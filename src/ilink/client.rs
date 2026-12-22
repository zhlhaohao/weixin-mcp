//! iLink HTTP 客户端。只做请求/响应/校验，不碰文件。
//!
//! 三层成功条件（缺一不可）：网络成功 → HTTP 2xx + JSON 可解析 → `ret`/`errcode` 为 0 或缺省。
//! HTTP 200 ≠ 已投递。

use std::time::Duration;

use base64::Engine;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
use tracing::debug;

use super::types::*;

#[derive(Debug, Error)]
pub enum IlinkError {
    #[error("network {kind}: {source}")]
    Network { kind: &'static str, #[source] source: reqwest::Error },
    #[error("http {status} {endpoint}: {body}")]
    Http { status: u16, endpoint: String, body: String },
    #[error("json parse failed: {0}")]
    Json(#[source] serde_json::Error),
    #[error("api {endpoint} ret={ret} errcode={errcode} {msg}")]
    Api { endpoint: String, ret: i64, errcode: i64, msg: String },
    /// 服务端临时不可用（登录接口 408/429/5xx），调用方应重试
    #[error("ilink temporarily unavailable: {0}")]
    Unavailable(String),
}

impl IlinkError {
    pub fn is_stale_token(&self) -> bool {
        matches!(self, IlinkError::Api { ret, errcode, .. } if *ret == ERRCODE_STALE_TOKEN || *errcode == ERRCODE_STALE_TOKEN)
    }

    /// 网络层错误分类（对齐腾讯包 2.4.5：dns / tcp / tls / timeout / unknown）
    pub fn net_kind(e: &reqwest::Error) -> &'static str {
        if e.is_timeout() {
            "timeout"
        } else if e.is_connect() {
            let s = e.to_string().to_ascii_lowercase();
            if s.contains("dns") || s.contains("resolve") || s.contains("enotfound") || s.contains("gai") {
                "dns"
            } else if s.contains("tls") || s.contains("ssl") || s.contains("cert") {
                "tls"
            } else {
                "tcp"
            }
        } else {
            "unknown"
        }
    }
}

#[derive(Clone)]
pub struct Client {
    pub base_url: String,
    pub bot_token: String,
    http: reqwest::Client,
}

pub trait ApiResp: DeserializeOwned {
    fn ret(&self) -> i64;
    fn errcode(&self) -> i64;
    fn errmsg(&self) -> &str;
}

macro_rules! impl_api_resp {
    ($($t:ty),*) => {$(
        impl ApiResp for $t {
            fn ret(&self) -> i64 { self.ret }
            fn errcode(&self) -> i64 { self.errcode }
            fn errmsg(&self) -> &str { &self.errmsg }
        }
    )*};
}

impl_api_resp!(GetUpdatesResp, QrcodeStatusResp);

// 无 errcode 字段的响应：errcode 恒 0
macro_rules! impl_api_resp_no_errcode {
    ($($t:ty),*) => {$(
        impl ApiResp for $t {
            fn ret(&self) -> i64 { self.ret }
            fn errcode(&self) -> i64 { 0 }
            fn errmsg(&self) -> &str { &self.errmsg }
        }
    )*};
}

impl_api_resp_no_errcode!(SendMessageResp, GetConfigResp, RetOnly);

impl Client {
    pub fn new(base_url: &str, bot_token: &str) -> Self {
        Self::with_timeout(base_url, bot_token, Duration::from_secs(40))
    }

    pub fn with_timeout(base_url: &str, bot_token: &str, default_timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .timeout(default_timeout)
            // 登录接口禁止自动重定向（只认协议验证过的 redirect_host）；业务接口也无需跟随
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");
        Self { base_url: base_url.trim_end_matches('/').to_string(), bot_token: bot_token.to_string(), http }
    }

    pub fn http_clone(&self) -> reqwest::Client {
        self.http.clone()
    }

    fn uin() -> String {
        let n: u32 = rand::random();
        base64::engine::general_purpose::STANDARD.encode(n.to_string().as_bytes())
    }

    fn headers(&self, with_token: bool) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("iLink-App-Id", HeaderValue::from_static("bot"));
        h.insert("iLink-App-ClientVersion", HeaderValue::from_str(&client_version_int().to_string()).unwrap());
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h.insert("AuthorizationType", HeaderValue::from_static("ilink_bot_token"));
        if let Ok(v) = HeaderValue::from_str(&Self::uin()) {
            h.insert("X-WECHAT-UIN", v);
        }
        if with_token && !self.bot_token.is_empty() {
            if let Ok(v) = HeaderValue::from_str(&format!("Bearer {}", self.bot_token)) {
                h.insert("Authorization", v);
            }
        }
        h
    }

    fn url(&self, endpoint: &str) -> String {
        format!("{}/{}", self.base_url, endpoint.trim_start_matches('/'))
    }

    /// 登录接口专用：只带 app 头，不带 token / AuthorizationType / UIN（对齐腾讯包 2.4.6 GET 最小集合）
    fn login_headers(&self) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("iLink-App-Id", HeaderValue::from_static("bot"));
        h.insert("iLink-App-ClientVersion", HeaderValue::from_str(&client_version_int().to_string()).unwrap());
        h
    }

    async fn parse<T: ApiResp>(resp: reqwest::Response, endpoint: &str) -> Result<T, IlinkError> {
        let status = resp.status();
        let text = resp.text().await.map_err(|e| IlinkError::Network { kind: IlinkError::net_kind(&e), source: e })?;
        if !status.is_success() {
            return Err(IlinkError::Http { status: status.as_u16(), endpoint: endpoint.into(), body: text.chars().take(300).collect() });
        }
        if text.trim().is_empty() {
            // 腾讯包：空体按 {} 处理
            return serde_json::from_str("{}").map_err(|e| IlinkError::Json(e));
        }
        // iLink 可能返回 Content-Type: octet-stream，reqwest 的 text() 不受影响，手动解析
        let v: T = serde_json::from_str(&text).map_err(IlinkError::Json)?;
        let (ret, errcode) = (v.ret(), v.errcode());
        if ret != 0 || errcode != 0 {
            return Err(IlinkError::Api { endpoint: endpoint.into(), ret, errcode, msg: v.errmsg().chars().take(200).collect() });
        }
        Ok(v)
    }

    pub async fn post<R: ApiResp>(&self, endpoint: &str, body: &impl Serialize, timeout: Duration) -> Result<R, IlinkError> {
        let url = self.url(endpoint);
        debug!(endpoint, "POST");
        let resp = self
            .http
            .post(&url)
            .headers(self.headers(true))
            .timeout(timeout)
            .json(body)
            .send()
            .await
            .map_err(|e| IlinkError::Network { kind: IlinkError::net_kind(&e), source: e })?;
        Self::parse(resp, endpoint).await
    }

    // ---------- 业务接口 ----------

    pub async fn get_updates(&self, buf: &str, timeout: Duration) -> Result<GetUpdatesResp, IlinkError> {
        self.post(
            "ilink/bot/getupdates",
            &GetUpdatesReq { get_updates_buf: buf.to_string(), base_info: BaseInfo::new() },
            timeout,
        )
        .await
    }

    /// 发送一条 TEXT。`context_token` 为空时照发（对齐腾讯包：warn 不阻断）。
    pub async fn send_text(&self, to: &str, text: &str, context_token: &str, client_id: &str, run_id: &str) -> Result<SendMessageResp, IlinkError> {
        if context_token.is_empty() {
            tracing::warn!("send_text: context_token missing for to={to}, sending without context");
        }
        let msg = WeixinMessage {
            from_user_id: String::new(),
            to_user_id: to.to_string(),
            client_id: client_id.to_string(),
            message_type: message_type::BOT,
            message_state: message_state::FINISH,
            item_list: vec![MessageItem::text(text)],
            context_token: context_token.to_string(),
            run_id: run_id.to_string(),
            ..Default::default()
        };
        self.post("ilink/bot/sendmessage", &SendMessageReq { msg }, Duration::from_secs(15)).await
    }

    pub async fn get_config(&self, user_id: &str, context_token: &str) -> Result<GetConfigResp, IlinkError> {
        self.post(
            "ilink/bot/getconfig",
            &GetConfigReq { ilink_user_id: user_id.to_string(), context_token: context_token.to_string(), base_info: BaseInfo::new() },
            Duration::from_secs(10),
        )
        .await
    }

    pub async fn send_typing(&self, user_id: &str, ticket: &str, typing: bool) -> Result<RetOnly, IlinkError> {
        self.post(
            "ilink/bot/sendtyping",
            &SendTypingReq {
                ilink_user_id: user_id.to_string(),
                typing_ticket: ticket.to_string(),
                status: if typing { 1 } else { 2 },
                base_info: BaseInfo::new(),
            },
            Duration::from_secs(10),
        )
        .await
    }

    pub async fn notify_start(&self) -> Result<RetOnly, IlinkError> {
        self.post("ilink/bot/msg/notifystart", &BaseInfo::new(), Duration::from_secs(10)).await
    }

    pub async fn notify_stop(&self) -> Result<RetOnly, IlinkError> {
        self.post("ilink/bot/msg/notifystop", &BaseInfo::new(), Duration::from_secs(5)).await
    }

    // ---------- 登录接口（固定入口，不带 token） ----------

    pub async fn get_bot_qrcode(base_url: &str, local_tokens: Vec<String>) -> Result<(GetBotQrcodeResp, reqwest::Client), IlinkError> {
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("reqwest client");
        let url = format!("{}/ilink/bot/get_bot_qrcode?bot_type=3", base_url.trim_end_matches('/'));
        let mut h = HeaderMap::new();
        h.insert("iLink-App-Id", HeaderValue::from_static("bot"));
        h.insert("iLink-App-ClientVersion", HeaderValue::from_str(&client_version_int().to_string()).unwrap());
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        h.insert("AuthorizationType", HeaderValue::from_static("ilink_bot_token"));
        if let Ok(v) = HeaderValue::from_str(&Self::uin()) {
            h.insert("X-WECHAT-UIN", v);
        }
        let resp = http.post(&url).headers(h).timeout(Duration::from_secs(15)).json(&GetBotQrcodeReq { local_token_list: local_tokens }).send().await.map_err(|e| IlinkError::Network { kind: IlinkError::net_kind(&e), source: e })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| IlinkError::Network { kind: IlinkError::net_kind(&e), source: e })?;
        if status == 408 || status == 429 || status.as_u16() >= 500 {
            return Err(IlinkError::Unavailable(format!("get_bot_qrcode HTTP {status}")));
        }
        if !status.is_success() {
            return Err(IlinkError::Http { status: status.as_u16(), endpoint: "get_bot_qrcode".into(), body: text.chars().take(300).collect() });
        }
        let v: GetBotQrcodeResp = serde_json::from_str(&text).map_err(IlinkError::Json)?;
        Ok((v, http))
    }

    /// GET 状态轮询。网络超时/5xx/不达按 `wait` 处理由调用方决定；这里只透传错误。
    pub async fn get_qrcode_status(http: &reqwest::Client, base_url: &str, qrcode: &str, verify_code: &str, timeout: Duration) -> Result<QrcodeStatusResp, IlinkError> {
        let mut url = format!("{}/ilink/bot/get_qrcode_status?qrcode={}", base_url.trim_end_matches('/'), urlencode(qrcode));
        if !verify_code.is_empty() {
            url.push_str(&format!("&verify_code={}", urlencode(verify_code)));
        }
        let mut h = HeaderMap::new();
        h.insert("iLink-App-Id", HeaderValue::from_static("bot"));
        h.insert("iLink-App-ClientVersion", HeaderValue::from_str(&client_version_int().to_string()).unwrap());
        let resp = http.get(&url).headers(h).timeout(timeout).send().await.map_err(|e| IlinkError::Network { kind: IlinkError::net_kind(&e), source: e })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| IlinkError::Network { kind: IlinkError::net_kind(&e), source: e })?;
        if status == 408 || status == 429 || status.as_u16() >= 500 {
            return Err(IlinkError::Unavailable(format!("get_qrcode_status HTTP {status}")));
        }
        if !status.is_success() {
            return Err(IlinkError::Http { status: status.as_u16(), endpoint: "get_qrcode_status".into(), body: text.chars().take(300).collect() });
        }
        serde_json::from_str(&text).map_err(IlinkError::Json)
    }

    // ---------- CDN ----------

    pub async fn cdn_download(http: &reqwest::Client, url: &str, timeout: Duration, max_bytes: usize) -> Result<Vec<u8>, IlinkError> {
        let resp = http.get(url).timeout(timeout).send().await.map_err(|e| IlinkError::Network { kind: IlinkError::net_kind(&e), source: e })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(IlinkError::Http { status: status.as_u16(), endpoint: "cdn/download".into(), body: body.chars().take(200).collect() });
        }
        if let Some(len) = resp.content_length() {
            if len as usize > max_bytes {
                return Err(IlinkError::Unavailable(format!("cdn body too large: {len}")));
            }
        }
        let bytes = resp.bytes().await.map_err(|e| IlinkError::Network { kind: IlinkError::net_kind(&e), source: e })?;
        if bytes.len() > max_bytes {
            return Err(IlinkError::Unavailable(format!("cdn body too large: {}", bytes.len())));
        }
        Ok(bytes.to_vec())
    }
}

/// 最小 percent-encoding（qrcode / verify_code 只含 URL 安全字符，防御性处理）
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn new_client_id() -> String {
    use rand::RngCore;
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    format!("weixin-mcp-{}", hex::encode(b))
}
