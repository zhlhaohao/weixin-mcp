//! iLink 线上类型。字段名与腾讯包 `src/api/types.ts` 一致（snake_case，缺省即 omit）。
//!
//! 原则：所有数字 ID 按字符串处理（`message_id` 是 uint64，JS 会丢精度，Rust 不会，
//! 但保持与腾讯包一致的语义：lossless string）。

use serde::{Deserialize, Serialize};

pub const ILINK_VERSION: (u8, u8, u8) = (2, 4, 10);

/// `(major << 16) | (minor << 8) | patch`
pub fn client_version_int() -> u32 {
    (u32::from(ILINK_VERSION.0) << 16) | (u32::from(ILINK_VERSION.1) << 8) | u32::from(ILINK_VERSION.2)
}

pub fn channel_version() -> String {
    format!("{}.{}.{}", ILINK_VERSION.0, ILINK_VERSION.1, ILINK_VERSION.2)
}

pub const BOT_AGENT: &str = concat!("weixin-mcp/", env!("CARGO_PKG_VERSION"));

pub const DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
pub const DEFAULT_CDN_BASE_URL: &str = "https://novac2c.cdn.weixin.qq.com/c2c";

// ---------- 枚举（线上是裸数字，用 const 而非 enum 以容忍未知值） ----------

pub mod message_type {
    pub const USER: u8 = 1;
    pub const BOT: u8 = 2;
}

pub mod item_type {
    pub const TEXT: u8 = 1;
    pub const IMAGE: u8 = 2;
    pub const VOICE: u8 = 3;
    pub const FILE: u8 = 4;
    pub const VIDEO: u8 = 5;
    pub const TOOL_CALL_START: u8 = 11;
    pub const TOOL_CALL_RESULT: u8 = 12;
}

pub mod message_state {
    pub const NEW: u8 = 0;
    pub const GENERATING: u8 = 1;
    pub const FINISH: u8 = 2;
}

pub mod upload_media_type {
    pub const IMAGE: u8 = 1;
    pub const VIDEO: u8 = 2;
    pub const FILE: u8 = 3;
    pub const VOICE: u8 = 4;
}

/// token 失效 / 过期（2.4.5 起明确为 stale token，非普通会话超时）
pub const ERRCODE_STALE_TOKEN: i64 = -14;

// ---------- 请求公共部分 ----------

#[derive(Debug, Clone, Serialize)]
pub struct BaseInfo {
    pub channel_version: String,
    pub bot_agent: String,
}

impl BaseInfo {
    pub fn new() -> Self {
        Self { channel_version: channel_version(), bot_agent: BOT_AGENT.to_string() }
    }
}

impl Default for BaseInfo {
    fn default() -> Self {
        Self::new()
    }
}

// ---------- 媒体 ----------

/// CDN 媒体引用。`aes_key` 线上是 base64；编码方式不唯一（见 [`parse_media_aes_key`]）。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CdnMedia {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub encrypt_query_param: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub aes_key: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub encrypt_type: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub full_url: String,
}

fn is_zero(v: &u8) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TextItem {
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ImageItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<CdnMedia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb_media: Option<CdnMedia>,
    /// 原始 AES-128 key 的 hex 字符串（16 字节）。入站解密**优先**于 `media.aes_key`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub aeskey: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_size: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct VoiceItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<CdnMedia>,
    /// 1=pcm 2=adpcm 3=feature 4=speex 5=amr 6=silk 7=mp3 8=ogg-speex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode_type: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playtime: Option<u64>,
    /// 云端语音转文字
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct FileItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<CdnMedia>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_name: String,
    /// 线上是字符串
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub len: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct VideoItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<CdnMedia>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_size: Option<u64>,
}

/// 一条消息项。`type` 决定哪个 `*_item` 有效；未知 type 保留原始数字，调用方不得当文本。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MessageItem {
    #[serde(default)]
    pub r#type: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub msg_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_item: Option<TextItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_item: Option<ImageItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_item: Option<VoiceItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_item: Option<FileItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_item: Option<VideoItem>,
}

impl MessageItem {
    pub fn text(text: impl Into<String>) -> Self {
        Self { r#type: item_type::TEXT, msg_id: String::new(), text_item: Some(TextItem { text: text.into() }), image_item: None, voice_item: None, file_item: None, video_item: None }
    }
}

// ---------- 消息 ----------

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct WeixinMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// uint64 线上值；腾讯包统一 lossless string。兼容数字形态。
    #[serde(default, with = "lossless_u64", skip_serializing_if = "String::is_empty")]
    pub message_id: String,
    #[serde(default)]
    pub from_user_id: String,
    #[serde(default)]
    pub to_user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_time_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default)]
    pub message_type: u8,
    #[serde(default)]
    pub message_state: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item_list: Vec<MessageItem>,
    /// 会话上下文令牌：回复时原样回传，让消息落到正确会话窗口
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run_id: String,
}

/// 线上 `message_id` 可能是数字也可能是字符串；统一转字符串，不失真。
mod lossless_u64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(u64),
            Str(String),
        }
        match Option::<Raw>::deserialize(d)? {
            None => Ok(String::new()),
            Some(Raw::Num(n)) => Ok(n.to_string()),
            Some(Raw::Str(s)) => Ok(s),
        }
    }
}

// ---------- getupdates ----------

#[derive(Debug, Serialize)]
pub struct GetUpdatesReq {
    #[serde(rename = "get_updates_buf")]
    pub get_updates_buf: String,
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GetUpdatesResp {
    #[serde(default)]
    pub ret: i64,
    #[serde(default)]
    pub errcode: i64,
    #[serde(default)]
    pub errmsg: String,
    #[serde(default)]
    pub msgs: Vec<WeixinMessage>,
    #[serde(rename = "get_updates_buf", default)]
    pub get_updates_buf: String,
    #[serde(rename = "longpolling_timeout_ms", default)]
    pub longpolling_timeout_ms: Option<u64>,
}

// ---------- sendmessage ----------

#[derive(Debug, Serialize)]
pub struct SendMessageReq {
    pub msg: WeixinMessage,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SendMessageResp {
    #[serde(default, with = "lossless_u64_opt")]
    pub message_id: Option<String>,
    #[serde(default)]
    pub ret: i64,
    #[serde(default)]
    pub errmsg: String,
}

mod lossless_u64_opt {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(u64),
            Str(String),
        }
        Ok(Option::<Raw>::deserialize(d)?.map(|r| match r {
            Raw::Num(n) => n.to_string(),
            Raw::Str(s) => s,
        }))
    }
}

// ---------- typing / config ----------

#[derive(Debug, Serialize)]
pub struct GetConfigReq {
    pub ilink_user_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub context_token: String,
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GetConfigResp {
    #[serde(default)]
    pub ret: i64,
    #[serde(default)]
    pub errmsg: String,
    #[serde(default)]
    pub typing_ticket: String,
}

#[derive(Debug, Serialize)]
pub struct SendTypingReq {
    pub ilink_user_id: String,
    pub typing_ticket: String,
    /// 1 = typing，2 = cancel
    pub status: u8,
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RetOnly {
    #[serde(default)]
    pub ret: i64,
    #[serde(default)]
    pub errmsg: String,
}

impl RetOnly {
    pub fn ok(&self) -> bool {
        self.ret == 0
    }
}

// ---------- getuploadurl（第二版出站图片用，先占位） ----------

#[derive(Debug, Serialize)]
pub struct GetUploadUrlReq {
    pub filekey: String,
    pub media_type: u8,
    pub to_user_id: String,
    pub rawsize: u64,
    pub rawfilemd5: String,
    pub filesize: u64,
    pub no_need_thumb: bool,
    pub aeskey: String,
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GetUploadUrlResp {
    #[serde(default)]
    pub upload_param: String,
    #[serde(default)]
    pub upload_full_url: String,
    #[serde(default)]
    pub thumb_upload_param: String,
}

// ---------- 登录 ----------

#[derive(Debug, Serialize)]
pub struct GetBotQrcodeReq {
    /// 已绑定的本地 bot_token（最多 10 个），服务端据此识别已绑定 bot
    pub local_token_list: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GetBotQrcodeResp {
    #[serde(default)]
    pub qrcode: String,
    /// 二维码内容的 URL（`https://liteapp.weixin.qq.com/q/...`），自渲染成图
    #[serde(default)]
    pub qrcode_img_content: String,
    #[serde(default)]
    pub ret: i64,
    #[serde(default)]
    pub errmsg: String,
}

/// `get_qrcode_status` 原始响应；`status` 归一化见 [`super::login`]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct QrcodeStatusResp {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub ilink_bot_id: String,
    #[serde(default)]
    pub ilink_user_id: String,
    #[serde(default)]
    pub baseurl: String,
    #[serde(default)]
    pub redirect_host: String,
    #[serde(default)]
    pub ret: i64,
    #[serde(default)]
    pub errcode: i64,
    #[serde(default)]
    pub errmsg: String,
}

/// 登录成功后需要持久化的四元组 + owner
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginState {
    pub bot_token: String,
    pub base_url: String,
    pub ilink_bot_id: String,
    /// 扫码者 = owner
    pub ilink_user_id: String,
}

// ---------- 测试辅助 ----------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn client_version_matches_tencent() {
        assert_eq!(client_version_int(), 132_106);
        assert_eq!(channel_version(), "2.4.10");
    }

    #[test]
    fn message_id_lossless() {
        let m: WeixinMessage = serde_json::from_str(r#"{"message_id": 18446744073709551615, "from_user_id":"a@im.wechat"}"#).unwrap();
        assert_eq!(m.message_id, "18446744073709551615");
        let m: WeixinMessage = serde_json::from_str(r#"{"message_id": "42"}"#).unwrap();
        assert_eq!(m.message_id, "42");
        let m: WeixinMessage = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(m.message_id, "");
    }

    #[test]
    fn outbound_shape() {
        let req = SendMessageReq {
            msg: WeixinMessage {
                from_user_id: String::new(),
                to_user_id: "u@im.wechat".into(),
                client_id: "weixin-mcp-abc".into(),
                message_type: message_type::BOT,
                message_state: message_state::FINISH,
                item_list: vec![MessageItem::text("hi")],
                ..Default::default()
            },
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains(r#""from_user_id":""#), "from_user_id 必须出现且为空串: {s}");
        assert!(s.contains(r#""message_type":2"#));
        assert!(!s.contains("context_token"), "空 context_token 应 omit");
        assert!(!s.contains("message_id"), "空 message_id 应 omit");
    }
}
