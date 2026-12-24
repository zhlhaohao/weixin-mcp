# weixin-mcp

个人微信（腾讯 iLink / ClawBot）桥接：**托盘守护 + MCP server** 二合一单 exe。
让 AI agent（如 doclens）能通过**你自己的微信**主动通知你、向你提问、向你索取验证码，并收到你的回复。

> 零 AI 逻辑。它只是管道：agent → 微信 → 你 → 微信 → agent。

## 它能做什么

| 场景 | agent 动作 | 你看到的 |
|---|---|---|
| 长任务完成 | `notify("报告已生成，产物在 …")` | 微信里收到一条 bot 消息 |
| 需要你决策 | `notify("方案 A 还是 B？")` → `wait_reply()` | 收到问题，回复"B"，agent 继续跑 |
| 需要验证码 | `notify("请发短信验证码")` → `wait_reply(sensitive=true)` | 回复验证码，agent 拿到后自己填 |
| 你发了截图 | —— | 图片落盘，agent 用 `inspect_image` 查看 |

**不做**：微信消息变成对话轮次（那是聊天机器人形态，本工具定位是通知侧信道）；群聊；多账号。

## 前置条件

- Windows 10/11
- 手机微信 iOS ≥ 8.0.70 / Android ≥ 8.0.69，且 `我 → 设置 → 插件` 里有 **ClawBot**
- 一个微信号当 bot（扫码用），**另一个**微信号当你自己（给 bot 发消息用）——你自己没法给自己发消息

## 安装

从 [Releases](../../releases) 下载 `weixin-mcp.exe`，放任意目录（建议 `%LOCALAPPDATA%\Programs\weixin-mcp\`）。

或从源码构建（需要 rustup + MSYS2 mingw64）：

```bash
cargo build --release
# 产物 target/release/weixin-mcp.exe（~3.4 MB）
```

## 使用

### 1. 登录

双击 `weixin-mcp.exe`，窗口自动弹出二维码，用 **bot 微信号**扫码并确认（需要输验证码时在窗口里填）。
登录态保存到 `%APPDATA%\weixin-mcp\state.json`，之后开机自启不用再扫。登录成功后窗口可关——程序驻留托盘继续长轮询。

### 2. 让 agent 能找到你

守护跑着的时候，用**你自己的微信号**给 bot 发一条任意消息（比如"hi"）。
这条消息让桥接拿到你的 `context_token`，之后 agent 发的消息才能可靠落到同一会话。

### 3. 接入 MCP 宿主

以 doclens 为例，在 MCP 配置里加。两种入口任选：

**stdio**（本机宿主，无需配置）：
```json
{
  "mcpServers": {
    "weixin": {
      "command": "C:/Users/you/AppData/Local/Programs/weixin-mcp/weixin-mcp.exe",
      "args": ["mcp"]
    }
  }
}
```

**HTTP**（远端 / 多宿主；在面板勾「HTTP MCP」→ 生成 Token → 应用）：
```json
{
  "mcpServers": {
    "weixin": {
      "type": "http",
      "url": "http://127.0.0.1:6199/mcp",
      "headers": { "Authorization": "Bearer <面板里的 token>" }
    }
  }
}
```

两种入口都要求**托盘守护在跑且已登录**，否则工具返回"微信桥接未运行"。

## MCP 工具

| 工具 | 入参 | 返回 | 说明 |
|---|---|---|---|
| `notify` | `text`, `to?` | `{sent, total_chars, context_token_used}` | 发文本。自动删 `## 参考资料` 节、删 `[N]`、剥 Markdown、>2000 字分段 |
| `wait_reply` | `to?`, `timeout_s=120`(≤600), `sensitive=false` | `{reply:{id,text,image_path?,ts}}` 或 `{timeout:true}` | 阻塞等回复 |
| `fetch_replies` | `include_expired=false` | `[{id,text,image_path?,ts}]` | 非阻塞拉全部未读（24h 内） |
| `contacts` | — | `[{id,name,token_ready,last_seen_ms?}]` | 当前只有 owner |

**守护没跑或未登录** → 所有工具返回 `"微信桥接未运行：请先启动 weixin-mcp"`。

## 接入 doclens

在 doclens 的 MCP 配置里按上文 **HTTP** 形态添加（stdio 形态也可以）。打开 doclens Web UI 的 MCP 状态页，应看到 `weixin` 已连接、4 个工具已注册。

## 运行模式

```
weixin-mcp.exe            GUI 托盘守护（默认）：长轮询 + 托盘 + 面板 + 可选 HTTP MCP
weixin-mcp.exe mcp        stdio MCP server（被宿主 spawn）
weixin-mcp.exe http       无 GUI：长轮询 + HTTP MCP（服务器/调试用，读 state.json 的 http 配置）
weixin-mcp.exe login      终端二维码登录
weixin-mcp.exe poll       前台长轮询（调试）
weixin-mcp.exe data-dir   打印数据目录
```

单 exe 双进程：守护负责**收**（长轮询 + 落盘），MCP 进程负责**发**（同步 HTTP）。两者通过 `%APPDATA%\weixin-mcp\` 下的文件通信。

## 数据目录

```
%APPDATA%\weixin-mcp\
├── state.json           登录态 + owner + 游标 + 心跳 + HTTP 配置
├── context_tokens.json  owner → context_token
├── pending.jsonl        待 agent 拉取的回复（24h TTL）
├── events.jsonl         收发事件流（面板用；入站不记正文）
├── inbox\               入站图片（AES 解密后）
└── logs\                按天滚动，保留 7 天
```

设置环境变量 `WEIXIN_MCP_DATA_DIR` 可重定向（便携模式 / 测试）。

## 隐私与安全

- `bot_token` / `context_token` / `typing_ticket` / AES key **永不入日志**
- 入站消息**不记正文**到 events（只记"[来自 owner] 文本/图片"），正文只在有 TTL 的 pending 里
- 非 owner 发来的消息静默忽略
- MCP stdio 无额外认证——信任边界 = 能 spawn 这个 exe 的本机用户
- 腾讯《微信ClawBot功能使用条款》：腾讯只是管道，不存储消息内容，但收集 IP/设备日志；可随时限速或终止服务——**不要把核心业务单押在这条通道上**

## 已知限制

- 协议不是正式规范（腾讯包 2.x 四个月改了 6 次），字段/错误码可能变
- 群聊不支持；语音只能收不能发；图片出站第二版
- `notify` 需要 owner 的 `context_token`（你给 bot 发过至少一条消息）。token 实测有效期 **≥ 2 小时**，过期后 `notify` 返回"请让用户先发一条消息"，让用户给 bot 发一条即可
- `-14` bot_token 失效后守护停止，需在面板重新扫码

## 设计文档

架构、需求决策、协议细节见 [DESIGN.md](DESIGN.md)。AI 协作约定见 [AGENTS.md](AGENTS.md)。

## License

MIT
