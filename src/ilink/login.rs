//! 扫码登录状态机。把 `get_qrcode_status` 的原始响应归一化为有限状态，
//! 调用方（GUI / CLI）只面对 [`LoginStep`]。
//!
//! 策略常量（腾讯包 2.4.6 客户端策略，非服务端保证）：二维码本地 TTL 5 分钟、
//! 整体等待 ~480s、过期/被限制最多刷新 3 次。

use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::client::{Client, IlinkError};
use super::types::{DEFAULT_BASE_URL, LoginState, QrcodeStatusResp};

#[derive(Debug, Error)]
pub enum LoginError {
    #[error(transparent)]
    Ilink(#[from] IlinkError),
    #[error("invalid redirect host: {0}")]
    BadRedirectHost(String),
    #[error("invalid verification code")]
    BadVerifyCode,
    #[error("login response missing token")]
    MissingToken,
    #[error("login response missing ilink_bot_id")]
    MissingBotId,
}

/// 归一化状态
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoginStep {
    /// 等待扫码
    Wait,
    /// 已扫码，等待手机确认
    Scanned,
    /// 需要数字验证码
    NeedVerifyCode,
    /// 验证码错太多次，被限制——应刷新二维码
    VerifyCodeBlocked,
    /// 二维码过期——应刷新
    Expired,
    /// 轮询需切换 IDC 节点
    Redirect { host: String },
    /// 账号已绑定到本客户端（本地有 token 才算成功）
    AlreadyBound,
    /// 用户取消
    Denied,
    /// 登录完成
    Confirmed(LoginState),
}

fn redirect_host_valid(host: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(?:[a-z0-9-]+\.)+(?:weixin\.qq\.com|wechat\.com)$").expect("regex"));
    re.is_match(host)
}

/// 把一次 `get_qrcode_status` 响应归一化
pub fn normalize(resp: &QrcodeStatusResp) -> Result<LoginStep, LoginError> {
    let s = resp.status.as_str();
    match s {
        "binded_redirect" => Ok(LoginStep::AlreadyBound),
        "verify_code_blocked" => Ok(LoginStep::VerifyCodeBlocked),
        "expired" => Ok(LoginStep::Expired),
        "cancel" | "canceled" | "denied" => Ok(LoginStep::Denied),
        "confirmed" => {
            if resp.bot_token.is_empty() {
                return Err(LoginError::MissingToken);
            }
            if resp.ilink_bot_id.is_empty() {
                return Err(LoginError::MissingBotId);
            }
            Ok(LoginStep::Confirmed(LoginState {
                bot_token: resp.bot_token.trim().to_string(),
                base_url: if resp.baseurl.trim().is_empty() { DEFAULT_BASE_URL.to_string() } else { resp.baseurl.trim().trim_end_matches('/').to_string() },
                ilink_bot_id: resp.ilink_bot_id.trim().to_string(),
                ilink_user_id: resp.ilink_user_id.trim().to_string(),
            }))
        }
        "need_verifycode" | "confirmed_but_need_verifycode" => Ok(LoginStep::NeedVerifyCode),
        "scaned_but_redirect" => {
            let host = resp.redirect_host.trim();
            if host.is_empty() || !redirect_host_valid(host) {
                return Err(LoginError::BadRedirectHost(host.to_string()));
            }
            Ok(LoginStep::Redirect { host: host.to_string() })
        }
        "wait" | "scaned" => Ok(LoginStep::Wait.or_scanned(s == "scaned")),
        _ => Ok(LoginStep::Wait),
    }
}

impl LoginStep {
    fn or_scanned(self, scanned: bool) -> Self {
        if scanned { LoginStep::Scanned } else { self }
    }
}

/// 一次登录会话。持有二维码标识与当前轮询 host。
pub struct LoginSession {
    pub qrcode: String,
    pub qrcode_img_content: String,
    pub poll_base_url: String,
    http: reqwest::Client,
    pub started_at: std::time::Instant,
}

impl LoginSession {
    /// 申请二维码。`local_tokens` 为本地已有 bot_token（≤10），用于识别已绑定账号。
    pub async fn begin(local_tokens: Vec<String>) -> Result<Self, LoginError> {
        let tokens: Vec<String> = local_tokens.into_iter().filter(|t| !t.is_empty()).take(10).collect();
        let (resp, http) = Client::get_bot_qrcode(DEFAULT_BASE_URL, tokens).await?;
        if resp.qrcode.is_empty() || resp.qrcode_img_content.is_empty() {
            return Err(IlinkError::Api { endpoint: "get_bot_qrcode".into(), ret: resp.ret, errcode: 0, msg: format!("empty qrcode fields: {}", resp.errmsg) }.into());
        }
        Ok(Self {
            qrcode: resp.qrcode,
            qrcode_img_content: resp.qrcode_img_content,
            poll_base_url: DEFAULT_BASE_URL.to_string(),
            http,
            started_at: std::time::Instant::now(),
        })
    }

    pub fn expired_locally(&self) -> bool {
        self.started_at.elapsed() > Duration::from_secs(300)
    }

    /// 轮询一次（服务端 hold ≤35s）。`verify_code` 仅在 [`LoginStep::NeedVerifyCode`] 后传入。
    pub async fn poll(&mut self, verify_code: &str) -> Result<LoginStep, LoginError> {
        if !verify_code.is_empty() && !verify_code.chars().all(|c| c.is_ascii_digit()) {
            return Err(LoginError::BadVerifyCode);
        }
        match Client::get_qrcode_status(&self.http, &self.poll_base_url, &self.qrcode, verify_code, Duration::from_secs(35)).await {
            Ok(resp) => {
                let step = normalize(&resp)?;
                if let LoginStep::Redirect { host } = &step {
                    self.poll_base_url = format!("https://{host}");
                }
                Ok(step)
            }
            // 客户端超时 / 临时不可用 / 连接错误 → 视为 wait 继续（对齐腾讯包）
            Err(IlinkError::Network { kind: "timeout", .. }) | Err(IlinkError::Unavailable(_)) => Ok(LoginStep::Wait),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: &str) -> QrcodeStatusResp {
        QrcodeStatusResp { status: status.into(), ..Default::default() }
    }

    #[test]
    fn normalizes_all_states() {
        assert_eq!(normalize(&resp("wait")).unwrap(), LoginStep::Wait);
        assert_eq!(normalize(&resp("scaned")).unwrap(), LoginStep::Scanned);
        assert_eq!(normalize(&resp("need_verifycode")).unwrap(), LoginStep::NeedVerifyCode);
        assert_eq!(normalize(&resp("verify_code_blocked")).unwrap(), LoginStep::VerifyCodeBlocked);
        assert_eq!(normalize(&resp("expired")).unwrap(), LoginStep::Expired);
        assert_eq!(normalize(&resp("binded_redirect")).unwrap(), LoginStep::AlreadyBound);
        assert_eq!(normalize(&resp("denied")).unwrap(), LoginStep::Denied);
        assert_eq!(normalize(&resp("whatever_new")).unwrap(), LoginStep::Wait);
    }

    #[test]
    fn redirect_host_whitelist() {
        let mut r = resp("scaned_but_redirect");
        r.redirect_host = "ilinkai.weixin.qq.com".into();
        assert_eq!(normalize(&r).unwrap(), LoginStep::Redirect { host: "ilinkai.weixin.qq.com".into() });
        for bad in ["evil.com", "weixin.qq.com.evil.com", "https://x.weixin.qq.com", "x weixin.qq.com", ""] {
            r.redirect_host = bad.into();
            assert!(matches!(normalize(&r), Err(LoginError::BadRedirectHost(_))), "{bad} should be rejected");
        }
    }

    #[test]
    fn confirmed_requires_fields() {
        let mut r = resp("confirmed");
        assert!(matches!(normalize(&r), Err(LoginError::MissingToken)));
        r.bot_token = "tok".into();
        assert!(matches!(normalize(&r), Err(LoginError::MissingBotId)));
        r.ilink_bot_id = "b@im.bot".into();
        r.ilink_user_id = "u@im.wechat".into();
        r.baseurl = "https://node.example/weixin/".into();
        match normalize(&r).unwrap() {
            LoginStep::Confirmed(s) => {
                assert_eq!(s.base_url, "https://node.example/weixin", "trailing slash trimmed");
                assert_eq!(s.ilink_user_id, "u@im.wechat");
            }
            other => panic!("{other:?}"),
        }
        // 空 baseurl 回退默认
        r.baseurl = "".into();
        assert!(matches!(normalize(&r).unwrap(), LoginStep::Confirmed(s) if s.base_url == DEFAULT_BASE_URL));
    }
}
