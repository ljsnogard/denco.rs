//! 驱动**取消路径**与**运行时自检**（CP2 验收：至少一条 token + 异步取消路径）。
//!
//! * [`cancel_demo_buffex`]：预先取消的令牌让 buffex `decode_async` 立即返回
//!   `DriverError::Cancelled`（在 compio runtime 内轮询）；
//! * [`cancel_demo_tokio`]：① 预先取消；② `tokio::io::duplex` 保持静默，20ms 后用
//!   `CancellationSource` 触发取消，解码 future 返回 `DriverError::Cancelled`；
//! * [`cancel_demo_compio`]：① 预先取消（`compio::io::null()` 设备）；② UDS 服务端
//!   保持静默，20ms 后触发取消，同样返回 `DriverError::Cancelled`；
//! * [`self_check_compio`]：最小 io_uring/UDS 探测，`run-all.sh` 用它在跑 compio
//!   矩阵前判断运行时是否可用（不可用则显式 SKIP，不静默降级）。
//!
//! 这些函数只做「一次自包含检查」，不参与矩阵的协议流程；成功打印一行
//! `OK demo driver=...`，失败返回可读错误（调用方退出非 0）。
//!
//! Driver **cancellation** and **runtime self-check** paths. Each demo prints one
//! `OK demo ...` line; failures return a readable error.

use std::{
    pin::pin,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use abs_denco::driver::{
    buffex::{
        CancelledToken as BuffexCancelledToken, SliceBuffRead, TrMayCancel, XtBuffReadDecode as _,
    },
    compio::{CancelledToken as CompioCancelledToken, XtReadDecode as _},
    tokio::{CancelledToken as TokioCancelledToken, XtReadDecode as _},
};
use cantok_rs::CancellationSource;
use json_denco::message::{JsonDecoder, JsonFormatConfig};

use crate::{
    config::{Case, DencoConfig, config_for_},
    model::Record,
};

/// 取消自检的整体超时（不做真实 IO，正常 1 秒内完成）。
/// Overall timeout for the cancellation self-checks.
const CANCEL_TIMEOUT_: Duration = Duration::from_secs(5u64);

/// 静默等待多久后触发取消（让解码 future 先 park 在设备等待上）。
/// How long to wait before triggering cancellation (park the decode future first).
const CANCEL_DELAY_: Duration = Duration::from_millis(20u64);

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
    let parser = Record::denco_decoder(&config.message);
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

/// tokio 取消自检：预先取消 + 运行中取消（20ms 后 `CancellationSource::cancel`）。
///
/// # Errors
///
/// 任一步未返回 `Cancelled` 或 5 秒超时返回可读错误。
///
/// Tokio cancellation self-check: pre-cancelled plus mid-flight cancellation.
pub async fn cancel_demo_tokio() -> Result<(), String> {
    // ① 预先取消：duplex 保持打开，令牌已是取消态。
    let config = json_record_config_()?;
    let parser = Record::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let (_hold_tx, mut rx) = tokio::io::duplex(64usize);
    let mut window = [0u8; 8192usize];
    match rx
        .decode_async(decoder, &mut window)
        .may_cancel_with(TokioCancelledToken::new())
        .await
    {
        Err(err) if err.is_cancelled() => {}
        _ => return Err("tokio 取消自检（预先取消）失败：未返回 Cancelled".to_string()),
    }

    // ② 运行中取消：静默 duplex + CancellationSource；扩展 `decode_async` 按住等待。
    let config = json_record_config_()?;
    let parser = Record::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let (_silent_tx, mut silent_rx) = tokio::io::duplex(64usize);
    let source = CancellationSource::new();
    let mut window = [0u8; 8192usize];
    let task = silent_rx
        .decode_async(decoder, &mut window)
        .may_cancel_with(source.child_token());
    let mut task = pin!(task);
    let result = tokio::time::timeout(CANCEL_TIMEOUT_, async {
        tokio::time::sleep(CANCEL_DELAY_).await;
        source.cancel();
        task.as_mut().await
    })
    .await
    .map_err(|_| "tokio 取消自检（运行中取消）超时".to_string())?;
    if !matches!(result, Err(ref err) if err.is_cancelled()) {
        return Err("tokio 取消自检（运行中取消）失败：未返回 Cancelled".to_string());
    }
    eprintln!(
        "OK demo driver=tokio case=cancel token=pre_cancelled,runtime_cancelled cancelled=ok"
    );
    Ok(())
}

/// compio 取消自检：预先取消 + 运行中取消（UDS 服务端保持静默）。
///
/// # Errors
///
/// 任一步未返回 `Cancelled` 或 5 秒超时返回可读错误；必须在 compio runtime 内调用。
///
/// Compio cancellation self-check: pre-cancelled plus mid-flight cancellation
/// over a silent UDS server. Must be called inside a compio runtime.
pub async fn cancel_demo_compio() -> Result<(), String> {
    // ① 预先取消：`compio::io::null()` 读端会立即 EOF，取消令牌先赢。
    let config = json_record_config_()?;
    let parser = Record::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let mut null = compio::io::null();
    match null
        .decode_async(decoder, vec![0u8; 8192usize])
        .may_cancel_with(CompioCancelledToken::new())
        .await
    {
        Err(err) if err.is_cancelled() => {}
        _ => return Err("compio 取消自检（预先取消）失败：未返回 Cancelled".to_string()),
    }

    // ② 运行中取消：本地 UDS 服务端只 accept 后静默，客户端解码 20ms 后取消。
    let path = temp_sock_path_();
    let listener = compio::net::UnixListener::bind(&path)
        .await
        .map_err(|err| format!("compio 取消自检绑定 UDS 失败：{err}"))?;
    let server = compio::runtime::spawn(async move {
        if let Ok((stream, _addr)) = listener.accept().await {
            compio::time::sleep(Duration::from_millis(500u64)).await;
            drop(stream);
        }
    });
    let stream = compio::net::UnixStream::connect(&path)
        .await
        .map_err(|err| format!("compio 取消自检连接 UDS 失败：{err}"))?;
    let (mut reader, _writer) = stream.into_split();

    let config = json_record_config_()?;
    let parser = Record::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let source = CancellationSource::new();
    let task = reader
        .decode_async(decoder, vec![0u8; 8192usize])
        .may_cancel_with(source.child_token());
    let mut task = pin!(task);
    let result = compio::time::timeout(CANCEL_TIMEOUT_, async {
        compio::time::sleep(CANCEL_DELAY_).await;
        source.cancel();
        task.as_mut().await
    })
    .await
    .map_err(|_| "compio 取消自检（运行中取消）超时".to_string())?;
    let _ = std::fs::remove_file(&path);
    drop(server);
    if !matches!(result, Err(ref err) if err.is_cancelled()) {
        return Err("compio 取消自检（运行中取消）失败：未返回 Cancelled".to_string());
    }
    eprintln!(
        "OK demo driver=compio case=cancel token=pre_cancelled,runtime_cancelled cancelled=ok"
    );
    Ok(())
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
