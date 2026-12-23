//! stdio MCP server。被 doclens 等 MCP 宿主 spawn；只读 state / tokens，写 pending ack 与 events。
//! **不发长轮询**——GUI 守护没跑时所有工具返回明确错误。

use schemars::JsonSchema;
use rmcp::{ServerHandler, handler::server::router::tool::ToolRouter, handler::server::wrapper::Parameters, model::ErrorData, service::serve_server, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{stdin, stdout};

use crate::ilink::client::{Client, new_client_id};
use crate::store;
use crate::text;

const BRIDGE_DOWN: &str = "微信桥接未运行：请先启动 weixin-mcp（托盘守护），并确认已扫码登录";

#[derive(Clone)]
pub struct WeixinMcp {
    tool_router: ToolRouter<WeixinMcp>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NotifyParams {
    /// 要发送的文本（Markdown 会被剥离；参考资料节会被删除；超长自动分段）
    pub text: String,
    /// 收件人 user_id；省略 = owner（扫码者）
    #[serde(default)]
    pub to: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct NotifyOut {
    sent: usize,
    total_chars: usize,
    /// 为 false 表示发送时无 context_token（对方尚未回复过），微信端呈现可能不在同一会话
    context_token_used: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WaitReplyParams {
    /// 收件人 user_id；省略 = owner
    #[serde(default)]
    pub to: Option<String>,
    /// 最长等待秒数，默认 120，上限 600
    #[serde(default = "default_timeout")]
    pub timeout_s: u64,
    /// 为 true 时该条回复视为敏感（验证码等）：调用方不应把它写进任何持久记录
    #[serde(default)]
    pub sensitive: bool,
}

fn default_timeout() -> u64 {
    120
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FetchRepliesParams {
    /// 是否包含已过期（>24h）的回复
    #[serde(default)]
    pub include_expired: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplyItem {
    pub id: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
    pub ts: u64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Contact {
    pub id: String,
    pub name: String,
    pub token_ready: bool,
    /// 最近一次该联系人发消息的时间（pending 里最新一条），无则 None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_ms: Option<u64>,
}

#[tool_router]
impl WeixinMcp {
    fn new() -> Self {
        Self { tool_router: Self::tool_router() }
    }

    fn ctx(&self) -> Result<(store::State, String), ErrorData> {
        let st = store::read_state().map_err(internal)?;
        if !st.logged_in() {
            return Err(ErrorData::invalid_params("微信未登录：请在 weixin-mcp 托盘程序里扫码登录", None));
        }
        if !st.bridge_alive() {
            return Err(ErrorData::invalid_params(BRIDGE_DOWN, None));
        }
        let to = st.owner_id.clone();
        if to.is_empty() {
            return Err(ErrorData::invalid_params("owner 未绑定：请用微信给 bot 发一条任意消息", None));
        }
        Ok((st, to))
    }

    #[tool(description = "通过个人微信给用户（owner，默认）发一条文本通知。
适用于：长任务完成通知、向用户提问并期望回复、向用户索取验证码等。
文本会自动处理：删除「## 参考资料」节与 [N] 引用标记、剥离 Markdown 语法、超过 2000 字按段落分段顺序发送。
如需用户回复，发送后调用 wait_reply 等待。
返回 {sent, total_chars, context_token_used}。")]
    async fn notify(&self, Parameters(params): Parameters<NotifyParams>) -> Result<String, ErrorData> {
        let (st, owner) = self.ctx()?;
        let to = params.to.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(&owner).to_string();
        if to != owner {
            return Err(ErrorData::invalid_params("当前只支持向 owner 发送", None));
        }
        let login = st.login.as_ref().expect("checked");
        let token = store::read_tokens().map_err(internal)?.get(&to).map(|s| s.to_string()).unwrap_or_default();
        let client = Client::new(&login.base_url, &login.bot_token);

        let cleaned = text::clean(&params.text);
        if cleaned.is_empty() {
            return Err(ErrorData::invalid_params("文本清理后为空", None));
        }
        let segs = text::segment(&cleaned, text::SEGMENT_CHARS);
        let run_id = new_client_id();
        let mut sent = 0usize;
        for (i, s) in segs.iter().enumerate() {
            // 段间延迟：服务端对连续 sendmessage 限速（实测 ~1 分钟 8 条触发 ret=-2）
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(SEGMENT_GAP_MS)).await;
            }
            let status = send_with_retry(&client, &to, s, &token, &run_id).await?;
            store::append_event("out", summarize(s), &status).map_err(internal)?;
            sent += 1;
        }
        Ok(json!({ "sent": sent, "total_chars": cleaned.chars().count(), "context_token_used": !token.is_empty() }).to_string())
    }

    #[tool(description = "等待用户（owner）的微信回复。阻塞直到有回复或超时。
默认等待 120 秒，上限 600 秒。拉走的回复不会再次返回。
返回 {reply: {id, text, image_path?, ts}} 或 {timeout: true}。
若 reply.image_path 非空：**必须先用 inspect_image 工具查看该图片**再作答，不要凭空猜测图片内容。
sensitive=true 表示这是敏感内容（如验证码）：请勿写入任何持久记录或日志。")]
    async fn wait_reply(&self, Parameters(params): Parameters<WaitReplyParams>) -> Result<String, ErrorData> {
        let (_, owner) = self.ctx()?;
        let to = params.to.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(&owner).to_string();
        if to != owner {
            return Err(ErrorData::invalid_params("当前只支持等待 owner 的回复", None));
        }
        let timeout = std::time::Duration::from_secs(params.timeout_s.clamp(1, 600));
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(item) = take_pending(&to)? {
                return Ok(json!({ "reply": item, "sensitive": params.sensitive }).to_string());
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(json!({ "timeout": true, "pending": 0 }).to_string());
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    #[tool(description = "非阻塞拉取用户（owner）的所有未读微信回复（24 小时内）。拉走的不会再次返回。
返回 [{id, text, image_path?, ts}]。
若某条 image_path 非空：**必须先用 inspect_image 工具查看该图片**再作答。")]
    async fn fetch_replies(&self, Parameters(params): Parameters<FetchRepliesParams>) -> Result<String, ErrorData> {
        let (st, _) = self.ctx()?;
        let _ = st;
        let items = store::read_pending(params.include_expired).map_err(internal)?;
        let mut out = Vec::new();
        for p in items {
            store::ack_pending(&p.id).map_err(internal)?;
            out.push(ReplyItem { id: p.id, text: p.text, image_path: p.image_path, ts: p.ts });
        }
        Ok(json!(out).to_string())
    }

    #[tool(description = "列出可联系的微信用户（当前只有 owner = 扫码登录者）。
返回 [{id, name, token_ready, last_seen_ms?}]。token_ready=false 表示对方尚未回复过，发送可能不在同一会话。")]
    async fn contacts(&self) -> Result<String, ErrorData> {
        let (st, owner) = self.ctx()?;
        let _ = st;
        let token_ready = store::read_tokens().map_err(internal)?.get(&owner).is_some();
        let last_seen = store::read_pending(true).map_err(internal)?.iter().filter(|p| p.from == owner).map(|p| p.ts).max();
        Ok(json!([Contact { id: owner, name: "主人".into(), token_ready, last_seen_ms: last_seen }]).to_string())
    }
}

/// 取该用户最早一条未 ack 未过期回复并 ack
fn take_pending(user: &str) -> Result<Option<ReplyItem>, ErrorData> {
    let items = store::read_pending(false).map_err(internal)?;
    let Some(p) = items.into_iter().find(|p| p.from == user) else {
        return Ok(None);
    };
    store::ack_pending(&p.id).map_err(internal)?;
    Ok(Some(ReplyItem { id: p.id, text: p.text, image_path: p.image_path, ts: p.ts }))
}

/// 分段发送的段间间隔（保留：对服务端限速保险）
const SEGMENT_GAP_MS: u64 = 1500;

/// 真机 2026-12-23：`ret=-2 prepare failed` = **context_token 过期**，不是限速。
/// 已知数据点：持续出站可续期到 ≥23 min，28 min 失败；静默阈值见 DESIGN §11。
/// 重试无效，必须让收件人先发一条消息刷新 token。直接返回可操作的错误。
const ERRCODE_TOKEN_EXPIRED: i64 = -2;

async fn send_with_retry(client: &Client, to: &str, s: &str, token: &str, run_id: &str) -> Result<String, ErrorData> {
    match client.send_text(to, s, token, &new_client_id(), run_id).await {
        Ok(_) => Ok("ok".to_string()),
        Err(crate::ilink::IlinkError::Api { ret, .. }) if ret == ERRCODE_TOKEN_EXPIRED => Err(ErrorData::internal_error(
            "context_token 已过期。请先让用户给 bot 发一条任意消息刷新会话，再重试 notify。".to_string(),
            None,
        )),
        Err(e) => Err(net_err(e)),
    }
}

fn summarize(s: &str) -> String {
    let one: String = s.chars().take(40).collect();
    if s.chars().count() > 40 { format!("{one}…") } else { one }
}

fn internal(e: anyhow::Error) -> ErrorData {
    ErrorData::internal_error(e.to_string(), None)
}

fn net_err(e: crate::ilink::IlinkError) -> ErrorData {
    ErrorData::internal_error(format!("微信发送失败: {e}"), None)
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for WeixinMcp {
    /// rmcp 0.6.4 的 `#[tool_handler]` 不生成 `get_info`（宏展开确认），默认 ServerCapabilities 为空。
    /// 严格的 MCP 客户端会因未声明 tools capability 而不调 tools/list——必须手写。
    fn get_info(&self) -> rmcp::model::ServerInfo {
        let mut info = rmcp::model::ServerInfo::default();
        info.capabilities.tools = Some(rmcp::model::ToolsCapability { list_changed: None });
        info.server_info.name = "weixin-mcp".into();
        info.server_info.version = env!("CARGO_PKG_VERSION").into();
        info
    }
}

pub fn run_stdio() -> anyhow::Result<()> {
    store::init_logging(false)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let service = WeixinMcp::new();
        let running = serve_server(service, (stdin(), stdout())).await?;
        running.waiting().await?;
        Ok(())
    })
}
