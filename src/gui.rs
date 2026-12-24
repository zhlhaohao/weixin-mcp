//! Win32 原生 GUI（native-windows-gui）：托盘常驻 + 主窗口（状态卡 / 二维码 / 消息流 / 设置）。
//!
//! 为什么是 nwg 不是 egui：egui 在 Windows 下 `ViewportCommand::Visible(false)` 后
//! `Visible(true)` 不生效（emilk/egui#3655），托盘恢复不了窗口；nwg 直接走 Win32
//! `ShowWindow`，且 GNU 工具链可编、不需要 MSVC / WebView。
//!
//! 线程模型：
//! - 主线程：Win32 消息循环 `dispatch_thread_events_with_callback`，每轮 drain 后端通道
//! - 后台线程：tokio runtime，跑 `bridge::run`（长轮询）或登录状态机
//! - 通信：`std::sync::mpsc`（后端 → UI 事件；UI → 后端命令）

use std::cell::RefCell;
use std::rc::Rc;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FreeConsole() -> i32;
}
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, atomic::Ordering};
use std::time::Duration;

use anyhow::Result;
use native_windows_gui as nwg;

use crate::bridge::{self, BridgeEvent, BridgeStatus};
use crate::ilink::{LoginSession, LoginStep};
use crate::store;

// ---------- 二维码 → BMP（纯函数，可单测） ----------

/// 把二维码矩阵渲染成 BMP 文件字节（24-bit，底部起行，Win32 原生可读，不经 WIC）。
/// `module_px`：每个二维码模块的像素数；`quiet_px`：静区像素数。
pub fn qr_matrix_to_bmp(dark: &[bool], width: usize, module_px: usize, quiet_px: usize) -> Vec<u8> {
    let dim = (width * module_px) + quiet_px * 2;
    let row_size = (dim * 3 + 3) & !3; // 4 字节对齐
    let data_size = row_size * dim;
    let mut buf = Vec::with_capacity(54 + data_size);
    // BITMAPFILEHEADER
    buf.extend_from_slice(b"BM");
    buf.extend_from_slice(&((54 + data_size) as u32).to_le_bytes());
    buf.extend_from_slice(&[0; 4]);
    buf.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(dim as i32).to_le_bytes());
    buf.extend_from_slice(&(dim as i32).to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&24u16.to_le_bytes());
    buf.extend_from_slice(&[0; 24]); // compression, image size, ppm, colors
    // 像素：自底向上
    let is_dark = |x: usize, y: usize| -> bool {
        let mx = x.wrapping_sub(quiet_px) / module_px;
        let my = y.wrapping_sub(quiet_px) / module_px;
        x >= quiet_px && y >= quiet_px && x < quiet_px + width * module_px && y < quiet_px + width * module_px && dark[my * width + mx]
    };
    let mut row = vec![0u8; row_size];
    for y in (0..dim).rev() {
        for x in 0..dim {
            let v = if is_dark(x, y) { 0u8 } else { 0xFFu8 };
            let off = x * 3;
            row[off] = v;
            row[off + 1] = v;
            row[off + 2] = v;
        }
        buf.extend_from_slice(&row);
    }
    buf
}

/// 生成二维码 BMP：`content` 是要编码的 URL
pub fn qr_bmp(content: &str) -> Result<Vec<u8>> {
    let code = qrcode::QrCode::new(content.as_bytes())?;
    let colors = code.to_colors();
    let w = code.width();
    let dark: Vec<bool> = colors.iter().map(|c| matches!(c, qrcode::Color::Dark)).collect();
    Ok(qr_matrix_to_bmp(&dark, w, 6, 3))
}

// ---------- UI ↔ 后端 通道 ----------

/// 后端 → UI
enum UiEvent {
    Bridge(BridgeEvent),
    Login(LoginStep),
    LoginError(String),
    LoginSessionStarted(String), // qrcode_img_content
    Exited,
}

/// UI → 后端
#[derive(Clone)]
enum UiCmd {
    StartLogin,
    SubmitVerifyCode(String),
    CancelLogin,
    StopBridge,
    /// 应用 HTTP MCP 配置（后端 sync_http）
    ApplyHttp(store::HttpConfig),
}

// ---------- UI 状态 ----------

#[derive(Default)]
struct UiState {
    last_events_len: usize,
    last_status: Option<BridgeStatus>,
}

// ---------- nwg 控件树 ----------

struct App {
    window: nwg::Window,
    icon: nwg::Icon,
    icon_warn: nwg::Icon,
    icon_err: nwg::Icon,
    tray: nwg::TrayNotification,
    tray_menu: nwg::Menu,
    tray_show: nwg::MenuItem,
    tray_relogin: nwg::MenuItem,
    tray_exit: nwg::MenuItem,

    // 状态区
    lbl_title: nwg::Label,
    lbl_status: nwg::Label,
    lbl_owner: nwg::Label,
    btn_login: nwg::Button,
    btn_logs: nwg::Button,
    chk_autostart: nwg::CheckBox,
    // HTTP MCP 配置行
    chk_http: nwg::CheckBox,
    lbl_port: nwg::Label,
    txt_port: nwg::TextBox,
    chk_bind_all: nwg::CheckBox,
    lbl_token: nwg::Label,
    txt_token: nwg::TextBox,
    btn_gen_token: nwg::Button,
    btn_copy_token: nwg::Button,
    btn_apply_http: nwg::Button,
    lbl_http_status: nwg::Label,

    // 登录区
    frame_login: nwg::Frame,
    img_qr: nwg::ImageFrame,
    bmp_qr: RefCell<Option<nwg::Bitmap>>,
    lbl_login_hint: nwg::Label,
    txt_verify: nwg::TextBox,
    btn_verify: nwg::Button,
    btn_cancel_login: nwg::Button,

    // 消息流
    lbl_events: nwg::Label,
    txt_events: nwg::TextBox,
    btn_clear_view: nwg::Button,


    // 通道
    tx_cmd: Sender<UiCmd>,
    rx_event: Receiver<UiEvent>,
    state: RefCell<UiState>,
}

struct AppUi {
    inner: Rc<App>,
    handler: RefCell<Vec<nwg::EventHandler>>,
}

impl Drop for AppUi {
    fn drop(&mut self) {
        for h in self.handler.borrow_mut().drain(..) {
            nwg::unbind_event_handler(&h);
        }
    }
}

impl std::ops::Deref for AppUi {
    type Target = App;
    fn deref(&self) -> &App {
        &self.inner
    }
}

// ---------- 事件处理 ----------

fn on_event(app: &App, evt: nwg::Event, evt_data: &nwg::EventData, handle: &nwg::ControlHandle) {
    use nwg::Event as E;
    match evt {
        E::OnWindowClose => {
            if handle == &app.window.handle {
                // 关窗 = 隐藏到托盘
                app.window.set_visible(false);
            }
        }
        E::OnContextMenu => {
            if handle == &app.tray.handle {
                let (x, y) = nwg::GlobalCursor::position();
                app.tray_menu.popup(x, y);
            }
        }
        E::OnMousePress(nwg::MousePressEvent::MousePressLeftUp) => {
            if handle == &app.tray.handle {
                app.window.set_visible(true);
                app.window.set_focus();
            }
        }
        E::OnMenuItemSelected => {
            if handle == &app.tray_show.handle {
                app.window.set_visible(true);
                app.window.set_focus();
            } else if handle == &app.tray_relogin.handle {
                app.window.set_visible(true);
                app.window.set_focus();
                let _ = app.tx_cmd.send(UiCmd::StartLogin);
            } else if handle == &app.tray_exit.handle {
                let _ = app.tx_cmd.send(UiCmd::StopBridge);
                nwg::stop_thread_dispatch();
            }
        }
        E::OnButtonClick => {
            if handle == &app.btn_login.handle {
                let _ = app.tx_cmd.send(UiCmd::StartLogin);
            } else if handle == &app.btn_logs.handle {
                if let Ok(d) = store::logs_dir() {
                    let _ = std::fs::create_dir_all(&d);
                    let _ = std::process::Command::new("explorer").arg(&d).spawn();
                }
            } else if handle == &app.btn_verify.handle {
                let code = app.txt_verify.text();
                if !code.trim().is_empty() {
                    let _ = app.tx_cmd.send(UiCmd::SubmitVerifyCode(code.trim().to_string()));
                }
            } else if handle == &app.btn_cancel_login.handle {
                let _ = app.tx_cmd.send(UiCmd::CancelLogin);
            } else if handle == &app.btn_clear_view.handle {
                app.state.borrow_mut().last_events_len = 0;
                app.txt_events.set_text("");
            } else if handle == &app.chk_autostart.handle {
                let on = app.chk_autostart.check_state() == nwg::CheckBoxState::Checked;
                if let Err(e) = set_autostart(on) {
                    let _ = nwg::modal_info_message(&app.window, "开机自启", &format!("设置失败：{e}"));
                }
            } else if handle == &app.btn_gen_token.handle {
                let tok = store::generate_token();
                let _ = store::update_state(|s| s.http.token = tok.clone());
                app.txt_token.set_text(&format!("{}…", &tok[..8]));
                refresh_http_status(app);
            } else if handle == &app.btn_copy_token.handle {
                let tok = store::read_state().map(|s| s.http.token).unwrap_or_default();
                if tok.is_empty() {
                    let _ = nwg::modal_info_message(&app.window, "复制 Token", "尚未生成 token。");
                } else {
                    set_clipboard(&tok);
                    app.lbl_http_status.set_text("Token 已复制到剪贴板");
                }
            } else if handle == &app.btn_apply_http.handle {
                let port: u16 = match app.txt_port.text().trim().parse() {
                    Ok(p) if p >= 1024 => p,
                    _ => {
                        let _ = nwg::modal_info_message(&app.window, "端口", "端口须为 1024–65535 的整数");
                        return;
                    }
                };
                let cfg = store::HttpConfig {
                    enabled: app.chk_http.check_state() == nwg::CheckBoxState::Checked,
                    port,
                    bind_all: app.chk_bind_all.check_state() == nwg::CheckBoxState::Checked,
                    token: store::read_state().map(|s| s.http.token).unwrap_or_default(),
                };
                if cfg.enabled && cfg.token.is_empty() {
                    let _ = nwg::modal_info_message(&app.window, "HTTP MCP", "启用前请先生成 Token。");
                    return;
                }
                let _ = store::update_state(|s| s.http = cfg.clone());
                let _ = app.tx_cmd.send(UiCmd::ApplyHttp(cfg));
            }
        }
        _ => {}
    }
    let _ = evt_data;
}

fn set_clipboard(text: &str) {
    // Win32 剪贴板：nwg 有 clipboard feature 时可用；这里用最小 FFI 避免加 feature
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd: *mut core::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, data: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut core::ffi::c_void;
        fn GlobalLock(h: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn GlobalUnlock(h: *mut core::ffi::c_void) -> i32;
    }
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    // UTF-16 + 终止 NUL
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * 2;
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if h.is_null() { return; }
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() { return; }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        GlobalUnlock(h);
        if OpenClipboard(std::ptr::null_mut()) != 0 {
            EmptyClipboard();
            SetClipboardData(CF_UNICODETEXT, h);
            CloseClipboard();
        }
    }
}

fn refresh_http_status(app: &App) {
    let st = store::read_state().unwrap_or_default();
    let s = if !st.http.enabled {
        "HTTP MCP 未启用".to_string()
    } else if st.http.token.is_empty() {
        "HTTP MCP：缺 token".to_string()
    } else {
        format!("HTTP MCP：http://{}/mcp  （Bearer token 认证）", st.http.bind_addr())
    };
    app.lbl_http_status.set_text(&s);
}

fn refresh_static(app: &App) {
    let st = store::read_state().unwrap_or_default();
    let owner = if st.owner_id.is_empty() { "未绑定".to_string() } else { st.owner_id.clone() };
    let login = if st.logged_in() { "已登录" } else { "未登录" };
    app.lbl_owner.set_text(&format!("账号：{login}    主人：{owner}"));
    refresh_http_status(app);
}

fn refresh_events(app: &App) {
    // drain 后端通道
    let mut status_changed = false;
    loop {
        match app.rx_event.try_recv() {
            Ok(UiEvent::Bridge(BridgeEvent::Status(s))) => {
                app.state.borrow_mut().last_status = Some(s);
                status_changed = true;
            }
            Ok(UiEvent::Bridge(BridgeEvent::Inbound { .. })) => { /* events.jsonl 会体现 */ }
            Ok(UiEvent::Bridge(BridgeEvent::Error(e))) => {
                app.lbl_status.set_text(&format!("错误：{e}"));
            }
            Ok(UiEvent::Login(step)) => handle_login_step(app, step),
            Ok(UiEvent::LoginError(e)) => {
                app.lbl_login_hint.set_text(&format!("登录失败：{e}"));
            }
            Ok(UiEvent::LoginSessionStarted(url)) => {
                match qr_bmp(&url) {
                    Ok(bytes) => {
                        let mut bmp = nwg::Bitmap::default();
                        if nwg::Bitmap::builder().source_bin(Some(&bytes)).build(&mut bmp).is_ok() {
                            *app.bmp_qr.borrow_mut() = Some(bmp);
                        }
                    }
                    Err(e) => tracing::warn!("qr_bmp failed: {e}"),
                }
                if let Some(b) = app.bmp_qr.borrow().as_ref() {
                    app.img_qr.set_bitmap(Some(b));
                }
                app.lbl_login_hint.set_text("请用微信扫码（bot 微信号）");
                app.txt_verify.set_visible(false);
                app.btn_verify.set_visible(false);
                set_login_panel(app, true);
                app.window.set_visible(true);
            }
            Ok(UiEvent::Exited) => {
                nwg::stop_thread_dispatch();
                return;
            }
            Err(_) => break,
        }
    }

    if status_changed {
        let s = app.state.borrow().last_status.clone();
        if let Some(s) = s {
            let (label, icon, tip) = match &s {
                BridgeStatus::Online { .. } => ("● 在线", &app.icon, "weixin-mcp：在线"),
                BridgeStatus::Connecting => ("● 连接中…", &app.icon_warn, "weixin-mcp：连接中"),
                BridgeStatus::Backoff { .. } => ("● 重试中", &app.icon_warn, "weixin-mcp：网络重试"),
                BridgeStatus::StaleToken => ("● 登录失效，请重新扫码", &app.icon_err, "weixin-mcp：登录失效"),
                BridgeStatus::NotLoggedIn => ("● 未登录", &app.icon_warn, "weixin-mcp：未登录"),
            };
            app.lbl_status.set_text(label);
            app.tray.set_icon(icon);
            let _ = app.tray.set_tip(tip);
            if matches!(s, BridgeStatus::StaleToken) {
                let _ = app.tray.show("登录已失效", Some("请打开 weixin-mcp 重新扫码"), Some(nwg::TrayNotificationFlags::USER_ICON), Some(&app.icon));
            }
        }
    }

    // 消息流：tail events.jsonl（每 tick 读一次，文件小）
    if let Ok(evs) = store::read_recent_events(200) {
        if evs.len() != app.state.borrow().last_events_len {
            app.state.borrow_mut().last_events_len = evs.len();
            let mut s = String::new();
            for e in &evs {
                let t = chrono::DateTime::from_timestamp_millis(e.ts as i64).map(|d| d.format("%H:%M:%S").to_string()).unwrap_or_default();
                let arrow = if e.dir == "in" { "←" } else { "→" };
                s.push_str(&format!("{t}  {arrow}  {}", e.summary));
                if !e.status.is_empty() {
                    s.push_str(&format!("  [{}]", e.status));
                }
                s.push('\n');
            }
            app.txt_events.set_text_unix2dos(&s); // Win32 EDIT 控件只认 CRLF 换行

        }
    }
}

// ---------- 后端线程：守护启停 + 登录流程 ----------
//
// - `Backend` 持有 tokio runtime、当前守护的 shutdown 发送端、UI 通道
// - 守护启停：`stop_bridge()` / `start_bridge()`，每次 start 都新建 watch 通道
// - 登录流程 `run_login_flow` 在 runtime 上 spawn，Confirmed 后自己写 state 并调 start_bridge
// - UI 通过 mpsc 发 UiCmd，本线程在 `rx_cmd.recv()` 上阻塞等待（tokio 任务在 runtime 线程池跑）

fn handle_login_step(app: &App, step: LoginStep) {
    match step {
        LoginStep::Wait => {}
        LoginStep::Scanned => app.lbl_login_hint.set_text("已扫码，请在手机上确认"),
        LoginStep::NeedVerifyCode => {
            app.lbl_login_hint.set_text("请输入微信显示的数字验证码");
            app.txt_verify.set_text("");
            app.txt_verify.set_visible(true);
            app.btn_verify.set_visible(true);
            app.btn_cancel_login.set_visible(true);
        }
        LoginStep::VerifyCodeBlocked => app.lbl_login_hint.set_text("验证码错误次数过多，已刷新二维码"),
        LoginStep::Expired => app.lbl_login_hint.set_text("二维码已过期，已刷新"),
        LoginStep::Redirect { .. } => {}
        LoginStep::AlreadyBound => app.lbl_login_hint.set_text("该账号已绑定本机，沿用本地登录态"),
        LoginStep::Denied => {
            app.lbl_login_hint.set_text("已取消登录");
        }
        LoginStep::Confirmed(_) => {
            // state 已由后端写入；UI 只刷新
            set_login_panel(app, false);
            refresh_static(app);
        }
    }
}

// ---------- 后端 ----------

static VERIFY_CODE_SLOT: Mutex<Option<String>> = Mutex::new(None);
static LOGIN_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct Backend {
    rt: tokio::runtime::Runtime,
    tx_event: Sender<UiEvent>,
    shutdown: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    /// 长轮询 bridge 是否在跑（HTTP MCP 工具用它判 BRIDGE_DOWN，不读 heartbeat 文件）
    bridge_running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    http: Mutex<Option<crate::mcp::HttpServer>>,
}

impl Backend {
    fn stop_bridge(&self) {
        if let Some(tx) = self.shutdown.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        self.bridge_running.store(false, Ordering::SeqCst);
    }

    /// 按 state.http 配置（重新）启动 HTTP MCP server。enabled=false 时停掉。
    fn sync_http(&self) {
        *self.http.lock().unwrap() = None;
        let Ok(st) = store::read_state() else { return };
        if !st.http.enabled {
            return;
        }
        let cfg = st.http.clone();
        let running = self.bridge_running.clone();
        match crate::mcp::HttpServer::start(&self.rt, &cfg, move || running.load(Ordering::SeqCst)) {
            Ok(srv) => {
                tracing::info!("HTTP MCP on {}", srv.addr);
                *self.http.lock().unwrap() = Some(srv);
            }
            Err(e) => {
                tracing::error!("HTTP MCP start failed: {e:#}");
                let _ = self.tx_event.send(UiEvent::Bridge(BridgeEvent::Error(format!("HTTP MCP 启动失败：{e:#}"))));
            }
        }
    }

    fn start_bridge(&self) {
        self.stop_bridge();
        let (tx, rx) = tokio::sync::watch::channel(false);
        *self.shutdown.lock().unwrap() = Some(tx);
        self.bridge_running.store(true, Ordering::SeqCst);
        let tx_ev = self.tx_event.clone();
        self.rt.spawn(async move {
            let mut last_status: Option<BridgeStatus> = None;
            let rx = rx;
            let result = bridge::run(rx.clone(), move |ev| {
                if let BridgeEvent::Status(s) = &ev {
                    if last_status.as_ref() == Some(s) {
                        return;
                    }
                    last_status = Some(s.clone());
                }
                let _ = tx_ev.send(UiEvent::Bridge(ev));
            })
            .await;
            if let Err(e) = result {
                tracing::error!("bridge exited: {e}");
            }
        });
    }

    /// 登录流程：申请二维码 → 推 UI 显示 → 轮询状态 → 验证码 → 写 state → 起守护
    async fn run_login_flow(&'static self) -> Result<()> {
        LOGIN_CANCEL.store(false, Ordering::SeqCst);
        VERIFY_CODE_SLOT.lock().unwrap().take();

        let existing = store::read_state()?.login.map(|l| l.bot_token).unwrap_or_default();
        let mut sess = LoginSession::begin(vec![existing.clone()]).await?;
        let _ = self.tx_event.send(UiEvent::LoginSessionStarted(sess.qrcode_img_content.clone()));

        let mut verify = String::new();
        let mut refreshes = 0u32;
        let mut need_verify_sent = false;
        loop {
            if LOGIN_CANCEL.load(Ordering::SeqCst) {
                let _ = self.tx_event.send(UiEvent::Login(LoginStep::Denied));
                return Ok(());
            }
            if sess.expired_locally() {
                if refreshes >= 3 {
                    anyhow::bail!("二维码多次过期，请重试");
                }
                refreshes += 1;
                sess = LoginSession::begin(vec![existing.clone()]).await?;
                let _ = self.tx_event.send(UiEvent::LoginSessionStarted(sess.qrcode_img_content.clone()));
                verify.clear();
                need_verify_sent = false;
            }
            if let Some(code) = VERIFY_CODE_SLOT.lock().unwrap().take() {
                verify = code;
                need_verify_sent = false;
            }
            match sess.poll(&verify).await? {
                LoginStep::Wait => {}
                LoginStep::Scanned => {
                    let _ = self.tx_event.send(UiEvent::Login(LoginStep::Scanned));
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                LoginStep::NeedVerifyCode => {
                    if !need_verify_sent {
                        let _ = self.tx_event.send(UiEvent::Login(LoginStep::NeedVerifyCode));
                        need_verify_sent = true;
                    }
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                LoginStep::VerifyCodeBlocked => {
                    refreshes += 1;
                    if refreshes > 3 {
                        anyhow::bail!("验证码错误次数过多");
                    }
                    let _ = self.tx_event.send(UiEvent::Login(LoginStep::VerifyCodeBlocked));
                    sess = LoginSession::begin(vec![existing.clone()]).await?;
                    let _ = self.tx_event.send(UiEvent::LoginSessionStarted(sess.qrcode_img_content.clone()));
                    verify.clear();
                }
                LoginStep::Expired => {
                    sess = LoginSession::begin(vec![existing.clone()]).await?;
                    let _ = self.tx_event.send(UiEvent::LoginSessionStarted(sess.qrcode_img_content.clone()));
                }
                LoginStep::Redirect { .. } => {}
                LoginStep::AlreadyBound => {
                    if existing.is_empty() {
                        sess = LoginSession::begin(vec![]).await?;
                        let _ = self.tx_event.send(UiEvent::LoginSessionStarted(sess.qrcode_img_content.clone()));
                    } else {
                        let st = store::read_state()?.login.expect("existing");
                        let _ = self.tx_event.send(UiEvent::Login(LoginStep::Confirmed(st)));
                        self.start_bridge();
                        return Ok(());
                    }
                }
                LoginStep::Denied => {
                    let _ = self.tx_event.send(UiEvent::Login(LoginStep::Denied));
                    return Ok(());
                }
                LoginStep::Confirmed(state) => {
                    let owner = state.ilink_user_id.clone();
                    store::update_state(|s| {
                        s.login = Some(state.clone());
                        s.owner_id = owner.clone();
                        s.sync_buf.clear();
                        s.heartbeat_ms = 0;
                    })?;
                    store::update_tokens(|t| t.clear())?;
                    let _ = self.tx_event.send(UiEvent::Login(LoginStep::Confirmed(state)));
                    self.start_bridge();
                    return Ok(());
                }
            }
        }
    }
}

fn spawn_backend(tx_event: Sender<UiEvent>, rx_cmd: Receiver<UiCmd>) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let backend: &'static Backend = Box::leak(Box::new(Backend {
        rt,
        tx_event,
        shutdown: Mutex::new(None),
        bridge_running: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        http: Mutex::new(None),
    }));

    // 启动时：按配置起 HTTP MCP（独立于 bridge，未登录也能起——tools 会返回未登录错误）
    backend.sync_http();

    // 启动时：已登录则起守护
    if store::read_state().map(|s| s.logged_in()).unwrap_or(false) {
        backend.start_bridge();
    }

    std::thread::Builder::new().name("weixin-backend".into()).spawn(move || {
        while let Ok(cmd) = rx_cmd.recv() {
            match cmd {
                UiCmd::StartLogin => {
                    backend.stop_bridge();
                    let b = backend;
                    backend.rt.spawn(async move {
                        if let Err(e) = b.run_login_flow().await {
                            tracing::error!("login flow failed: {e:#}");
                            let _ = b.tx_event.send(UiEvent::LoginError(e.to_string()));
                        }
                    });
                }
                UiCmd::SubmitVerifyCode(code) => {
                    *VERIFY_CODE_SLOT.lock().unwrap() = Some(code);
                }
                UiCmd::CancelLogin => LOGIN_CANCEL.store(true, Ordering::SeqCst),
                UiCmd::ApplyHttp(_) => backend.sync_http(),
                UiCmd::StopBridge => {
                    backend.stop_bridge();
                    let _ = backend.tx_event.send(UiEvent::Exited);
                    break;
                }
            }
        }
    })?;
    Ok(())
}

// ---------- 自启动 ----------

fn autostart_enabled() -> bool {
    use winreg::enums::*;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(run) = hkcu.open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run") else { return false };
    run.get_value::<String, _>("weixin-mcp").is_ok()
}

fn set_autostart(on: bool) -> Result<()> {
    use winreg::enums::*;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (run, _) = hkcu.create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")?;
    if on {
        let exe = std::env::current_exe()?;
        run.set_value("weixin-mcp", &format!("\"{}\"", exe.to_string_lossy()))?;
    } else {
        let _ = run.delete_value("weixin-mcp");
    }
    Ok(())
}

// ---------- 构建 UI ----------

// ---------- 尺寸单位 ----------
//
// **全部传逻辑值（96 DPI 基准）**。nwg 内部已做 DPI 换算：Window/控件 builder 用
// `physical_to_logical`，Font builder 用 `logical_to_physical`。外面再乘 scale_factor 会双重缩放
// （2026-12-23 真机：250% 屏上窗口 560×720 被放大到 1400×1800 占满屏）。
// `px()` 保留为恒等函数，只为让调用点显式标注"这是逻辑像素"。

fn px(v: i32) -> i32 {
    v
}

fn sz(w: i32, h: i32) -> (i32, i32) {
    (w, h)
}

fn pos(x: i32, y: i32) -> (i32, i32) {
    (x, y)
}

/// 字号直接传逻辑值（Font builder 内部 `logical_to_physical`）
fn font_pt(pt: u32) -> u32 {
    pt
}

/// 布局常量（逻辑像素）
const WIN_W: i32 = 560;
const WIN_H: i32 = 680;
const PAD: i32 = 20;
const INNER_W: i32 = WIN_W - PAD * 2;
const BTN_ROW_Y: i32 = 96;
const LOGIN_FRAME_H: i32 = 330;
/// 登录区隐藏 / 显示时消息流标题的 y
const HTTP_ROW_Y: i32 = BTN_ROW_Y + 40;
const HTTP_STATUS_Y: i32 = HTTP_ROW_Y + 34;
const EVENTS_Y_COMPACT: i32 = HTTP_ROW_Y + 66;
const EVENTS_Y_WITH_LOGIN: i32 = HTTP_ROW_Y + 66 + LOGIN_FRAME_H + 8;

fn build_font() -> nwg::Font {
    // 中文字体：系统 UI 字体（微软雅黑），不打包
    let mut f = nwg::Font::default();
    let _ = nwg::Font::builder().family("Microsoft YaHei UI").size(font_pt(16)).build(&mut f);
    f
}

/// 登录区显隐 + 消息流位置联动
fn set_login_panel(app: &App, visible: bool) {
    app.frame_login.set_visible(visible);
    let y = if visible { EVENTS_Y_WITH_LOGIN } else { EVENTS_Y_COMPACT };
    let (_, py) = pos(0, y);
    // 标题行 28（按钮 22 + 下方 6px 间距）
    let (_, h_events_label) = sz(0, 28);
    let (_, h_events_box) = sz(0, WIN_H - y - 28 - 12 - PAD);
    let u = |v: i32| v.max(0) as u32;
    app.lbl_events.set_position(px(PAD), py);
    app.btn_clear_view.set_position(px(WIN_W - PAD - 100), py);
    app.txt_events.set_size(u(px(INNER_W)), u(h_events_box));
    app.txt_events.set_position(px(PAD), py + h_events_label);
}

fn build_ui(tx_cmd: Sender<UiCmd>, rx_event: Receiver<UiEvent>) -> Result<AppUi> {
    let mut app = App {
        window: Default::default(),
        icon: Default::default(),
        icon_warn: Default::default(),
        icon_err: Default::default(),
        tray: Default::default(),
        tray_menu: Default::default(),
        tray_show: Default::default(),
        tray_relogin: Default::default(),
        tray_exit: Default::default(),
        lbl_title: Default::default(),
        lbl_status: Default::default(),
        lbl_owner: Default::default(),
        btn_login: Default::default(),
        btn_logs: Default::default(),
        chk_autostart: Default::default(),
        chk_http: Default::default(),
        lbl_port: Default::default(),
        txt_port: Default::default(),
        chk_bind_all: Default::default(),
        lbl_token: Default::default(),
        txt_token: Default::default(),
        btn_gen_token: Default::default(),
        btn_copy_token: Default::default(),
        btn_apply_http: Default::default(),
        lbl_http_status: Default::default(),
        frame_login: Default::default(),
        img_qr: Default::default(),
        bmp_qr: RefCell::new(None),
        lbl_login_hint: Default::default(),
        txt_verify: Default::default(),
        btn_verify: Default::default(),
        btn_cancel_login: Default::default(),
        lbl_events: Default::default(),
        txt_events: Default::default(),
        btn_clear_view: Default::default(),
        tx_cmd,
        rx_event,
        state: RefCell::new(UiState::default()),
    };

    // 图标：assets/ 由 assets/gen_icons.py 从 weixin.svg 生成（改 svg 后重跑脚本）
    const ICON_ONLINE: &[u8] = include_bytes!("../assets/icon_online.ico");
    const ICON_WARN: &[u8] = include_bytes!("../assets/icon_warn.ico");
    const ICON_ERR: &[u8] = include_bytes!("../assets/icon_err.ico");
    nwg::Icon::builder().source_bin(Some(ICON_ONLINE)).build(&mut app.icon)?;
    nwg::Icon::builder().source_bin(Some(ICON_WARN)).build(&mut app.icon_warn)?;
    nwg::Icon::builder().source_bin(Some(ICON_ERR)).build(&mut app.icon_err)?;

    nwg::Window::builder()
        .title("weixin-mcp")
        .icon(Some(&app.icon))
        .size(sz(WIN_W, WIN_H))
        .center(true)
        .flags(nwg::WindowFlags::WINDOW | nwg::WindowFlags::MINIMIZE_BOX | nwg::WindowFlags::SYS_MENU)
        .build(&mut app.window)?;

    nwg::TrayNotification::builder()
        .parent(&app.window)
        .icon(Some(&app.icon))
        .tip(Some("weixin-mcp"))
        .flags(nwg::TrayNotificationFlags::USER_ICON)
        .build(&mut app.tray)?;

    nwg::Menu::builder().popup(true).parent(&app.window).build(&mut app.tray_menu)?;
    nwg::MenuItem::builder().text("显示窗口").parent(&app.tray_menu).build(&mut app.tray_show)?;
    nwg::MenuItem::builder().text("重新登录").parent(&app.tray_menu).build(&mut app.tray_relogin)?;
    nwg::MenuItem::builder().text("退出").parent(&app.tray_menu).build(&mut app.tray_exit)?;

    // ---- 状态区 ----
    nwg::Label::builder()
        .text("weixin-mcp · 个人微信桥接")
        .size(sz(INNER_W, 28))
        .position(pos(PAD, 10))
        .parent(&app.window)
        .build(&mut app.lbl_title)?;
    nwg::Label::builder()
        .text("● 未登录")
        .size(sz(240, 26))
        .position(pos(PAD, 38))
        .parent(&app.window)
        .build(&mut app.lbl_status)?;
    nwg::Label::builder()
        .text("账号：未登录    主人：未绑定")
        .size(sz(INNER_W, 24))
        .position(pos(PAD, 64))
        .parent(&app.window)
        .build(&mut app.lbl_owner)?;
    nwg::Button::builder().text("扫码登录 / 重新登录").size(sz(170, 30)).position(pos(PAD, BTN_ROW_Y)).parent(&app.window).build(&mut app.btn_login)?;
    nwg::Button::builder().text("打开日志").size(sz(100, 30)).position(pos(PAD + 180, BTN_ROW_Y)).parent(&app.window).build(&mut app.btn_logs)?;
    nwg::CheckBox::builder()
        .text("开机自启")
        .size(sz(110, 30))
        .position(pos(PAD + 400, BTN_ROW_Y))
        .check_state(if autostart_enabled() { nwg::CheckBoxState::Checked } else { nwg::CheckBoxState::Unchecked })
        .parent(&app.window)
        .build(&mut app.chk_autostart)?;

    // ---- HTTP MCP 配置行 ----
    let st0 = store::read_state().unwrap_or_default();
    nwg::CheckBox::builder()
        .text("HTTP MCP")
        .size(sz(100, 30))
        .position(pos(PAD, HTTP_ROW_Y))
        .check_state(if st0.http.enabled { nwg::CheckBoxState::Checked } else { nwg::CheckBoxState::Unchecked })
        .parent(&app.window)
        .build(&mut app.chk_http)?;
    nwg::Label::builder()
        .text("端口")
        .size(sz(34, 30))
        .position(pos(PAD + 105, HTTP_ROW_Y))
        .parent(&app.window)
        .build(&mut app.lbl_port)?;
    nwg::TextBox::builder()
        .text(&st0.http.port.to_string())
        .flags(nwg::TextBoxFlags::VISIBLE | nwg::TextBoxFlags::TAB_STOP) // 单行：去默认的 VSCROLL/HSCROLL
        .size(sz(60, 28))
        .position(pos(PAD + 140, HTTP_ROW_Y))
        .parent(&app.window)
        .build(&mut app.txt_port)?;
    nwg::CheckBox::builder()
        .text("局域网")
        .size(sz(80, 30))
        .position(pos(PAD + 210, HTTP_ROW_Y))
        .check_state(if st0.http.bind_all { nwg::CheckBoxState::Checked } else { nwg::CheckBoxState::Unchecked })
        .parent(&app.window)
        .build(&mut app.chk_bind_all)?;
    nwg::Label::builder()
        .text("Token")
        .size(sz(44, 30))
        .position(pos(PAD + 300, HTTP_ROW_Y))
        .parent(&app.window)
        .build(&mut app.lbl_token)?;
    let tok_disp = if st0.http.token.is_empty() { String::new() } else { format!("{}…", &st0.http.token[..8]) };
    nwg::TextBox::builder()
        .text(&tok_disp)
        .readonly(true)
        .flags(nwg::TextBoxFlags::VISIBLE | nwg::TextBoxFlags::TAB_STOP)
        .size(sz(70, 28))
        .position(pos(PAD + 345, HTTP_ROW_Y))
        .parent(&app.window)
        .build(&mut app.txt_token)?;
    nwg::Button::builder().text("生成").size(sz(50, 28)).position(pos(PAD + 420, HTTP_ROW_Y)).parent(&app.window).build(&mut app.btn_gen_token)?;
    nwg::Button::builder().text("应用").size(sz(60, 28)).position(pos(WIN_W - PAD - 60, HTTP_ROW_Y)).parent(&app.window).build(&mut app.btn_apply_http)?;
    nwg::Label::builder()
        .text("")
        .size(sz(INNER_W - 110, 22))
        .position(pos(PAD, HTTP_STATUS_Y))
        .parent(&app.window)
        .build(&mut app.lbl_http_status)?;
    nwg::Button::builder().text("复制 Token").size(sz(100, 24)).position(pos(WIN_W - PAD - 100, HTTP_STATUS_Y)).parent(&app.window).build(&mut app.btn_copy_token)?;

    // ---- 登录区（Frame 容器；二维码 252 逻辑像素 + 提示 + 验证码行） ----
    nwg::Frame::builder()
        .size(sz(INNER_W, LOGIN_FRAME_H))
        .position(pos(PAD, HTTP_ROW_Y + 66))
        .parent(&app.window)
        .build(&mut app.frame_login)?;
    let qr_sz = 252;
    nwg::ImageFrame::builder()
        .size(sz(qr_sz, qr_sz))
        .position(pos((INNER_W - qr_sz) / 2, 8))
        .parent(&app.frame_login)
        .build(&mut app.img_qr)?;
    nwg::Label::builder()
        .text("请用微信扫码")
        .size(sz(INNER_W - 40, 22))
        .position(pos(20, qr_sz + 14))
        .parent(&app.frame_login)
        .build(&mut app.lbl_login_hint)?;
    nwg::TextBox::builder()
        .flags(nwg::TextBoxFlags::VISIBLE | nwg::TextBoxFlags::TAB_STOP)
        .size(sz(200, 28))
        .position(pos(20, qr_sz + 44))
        .parent(&app.frame_login)
        .build(&mut app.txt_verify)?;
    app.txt_verify.set_visible(false);
    nwg::Button::builder().text("提交验证码").size(sz(120, 28)).position(pos(230, qr_sz + 44)).parent(&app.frame_login).build(&mut app.btn_verify)?;
    app.btn_verify.set_visible(false);
    nwg::Button::builder().text("取消").size(sz(80, 28)).position(pos(360, qr_sz + 44)).parent(&app.frame_login).build(&mut app.btn_cancel_login)?;
    app.btn_cancel_login.set_visible(false);

    // ---- 消息流 ----
    nwg::Label::builder().text("消息流").size(sz(200, 24)).position(pos(PAD, EVENTS_Y_COMPACT)).parent(&app.window).build(&mut app.lbl_events)?;
    nwg::Button::builder().text("清空显示").size(sz(100, 22)).position(pos(WIN_W - PAD - 100, EVENTS_Y_COMPACT)).parent(&app.window).build(&mut app.btn_clear_view)?;
    let mut font_events = nwg::Font::default();
    let _ = nwg::Font::builder().family("Consolas").size(font_pt(15)).build(&mut font_events);
    nwg::TextBox::builder()
        .font(Some(&font_events))
        .size(sz(INNER_W, WIN_H - EVENTS_Y_COMPACT - 24 - 12 - PAD))
        .position(pos(PAD, EVENTS_Y_COMPACT + 24))
        .readonly(true)
        // 必须显式带 VISIBLE：.flags() 覆盖默认集（默认含 WS_VISIBLE），漏了控件不显示
        .flags(nwg::TextBoxFlags::VISIBLE | nwg::TextBoxFlags::VSCROLL | nwg::TextBoxFlags::AUTOVSCROLL) // 无 HSCROLL：多行自动换行
        .parent(&app.window)
        .build(&mut app.txt_events)?;
    set_login_panel(&app, false);

    let app = Rc::new(app);
    let ui = AppUi { inner: app.clone(), handler: RefCell::new(Vec::new()) };

    // 事件绑定：只绑顶层窗口。full_bind_event_handler 会递归绑定所有子控件；
    // 托盘 / 菜单项不是 HWND，它们的事件经 window 消息循环派发，在 on_event 里按 handle 比对识别。
    {
        let app2 = app.clone();
        let handler = nwg::full_bind_event_handler(&app.window.handle, move |evt, data, handle| {
            on_event(&app2, evt, &data, &handle)
        });
        ui.handler.borrow_mut().push(handler);
    }

    refresh_static(&ui);
    Ok(ui)
}

pub fn run() -> Result<()> {
    // 双击 exe 弹黑窗口：本程序是控制台子系统，Windows 默认分配终端。
    // 不能用 `#![windows_subsystem = "windows"]`——那会让 `mcp` 子命令失去 stdout（stdio 协议）。
    // 运行时 FreeConsole：GUI 模式释放终端；login/poll/mcp 不调，保留 stdio。
    unsafe { FreeConsole() };

    store::init_logging(true)?;

    let (tx_cmd, rx_cmd) = channel::<UiCmd>();
    let (tx_event, rx_event) = channel::<UiEvent>();

    nwg::init()?;
    // DPI 感知：必须在任何窗口创建前调用；之后所有尺寸经 px() 按逻辑值换算
    #[allow(deprecated)]
    unsafe { nwg::set_dpi_awareness() };
    let _ = nwg::Font::set_global_default(Some(build_font()));

    let ui = build_ui(tx_cmd.clone(), rx_event)?;

    spawn_backend(tx_event, rx_cmd)?;

    // 启动时：未登录自动弹登录
    if !store::read_state()?.logged_in() {
        let _ = ui.tx_cmd.send(UiCmd::StartLogin);
    }

    // 消息循环：每轮 drain 通道 + 刷新面板。callback 在每批消息处理完后调用，
    // 轮询节奏由 callback 内 sleep 控制（30ms 对人眼即时，CPU 可忽略）。
    let ui_rc = Rc::new(());
    let _ = ui_rc;
    let app_ptr: *const App = &*ui;
    nwg::dispatch_thread_events_with_callback(move || {
        // SAFETY: ui 存活至 dispatch 返回；App 字段均在主线程访问
        unsafe { refresh_events(&*app_ptr) };
        std::thread::sleep(Duration::from_millis(50));
    });

    // 退出：停守护
    let _ = ui.tx_cmd.send(UiCmd::StopBridge);
    let _ = store::update_state(|s| s.heartbeat_ms = 0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmp_header_valid() {
        let dark = vec![true, false, false, true];
        let bmp = qr_matrix_to_bmp(&dark, 2, 2, 1);
        assert_eq!(&bmp[0..2], b"BM");
        let total = u32::from_le_bytes([bmp[2], bmp[3], bmp[4], bmp[5]]) as usize;
        assert_eq!(total, bmp.len());
        let data_off = u32::from_le_bytes([bmp[10], bmp[11], bmp[12], bmp[13]]) as usize;
        assert_eq!(data_off, 54);
        let bw = i32::from_le_bytes([bmp[18], bmp[19], bmp[20], bmp[21]]);
        let bh = i32::from_le_bytes([bmp[22], bmp[23], bmp[24], bmp[25]]);
        assert_eq!((bw, bh), (6, 6)); // 2*2 + 2*1 quiet each side
        assert_eq!(u16::from_le_bytes([bmp[28], bmp[29]]), 24);
        // 像素自底向上：最后一行（bmp 顺序第一个像素行）对应 y=5（静区）→ 白
        assert_eq!(bmp[54], 0xFF);
        // dim=6：静区 1 + 模块 2*2px + 静区 1。x∈{1,2}→模块0，x∈{3,4}→模块1
        // 行序：文件第 i 行对应 y=5-i；y=1（模块行 0）→ i=4
        let row_size = (6 * 3 + 3) & !3;
        let row_y1 = 54 + 4 * row_size;
        assert_eq!(bmp[row_y1 + 1 * 3], 0x00, "dark module (0,0) @ x=1");
        assert_eq!(bmp[row_y1 + 2 * 3], 0x00, "dark module (0,0) @ x=2");
        assert_eq!(bmp[row_y1 + 3 * 3], 0xFF, "light module (1,0) @ x=3");
        assert_eq!(bmp[row_y1 + 4 * 3], 0xFF, "light module (1,0) @ x=4");
    }

}
