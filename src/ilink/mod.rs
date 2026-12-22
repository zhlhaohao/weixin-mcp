//! iLink 协议层：HTTP / 类型 / 登录状态机 / 媒体加解密。不知道文件、MCP、GUI。

pub mod client;
pub mod login;
pub mod media;
pub mod types;

pub use client::{Client, IlinkError};
pub use login::{LoginSession, LoginStep};

use std::time::Duration;

/// 入站一条消息的扁平化结果（供 bridge / store 消费）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundItem {
    pub text: String,
    /// 非空表示已落盘的图片绝对路径
    pub image_path: Option<String>,
}

impl InboundItem {
    pub fn text_only(s: impl Into<String>) -> Self {
        Self { text: s.into(), image_path: None }
    }
}

/// 把 `item_list` 扁平化：文本/语音转文字取 text，图片下载解密落盘，文件视频只记名。
/// `client` 需要 bot_token 用于 CDN（CDN 下载不需要 token，但复用其 http）。
pub async fn flatten_items(
    http: &reqwest::Client,
    cdn_base: &str,
    items: &[types::MessageItem],
    inbox_dir: &std::path::Path,
    ts_ms: u64,
) -> Vec<InboundItem> {
    let mut out = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match item.r#type {
            types::item_type::TEXT => {
                if let Some(t) = &item.text_item {
                    if !t.text.trim().is_empty() {
                        out.push(InboundItem::text_only(t.text.clone()));
                    }
                }
            }
            types::item_type::VOICE => {
                if let Some(v) = &item.voice_item {
                    if !v.text.trim().is_empty() {
                        out.push(InboundItem::text_only(format!("[语音] {}", v.text)));
                    } else {
                        out.push(InboundItem::text_only("[语音（无转写）]"));
                    }
                }
            }
            types::item_type::IMAGE => {
                let path = match download_image(http, cdn_base, item, inbox_dir, ts_ms, i).await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("image download failed: {e}");
                        out.push(InboundItem::text_only("[图片（下载失败）]"));
                        continue;
                    }
                };
                out.push(InboundItem { text: String::new(), image_path: Some(path) });
            }
            types::item_type::FILE => {
                let name = item.file_item.as_ref().map(|f| f.file_name.as_str()).unwrap_or("");
                out.push(InboundItem::text_only(if name.is_empty() { "[文件]".into() } else { format!("[文件: {name}]") }));
            }
            types::item_type::VIDEO => out.push(InboundItem::text_only("[视频]")),
            _ => {} // 11/12 工具进度与未知类型：忽略，绝不当文本
        }
    }
    out
}

async fn download_image(
    http: &reqwest::Client,
    cdn_base: &str,
    item: &types::MessageItem,
    inbox_dir: &std::path::Path,
    ts_ms: u64,
    idx: usize,
) -> anyhow::Result<String> {
    use anyhow::Context;
    let img = item.image_item.as_ref().context("image_item missing")?;
    let media = img.media.as_ref().or(img.thumb_media.as_ref()).context("media missing")?;
    let key_hex = img.aeskey.clone();
    let media_key = media.aes_key.clone();
    let key = if !key_hex.is_empty() { media::inbound_image_key(&key_hex, "")? } else { media::parse_media_aes_key(&media_key)? };

    let url = if !media.full_url.is_empty() {
        media.full_url.clone()
    } else if !media.encrypt_query_param.is_empty() {
        format!("{cdn_base}/download?encrypted_query_param={}", urlencode(&media.encrypt_query_param))
    } else {
        anyhow::bail!("no download url");
    };
    let bytes = Client::cdn_download(http, &url, Duration::from_secs(30), 100 * 1024 * 1024).await?;
    let plain = media::decrypt_ecb(&key, &bytes)?;

    std::fs::create_dir_all(inbox_dir)?;
    let ext = sniff_ext(&plain);
    let path = inbox_dir.join(format!("{ts_ms}_{idx}.{ext}"));
    std::fs::write(&path, &plain)?;
    Ok(path.to_string_lossy().into_owned())
}

fn sniff_ext(b: &[u8]) -> &'static str {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if b.starts_with(b"\x89PNG") {
        "png"
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "webp"
    } else if b.starts_with(b"GIF8") {
        "gif"
    } else {
        "bin"
    }
}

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
