//! 文件持久化：state / context_tokens / pending / events / 日志。唯一有磁盘副作用的模块。
//!
//! 目录布局（`%APPDATA%\weixin-mcp\`）：
//!
//! ```text
//! state.json           登录四元组 + owner + sync_buf（fd-lock 独占写，临时文件 + rename）
//! context_tokens.json  { user_id: token }（同上）
//! pending.jsonl        入站待拉取（纯 append；ack 以 {"ack": id} 行追加）
//! events.jsonl         收发事件流（纯 append；1 MB 切文件保留 5 个）
//! inbox/               入站图片
//! logs/                按天滚动保留 7 天
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use fd_lock::RwLock;
use serde::{Deserialize, Serialize};

use crate::ilink::types::LoginState;

pub const PENDING_TTL: Duration = Duration::from_secs(24 * 3600);

// ---------- 路径 ----------

/// 数据目录：`WEIXIN_MCP_DATA_DIR` 环境变量优先（测试 / 便携模式），否则 `%APPDATA%\weixin-mcp\`
pub fn data_dir() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("WEIXIN_MCP_DATA_DIR") {
        if !p.trim().is_empty() {
            return Ok(PathBuf::from(p));
        }
    }
    let base = dirs::data_dir().context("no data dir")?;
    Ok(base.join("weixin-mcp"))
}

pub fn state_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("state.json"))
}
pub fn tokens_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("context_tokens.json"))
}
pub fn pending_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("pending.jsonl"))
}
pub fn events_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("events.jsonl"))
}
pub fn inbox_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("inbox"))
}
pub fn logs_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("logs"))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

// ---------- state ----------

/// 持久化状态。GUI 写，MCP 读。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub login: Option<LoginState>,
    /// 扫码者 = 唯一允许的对话对象
    #[serde(default)]
    pub owner_id: String,
    /// getupdates 游标
    #[serde(default)]
    pub sync_buf: String,
    /// GUI 守护最近一次心跳（ms）。stdio MCP 子进程用它判断桥接是否在跑。
    #[serde(default)]
    pub heartbeat_ms: u64,
    /// HTTP MCP server 配置（守护进程内监听）
    #[serde(default)]
    pub http: HttpConfig,
}

/// HTTP MCP server 配置。`token` 为 Bearer 凭据（明文存 state.json，与 bot_token 同级）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpConfig {
    /// 启用 = token 非空（面板「应用」时自动生成）；无字段，避免与 token 不一致
    #[serde(default = "default_http_port")]
    pub port: u16,
    /// true = 监听 0.0.0.0（局域网可达）；false = 仅 127.0.0.1
    #[serde(default)]
    pub bind_all: bool,
    #[serde(default)]
    pub token: String,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self { port: default_http_port(), bind_all: false, token: String::new() }
    }
}

fn default_http_port() -> u16 {
    6199
}

impl HttpConfig {
    pub fn bind_addr(&self) -> String {
        format!("{}:{}", if self.bind_all { "0.0.0.0" } else { "127.0.0.1" }, self.port)
    }
}

/// 生成 8 位 token（小写字母+数字，去掉易混的 0/o/l/i）
pub fn generate_token() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz123456789";
    let mut rng = rand::thread_rng();
    (0..8).map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char).collect()
}

impl State {
    pub fn logged_in(&self) -> bool {
        self.login.as_ref().is_some_and(|l| !l.bot_token.is_empty())
    }

    /// 桥接在跑 = 心跳在 90s 内（长轮询 hold 35s，留余量）
    pub fn bridge_alive(&self) -> bool {
        let hb = self.heartbeat_ms;
        hb > 0 && now_ms().saturating_sub(hb) < 90_000
    }
}

/// 读 state。文件不存在 → 默认。
pub fn read_state() -> Result<State> {
    let p = state_path()?;
    if !p.exists() {
        return Ok(State::default());
    }
    let raw = fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
    if raw.trim().is_empty() {
        return Ok(State::default());
    }
    Ok(serde_json::from_str(&raw).with_context(|| format!("parse {}", p.display()))?)
}

/// 写 state：fd-lock 独占 + 临时文件 + rename 原子替换。
/// `f` 在锁内对当前值做修改，返回是否需要落盘。
pub fn update_state<F: FnOnce(&mut State)>(f: F) -> Result<State> {
    let dir = data_dir()?;
    fs::create_dir_all(&dir)?;
    let p = state_path()?;
    let file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&p)?;
    let mut lock = RwLock::new(file);
    let mut guard = lock.write().context("state lock")?;
    let mut st: State = {
        let mut s = String::new();
        guard.read_to_string(&mut s)?;
        if s.trim().is_empty() { State::default() } else { serde_json::from_str(&s).unwrap_or_default() }
    };
    f(&mut st);
    let json = serde_json::to_string_pretty(&st)?;
    let tmp = dir.join(format!(".state.{}.tmp", std::process::id()));
    fs::write(&tmp, json.as_bytes())?;
    fs::rename(&tmp, &p)?;
    // 重写锁文件内容（rename 已替换路径；锁文件句柄指向旧 inode，重写以保证下次读一致）
    guard.seek(std::io::SeekFrom::Start(0))?;
    guard.set_len(0)?;
    guard.write_all(json.as_bytes())?;
    drop(guard);
    Ok(st)
}

// ---------- context tokens ----------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Tokens(#[serde(default)] std::collections::BTreeMap<String, String>);

impl Tokens {
    pub fn get(&self, user: &str) -> Option<&str> {
        self.0.get(user).map(|s| s.as_str())
    }
    pub fn set(&mut self, user: &str, token: &str) {
        self.0.insert(user.to_string(), token.to_string());
    }
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

pub fn read_tokens() -> Result<Tokens> {
    let p = tokens_path()?;
    if !p.exists() {
        return Ok(Tokens::default());
    }
    let raw = fs::read_to_string(&p)?;
    if raw.trim().is_empty() {
        return Ok(Tokens::default());
    }
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

pub fn update_tokens<F: FnOnce(&mut Tokens)>(f: F) -> Result<Tokens> {
    let mut t = read_tokens()?;
    f(&mut t);
    let dir = data_dir()?;
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".tokens.{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_string_pretty(&t)?)?;
    fs::rename(&tmp, tokens_path()?)?;
    Ok(t)
}

// ---------- pending ----------

/// 入站待拉取条目（GUI 追加；MCP 读 + ack）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub id: String,
    pub from: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
    pub ts: u64,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum PendingLine {
    Pending(Pending),
    Ack { ack: String },
}

/// GUI：追加一条入站
pub fn append_pending(p: &Pending) -> Result<()> {
    append_jsonl(&pending_path()?, p)
}

/// MCP：读取未 ack、未过期的条目
pub fn read_pending(include_expired: bool) -> Result<Vec<Pending>> {
    let p = pending_path()?;
    if !p.exists() {
        return Ok(vec![]);
    }
    let file = File::open(&p)?;
    let mut acked = std::collections::HashSet::new();
    let mut items = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<PendingLine>(&line) {
            Ok(PendingLine::Pending(it)) => items.push(it),
            Ok(PendingLine::Ack { ack }) => {
                acked.insert(ack);
            }
            Err(_) => continue, // 半行（并发写）跳过
        }
    }
    let now = now_ms();
    Ok(items
        .into_iter()
        .filter(|it| !acked.contains(&it.id))
        .filter(|it| include_expired || now.saturating_sub(it.ts) < PENDING_TTL.as_millis() as u64)
        .collect())
}

/// MCP：ack 一条
pub fn ack_pending(id: &str) -> Result<()> {
    append_jsonl(&pending_path()?, &serde_json::json!({ "ack": id }))
}

/// 压缩 pending：重写为「未 ack 的最近 7 天条目」。GUI 定期调。
pub fn compact_pending() -> Result<()> {
    let all = read_pending(true)?;
    let keep: Vec<&Pending> = all.iter().filter(|it| now_ms().saturating_sub(it.ts) < 7 * 24 * 3600 * 1000).collect();
    let dir = data_dir()?;
    let tmp = dir.join(format!(".pending.{}.tmp", std::process::id()));
    let mut f = File::create(&tmp)?;
    for it in keep {
        serde_json::to_writer(&mut f, it)?;
        f.write_all(b"\n")?;
    }
    drop(f);
    fs::rename(&tmp, pending_path()?)?;
    Ok(())
}

// ---------- events ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub ts: u64,
    /// "in" | "out"
    pub dir: String,
    /// 文本摘要。入站**不记正文**（见 DESIGN §4 修正），只记类型。
    pub summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
}

pub const EVENTS_MAX_BYTES: u64 = 1024 * 1024;
pub const EVENTS_KEEP: usize = 5;

pub fn append_event(dir: &str, summary: impl Into<String>, status: impl Into<String>) -> Result<()> {
    let ev = Event { ts: now_ms(), dir: dir.to_string(), summary: summary.into(), status: status.into() };
    let p = events_path()?;
    // 超限则滚动：events.jsonl → events.1.jsonl …
    if let Ok(meta) = fs::metadata(&p) {
        if meta.len() >= EVENTS_MAX_BYTES {
            rotate_events()?;
        }
    }
    append_jsonl(&p, &ev)
}

fn rotate_events() -> Result<()> {
    let dir = data_dir()?;
    for i in (1..EVENTS_KEEP).rev() {
        let from = dir.join(format!("events.{i}.jsonl"));
        let to = dir.join(format!("events.{}.jsonl", i + 1));
        if from.exists() {
            let _ = fs::rename(&from, &to);
        }
    }
    let _ = fs::rename(dir.join("events.jsonl"), dir.join("events.1.jsonl"));
    Ok(())
}

/// 面板用：读最近 N 条（只读当前文件，够用）
pub fn read_recent_events(n: usize) -> Result<Vec<Event>> {
    let p = events_path()?;
    if !p.exists() {
        return Ok(vec![]);
    }
    let file = File::open(&p)?;
    let mut all: Vec<Event> = Vec::new();
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        if let Ok(e) = serde_json::from_str::<Event>(&line) {
            all.push(e);
        }
    }
    let start = all.len().saturating_sub(n);
    Ok(all[start..].to_vec())
}

// ---------- 通用 ----------

fn append_jsonl<T: Serialize>(path: &Path, v: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let mut line = serde_json::to_string(v)?;
    line.push('\n');
    // 单行 write，append 模式下 POSIX/Windows 对 <4KB 的行基本原子
    f.write_all(line.as_bytes())?;
    Ok(())
}

// ---------- 日志 ----------

/// 初始化 tracing：stderr（CLI/MCP 用）+ 按天滚动文件（GUI 用）。`file=true` 时同时写文件。
pub fn init_logging(file: bool) -> Result<()> {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,weixin_mcp=debug,reqwest=warn"));
    // 文件模式：日志进文件；WARN+ 同时进 stderr（终端只看告警，细节看文件）
    if file {
        let dir = logs_dir()?;
        fs::create_dir_all(&dir)?;
        let appender = tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("weixin-mcp")
            .max_log_files(7)
            .build(&dir)?;
        tracing_subscriber::fmt().with_env_filter(filter).with_target(false).with_writer(appender).init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).with_target(false).with_writer(std::io::stderr).init();
    }
    // MCP 模式：stderr 不污染 stdout（stdio 协议走 stdout），tracing 默认写 stderr，安全。
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // 这些测试需要 data_dir 可重定向；用环境变量 WEIXIN_MCP_DATA_DIR 覆盖。
    // 注意：set_var 在 edition 2024 是 unsafe；各测试串行（cargo test 默认多线程，
    // 但这些测试都走同一个 data_dir 且各自创建唯一子目录，数据文件互不覆盖——
    // 实际上会覆盖 state.json。改为每个测试用串行锁保护。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn temp_data_dir(_guard: &std::sync::MutexGuard<()>) {
        let p = std::env::temp_dir().join(format!("weixin-mcp-test-{}-{}", std::process::id(), now_ms() % 1_000_000));
        fs::create_dir_all(&p).unwrap();
        // SAFETY: 测试内唯一写者，且持有 TEST_LOCK
        unsafe { std::env::set_var("WEIXIN_MCP_DATA_DIR", &p) };
    }

    #[test]
    fn state_roundtrip_and_heartbeat() {
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        temp_data_dir(&guard);
        let st = read_state().unwrap();
        assert!(!st.logged_in());
        assert!(!st.bridge_alive());
        let st = update_state(|s| {
            s.login = Some(LoginState { bot_token: "t".into(), base_url: "u".into(), ilink_bot_id: "b".into(), ilink_user_id: "o".into() });
            s.owner_id = "o".into();
            s.heartbeat_ms = now_ms();
        })
        .unwrap();
        assert!(st.logged_in() && st.bridge_alive());
        let again = read_state().unwrap();
        assert_eq!(again.owner_id, "o");
        assert!(again.bridge_alive());
    }

    #[test]
    fn pending_ack_ttl() {
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        temp_data_dir(&guard);
        append_pending(&Pending { id: "1".into(), from: "o".into(), text: "hello".into(), image_path: None, ts: now_ms() }).unwrap();
        append_pending(&Pending { id: "2".into(), from: "o".into(), text: "old".into(), image_path: None, ts: now_ms() - 25 * 3600 * 1000 }).unwrap();
        let fresh = read_pending(false).unwrap();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].id, "1");
        let all = read_pending(true).unwrap();
        assert_eq!(all.len(), 2);
        ack_pending("1").unwrap();
        // ack 只 ack 了 "1"；"2"（过期）仍在
        let rest = read_pending(true).unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, "2");
        ack_pending("2").unwrap();
        assert!(read_pending(true).unwrap().is_empty());
    }

    #[test]
    fn events_append_read() {
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        temp_data_dir(&guard);
        append_event("in", "[来自 owner]", "").unwrap();
        append_event("out", "hello", "ok").unwrap();
        let evs = read_recent_events(10).unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].dir, "in");
        assert_eq!(evs[1].summary, "hello");
    }
}
