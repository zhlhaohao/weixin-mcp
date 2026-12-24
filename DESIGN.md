# weixin-mcp 设计

> 定位：Windows 托盘守护 + MCP server 二合一（单 exe），让 doclens 的 agent 能通过**个人微信**
> 联系你（owner）并收到你的回复。**零 AI 逻辑**——它是管道，不是大脑。
>
> 协议：腾讯 iLink Bot API（`@tencent-weixin/openclaw-weixin` 2.4.10 同源），
> 接入点 `https://ilinkai.weixin.qq.com`，HTTP/JSON + AES-128-ECB 媒体。

## 1. 目标与非目标

| 做 | 不做 |
|---|---|
| agent → owner 主动发通知、问问题、要验证码 | 微信消息变成对话轮次（那是 channel 形态，已否决） |
| owner 回复 → agent 拉取 | 多账号、群聊 |
| 扫码登录 / 托盘常驻 / 消息流 / 自启 | 图片出站（第二版） |
| 入站图片落盘给路径 | 入站视觉转述（prompt 约定 agent 自己 `inspect_image`） |

## 2. 进程模型：单 exe，两种 MCP 入口

```
weixin-mcp.exe            → GUI 守护（nwg）：托盘 + 主窗口 + 长轮询 getupdates + HTTP MCP server（可选）
weixin-mcp.exe mcp        → stdio MCP server（被宿主 spawn）：4 个工具，无长轮询；经文件与守护通信
weixin-mcp.exe http       → 无 GUI：长轮询 + HTTP MCP（服务器/调试用）
weixin-mcp.exe login      → CLI 终端二维码（调试用）
weixin-mcp.exe poll       → CLI 前台长轮询（调试用）
```

**两种 MCP 入口并存**，宿主任选：

| | stdio（`mcp` 子命令） | HTTP（守护进程内） |
|---|---|---|
| 形态 | 宿主 spawn 子进程 | `POST http://host:port/mcp`（Streamable HTTP，**stateless**） |
| 认证 | 无（信任 spawn 权限） | `Authorization: Bearer <token>`，每次请求校验 `state.http.token` |
| bridge 存活判定 | 读 `state.heartbeat_ms`（90s 窗口） | 守护进程内存 `AtomicBool` |
| 适用 | 本机宿主（doclens、Claude Desktop） | 远端 / 多宿主 / curl 调试 |
| 服务端重启 | stdio 子进程随之退出，宿主重 spawn | **stateless**：session 不存服务端，重启后客户端无需重连（stateful 模式下重启会丢 session，doclens 等客户端不会自动重新 initialize，直接报错——2026-12-24 真机） |
| 默认 | 始终可用 | 无 token 时不启动；面板「应用」即生成 token 并启动 |

守护与 stdio 子进程通过 `%APPDATA%\weixin-mcp\` 下的文件通信：

| 文件 | 写者 | 读者 | 并发策略 |
|---|---|---|---|
| `state.json` | GUI（token / base_url / bot_id / owner / sync_buf / http 配置） | MCP | `fd-lock` 独占写，临时文件 + rename 原子替换 |
| `context_tokens.json` | GUI（owner → token） | MCP | 同上 |
| `pending.jsonl` | GUI 追加 `{id, from, text, image_path, ts}` | MCP 读；MCP 追加 `{"ack": id}` 行 | 纯 append，单行原子 |
| `events.jsonl` | GUI 追加 `in`；MCP 追加 `out` | GUI 面板 tail | 纯 append；1 MB 切文件，保留 5 个 |
| `inbox/<ts>.<ext>` | GUI 落盘图片 | agent 经路径读 | — |
| `logs/*.log` | 各自进程 | 人 | 按天滚动保留 7 天 |

**约束**：守护没跑 → stdio MCP 所有工具返回 `"微信桥接未运行，请先启动 weixin-mcp"`；HTTP 模式下 server 就在守护进程里，但 bridge 未起（未登录）时同样返回该错误。
stdio 子进程**不发长轮询**，只做 `sendmessage` / `getconfig` / `sendtyping` 同步 HTTP。

## 3. 账号与联系人

- **单账号**。`state.json` 一份。
- **owner = 扫码者**：登录 `confirmed` 响应的 `ilink_user_id`。登录即可用，**零冷启动**。
- 非 owner 的入站消息：静默忽略 + 日志一行。
- `context_token`：收到 owner 入站消息时缓存（`context_tokens.json`），出站 `sendmessage` 带上。
  **有效期很长**——真机实测距上次入站 **≥2 小时 17 分钟**仍可发送（见 §11）。`notify` 基本不受限。
  没有 token 时照发（腾讯原包行为：warn 后照发），但微信端呈现可能不在同一会话——未验证。
  若发送遇 `ret=-2`，`notify` 返回"请让用户先发一条消息"，agent 据此提示。
- 面板：显示 owner ID、token 是否就绪。换主人 = 重新扫码（重新登录会覆盖 owner + 清 token）。**不设「重置主人」**：单独清 owner 会让"下一个发件人自动成为主人"的回退逻辑打开安全窗口。
- token 失效（`ret/errcode == -14`）：停止轮询、托盘红、Windows toast；**不自动弹窗**。

## 4. 入站（GUI 守护）

长轮询 `POST ilink/bot/getupdates {get_updates_buf}`，服务端 hold ≤35s，游标每次成功响应后原子持久化。

`item_list[].type`：

| type | 处理 |
|---|---|
| 1 文本 | `text_item.text` |
| 2 图片 | CDN 下载 → AES-128-ECB 解密 → `inbox/<ts>.jpg` → pending 带 `image_path` |
| 3 语音 | `voice_item.text`（云端转文字）当文本；不解码 SILK |
| 4 文件 / 5 视频 | 只记 `[文件: <file_name>]` / `[视频]`，不下载 |
| 11/12 工具进度 | 忽略 |

**pending 条目**：`{id, from, text?, image_path?, ts, sensitive: false}`，24h TTL。
`fetch_replies` 默认只返回未过期；`include_expired=true` 拉全部。

**脱敏**：`sensitive` 条目的 `text` 在 pending 与 events 中只存 `[已隐藏]`，原文只在 `wait_reply(sensitive=true)` 的那一次返回里出现。实现：GUI 把原文写到 `pending.jsonl` 时**不写**（sensitive 是 agent 侧标记，GUI 无法预知）——

> **修正**：sensitive 由 agent 在 `wait_reply` 时声明，GUI 入站时不知道。所以 sensitive 语义只能是：
> `wait_reply(sensitive=true)` 拉走的条目，**events.jsonl 里该条已被 GUI 记录**（无法撤回）。
> 妥协方案：events 入站文本**一律**截断到 40 字符 + 不记图片路径；验证码通常 4–6 位，
> 仍在其中。**最终决定：入站 events 只记 `[来自 owner]` 不记正文**，正文只在 pending 里（有 TTL）。
> 这样 sensitive 不需要特殊处理，日志天然安全。

## 5. 出站（MCP 进程）

`notify(text)` 处理链：
1. 删 `## 参考资料` 节（到下一个 `## ` 或文末）
2. 删 `[N]` / `[N][M]` 标记
3. 剥 Markdown 装饰：`**` `__` `*` `_` `#` `>` `~~~` 反引号；围栏代码块去围栏留内容；列表符号 `-` `*` `1.` 保留文字
4. 按 `\n\n` 段落切，单段 >2000 字再硬切；顺序 `sendmessage`，每条一个 TEXT item
5. 返回 `{sent: N, total_chars}`

无 `raw` 开关。

## 6. MCP 工具（stdio 与 HTTP 共用同一工具层，`rmcp`）

| 工具 | 入参 | 返回 |
|---|---|---|
| `notify` | `text`, `to?=owner` | `{sent, total_chars}` 或 `Error: 桥接未运行 / 发送失败 ret=X` |
| `wait_reply` | `to`, `timeout_s=120`（≤600）, `sensitive=false` | `{reply: {text, image_path?, ts}}` 或 `{timeout: true, pending: 0}` |
| `fetch_replies` | `include_expired=false` | `[{id, text, image_path?, ts}]` |
| `contacts` | — | `[{id, name: "主人", token_ready, last_seen}]` |

工具描述必须写明：`image_path` 非空时先 `inspect_image` 再作答。
`wait_reply` / `fetch_replies` 拉走即标 `fetched`，不重复返回。

## 7. GUI（native-windows-gui）

- **托盘**（`tray-item` crate）：图标三态（绿在线 / 黄连接中 / 红 token 失效或未登录）；
  左键显示窗口；菜单：显示 / 重新登录 / 退出。关窗 = 隐藏。
- **主窗口**：
  - 状态卡：账号、owner、token 就绪、上次轮询时间；未登录时内嵌**二维码**（`qrcode` crate 把 `qrcode_img_content` URL 自渲染成 `ColorImage`）+ 验证码输入框 + 状态文字（等待扫码 / 已扫码请确认 / 需要验证码 / 已过期）
  - 消息流：tail `events.jsonl`，最新在底，自动滚动；行格式 `HH:MM:SS ←/→ 对端 摘要`
  - 操作：重新登录（= 换主人）、打开日志文件夹、开机自启开关（HKCU Run）
  - **HTTP MCP 配置行**：端口（默认 6199）/ 局域网 ☐（0.0.0.0）/ Token（只读显示 8 位，可选中复制）/「应用」。**有 token = 启用**；「应用」时 token 为空或非 8 位则自动生成 8 位（字母数字去易混字符）；改端口需「应用」重启 server
- 中文字体：运行时加载 `C:\Windows\Fonts\msyh.ttc`，不打包。
- 二维码 5 分钟过期，自动刷新最多 3 次。

## 8. 日志

- `tracing` + `tracing-appender`，按天滚动，保留 7 天。
- **永不入日志**：`bot_token`、`context_token`、`typing_ticket`、`aeskey`、`qrcode` 标识。
- 入站 events 不记正文（见 §4 修正）。

## 9. 协议层要点（移植自腾讯包 / AstrBot）

- 请求头：`iLink-App-Id: bot`、`iLink-App-ClientVersion: 132106`（2.4.10 → `int.from_bytes([2,4,10])`）、
  `AuthorizationType: ilink_bot_token`、`X-WECHAT-UIN: base64(随机 uint32 十进制串)`、登录后 `Authorization: Bearer`
- `base_info: {channel_version: "2.4.10", bot_agent: "weixin-mcp/0.1.0"}` 随每个业务 POST
- 登录：`POST get_bot_qrcode?bot_type=3 {local_token_list}` → `GET get_qrcode_status` 35s 长轮询；
  状态 `wait / scaned / need_verifycode / verify_code_blocked / expired / scaned_but_redirect / binded_redirect / confirmed`；
  `redirect_host` 必须匹配 `(?:[a-z0-9-]+\.)+(?:weixin\.qq\.com|wechat\.com)`；登录请求不跟随 HTTP 重定向
- 三层成功：网络 → HTTP 2xx + JSON → `ret`/`errcode` 为 0 或缺省
- `-14` = token 失效；退避：失败 2s，连续 3 次 30s
- 超时：getupdates 35s（采用服务端 `longpolling_timeout_ms`）、sendmessage 15s、其余 10s
- 媒体：`ImageItem.aeskey`（hex）优先于 `media.aes_key`（base64 of raw 16B 或 base64 of 32-char hex，两者都兼容）；
  下载优先 `CDNMedia.full_url`，回退 `novac2c.cdn.weixin.qq.com/c2c/download?encrypted_query_param=`
- `message_id` uint64 一律按字符串处理

## 10. 依赖选型

tokio · reqwest(rustls) · serde/serde_json · aes+ecb+block-padding · base64 · md-5 · hex · rand ·
rmcp · qrcode · anyhow · tracing(+appender) · fd-lock · eframe/egui · tray-item · winreg · dirs

GNU 工具链（`x86_64-pc-windows-gnu`），不依赖 MSVC。

## 11. 验证记录

### 2026-12-23 真机验证（CLI login + GUI 扫码）

| 问题 | 结论 |
|---|---|
| `confirmed.ilink_user_id` 是 bot 还是扫码者 | **扫码者**。实测 bot 自身 ID 形如 `xxx@im.bot`，`ilink_user_id` 形如 `xxx@im.wechat`，两者不同。§3 "owner = 扫码者" 成立 |
| 入站消息链路 | ✅ owner 发"你好" → `getupdates` 收到 → `pending.jsonl` 落盘 → `events.jsonl` 记 `[来自 owner] 文本`（不记正文） |
| `context_token` 缓存 | ✅ 首条入站后 `context_tokens.json` 持久化，后续 `sendmessage` 带上 |
| **`ret=-2 prepare failed` 语义** | **context_token 失效**（不是限速）。重试无效，`notify` 直接返回"请让用户先发一条消息" |
| **context_token 有效期**（全天累计数据） | **≥ 2 h 17 min**（16:05 发送成功，token 来自 13:48 的入站）。全天绝大多数发送成功；仅两次 `-2`（11:31 距入站 13 min；13:07 距入站 25 min）**均未复现**，两次之前都有守护重启，疑似竞争。设计结论：**`notify` 基本不受 token 时效限制**，`-2` 当偶发处理，给可操作提示即可 |
| `baseurl` | 与默认入口相同（`ilinkai.weixin.qq.com`），未触发 `scaned_but_redirect` |
| 二维码 | 终端半块字符渲染（`weixin-mcp login`）与 GUI 24-bit BMP 渲染均可扫 |
| 待验证 | 不带 `context_token` 的 `sendmessage` 在微信端呈现（已不阻塞——首条入站后必有 token）；5 分钟 TTL / 35s hold 与服务端是否一致（本次未触发过期） |
