//! 统一的命令行解析（demo 的四个驱动 bin 与两个 Rust 对端 bin 共用）。
//!
//! 约定（详见 `docs/PEER_PROTOCOL.md`）：
//!
//! ```text
//! <bin> --role server|client --transport uds|stdio --case <case-id>
//!       [--path <uds-path>] [--evidence <dir>]
//! ```
//!
//! * `--role server`：bind + accept（demo 的四种驱动都用这个角色）；
//! * `--role client`：connect（Rust 对端用这个角色）；
//! * `--transport uds` 时必须给 `--path`；`--transport stdio` 时忽略 `--path`；
//! * `--evidence <dir>`：仅对端使用，把请求/响应原始字节写到该目录（证据）。
//!
//! Shared CLI parser for the four driver bins and the two Rust peer bins.

use std::path::PathBuf;

use crate::config::Case;

/// 进程角色：服务端（bind/accept）或客户端（connect）。
/// Process role: server (bind/accept) or client (connect).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// 绑定 UDS / 占用 stdio 的服务端。
    /// Server that binds the UDS path / owns the stdio stream.
    Server,
    /// 连接 UDS / 主动写 stdio 的客户端。
    /// Client that connects to the UDS path / writes to stdio first.
    Client,
}

/// 传输种类。
/// Transport kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    /// Unix domain socket（每连接单条消息，EOF 为响应边界）。
    /// Unix domain socket (one message per connection, EOF bounds the response).
    Uds,
    /// stdin/stdout 管道对照路径（仅同步驱动支持）。
    /// stdin/stdout pipe control path (sync driver only).
    Stdio,
}

/// 解析后的命令行参数。
/// Parsed command-line arguments.
#[derive(Clone, Debug)]
pub struct Cli {
    /// 进程角色。
    /// Process role.
    pub role: Role,
    /// 传输种类。
    /// Transport kind.
    pub transport: TransportKind,
    /// UDS 路径（`--transport uds` 时必有）。
    /// UDS path (always present for `--transport uds`).
    pub path: Option<PathBuf>,
    /// 要演示的 case。
    /// The demo case to run.
    pub case: Case,
    /// 证据目录（仅对端使用；`None` 时不写证据文件）。
    /// Evidence directory (peers only; no evidence files are written when
    /// `None`).
    pub evidence: Option<PathBuf>,
    /// 是否运行驱动**取消路径自检**（`--cancel-demo`；忽略 role/transport/path）。
    /// Whether to run the driver **cancellation self-check** (`--cancel-demo`;
    /// role/transport/path are ignored).
    pub cancel_demo: bool,
    /// 是否运行**运行时自检**（`--self-check`；目前用于 compio 可用性探测）。
    /// Whether to run a **runtime self-check** (`--self-check`; used to probe
    /// compio availability).
    pub self_check: bool,
}

/// 解析命令行参数（已跳过 `argv[0]`）。
///
/// # Errors
///
/// 参数缺失、取值非法或出现未知选项时返回可读的错误字符串。
///
/// Parse CLI arguments (with `argv[0]` already skipped).
pub fn parse<I>(args: I) -> Result<Cli, String>
where
    I: IntoIterator<Item = String>,
{
    let mut role: Option<Role> = None;
    let mut transport: Option<TransportKind> = None;
    let mut path: Option<PathBuf> = None;
    let mut case: Option<Case> = None;
    let mut evidence: Option<PathBuf> = None;
    let mut cancel_demo = false;
    let mut self_check = false;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--role" => {
                let value = iter.next().ok_or("--role 缺少取值")?;
                role = Some(match value.as_str() {
                    "server" => Role::Server,
                    "client" => Role::Client,
                    other => return Err(format!("--role 取值非法：{other}（应为 server|client）")),
                });
            }
            "--transport" => {
                let value = iter.next().ok_or("--transport 缺少取值")?;
                transport = Some(match value.as_str() {
                    "uds" => TransportKind::Uds,
                    "stdio" => TransportKind::Stdio,
                    other => {
                        return Err(format!("--transport 取值非法：{other}（应为 uds|stdio）"));
                    }
                });
            }
            "--path" => {
                let value = iter.next().ok_or("--path 缺少取值")?;
                path = Some(PathBuf::from(value));
            }
            "--case" => {
                let value = iter.next().ok_or("--case 缺少取值")?;
                let parsed =
                    Case::from_id(&value).ok_or_else(|| format!("--case 取值非法：{value}"))?;
                case = Some(parsed);
            }
            "--evidence" => {
                let value = iter.next().ok_or("--evidence 缺少取值")?;
                evidence = Some(PathBuf::from(value));
            }
            "--cancel-demo" => cancel_demo = true,
            "--self-check" => self_check = true,
            "--help" | "-h" => return Err(usage_()),
            other => return Err(format!("未知参数：{other}（--help 查看用法）")),
        }
    }

    let case = case.ok_or("缺少 --case <case-id>")?;
    // `--cancel-demo` / `--self-check` 是自包含模式：不需要 role/transport/path
    // （case 仍要求但被忽略，便于 run-all 用统一 CLI 调用）。
    if cancel_demo || self_check {
        return Ok(Cli {
            role: role.unwrap_or(Role::Server),
            transport: transport.unwrap_or(TransportKind::Uds),
            path,
            case,
            evidence,
            cancel_demo,
            self_check,
        });
    }
    let role = role.ok_or("缺少 --role server|client")?;
    let transport = transport.ok_or("缺少 --transport uds|stdio")?;
    let path = match transport {
        TransportKind::Uds => Some(path.ok_or("--transport uds 时必须给 --path <sock>")?),
        TransportKind::Stdio => path,
    };
    Ok(Cli {
        role,
        transport,
        path,
        case,
        evidence,
        cancel_demo,
        self_check,
    })
}

/// 传输种类的稳定字符串 id（日志与报告用）。
/// Stable string id of a transport kind (used in logs and reports).
pub(crate) fn transport_id_(transport: TransportKind) -> &'static str {
    match transport {
        TransportKind::Uds => "uds",
        TransportKind::Stdio => "stdio",
    }
}

/// 返回通用的用法说明文本（由各 bin 在 `--help` 或参数错误时打印）。
/// Return the shared usage text (printed by the bins on `--help` or bad args).
pub fn usage_() -> String {
    let mut text = String::from(
        "用法 / usage:\n  <bin> --role server|client --transport uds|stdio --case <case-id> \
         [--path <uds-path>] [--evidence <dir>]\n  <driver-bin> --cancel-demo --case <case-id>   # 取消路径自检（token 取消由 buffex 提供）\n  <driver-bin> --self-check --case <case-id>   # 运行时自检（compio）\n\n可用 case / available cases:\n",
    );
    for case in Case::ALL_ {
        text.push_str("  ");
        text.push_str(case.id());
        text.push('\n');
    }
    text
}
