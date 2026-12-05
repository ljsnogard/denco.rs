//! UDS / stdio 设备构造与生命周期（demo 与 Rust 对端共用）。
//!
//! 本模块只负责「拿到一个 `std::io::Read` / `std::io::Write` 设备」，消息时序与
//! 编解码在 [`crate::protocol`] / [`crate::peers`] 中完成；真正的 IO 推进交给
//! `abs_denco::driver::sync`（demo 内不允许手写 feed 循环）。
//!
//! UDS 路径由 `run-all.sh` 用 `mktemp -d /tmp/denco-demo-XXXXXX` 生成（短路径，
//! 远低于 UDS 约 108 字节的上限），并由脚本 `trap` 清理；本模块不做全局清理。
//!
//! UDS / stdio device setup shared by the demo and the Rust peers. This module
//! only produces `std::io::Read` / `std::io::Write` devices; message sequencing
//! lives in `protocol` / `peers`, and IO progress is driven by
//! `abs_denco::driver::sync`.

use std::{io, net::Shutdown, os::unix::net::UnixStream, path::Path, time::Duration};

// 服务端专用（bind/accept/READY）只在 `driver` feature 下编译，避免默认构建
// （对端 bin / workspace build）出现 dead_code 警告。
// Server-only helpers are compiled under the `driver` feature only.
#[cfg(feature = "driver")]
use std::{io::Write, os::unix::net::UnixListener};

/// 每个阻塞设备的读/写超时，避免驱动 bug 导致永久挂起（AGENTS #12）。
/// Blocking read/write timeout, so driver bugs cannot hang the demo forever.
pub(crate) const IO_TIMEOUT_: Duration = Duration::from_secs(5u64);

/// 服务端就绪标记行前缀（`run-all.sh` 轮询 stdout 等待它后再启动对端）。
/// Server-ready marker prefix; `run-all.sh` waits for it before starting a peer.
#[cfg(feature = "driver")]
pub(crate) const READY_PREFIX_: &str = "READY ";

/// 绑定 UDS 监听器（`SO_REUSEADDR` 之类的清理由脚本删除旧文件负责）。
/// Bind the UDS listener (the script removes stale socket files beforehand).
#[cfg(feature = "driver")]
pub(crate) fn bind_uds_(path: &Path) -> Result<UnixListener, String> {
    UnixListener::bind(path).map_err(|err| format!("绑定 UDS {} 失败：{err}", path.display()))
}

/// 接受一条连接（协议是「每连接一条消息」）。
/// Accept one connection (the protocol is one message per connection).
#[cfg(feature = "driver")]
pub(crate) fn accept_uds_(listener: &UnixListener) -> Result<UnixStream, String> {
    let (stream, _addr) = listener
        .accept()
        .map_err(|err| format!("accept 失败：{err}"))?;
    Ok(stream)
}

/// 连接 UDS 服务端。
/// Connect to the UDS server.
pub(crate) fn connect_uds_(path: &Path) -> Result<UnixStream, String> {
    UnixStream::connect(path).map_err(|err| format!("连接 UDS {} 失败：{err}", path.display()))
}

/// 设置阻塞读/写超时（`run-all.sh` 另有 `timeout 30` 兜底）。
/// Set blocking read/write timeouts (the script also wraps every case in
/// `timeout 30`).
pub(crate) fn set_timeouts_(stream: &UnixStream) -> Result<(), String> {
    stream
        .set_read_timeout(Some(IO_TIMEOUT_))
        .map_err(|err| format!("设置读超时失败：{err}"))?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT_))
        .map_err(|err| format!("设置写超时失败：{err}"))?;
    Ok(())
}

/// 向 stdout 打印 `READY <path>` 并立即 flush（服务端启动完成信号）。
/// Print `READY <path>` to stdout and flush (server-ready signal).
#[cfg(feature = "driver")]
pub(crate) fn announce_ready_(path: &Path) {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{READY_PREFIX_}{}", path.display());
    let _ = stdout.flush();
}

/// 关闭写半部，让对端 `read_to_end` 读到 EOF（响应结束边界）。
/// Shut down the write half so the peer's `read_to_end` observes EOF.
pub(crate) fn shutdown_write_(stream: &UnixStream) -> Result<(), String> {
    stream
        .shutdown(Shutdown::Write)
        .map_err(|err| format!("shutdown(Write) 失败：{err}"))
}

/// 取标准输入的阻塞读锁（stdio 对照路径）。
/// Take the blocking lock of stdin (stdio control path).
pub(crate) fn stdin_lock_() -> io::StdinLock<'static> {
    io::stdin().lock()
}

/// 取标准输出的阻塞写锁（stdio 对照路径；调用方负责 flush）。
/// Take the blocking lock of stdout (stdio control path; the caller flushes).
pub(crate) fn stdout_lock_() -> io::StdoutLock<'static> {
    io::stdout().lock()
}

/// 把原始字节写到证据文件（对端请求/响应证据）。
/// Write raw bytes to an evidence file (peer request/response evidence).
pub(crate) fn write_evidence_(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("创建证据目录 {} 失败：{err}", parent.display()))?;
    }
    std::fs::write(path, bytes).map_err(|err| format!("写证据文件 {} 失败：{err}", path.display()))
}
