//! demo（服务端）侧的消息时序：解码 → 语义校验 → 编码回写。
//!
//! 协议是「每连接一条消息 × 双向各一条」，JSON / MessagePack 都是自定界格式，
//! 因此**不读也不写长度前缀**：对端先写自己的编码，demo 解码到 `Success` 后回写
//! denco 的编码，随后关闭写半部让对端的 `read_to_end` 读到 EOF。
//!
//! 真正的 IO 推进由 `abs_denco::driver::sync` 完成（D0 驱动层），本模块只做：
//! 设备衔接、语义校验、以及把解码值重新编码回写。
//!
//! Demo (server) message sequencing: decode → semantic check → encode the echo
//! response. All IO progress is delegated to `abs_denco::driver::sync`; this
//! module only wires devices, verifies semantics and re-encodes the value.

use std::io::{Read, Write};

use abs_denco::driver::sync;
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

use crate::{
    cli::{Cli, TransportKind, transport_id_},
    config::{Case, DencoConfig, config_for_},
    model::{Batch, Record, batch_sample_, record_sample_},
    transport,
};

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

/// 同步驱动下的一条消息往返。
/// A single message round trip under the sync driver.
fn handle_sync_<R, W>(cli: &Cli, reader: &mut R, writer: &mut W) -> Result<(), String>
where
    R: Read,
    W: Write,
{
    match config_for_(cli.case) {
        DencoConfig::Json(config) => {
            let got = decode_json_(config, reader)?;
            let expected = record_sample_();
            if got != expected {
                return Err(format!(
                    "JSON 解码语义不符：期望 {expected:?}，实际 {got:?}"
                ));
            }
            let written = encode_json_(config, &got, writer)?;
            report_ok_(cli, written);
        }
        DencoConfig::Mp(config) => match cli.case {
            Case::MpEnumH => {
                let got = decode_mp_batch_(config, reader)?;
                let expected = batch_sample_();
                if got != expected {
                    return Err(format!(
                        "MP enum 解码语义不符：期望 {expected:?}，实际 {got:?}"
                    ));
                }
                let written = encode_mp_batch_(config, &got, writer)?;
                report_ok_(cli, written);
            }
            _ => {
                let got = decode_mp_record_(config, reader)?;
                let expected = record_sample_();
                if got != expected {
                    return Err(format!(
                        "MP struct 解码语义不符：期望 {expected:?}，实际 {got:?}"
                    ));
                }
                let written = encode_mp_record_(config, &got, writer)?;
                report_ok_(cli, written);
            }
        },
    }
    Ok(())
}

/// 用 `driver::sync::decode` 解码一条 JSON 消息（禁止手写 feed 循环）。
/// Decode one JSON message with `driver::sync::decode` (no hand-written loop).
fn decode_json_(config: JsonFormatConfig, reader: &mut impl Read) -> Result<Record, String> {
    let parser = Record::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    sync::decode::<_, Record, _>(decoder, reader).map_err(|err| format!("JSON 解码失败：{err}"))
}

/// 用 `driver::sync::encode` 编码一条 JSON 消息。
/// Encode one JSON message with `driver::sync::encode`.
fn encode_json_(
    config: JsonFormatConfig,
    value: &Record,
    writer: &mut impl Write,
) -> Result<usize, String> {
    let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
    sync::encode::<Record, _, _>(&mut encoder, writer)
        .map_err(|err| format!("JSON 编码失败：{err}"))
}

/// 用 `driver::sync::decode` 解码一条 MP struct 消息。
/// Decode one MP-struct message with `driver::sync::decode`.
fn decode_mp_record_(config: MpFormatConfig, reader: &mut impl Read) -> Result<Record, String> {
    let parser = Record::denco_decoder(&config.message);
    let decoder = MpDecoder::new(parser, config);
    sync::decode::<_, Record, _>(decoder, reader).map_err(|err| format!("MP 解码失败：{err}"))
}

/// 用 `driver::sync::encode` 编码一条 MP struct 消息。
/// Encode one MP-struct message with `driver::sync::encode`.
fn encode_mp_record_(
    config: MpFormatConfig,
    value: &Record,
    writer: &mut impl Write,
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.denco_encoder(&config.message), config);
    sync::encode::<Record, _, _>(&mut encoder, writer).map_err(|err| format!("MP 编码失败：{err}"))
}

/// 用 `driver::sync::decode` 解码一条 MP enum H 消息。
/// Decode one MP-enum-H message with `driver::sync::decode`.
fn decode_mp_batch_(config: MpFormatConfig, reader: &mut impl Read) -> Result<Batch, String> {
    let parser = Batch::denco_decoder(&config.message);
    let decoder = MpDecoder::new(parser, config);
    sync::decode::<_, Batch, _>(decoder, reader).map_err(|err| format!("MP enum 解码失败：{err}"))
}

/// 用 `driver::sync::encode` 编码一条 MP enum H 消息。
/// Encode one MP-enum-H message with `driver::sync::encode`.
fn encode_mp_batch_(
    config: MpFormatConfig,
    value: &Batch,
    writer: &mut impl Write,
) -> Result<usize, String> {
    let mut encoder = MpEncoder::new(value.denco_encoder(&config.message), config);
    sync::encode::<Batch, _, _>(&mut encoder, writer)
        .map_err(|err| format!("MP enum 编码失败：{err}"))
}

/// 打印一行统一的 `OK demo ...` 成功日志（写 stderr，避免污染 stdio 协议流）。
/// Print the unified `OK demo ...` success line (to stderr, so the stdio protocol
/// stream is never polluted).
fn report_ok_(cli: &Cli, response_bytes: usize) {
    eprintln!(
        "OK demo case={} driver=sync transport={} decoded=ok response_bytes={response_bytes}",
        cli.case.id(),
        transport_id_(cli.transport),
    );
}
