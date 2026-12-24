//! weixin-mcp: 个人微信（iLink）桥接——托盘守护 + MCP server。
//!
//! 运行模式见 `DESIGN.md` §2。模块分层：
//!
//! - [`ilink`]: 纯协议层（HTTP / 类型 / 登录状态机 / 媒体加解密），不知道文件、MCP、GUI
//! - [`store`]:  文件持久化（state / pending / events），唯一有磁盘副作用的模块
//! - [`bridge`]: 入站长轮询守护（协议层 + store）
//! - [`mcp`]:    stdio MCP server（协议层 + store）
//! - [`gui`]:    egui 托盘 + 面板
//! - [`text`]:   出站文本过滤（Markdown 剥离 / 分段）

mod bridge;
mod gui;
mod ilink;
mod mcp;
mod store;
mod text;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "weixin-mcp", version, about = "个人微信桥接：托盘守护 + MCP server")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// GUI 守护：托盘 + 主窗口 + 长轮询（默认，无子命令时）
    Gui,
    /// 以 stdio MCP server 运行（被 doclens 等 MCP 宿主 spawn）
    Mcp,
    /// 无 GUI：长轮询 + HTTP MCP server（按 state.json 的 http 配置；服务器/调试用）
    Http,
    /// CLI：终端显示登录二维码，扫码后写入 state.json
    Login,
    /// CLI：前台长轮询，打印收到的消息（调试用）
    Poll,
    /// 打印数据目录路径
    DataDir,
}

fn main() -> anyhow::Result<()> {
    let command = Cli::parse().command.unwrap_or(Command::Gui);
    match command {
        Command::Gui => gui::run(),
        Command::Mcp => mcp::run_stdio(),
        Command::Http => bridge::cli_http(),
        Command::Login => bridge::cli_login(),
        Command::Poll => bridge::cli_poll(),
        Command::DataDir => {
            println!("{}", store::data_dir()?.display());
            Ok(())
        }
    }
}
