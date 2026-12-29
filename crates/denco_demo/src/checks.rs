//! 驱动**取消路径**与**运行时自检**。
//!
//! * [`cancel_demo_buffex`]：预先取消的令牌让 buffex `decode_async` 立即返回
//!   `DriverError::Cancelled`（在 compio runtime 内轮询）。token 取消只保留在
//!   `buffex`（sans-io 设备）；`tokio` / `smol` / `compio` 驱动是普通 `async fn`，
//!   取消由调用方 drop future 决定；
//! * [`self_check_compio`]：最小 io_uring/UDS 探测，`run-all.sh` 用它在跑 compio
//!   矩阵前判断运行时是否可用（不可用则显式 SKIP，不静默降级）。
//!
//! 这些函数只做「一次自包含检查」，不参与矩阵的协议流程；成功打印一行
//! `OK demo driver=...`，失败返回可读错误（调用方退出非 0）。
//!
//! Driver **cancellation** (buffex only) and **runtime self-check** paths.

use std::time::{SystemTime, UNIX_EPOCH};

use abs_denco::driver::buffex::{
    CancelledToken as BuffexCancelledToken, SliceBuffRead, TrMayCancel, XtBuffReadDecode as _,
};
use json_denco::message::{JsonDecoder, JsonFormatConfig};

use crate::{
    config::{Case, DencoConfig, config_for_},
    protocol::record_parser_,
};

/// 取 canonical JSON `Record` 的格式配置（与 `json-null` case 相同）。
/// Format config of the canonical JSON `Record` (same as the `json-null` case).
fn json_record_config_() -> Result<JsonFormatConfig, String> {
    match config_for_(Case::JsonNull) {
        DencoConfig::Json(config) => Ok(config),
        DencoConfig::Mp(_) => Err("json-null case 的配置应为 JSON".to_string()),
    }
}

/// buffex 取消自检：预先取消的令牌 → 解码立即返回 `Cancelled`。
///
/// buffex 体系优先匹配 compio，因此本入口在运行中的 compio runtime 内调用。
///
/// # Errors
///
/// 未返回 `Cancelled` 时返回可读错误；必须在 compio runtime 内调用。
///
/// Buffex cancellation self-check: a pre-cancelled token makes `decode_async`
/// return `Cancelled` immediately. Runs inside the compio runtime.
pub async fn cancel_demo_buffex() -> Result<(), String> {
    let config = json_record_config_()?;
    let parser = record_parser_(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let bytes: [u8; 0] = [];
    let mut reader = SliceBuffRead::new(&bytes[..]);
    match reader
        .decode_async(decoder)
        .may_cancel_with(BuffexCancelledToken::new())
        .await
    {
        Err(err) if err.is_cancelled() => {
            eprintln!("OK demo driver=buffex case=cancel token=pre_cancelled cancelled=ok");
            Ok(())
        }
        _ => Err("buffex 取消自检失败：未返回 Cancelled".to_string()),
    }
}

/// compio 运行时自检：最小 UDS bind/accept/connect/write 探测 io_uring 可用性。
///
/// `run-all.sh` 在跑 compio 矩阵前调用；失败时显式 `SKIP driver=compio` 并注明
/// 验收第 3 条 compio 项不通过（不静默降级）。
///
/// # Errors
///
/// 任一 IO 步骤失败返回可读错误；必须在 compio runtime 内调用。
///
/// Compio runtime self-check: a minimal UDS bind/accept/connect/write probe.
pub async fn self_check_compio() -> Result<(), String> {
    let path = temp_sock_path_();
    let listener = compio::net::UnixListener::bind(&path)
        .await
        .map_err(|err| format!("compio 自检绑定 UDS 失败：{err}"))?;
    let server = compio::runtime::spawn(async move {
        if let Ok((mut stream, _addr)) = listener.accept().await {
            let buf = vec![0u8; 4usize];
            let _ = compio::io::AsyncReadExt::read_exact(&mut stream, buf)
                .await
                .0;
        }
    });
    let mut stream = compio::net::UnixStream::connect(&path)
        .await
        .map_err(|err| format!("compio 自检连接 UDS 失败：{err}"))?;
    let _ = std::fs::remove_file(&path);
    // compio 的写方法是完成式：`write_all` 返回 `BufResult<(), _>`，`flush` 返回
    // `IoResult<()>`（`AsyncWrite` trait）；分别解构/映射。
    compio::io::AsyncWriteExt::write_all(&mut stream, b"ping")
        .await
        .0
        .map_err(|err| format!("compio 自检写失败：{err}"))?;
    compio::io::AsyncWrite::flush(&mut stream)
        .await
        .map_err(|err| format!("compio 自检 flush 失败：{err}"))?;
    drop(server);
    eprintln!("OK demo driver=compio self_check=ok");
    Ok(())
}

/// 一个短临时 socket 路径（UDS 路径上限约 108 B）。
/// A short temporary socket path (UDS paths are capped at about 108 bytes).
fn temp_sock_path_() -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0u32);
    std::env::temp_dir().join(format!(
        "denco-demo-selfcheck-{}-{nanos}.sock",
        std::process::id()
    ))
}
