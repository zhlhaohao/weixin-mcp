# AGENTS.md — AI 协作约定

给在这个仓库里工作的 AI 代理（Claude Code / doclens / 其他）的项目约定。先读 [DESIGN.md](DESIGN.md) 了解需求与架构决策，再读本文了解怎么改。

## 项目定位（不可协商）

**零 AI 逻辑的管道**。weixin-mcp 不调模型、不解析意图、不做决策。它只做：收微信消息 → 落盘；agent 调工具 → 发微信消息。任何"让 bridge 更智能"的提议（自动回复、图片转述、过滤敏感词）一律拒绝——那是 agent 侧的事。

## 代码地图

```
src/
├── main.rs        clap 子命令分发：Gui(默认) / Mcp / Login / Poll / DataDir
├── ilink/         纯协议层——不知道文件、MCP、GUI
│   ├── types.rs   线上类型（字段名 = 腾讯包 types.ts，snake_case）
│   ├── client.rs  HTTP：请求头 / 三层校验 / 错误分类 / 各端点
│   ├── login.rs   扫码状态机：8 态归一化 / redirect_host 白名单
│   └── media.rs   AES-128-ECB（手动 PKCS7）/ aes_key 两种编码兼容
├── store.rs       唯一有磁盘副作用的模块：state / tokens / pending / events / 日志
├── text.rs        出站文本过滤（纯函数）：删参考资料 / [N] / Markdown / 分段
├── bridge.rs      入站守护：getupdates → owner 过滤 → 图片落盘 → pending/events；CLI login/poll
├── mcp.rs         MCP server：notify / wait_reply / fetch_replies / contacts；stdio + Streamable HTTP 两种 transport
└── gui.rs         nwg 托盘 + 面板（含 HTTP 配置行）
```

**依赖方向**：`ilink` ← `store` ← `bridge` / `mcp` ← `gui`。`ilink` 不得 import 其他模块。`bridge` 和 `mcp` 互不依赖，只通过 store 的文件交汇。

## 硬约束

### 协议层
- 字段名/枚举值以腾讯包 `@tencent-weixin/openclaw-weixin` 为准（当前对齐 2.4.10）。改协议字段前先 `npm view @tencent-weixin/openclaw-weixin version` 确认最新，拉 tarball 看 `src/api/types.ts`
- `ILINK_VERSION` 改了要同步改 `client_version_int()` 的测试期望（`int.from_bytes([maj,min,patch])`）
- `message_id` 是 uint64：一律按字符串处理，`lossless_u64` 模块不动
- `redirect_host` 必须匹配 `(?:[a-z0-9-]+\.)+(?:weixin\.qq\.com|wechat\.com)`，登录请求禁止自动跟随重定向
- 三层成功条件缺一不可：网络 → HTTP 2xx + JSON → `ret`/`errcode` 为 0。HTTP 200 ≠ 已投递
- `-14` = token 失效（bot_token 级），守护停止；不是普通超时
- `-2`（`prepare failed`）= context_token 失效（会话级），不是限速——重试无效，`notify` 返回"请让用户先发一条消息"。真机数据：token 有效期 ≥ 2 h；全天仅两次 `-2` 未复现（之前都有守护重启，疑似竞争）
- `sendmessage` 缺 `context_token` 时腾讯原包 warn 后照发；我们缓存有就带，没有就空串

### 持久化
- `state.json` 写必须走 `update_state()`（fd-lock + 临时文件 + rename），不许直接 `fs::write`
- `pending.jsonl` / `events.jsonl` 只 append，不改写（`compact_pending` 除外，它整体重写）
- 入站 events **不记正文**——只记 `[来自 owner] 文本/图片`。正文只在 pending（有 24h TTL）。这是隐私底线，不要"为了调试方便"加正文
- 日志永不输出 `bot_token` / `context_token` / `typing_ticket` / `aeskey` / `qrcode`

### MCP
- 用 `rmcp` 0.6 的 `#[tool_router]` + `#[tool_handler(router = self.tool_router)]` 宏；参数结构体 `#[derive(Deserialize, JsonSchema)]`，用 `Parameters<T>` 包装
- **`get_info` 必须手写**：rmcp 0.6.4 的 `#[tool_handler]` 不生成它（宏展开确认），默认 `ServerCapabilities` 为空，严格客户端会因未声明 tools capability 不调 `tools/list`
- 工具返回 `Result<String, ErrorData>`（JSON 字符串）——`serde_json::Value` 不满足 `IntoContents`
- **bridge 存活判定是注入的**：`WeixinMcp::new(bridge_alive)`——stdio 子进程传 `bridge_alive_from_file`（读 `state.heartbeat_ms`，90s 窗口），HTTP 模式（守护进程内）传 `Backend.bridge_running` 的 `AtomicBool`。**不要**在 MCP 进程里兜底起长轮询
- **HTTP transport**：`StreamableHttpService` 是 `tower::Service` 不是 axum `Handler`，必须用 `Router::nest_service("/mcp", svc)` 挂载；**用 `NeverSessionManager` + `stateful_mode: false`（stateless）**——stateful 模式下服务端重启丢 session，doclens 等客户端不会自动重 initialize，直接报 "Server returned an error response"（2026-12-24 真机排查一小时）；Bearer 中间件每次请求读 `state.http.token`（面板改 token 即时生效）；401 必须记 `warn!`（否则排查无一手证据）
- `notify` 只发 owner；`to` 参数留给未来扩展，当前非 owner 直接拒
- `image_path` 非空时工具描述必须写明"先 `inspect_image`"——这是 prompt 约定，不是代码能保证的

### 文本过滤
- `regex` crate **不支持** look-around（`(?=...)` `(?<!...)`）和 backreference（`\1`）——写正则前记住这条，编译期不报错运行期 panic
- 粗体/斜体用 `strip_emphasis` 逐字符扫描；`_` 在单词中间（`a_b_c`）不算强调
- 不加 `raw=true` 逃生口——过滤是幂等的，没有理由绕过

## 工具链

- rustup **GNU** 工具链（`x86_64-pc-windows-gnu`），不是 MSVC——VS Build Tools 在本机 winget 装不上
- 链接用 MSYS2 mingw64：`.cargo/config.toml` 指定 `C:/msys64/mingw64/bin/gcc.exe`
- `windows-sys` / `parking_lot_core` 的 build script 要 `dlltool`——rustup self-contained 的那个在 Git Bash 下 `CreateProcess` 失败，必须用 MSYS2 的
- **exe 图标嵌入**（build.rs + winres）：① ICO 路径必须绝对路径，否则 windres 在 build 目录找不到、静默产出空 `.rsrc`；② winres emit 的 `rustc-link-lib=static=resource` 经 cargo 1.100 传给 rustc 时末尾多一个反引号（`-l static=resource\``），链接器静默忽略——绕过法：`rustc-link-arg-bins` 直接喂 `resource.o`（路径改正斜杠，cargo 对含反斜杠的值会加反引号包裹）。验证：`objdump -h x.exe | grep rsrc` 看段大小
- 改图标：改 `weixin.svg` → `python assets/gen_icons.py`（依赖 `pip install resvg-py`）→ 重新 build
- Git Bash 里 cargo 不在 PATH，每条命令前 `export PATH="$HOME/.cargo/bin:/c/msys64/mingw64/bin:$PATH"`
- `edition = "2024"`：`std::env::set_var` 是 `unsafe`，测试里用 `TEST_LOCK` 串行化

## 测试纪律

- `cargo test` 必须全绿再 commit
- 协议层测试不碰网络：`normalize()` 吃的是 `QrcodeStatusResp` 结构体，不是 HTTP
- store 测试用 `WEIXIN_MCP_DATA_DIR` 重定向到 temp，持有 `TEST_LOCK`（环境变量是进程全局）
- 不写需要真机的测试——真机验证是手动步骤，结论写进 DESIGN.md

## 当前进度与路线

| 阶段 | 状态 |
|---|---|
| ilink 协议层 + 单测 | ✅ |
| store / text | ✅ |
| CLI `login` / `poll` | ✅ 真机验证 2026-12-23 |
| MCP 4 工具（stdio） | ✅ 真机验证 2026-12-23（JSON-RPC 直喂） |
| MCP 4 工具（HTTP + Bearer） | ✅ 真机验证 2026-12-24（curl：401 / initialize / tools/list / notify） |
| nwg 托盘 + 面板 + HTTP 配置 | ✅ 真机验证（egui 弃用，#3655） |
| doclens 侧接 HTTP MCP | ⬜ 面板配好后加 mcp_servers.json 条目即可 |

### 真机已回答（详见 DESIGN.md §11）

1. `ilink_user_id` = **扫码者**，owner 绑定设计成立
2. 入站 / context_token 缓存 / events 脱敏 全部按预期

### 真机待回答

- 不带 `context_token` 的 `sendmessage` 微信端呈现（不阻塞）
- 二维码 5 分钟 TTL、`getupdates` 35s hold 是否和服务端一致

### GUI 实现要点（已落地，nwg）

- `native-windows-gui` 1.0.13，不用 derive 宏（已废弃）；GNU 工具链可编，**不需要 MSVC / WebView**
- **DPI**：`set_dpi_awareness()` 让文字清晰，但尺寸**全部传逻辑值**——nwg 的 Window/控件 builder 内部已做 `physical_to_logical`，Font builder 内部已做 `logical_to_physical`，外层再乘 `scale_factor()` 会双重缩放（250% 屏上 560×720 被放大到占满屏）
- 字号：nwg `Font.size` = LOGFONT nHeight 逻辑像素，默认 16 ≈ 12pt；UI 用 16、等宽消息流 15
- 事件只绑顶层 `Window`（`full_bind_event_handler` 递归绑子控件）；托盘/菜单项不是 HWND，单独绑会 panic
- 刷新由 `dispatch_thread_events_with_callback` 每轮驱动（`Timer` 不可绑定且 deprecated）
- 托盘三态图标 `assets/icon_{online,warn,err}.ico`（由 `gen_icons.py` 从 `weixin.svg` 生成），`include_bytes!` 进 exe，`tray.set_icon` 运行时切换
- 二维码 `qrcode` → 手拼 24-bit BMP → `Bitmap::builder().source_bin`，不经 WIC
- `Label` 没有 `set_text_color`（颜色只在构造时 hook）——状态用文字 + 托盘图标表达
- `TextBox`：`.flags()` **覆盖**默认集，必须显式带 `VISIBLE`（否则控件不显示）；多行文本用 `set_text_unix2dos`（Win32 EDIT 只认 CRLF）；去掉 `HSCROLL` 才自动换行
- 事件只绑顶层 `Window`；刷新由 `dispatch_thread_events_with_callback` 每轮驱动
- 后端线程：`Box::leak` 一个 `Backend { rt, shutdown: Mutex<Option<watch::Sender>> }`，登录流程 `&'static self`

## 提交约定

中文 commit message，首行一句话概括，正文列改动点。改动涉及 DESIGN.md 里的决策时**同步改 DESIGN.md**——它是需求的单一真相源。
