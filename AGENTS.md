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
├── mcp.rs         stdio MCP server：notify / wait_reply / fetch_replies / contacts
└── gui.rs         egui 托盘 + 面板（当前为桩）
```

**依赖方向**：`ilink` ← `store` ← `bridge` / `mcp` ← `gui`。`ilink` 不得 import 其他模块。`bridge` 和 `mcp` 互不依赖，只通过 store 的文件交汇。

## 硬约束

### 协议层
- 字段名/枚举值以腾讯包 `@tencent-weixin/openclaw-weixin` 为准（当前对齐 2.4.10）。改协议字段前先 `npm view @tencent-weixin/openclaw-weixin version` 确认最新，拉 tarball 看 `src/api/types.ts`
- `ILINK_VERSION` 改了要同步改 `client_version_int()` 的测试期望（`int.from_bytes([maj,min,patch])`）
- `message_id` 是 uint64：一律按字符串处理，`lossless_u64` 模块不动
- `redirect_host` 必须匹配 `(?:[a-z0-9-]+\.)+(?:weixin\.qq\.com|wechat\.com)`，登录请求禁止自动跟随重定向
- 三层成功条件缺一不可：网络 → HTTP 2xx + JSON → `ret`/`errcode` 为 0。HTTP 200 ≠ 已投递
- `-14` = token 失效，守护停止；不是普通超时

### 持久化
- `state.json` 写必须走 `update_state()`（fd-lock + 临时文件 + rename），不许直接 `fs::write`
- `pending.jsonl` / `events.jsonl` 只 append，不改写（`compact_pending` 除外，它整体重写）
- 入站 events **不记正文**——只记 `[来自 owner] 文本/图片`。正文只在 pending（有 24h TTL）。这是隐私底线，不要"为了调试方便"加正文
- 日志永不输出 `bot_token` / `context_token` / `typing_ticket` / `aeskey` / `qrcode`

### MCP
- 用 `rmcp` 0.6 的 `#[tool_router]` + `#[tool_handler]` 宏；参数结构体 `#[derive(Deserialize, JsonSchema)]`，用 `Parameters<T>` 包装
- 工具返回 `Result<String, ErrorData>`（JSON 字符串）——`serde_json::Value` 不满足 `IntoContents`
- 守护没跑（`state.heartbeat_ms` 超 90s）→ 所有工具返回 `BRIDGE_DOWN`，**不要**在 MCP 进程里兜底起长轮询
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
| CLI `login` / `poll` | ✅ 代码完成，**真机未验证** |
| MCP 4 工具 | ✅ 代码完成，**Inspector 未验证** |
| egui 托盘 + 面板 | ⬜ 桩 |
| doclens 侧 `mcp_client.py` 加条目 | ⬜ |

### 真机验证待回答的问题（验证后把结论写进 DESIGN.md）

1. 扫码 `confirmed` 返回的 `ilink_user_id` 是 **bot 自己**还是**扫码者**？如果 bot 本身，`owner = ilink_user_id` 的设计要改成"第一个发件人 = owner"
2. 不带 `context_token` 的 `sendmessage` 在微信端怎么呈现——落独立会话？不显示？
3. 二维码 5 分钟 TTL、`getupdates` 35s hold 是否和服务端一致

### GUI 实现要点（阶段 4）

- `eframe` 0.31 单 viewport；托盘用 `tray-item` crate（Win32 `Shell_NotifyIcon`），关窗 = 隐藏
- 二维码用 `qrcode` crate 把 `qrcode_img_content` **URL** 自渲染成 `egui::ColorImage`，不下载
- 中文字体运行时加载 `C:\Windows\Fonts\msyh.ttc`，不打包
- 守护跑在 tokio runtime 的独立线程，GUI 用 `std::sync::mpsc` 或 `watch` 订阅 `BridgeEvent`
- 消息流面板 `tail` `events.jsonl`，入站显示 `[来自 owner]`，出站显示摘要前 40 字

## 提交约定

中文 commit message，首行一句话概括，正文列改动点。改动涉及 DESIGN.md 里的决策时**同步改 DESIGN.md**——它是需求的单一真相源。
