//! 显式 `Step` 状态机原型：输入 `&[u8]`、输出 `&mut [u8]`，同步/异步共用。

use std::{
    io::Cursor,
    string::ToString,
    vec::Vec,
};

use buffex_tokio_adapt::{BuffRead, BuffWrite, DefaultAllocConfig};
use v02_app::{
    step_core::{
        decode_sync, encode_sync, DecodeMachine, DecodeStep, EncodeMachine, EncodeStep, StepError,
        StreamUser, StreamUserDecoder, StreamUserEncoder,
    },
    stream_core::{BuffexReader, BuffexWriter, ByteRead, ByteWrite},
};

fn sample_() -> StreamUser {
    StreamUser {
        id: 0x0102_0304,
        name: "step-machine".to_string(),
        tags: vec![7, 8, 9],
    }
}

/// 测试编码状态机每次只借出 1 字节输出。
/// Test the encode state machine with a one-byte output buffer per step.
///
/// - 测试目标 / Goal：`EncodeMachine::step(&mut [u8])` 只返回
///   `NeedOutput` / `Done`，不要求一次覆盖完整值。
/// - 手段 / Method：用 `encode_sync`，`chunk = 1`，把字节写进 `Vec`；再数
///   `NeedOutput` 次数。
/// - 判断 / Assert：输出非空，且能在 1 字节缓冲下完成。
#[test]
fn encode_step_one_byte_output_() {
    let value = sample_();
    let mut output = Vec::new();
    let mut cursor = Cursor::new(&mut output);
    encode_sync(&mut StreamUserEncoder::new(&value), &mut cursor, 1)
        .expect("1 字节输出编码应当成功");
    assert!(output.len() > 1);
    assert_eq!(output[0], 0x83, "map header");
}

/// 测试解码状态机每次只喂入 1 字节输入。
/// Test the decode state machine with a one-byte input per step.
///
/// - 测试目标 / Goal：`DecodeMachine::step(&[u8])` 返回 `NeedMore` 后保留
///   字段级状态，下一次可从同一字段继续。
/// - 手段 / Method：先用编码状态机生成字节，再以 `chunk = 1` 调用
///   `decode_sync`。
/// - 判断 / Assert：解码结果与原值一致。
#[test]
fn decode_step_one_byte_input_() {
    let value = sample_();
    let mut bytes = Vec::new();
    let mut cursor = Cursor::new(&mut bytes);
    encode_sync(&mut StreamUserEncoder::new(&value), &mut cursor, 1).expect("编码应当成功");
    let mut source = Cursor::new(&bytes);
    let decoded = decode_sync(&mut StreamUserDecoder::new(), &mut source, 1)
        .expect("1 字节输入解码应当成功");
    assert_eq!(decoded, value);
}

/// 手动观察 `NeedMore` 与 `Done`。
/// Manually observe `NeedMore` and `Done`.
///
/// - 测试目标 / Goal：`DecodeStep` 的两个分支都能被外部驱动观察到。
/// - 手段 / Method：逐字节喂入，累计 `NeedMore` 次数，直到 `Done`。
/// - 判断 / Assert：`NeedMore` 至少出现一次，最终值正确。
#[test]
fn decode_step_returns_need_more_then_done_() {
    let value = sample_();
    let mut bytes = Vec::new();
    let mut cursor = Cursor::new(&mut bytes);
    encode_sync(&mut StreamUserEncoder::new(&value), &mut cursor, 1).expect("编码应当成功");
    let mut machine = StreamUserDecoder::new();
    let mut need_more = 0usize;
    let mut decoded = None;
    for byte in &bytes {
        match machine.step(&[*byte]).expect("step 不应失败") {
            DecodeStep::NeedMore { .. } => need_more += 1,
            DecodeStep::Done { value, .. } => {
                decoded = Some(value);
                break;
            }
        }
    }
    assert!(need_more > 0, "1 字节输入应当多次 NeedMore");
    assert_eq!(decoded.expect("应当完成"), value);
}

async fn write_all_<W: ByteWrite>(writer: &mut W, bytes: &[u8]) -> Result<(), StepError> {
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let moved = writer
            .write(remaining)
            .await
            .map_err(|error| StepError::new(format_args!("buffex write: {error}")))?;
        if moved == 0 {
            return Err(StepError::new("buffex write made no progress"));
        }
        remaining = &remaining[moved..];
    }
    Ok(())
}

async fn encode_step_async<W: ByteWrite, M: EncodeMachine>(
    machine: &mut M,
    writer: &mut W,
) -> Result<(), StepError> {
    let mut buffer = [0u8; 1];
    loop {
        match machine.step(&mut buffer)? {
            EncodeStep::Done { written } => {
                write_all_(writer, &buffer[..written]).await?;
                return Ok(());
            }
            EncodeStep::NeedOutput { written, .. } => {
                write_all_(writer, &buffer[..written]).await?;
            }
        }
    }
}

async fn decode_step_async<R: ByteRead, M: DecodeMachine>(
    machine: &mut M,
    reader: &mut R,
) -> Result<M::Value, StepError> {
    let mut buffer = [0u8; 1];
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|error| StepError::new(format_args!("buffex read: {error}")))?;
        if read == 0 {
            return Err(StepError::new("unexpected end of input"));
        }
        match machine.step(&buffer[..read])? {
            DecodeStep::Done { value, .. } => return Ok(value),
            DecodeStep::NeedMore { .. } => {}
        }
    }
}

/// 测试同一个 `Step` 状态机被 buffex ring 容量 1 的异步驱动运行。
/// Test the same `Step` state machine under a buffex async driver with ring
/// capacity one.
///
/// - 测试目标 / Goal：显式状态机不依赖 async；异步驱动只负责喂/取 1 字节。
/// - 手段 / Method：`BuffWrite`/`BuffRead` 容量 1，包装成 `BuffexWriter`/
///   `BuffexReader`，用 `encode_step_async` / `decode_step_async` 驱动。
/// - 判断 / Assert：异步往返结果与同步一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_state_machine_with_buffex_one_byte_() {
    let value = sample_();
    let (write_device, read_device) = tokio::io::duplex(64 * 1024);
    let writer = BuffWrite::<_, DefaultAllocConfig>::try_new(write_device, 1, DefaultAllocConfig)
        .expect("容量 1 的 buffex 写端应当合法");
    let reader = BuffRead::<_, DefaultAllocConfig>::try_new(read_device, 1, DefaultAllocConfig)
        .expect("容量 1 的 buffex 读端应当合法");
    let mut writer = BuffexWriter::new(writer);
    let mut reader = BuffexReader::new(reader);
    let expected = value.clone();

    let write_task = async {
        encode_step_async(&mut StreamUserEncoder::new(&value), &mut writer)
            .await
            .expect("异步编码应当成功");
        let mut inner = writer.into_inner();
        inner.flush_async().await.expect("flush 应当成功");
        inner.close_async().await.expect("close 应当成功");
    };
    let read_task = async {
        decode_step_async(&mut StreamUserDecoder::new(), &mut reader)
            .await
            .expect("异步解码应当成功")
    };
    let ((), decoded) = tokio::join!(write_task, read_task);
    assert_eq!(decoded, expected);
}
