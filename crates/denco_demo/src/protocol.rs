//! demo（服务端）侧的消息时序：解码 → 语义校验 → 编码回写。
//!
//! 协议是「每连接一条消息 × 双向各一条」，JSON / MessagePack 都是自定界格式，
//! 因此**不读也不写长度前缀**：对端先写自己的编码，demo 解码到 `Success` 后回写
//! denco 的编码，随后关闭写半部让对端的 `read_to_end` 读到 EOF。
//!
//! 四种驱动各有一个公开入口（与 `src/bin/demo_*.rs` 一一对应），驱动调用一律
//! 「一行薄封装」：
//!
//! | 入口 | 驱动 | 设备 |
//! | --- | --- | --- |
//! | [`serve_sync`] | `abs_denco::driver::sync` | 阻塞 `std::io`（UDS / stdio） |
//! | [`serve_buffex`] | `abs_denco::driver::buffex` | UDS 收整条后，在 compio runtime 内用 `SliceBuffRead`/`SliceBuffWrite` 驱动 |
//! | [`serve_tokio`] | `abs_denco::driver::tokio` | tokio UDS 读/写半部（`&mut` 借用） |
//! | [`serve_compio`] | `abs_denco::driver::compio` | compio UDS（`&mut` 借用，runtime 内） |
//!
//! Demo (server) message sequencing for all four drivers: decode → semantic check
//! → encode the echo response. All IO progress is delegated to the D0 driver
//! layer; this module only wires devices, verifies semantics and re-encodes.

use std::{
    alloc::Global,
    io::{Read, Write},
};

use abs_denco::driver::{
    buffex::{self, XtBuffReadDecode as _, XtBuffWriteEncode as _},
    compio::{XtReadDecode as _, XtWriteEncode as _},
    sync::{XtReadDecode as _, XtWriteEncode as _},
    tokio::{XtReadDecode as _, XtWriteEncode as _},
};
use abs_denco::message::{DecodeCtx, MessageConfig, TrDecode, TrEncodeExt, TrMessageDecoder};
use compio::{
    buf::BufResult,
    io::{AsyncReadExt as _, AsyncWrite as _, AsyncWriteExt as _},
};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

use crate::{
    cli::{Cli, TransportKind, transport_id_},
    config::{Case, DencoConfig, config_for_},
    model::{Batch, Record, batch_sample_, record_sample_},
    transport,
};

/// buffex 驱动的响应缓冲上限（canonical 消息远小于该值）。
/// Response buffer size for the buffex driver (canonical messages are tiny).
const BUFFEX_RESPONSE_BUF_: usize = 64usize * 1024usize;

/// tokio / smol / compio 驱动每次读写的窗口（字节）；与旧 `DEFAULT_WINDOW` 同值。
/// Per-read/write window for the async drivers (same value as the old
/// `DEFAULT_WINDOW`).
const DRIVER_WINDOW_: usize = 8192usize;

/// 一个 case 对应的「消息形状 + 格式配置」。
/// Message shape + format config for one case.
enum MessageTask {
    /// JSON object（`Record`）。
    /// JSON object (`Record`).
    Json(JsonFormatConfig),
    /// MP struct（`Record`，Array / MapName 布局）。
    /// MP struct (`Record`, Array / MapName layout).
    MpRecord(MpFormatConfig),
    /// MP enum H（`Batch`）。
    /// MP enum H (`Batch`).
    MpBatch(MpFormatConfig),
}

/// 构造 `Record` 的格式无关 parser。
///
/// `Record` 没有 allocator 参数，`TrDecode::Alloc = Global`；用 `DefaultProvider`
/// 生成 `DecodeCtx`，parser 实际不读取 provider。
pub(crate) fn record_parser_(config: &MessageConfig) -> impl TrMessageDecoder<Output = Record> {
    Record::decoder_with_ctx(DecodeCtx::<Global, _>::default_alloc(*config))
}

/// 构造 `Batch` 的格式无关 parser。
pub(crate) fn batch_parser_(config: &MessageConfig) -> impl TrMessageDecoder<Output = Batch> {
    Batch::decoder_with_ctx(DecodeCtx::<Global, _>::default_alloc(*config))
}

/// case → 消息任务的唯一映射（配置来自 `config.rs`）。
/// The single case → message-task mapping (configs come from `config.rs`).
fn task_for_(case: Case) -> MessageTask {
    match config_for_(case) {
        DencoConfig::Json(config) => MessageTask::Json(config),
        DencoConfig::Mp(config) => match case {
            Case::MpEnumH => MessageTask::MpBatch(config),
            _ => MessageTask::MpRecord(config),
        },
    }
}

/// 打印一行统一的 `OK demo ...` 成功日志（写 stderr，避免污染 stdio 协议流）。
/// Print the unified `OK demo ...` success line (to stderr, so the stdio protocol
/// stream is never polluted).
fn report_ok_(cli: &Cli, driver: &str, transport: &str, response_bytes: usize) {
    eprintln!(
        "OK demo case={} driver={driver} transport={transport} decoded=ok \
         response_bytes={response_bytes}",
        cli.case.id(),
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 公开入口（每个驱动 bin 一个）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 运行同步驱动服务端（`demo_sync` bin 的唯一入口）。
///
/// * `--transport uds`：bind、打印 `READY <path>`、accept 一条连接；
/// * `--transport stdio`：使用 stdin/stdout 双 FIFO 对照路径（不需要 `--path`）。
///
/// # Errors
///
/// 设备 / 驱动 / 语义校验任何一步失败都返回可读错误；调用方应退出非 0。
///
/// Run the sync-driver server (the only entry of the `demo_sync` bin).
pub fn serve_sync(cli: &Cli) -> Result<(), String> {
    match cli.transport {
        TransportKind::Uds => {
            let path = cli
                .path
                .as_deref()
                .ok_or("--transport uds 时必须给 --path <sock>")?;
            let listener = transport::bind_uds_(path)?;
            transport::announce_ready_(path);
            let stream = transport::accept_uds_(&listener)?;
            transport::set_timeouts_(&stream)?;
            // 读/写用同一 socket 的两个句柄：驱动分别接收 `&mut Read` 与
            // `&mut Write`，克隆 fd 后即可同时持有两个可变借用。
            let mut reader = stream
                .try_clone()
                .map_err(|err| format!("复制 UDS 句柄失败：{err}"))?;
            let mut writer = stream;
            let handled = handle_sync_(cli, &mut reader, &mut writer);
            // 无论编解码是否成功，都先关闭写半部，避免对端 read_to_end 悬挂。
            let shutdown = transport::shutdown_write_(&writer);
            handled?;
            shutdown?;
            Ok(())
        }
        TransportKind::Stdio => {
            let mut reader = transport::stdin_lock_();
            let mut writer = transport::stdout_lock_();
            handle_sync_(cli, &mut reader, &mut writer)?;
            writer
                .flush()
                .map_err(|err| format!("flush stdout 失败：{err}"))
        }
    }
}

/// 运行 buffex（sans-io 内存设备）驱动服务端（`demo_buffex` bin 的唯一入口）。
///
/// buffex 体系优先匹配 compio：本入口在运行中的 compio runtime 内，用 compio UDS
/// 收整条请求（对端写完后关闭写半部，`read_to_end` 才能返回），再交给
/// `abs_denco::driver::buffex` 在 `SliceBuffRead`/`SliceBuffWrite` 上驱动状态机，
/// 最后把响应字节用 compio 写回。**不使用任何 `block_on`**。
///
/// # Errors
///
/// 只支持 `--transport uds`；设备 / 驱动 / 语义校验失败返回可读错误；必须在
/// 运行中的 compio runtime 内调用。
///
/// Run the buffex (sans-io memory-device) driver server inside the compio runtime;
/// the UDS transport is compio and the codec is driven over in-memory slices.
pub async fn serve_buffex(cli: &Cli) -> Result<(), String> {
    if cli.transport != TransportKind::Uds {
        return Err("demo_buffex 仅支持 --transport uds（设备是内存切片）".to_string());
    }
    let path = cli
        .path
        .as_deref()
        .ok_or("--transport uds 时必须给 --path <sock>")?;
    let listener = compio::net::UnixListener::bind(path)
        .await
        .map_err(|err| format!("绑定 UDS 失败：{err}"))?;
    transport::announce_ready_(path);
    let (mut stream, _addr) = listener
        .accept()
        .await
        .map_err(|err| format!("accept 失败：{err}"))?;

    // 收整条请求 → sans-io 解码/编码 → 写回响应。
    // Read the whole request, drive the sans-io state machine over memory
    // slices, then write the response back.
    let BufResult(res, request) = stream.read_to_end(Vec::new()).await;
    res.map_err(|err| format!("读取请求失败：{err}"))?;
    let response = handle_buffex_(cli, &request).await?;
    let response_len = response.len();
    let BufResult(res, _buf) = stream.write_all(response).await;
    res.map_err(|err| format!("写响应失败：{err}"))?;
    stream
        .flush()
        .await
        .map_err(|err| format!("flush 响应失败：{err}"))?;
    stream
        .shutdown()
        .await
        .map_err(|err| format!("shutdown 响应失败：{err}"))?;
    report_ok_(cli, "buffex", "uds", response_len);
    Ok(())
}

/// 运行 tokio 驱动服务端（`demo_tokio` bin 的唯一入口）。
///
/// UDS 用 `tokio::net::UnixStream::into_split` 拆成读/写半部，按值借用给
/// `abs_denco::driver::tokio` 的扩展 `decode_async` / `encode_close_async`；
/// `encode_close_async` 负责 flush + shutdown，让对端读到 EOF。
///
/// # Errors
///
/// 只支持 `--transport uds`；设备 / 驱动 / 语义校验失败返回可读错误。
///
/// Run the tokio-driver server: split the UDS stream into owned halves and hand
/// them to the direct tokio driver; `encode_close` flushes and shuts down.
pub async fn serve_tokio(cli: &Cli) -> Result<(), String> {
    if cli.transport != TransportKind::Uds {
        return Err("demo_tokio 仅支持 --transport uds".to_string());
    }
    let path = cli
        .path
        .as_deref()
        .ok_or("--transport uds 时必须给 --path <sock>")?;
    let listener =
        tokio::net::UnixListener::bind(path).map_err(|err| format!("绑定 UDS 失败：{err}"))?;
    transport::announce_ready_(path);
    let (stream, _addr) = listener
        .accept()
        .await
        .map_err(|err| format!("accept 失败：{err}"))?;
    let (reader, writer) = stream.into_split();
    handle_tokio_(cli, reader, writer).await
}

/// 运行 compio 驱动服务端（`demo_compio` bin 的唯一入口）。
///
/// 必须在 compio runtime 内调用（bin 用 `#[compio::main]`）；UDS 用
/// `compio::net::UnixStream::into_split` 拆成两个句柄，借用给
/// `abs_denco::driver::compio` 的扩展 `decode_async` / `encode_close_async`。
///
/// # Errors
///
/// 只支持 `--transport uds`；设备 / 驱动 / 语义校验失败返回可读错误。
///
/// Run the compio-driver server (must be called inside a compio runtime).
pub async fn serve_compio(cli: &Cli) -> Result<(), String> {
    if cli.transport != TransportKind::Uds {
        return Err("demo_compio 仅支持 --transport uds".to_string());
    }
    let path = cli
        .path
        .as_deref()
        .ok_or("--transport uds 时必须给 --path <sock>")?;
    let listener = compio::net::UnixListener::bind(path)
        .await
        .map_err(|err| format!("绑定 UDS 失败：{err}"))?;
    transport::announce_ready_(path);
    let (stream, _addr) = listener
        .accept()
        .await
        .map_err(|err| format!("accept 失败：{err}"))?;
    let (reader, writer) = stream.into_split();
    handle_compio_(cli, reader, writer).await
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 每个驱动的一条消息往返
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 同步驱动下的一条消息往返。
/// A single message round trip under the sync driver.
fn handle_sync_<R, W>(cli: &Cli, reader: &mut R, writer: &mut W) -> Result<(), String>
where
    R: Read,
    W: Write,
{
    let written = match task_for_(cli.case) {
        MessageTask::Json(config) => {
            let got = decode_json_sync_(config, reader)?;
            check_json_(&got)?;
            encode_json_sync_(config, &got, writer)?
        }
        MessageTask::MpRecord(config) => {
            let got = decode_mp_record_sync_(config, reader)?;
            check_mp_record_(&got)?;
            encode_mp_record_sync_(config, &got, writer)?
        }
        MessageTask::MpBatch(config) => {
            let got = decode_mp_batch_sync_(config, reader)?;
            check_mp_batch_(&got)?;
            encode_mp_batch_sync_(config, &got, writer)?
        }
    };
    report_ok_(cli, "sync", transport_id_(cli.transport), written);
    Ok(())
}

/// buffex 驱动下的一条消息往返：请求字节 → 响应字节（无 socket）。
/// A single message round trip under the buffex driver: request bytes → response
/// bytes (no socket here).
async fn handle_buffex_(cli: &Cli, request: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = vec![0u8; BUFFEX_RESPONSE_BUF_];
    let written = match task_for_(cli.case) {
        MessageTask::Json(config) => {
            let got = decode_json_buffex_(config, request).await?;
            check_json_(&got)?;
            encode_json_buffex_(config, &got, &mut out).await?
        }
        MessageTask::MpRecord(config) => {
            let got = decode_mp_record_buffex_(config, request).await?;
            check_mp_record_(&got)?;
            encode_mp_record_buffex_(config, &got, &mut out).await?
        }
        MessageTask::MpBatch(config) => {
            let got = decode_mp_batch_buffex_(config, request).await?;
            check_mp_batch_(&got)?;
            encode_mp_batch_buffex_(config, &got, &mut out).await?
        }
    };
    out.truncate(written);
    Ok(out)
}

/// tokio 驱动下的一条消息往返。
/// A single message round trip under the tokio driver.
async fn handle_tokio_(
    cli: &Cli,
    reader: tokio::net::unix::OwnedReadHalf,
    writer: tokio::net::unix::OwnedWriteHalf,
) -> Result<(), String> {
    let written = match task_for_(cli.case) {
        MessageTask::Json(config) => {
            let got = decode_json_tokio_(config, reader).await?;
            check_json_(&got)?;
            encode_json_tokio_(config, &got, writer).await?
        }
        MessageTask::MpRecord(config) => {
            let got = decode_mp_record_tokio_(config, reader).await?;
            check_mp_record_(&got)?;
            encode_mp_record_tokio_(config, &got, writer).await?
        }
        MessageTask::MpBatch(config) => {
            let got = decode_mp_batch_tokio_(config, reader).await?;
            check_mp_batch_(&got)?;
            encode_mp_batch_tokio_(config, &got, writer).await?
        }
    };
    report_ok_(cli, "tokio", "uds", written);
    Ok(())
}

/// compio 驱动下的一条消息往返。
/// A single message round trip under the compio driver.
async fn handle_compio_(
    cli: &Cli,
    reader: compio::net::UnixStream,
    writer: compio::net::UnixStream,
) -> Result<(), String> {
    let written = match task_for_(cli.case) {
        MessageTask::Json(config) => {
            let got = decode_json_compio_(config, reader).await?;
            check_json_(&got)?;
            encode_json_compio_(config, &got, writer).await?
        }
        MessageTask::MpRecord(config) => {
            let got = decode_mp_record_compio_(config, reader).await?;
            check_mp_record_(&got)?;
            encode_mp_record_compio_(config, &got, writer).await?
        }
        MessageTask::MpBatch(config) => {
            let got = decode_mp_batch_compio_(config, reader).await?;
            check_mp_batch_(&got)?;
            encode_mp_batch_compio_(config, &got, writer).await?
        }
    };
    report_ok_(cli, "compio", "uds", written);
    Ok(())
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 语义校验（编码回写前保证「对端编码 == canonical 语义」）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 校验 JSON 解码值等于 canonical `Record`。
/// Check the decoded JSON value equals the canonical `Record`.
fn check_json_(got: &Record) -> Result<(), String> {
    let expected = record_sample_();
    if *got != expected {
        return Err(format!(
            "JSON 解码语义不符：期望 {expected:?}，实际 {got:?}"
        ));
    }
    Ok(())
}

/// 校验 MP struct 解码值等于 canonical `Record`。
/// Check the decoded MP-struct value equals the canonical `Record`.
fn check_mp_record_(got: &Record) -> Result<(), String> {
    let expected = record_sample_();
    if *got != expected {
        return Err(format!(
            "MP struct 解码语义不符：期望 {expected:?}，实际 {got:?}"
        ));
    }
    Ok(())
}

/// 校验 MP enum H 解码值等于 canonical `Batch`。
/// Check the decoded MP-enum-H value equals the canonical `Batch`.
fn check_mp_batch_(got: &Batch) -> Result<(), String> {
    let expected = batch_sample_();
    if *got != expected {
        return Err(format!(
            "MP enum 解码语义不符：期望 {expected:?}，实际 {got:?}"
        ));
    }
    Ok(())
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 同步驱动薄封装
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 用 `XtReadDecode::decode` 解码一条 JSON 消息（禁止手写 feed 循环）。
/// Decode one JSON message with the `XtReadDecode::decode` extension.
fn decode_json_sync_(config: JsonFormatConfig, reader: &mut impl Read) -> Result<Record, String> {
    let parser = record_parser_(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let mut window = [0u8; DRIVER_WINDOW_];
    reader
        .decode(decoder, &mut window)
        .map_err(|err| format!("JSON 解码失败：{err}"))
}

/// 用 `XtWriteEncode::encode` 编码一条 JSON 消息。
/// Encode one JSON message with the `XtWriteEncode::encode` extension.
fn encode_json_sync_(
    config: JsonFormatConfig,
    value: &Record,
    writer: &mut impl Write,
) -> Result<usize, String> {
    let mut encoder = JsonEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut window = [0u8; DRIVER_WINDOW_];
    writer
        .encode::<Record, _>(&mut encoder, &mut window)
        .map_err(|err| format!("JSON 编码失败：{err}"))
}

/// 用 `XtReadDecode::decode` 解码一条 MP struct 消息。
/// Decode one MP-struct message with the `XtReadDecode::decode` extension.
fn decode_mp_record_sync_(
    config: MpFormatConfig,
    reader: &mut impl Read,
) -> Result<Record, String> {
    let parser = record_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let mut window = [0u8; DRIVER_WINDOW_];
    reader
        .decode(decoder, &mut window)
        .map_err(|err| format!("MP 解码失败：{err}"))
}

/// 用 `XtWriteEncode::encode` 编码一条 MP struct 消息。
/// Encode one MP-struct message with the `XtWriteEncode::encode` extension.
fn encode_mp_record_sync_(
    config: MpFormatConfig,
    value: &Record,
    writer: &mut impl Write,
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut window = [0u8; DRIVER_WINDOW_];
    writer
        .encode::<Record, _>(&mut encoder, &mut window)
        .map_err(|err| format!("MP 编码失败：{err}"))
}

/// 用 `XtReadDecode::decode` 解码一条 MP enum H 消息。
/// Decode one MP-enum-H message with the `XtReadDecode::decode` extension.
fn decode_mp_batch_sync_(config: MpFormatConfig, reader: &mut impl Read) -> Result<Batch, String> {
    let parser = batch_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let mut window = [0u8; DRIVER_WINDOW_];
    reader
        .decode(decoder, &mut window)
        .map_err(|err| format!("MP enum 解码失败：{err}"))
}

/// 用 `XtWriteEncode::encode` 编码一条 MP enum H 消息。
/// Encode one MP-enum-H message with the `XtWriteEncode::encode` extension.
fn encode_mp_batch_sync_(
    config: MpFormatConfig,
    value: &Batch,
    writer: &mut impl Write,
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut window = [0u8; DRIVER_WINDOW_];
    writer
        .encode::<Batch, _>(&mut encoder, &mut window)
        .map_err(|err| format!("MP enum 编码失败：{err}"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// buffex 驱动薄封装（内存切片 + 真实执行器；设备永不 Pending）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 用 `XtBuffReadDecode::decode_async` 在请求字节上解码一条 JSON 消息。
/// Decode one JSON message over the request bytes with `decode_async`.
async fn decode_json_buffex_(config: JsonFormatConfig, request: &[u8]) -> Result<Record, String> {
    let parser = record_parser_(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let mut reader = buffex::SliceBuffRead::new(request);
    reader
        .decode_async(decoder)
        .await
        .map_err(|err| format!("JSON 解码失败：{err}"))
}

/// 用 `XtBuffWriteEncode::encode_async` 编码一条 JSON 消息到内存切片。
/// Encode one JSON message into the memory slice with `encode_async`.
async fn encode_json_buffex_(
    config: JsonFormatConfig,
    value: &Record,
    out: &mut [u8],
) -> Result<usize, String> {
    let mut encoder = JsonEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut writer = buffex::SliceBuffWrite::new(out);
    writer
        .encode_async::<_, Record>(&mut encoder)
        .await
        .map_err(|err| format!("JSON 编码失败：{err}"))
}

/// 用 `XtBuffReadDecode::decode_async` 在请求字节上解码一条 MP struct 消息。
/// Decode one MP-struct message over the request bytes with `decode_async`.
async fn decode_mp_record_buffex_(
    config: MpFormatConfig,
    request: &[u8],
) -> Result<Record, String> {
    let parser = record_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let mut reader = buffex::SliceBuffRead::new(request);
    reader
        .decode_async(decoder)
        .await
        .map_err(|err| format!("MP 解码失败：{err}"))
}

/// 用 `XtBuffWriteEncode::encode_async` 编码一条 MP struct 消息到内存切片。
/// Encode one MP-struct message into the memory slice with `encode_async`.
async fn encode_mp_record_buffex_(
    config: MpFormatConfig,
    value: &Record,
    out: &mut [u8],
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut writer = buffex::SliceBuffWrite::new(out);
    writer
        .encode_async::<_, Record>(&mut encoder)
        .await
        .map_err(|err| format!("MP 编码失败：{err}"))
}

/// 用 `XtBuffReadDecode::decode_async` 在请求字节上解码一条 MP enum H 消息。
/// Decode one MP-enum-H message over the request bytes with `decode_async`.
async fn decode_mp_batch_buffex_(config: MpFormatConfig, request: &[u8]) -> Result<Batch, String> {
    let parser = batch_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let mut reader = buffex::SliceBuffRead::new(request);
    reader
        .decode_async(decoder)
        .await
        .map_err(|err| format!("MP enum 解码失败：{err}"))
}

/// 用 `XtBuffWriteEncode::encode_async` 编码一条 MP enum H 消息到内存切片。
/// Encode one MP-enum-H message into the memory slice with `encode_async`.
async fn encode_mp_batch_buffex_(
    config: MpFormatConfig,
    value: &Batch,
    out: &mut [u8],
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut writer = buffex::SliceBuffWrite::new(out);
    writer
        .encode_async::<_, Batch>(&mut encoder)
        .await
        .map_err(|err| format!("MP enum 编码失败：{err}"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// tokio 驱动薄封装
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 用 tokio `XtReadDecode::decode_async` 解码一条 JSON 消息。
/// Decode one JSON message with the tokio `decode_async` extension.
async fn decode_json_tokio_(
    config: JsonFormatConfig,
    mut reader: tokio::net::unix::OwnedReadHalf,
) -> Result<Record, String> {
    let parser = record_parser_(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let mut window = [0u8; DRIVER_WINDOW_];
    reader
        .decode_async(decoder, &mut window)
        .await
        .map_err(|err| format!("JSON 解码失败：{err}"))
}

/// 用 tokio `XtWriteEncode::encode_close_async` 编码一条 JSON 消息并关闭写半部。
/// Encode one JSON message with the tokio `encode_close_async` extension.
async fn encode_json_tokio_(
    config: JsonFormatConfig,
    value: &Record,
    mut writer: tokio::net::unix::OwnedWriteHalf,
) -> Result<usize, String> {
    let mut encoder = JsonEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut window = [0u8; DRIVER_WINDOW_];
    writer
        .encode_close_async::<_, Record>(&mut encoder, &mut window)
        .await
        .map_err(|err| format!("JSON 编码失败：{err}"))
}

/// 用 tokio `XtReadDecode::decode_async` 解码一条 MP struct 消息。
/// Decode one MP-struct message with the tokio `decode_async` extension.
async fn decode_mp_record_tokio_(
    config: MpFormatConfig,
    mut reader: tokio::net::unix::OwnedReadHalf,
) -> Result<Record, String> {
    let parser = record_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let mut window = [0u8; DRIVER_WINDOW_];
    reader
        .decode_async(decoder, &mut window)
        .await
        .map_err(|err| format!("MP 解码失败：{err}"))
}

/// 用 tokio `XtWriteEncode::encode_close_async` 编码一条 MP struct 消息并关闭写半部。
/// Encode one MP-struct message with the tokio `encode_close_async` extension.
async fn encode_mp_record_tokio_(
    config: MpFormatConfig,
    value: &Record,
    mut writer: tokio::net::unix::OwnedWriteHalf,
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut window = [0u8; DRIVER_WINDOW_];
    writer
        .encode_close_async::<_, Record>(&mut encoder, &mut window)
        .await
        .map_err(|err| format!("MP 编码失败：{err}"))
}

/// 用 tokio `XtReadDecode::decode_async` 解码一条 MP enum H 消息。
/// Decode one MP-enum-H message with the tokio `decode_async` extension.
async fn decode_mp_batch_tokio_(
    config: MpFormatConfig,
    mut reader: tokio::net::unix::OwnedReadHalf,
) -> Result<Batch, String> {
    let parser = batch_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let mut window = [0u8; DRIVER_WINDOW_];
    reader
        .decode_async(decoder, &mut window)
        .await
        .map_err(|err| format!("MP enum 解码失败：{err}"))
}

/// 用 tokio `XtWriteEncode::encode_close_async` 编码一条 MP enum H 消息并关闭写半部。
/// Encode one MP-enum-H message with the tokio `encode_close_async` extension.
async fn encode_mp_batch_tokio_(
    config: MpFormatConfig,
    value: &Batch,
    mut writer: tokio::net::unix::OwnedWriteHalf,
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut window = [0u8; DRIVER_WINDOW_];
    writer
        .encode_close_async::<_, Batch>(&mut encoder, &mut window)
        .await
        .map_err(|err| format!("MP enum 编码失败：{err}"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// compio 驱动薄封装
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 用 compio `XtReadDecode::decode_async` 解码一条 JSON 消息。
/// Decode one JSON message with the compio `decode_async` extension.
async fn decode_json_compio_(
    config: JsonFormatConfig,
    mut reader: compio::net::UnixStream,
) -> Result<Record, String> {
    let parser = record_parser_(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    reader
        .decode_async(decoder, vec![0u8; DRIVER_WINDOW_])
        .await
        .map_err(|err| format!("JSON 解码失败：{err}"))
}

/// 用 compio `XtWriteEncode::encode_close_async` 编码一条 JSON 消息并关闭写半部。
/// Encode one JSON message with the compio `encode_close_async` extension.
async fn encode_json_compio_(
    config: JsonFormatConfig,
    value: &Record,
    mut writer: compio::net::UnixStream,
) -> Result<usize, String> {
    let mut encoder = JsonEncoder::new(value.encoder_with_ctx(config.message), config);
    writer
        .encode_close_async::<_, Record, _>(&mut encoder, vec![0u8; DRIVER_WINDOW_])
        .await
        .map_err(|err| format!("JSON 编码失败：{err}"))
}

/// 用 compio `XtReadDecode::decode_async` 解码一条 MP struct 消息。
/// Decode one MP-struct message with the compio `decode_async` extension.
async fn decode_mp_record_compio_(
    config: MpFormatConfig,
    mut reader: compio::net::UnixStream,
) -> Result<Record, String> {
    let parser = record_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    reader
        .decode_async(decoder, vec![0u8; DRIVER_WINDOW_])
        .await
        .map_err(|err| format!("MP 解码失败：{err}"))
}

/// 用 compio `XtWriteEncode::encode_close_async` 编码一条 MP struct 消息并关闭写半部。
/// Encode one MP-struct message with the compio `encode_close_async` extension.
async fn encode_mp_record_compio_(
    config: MpFormatConfig,
    value: &Record,
    mut writer: compio::net::UnixStream,
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    writer
        .encode_close_async::<_, Record, _>(&mut encoder, vec![0u8; DRIVER_WINDOW_])
        .await
        .map_err(|err| format!("MP 编码失败：{err}"))
}

/// 用 compio `XtReadDecode::decode_async` 解码一条 MP enum H 消息。
/// Decode one MP-enum-H message with the compio `decode_async` extension.
async fn decode_mp_batch_compio_(
    config: MpFormatConfig,
    mut reader: compio::net::UnixStream,
) -> Result<Batch, String> {
    let parser = batch_parser_(&config.message);
    let decoder = MpDecoder::new(parser, config);
    reader
        .decode_async(decoder, vec![0u8; DRIVER_WINDOW_])
        .await
        .map_err(|err| format!("MP enum 解码失败：{err}"))
}

/// 用 compio `XtWriteEncode::encode_close_async` 编码一条 MP enum H 消息并关闭写半部。
/// Encode one MP-enum-H message with the compio `encode_close_async` extension.
async fn encode_mp_batch_compio_(
    config: MpFormatConfig,
    value: &Batch,
    mut writer: compio::net::UnixStream,
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    writer
        .encode_close_async::<_, Batch, _>(&mut encoder, vec![0u8; DRIVER_WINDOW_])
        .await
        .map_err(|err| format!("MP enum 编码失败：{err}"))
}
