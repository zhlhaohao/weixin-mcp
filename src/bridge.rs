//! 入站长轮询守护：getupdates → 过滤 owner → 图片落盘 → pending + events → 心跳。
//!
//! 同时承载 CLI 子命令 `login` / `poll`（GUI 的前置验证路径）。

use std::time::Duration;

use anyhow::{Result, bail};
use tokio::sync::watch;

use crate::ilink::{Client, IlinkError, LoginSession, LoginStep, flatten_items};
use crate::store;

/// 长轮询失败退避（腾讯包 2.4.5）：普通 2s；连续 3 次后 30s
const BACKOFF_NORMAL: Duration = Duration::from_secs(2);
const BACKOFF_AFTER_STREAK: Duration = Duration::from_secs(30);
const BACKOFF_STREAK: u32 = 3;

/// 守护状态，供 GUI 展示
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeStatus {
    NotLoggedIn,
    Connecting,
    Online { last_poll_ms: u64 },
    /// token 失效（-14），需重新登录
    StaleToken,
    Backoff { until_ms: u64, reason: String },
}

/// 守护运行时事件（GUI 订阅）
#[derive(Debug, Clone)]
pub enum BridgeEvent {
    Status(BridgeStatus),
    Inbound { from: String, summary: String },
    Error(String),
}

/// 运行守护直到 `shutdown` 变 true。`emit` 用于向 GUI 推事件。
pub async fn run<F>(mut shutdown: watch::Receiver<bool>, mut emit: F) -> Result<()>
where
    F: FnMut(BridgeEvent) + Send,
{
    let st = store::read_state()?;
    let Some(login) = st.login.clone().filter(|l| !l.bot_token.is_empty()) else {
        emit(BridgeEvent::Status(BridgeStatus::NotLoggedIn));
        bail!("not logged in");
    };
    let owner = st.owner_id.clone();
    let client = Client::new(&login.base_url, &login.bot_token);
    let cdn_base = crate::ilink::types::DEFAULT_CDN_BASE_URL.to_string();

    emit(BridgeEvent::Status(BridgeStatus::Connecting));
    // 入口即写心跳：否则首个长轮询 hold 期间（≤35s）MCP 会误判守护未运行
    store::update_state(|s| s.heartbeat_ms = now_ms())?;
    // 生命周期通知：最佳努力，不阻断
    if let Err(e) = client.notify_start().await {
        tracing::warn!("notifystart failed (ignored): {e}");
    }

    let mut streak = 0u32;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let buf = store::read_state()?.sync_buf;
        let timeout = Duration::from_secs(35);
        let owner2 = owner.clone();
        let inbox = store::inbox_dir()?;
        match client.get_updates(&buf, timeout).await {
            Ok(resp) => {
                streak = 0;
                let mut dirty = resp.get_updates_buf != buf;
                if dirty {
                    store::update_state(|s| s.sync_buf = resp.get_updates_buf.clone())?;
                }
                let owner = owner2.clone();
                for msg in &resp.msgs {
                    if msg.message_type != crate::ilink::types::message_type::USER {
                        continue;
                    }
                    let from = msg.from_user_id.trim();
                    if from.is_empty() {
                        continue;
                    }
                    // owner 绑定：未绑定时第一个发件人成为 owner（真机验证扫码者路径失败时的回退）
                    if owner.is_empty() {
                        tracing::info!("binding owner from first sender");
                        store::update_state(|s| s.owner_id = from.to_string())?;
                    } else if from != owner {
                        tracing::info!("ignore non-owner sender");
                        continue;
                    }
                    // context_token 缓存
                    if !msg.context_token.is_empty() {
                        let tok = msg.context_token.clone();
                        let f = from.to_string();
                        store::update_tokens(|t| t.set(&f, &tok))?;
                    }
                    let ts = msg.create_time_ms.unwrap_or_else(|| now_ms());
                    let items = flatten_items(&client_http(&client), &cdn_base, &msg.item_list, &inbox, ts).await;
                    let has_image = items.iter().any(|i| i.image_path.is_some());
                    for it in items {
                        if it.text.is_empty() && it.image_path.is_none() {
                            continue;
                        }
                        let text = if has_image && it.text.is_empty() { "[图片]".to_string() } else { it.text.clone() };
                        let p = store::Pending {
                            id: if msg.message_id.is_empty() { crate::ilink::client::new_client_id() } else { msg.message_id.clone() },
                            from: from.to_string(),
                            text,
                            image_path: it.image_path.clone(),
                            ts,
                        };
                        store::append_pending(&p)?;
                        store::append_event("in", if p.image_path.is_some() { "[来自 owner] 图片" } else { "[来自 owner] 文本" }, "")?;
                        emit(BridgeEvent::Inbound { from: from.to_string(), summary: if p.image_path.is_some() { "[图片]".into() } else { "[文本]".into() } });
                        dirty = true;
                    }
                }
                let ts = now_ms();
                store::update_state(|s| s.heartbeat_ms = ts)?;
                emit(BridgeEvent::Status(BridgeStatus::Online { last_poll_ms: ts }));
            }
            Err(e) => {
                if e.is_stale_token() {
                    tracing::error!("bot token stale (-14); stopping poller");
                    emit(BridgeEvent::Status(BridgeStatus::StaleToken));
                    // 对齐腾讯包：暂停该账号全部请求 1 小时；这里直接退出，GUI 提示重新登录
                    break;
                }
                streak += 1;
                let wait = if streak >= BACKOFF_STREAK { BACKOFF_AFTER_STREAK } else { BACKOFF_NORMAL };
                if streak == BACKOFF_STREAK {
                    streak = 0; // 重置计数，但本次用长退避
                }
                let msg = describe(&e);
                tracing::warn!("getupdates failed ({msg}); backoff {wait:?}");
                let until = now_ms() + wait.as_millis() as u64;
                emit(BridgeEvent::Status(BridgeStatus::Backoff { until_ms: until, reason: msg.clone() }));
                emit(BridgeEvent::Error(msg));
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = shutdown.changed() => break,
                }
            }
        }
    }
    if let Err(e) = client.notify_stop().await {
        tracing::warn!("notifystop failed (ignored): {e}");
    }
    Ok(())
}

fn client_http(c: &Client) -> reqwest::Client {
    c.http_clone()
}

fn describe(e: &IlinkError) -> String {
    match e {
        IlinkError::Network { kind, .. } => format!("network/{kind}"),
        IlinkError::Http { status, .. } => format!("http {status}"),
        IlinkError::Api { ret, errcode, msg, .. } => format!("api ret={ret} errcode={errcode} {msg}"),
        other => other.to_string(),
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

// ---------- CLI ----------

/// `weixin-mcp login`：终端二维码
pub fn cli_login() -> Result<()> {
    store::init_logging(false)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let existing = store::read_state()?.login.map(|l| l.bot_token).unwrap_or_default();
        let mut sess = LoginSession::begin(vec![existing.clone()]).await?;
        eprintln!("请用微信扫描以下二维码（或打开 {}）：", sess.qrcode_img_content);
        print_qr_terminal(&sess.qrcode_img_content);
        let mut verify = String::new();
        let mut refreshes = 0u32;
        loop {
            if sess.expired_locally() {
                if refreshes >= 3 {
                    bail!("二维码多次过期，退出");
                }
                refreshes += 1;
                eprintln!("[二维码过期，刷新 #{refreshes}]");
                sess = LoginSession::begin(vec![existing.clone()]).await?;
                print_qr_terminal(&sess.qrcode_img_content);
                verify.clear();
            }
            match sess.poll(&verify).await? {
                LoginStep::Wait => continue,
                LoginStep::Scanned => eprintln!("[已扫码，请在手机上确认]"),
                LoginStep::NeedVerifyCode => {
                    eprint!("[需要验证码] 请输入数字: ");
                    verify = read_line()?;
                    continue;
                }
                LoginStep::VerifyCodeBlocked => {
                    refreshes += 1;
                    if refreshes > 3 {
                        bail!("验证码被限制");
                    }
                    eprintln!("[验证码错误次数过多，刷新二维码]");
                    sess = LoginSession::begin(vec![existing.clone()]).await?;
                    print_qr_terminal(&sess.qrcode_img_content);
                    verify.clear();
                }
                LoginStep::Expired => {
                    sess = LoginSession::begin(vec![existing.clone()]).await?;
                    print_qr_terminal(&sess.qrcode_img_content);
                }
                LoginStep::Redirect { .. } => continue,
                LoginStep::AlreadyBound => {
                    if !existing.is_empty() {
                        eprintln!("[已绑定，沿用本地登录态]");
                        return Ok(());
                    }
                    eprintln!("[服务端返回已绑定，但本地无登录态；请重新扫码]");
                    sess = LoginSession::begin(vec![]).await?;
                    print_qr_terminal(&sess.qrcode_img_content);
                }
                LoginStep::Denied => bail!("用户取消登录"),
                LoginStep::Confirmed(state) => {
                    let owner = state.ilink_user_id.clone();
                    store::update_state(|s| {
                        s.login = Some(state.clone());
                        s.owner_id = owner.clone();
                        s.sync_buf.clear();
                    })?;
                    store::update_tokens(|t| t.clear())?;
                    eprintln!("[登录成功] owner={owner}");
                    return Ok(());
                }
            }
        }
    })
}

/// `weixin-mcp poll`：前台长轮询，打印收到的消息
pub fn cli_poll() -> Result<()> {
    store::init_logging(false)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            use std::io::Read;
            let _ = std::io::stdin().read_exact(&mut [0u8; 1]);
            let _ = tx.send(true);
        });
        run(rx, |ev| match ev {
            BridgeEvent::Status(s) => eprintln!("[status] {s:?}"),
            BridgeEvent::Inbound { from, summary } => eprintln!("[in] {from}: {summary}"),
            BridgeEvent::Error(e) => eprintln!("[error] {e}"),
        })
        .await
    })
}

/// `weixin-mcp http`：无 GUI，长轮询 + HTTP MCP，Ctrl+C 退出
pub fn cli_http() -> Result<()> {
    store::init_logging(false)?;
    let rt = tokio::runtime::Runtime::new()?;
    let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let st = store::read_state()?;
    let _http = if st.http.enabled {
        let r = running.clone();
        Some(crate::mcp::HttpServer::start(&rt, &st.http, move || r.load(std::sync::atomic::Ordering::SeqCst))?)
    } else {
        eprintln!("HTTP MCP 未启用（state.json http.enabled=false），只跑长轮询");
        None
    };
    rt.block_on(async {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            use std::io::Read;
            let _ = std::io::stdin().read_exact(&mut [0u8; 1]);
            let _ = tx.send(true);
        });
        run(rx, |ev| match ev {
            BridgeEvent::Status(s) => eprintln!("[status] {s:?}"),
            BridgeEvent::Inbound { from, summary } => eprintln!("[in] {from}: {summary}"),
            BridgeEvent::Error(e) => eprintln!("[error] {e}"),
        })
        .await
    })
}

fn read_line() -> Result<String> {
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

/// 终端二维码：用 `qrcode` crate 编码，半块字符渲染
fn print_qr_terminal(content: &str) {
    let code = match qrcode::QrCode::new(content.as_bytes()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[二维码生成失败: {e}]");
            return;
        }
    };
    let m = code.to_colors();
    let w = code.width() as i64;
    // 每行两个模块拼成一个半块字符；加 1 模块静区
    let quiet: i64 = 1;
    let get = |x: i64, y: i64| -> bool {
        if x < quiet || y < quiet || x >= quiet + w || y >= quiet + w {
            return false; // 静区白
        }
        matches!(m[(y - quiet) as usize * w as usize + (x - quiet) as usize], qrcode::Color::Dark)
    };
    let full = w + quiet * 2;
    for y in (0..full).step_by(2) {
        let mut line = String::with_capacity(full as usize);
        for x in 0..full {
            let top = get(x, y);
            let bottom = y + 1 < full && get(x, y + 1);
            line.push(match (top, bottom) {
                (false, false) => ' ',
                (true, false) => '▀',
                (false, true) => '▄',
                (true, true) => '█',
            });
        }
        eprintln!("{line}");
    }
}
