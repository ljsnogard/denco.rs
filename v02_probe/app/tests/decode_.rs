//! 修正后的 decode API：增量消费、`finish()` 输出、1 字节 ring。

use std::{
    io::Cursor,
    string::ToString,
    vec::Vec,
};

use buffex_tokio_adapt::{BuffRead, BuffWrite, DefaultAllocConfig};
use v02_app::{
    decode_core::{decode_sync, DecodeState, DecodeStep, MpDecoder, UserDecodeState},
    layered_core::{encode_sync, MpFormat, StructMode, User},
    stream_core::{BuffexReader, BuffexWriter, ByteRead, ByteWrite},
};

fn sample_() -> User {
    User {
        id: 0x0102_0304,
        name: "decode".to_string(),
        tags: vec![9, 8, 7],
    }
}

fn encode_<F>(value: &User, format: &mut F) -> Vec<u8>
where
    F: v02_app::layered_core::FormatEncode,
{
    let mut bytes = Vec::new();
    encode_sync(value, format, &mut Cursor::new(&mut bytes), 1).expect("编码应当成功");
    bytes
}

/// 测试 Named / Positional 两种字节流都能被同一状态机解码。
/// Test that one state machine decodes both named and positional byte streams.
///
/// - 测试目标 / Goal：`StructHeader` 决定按名或按位置；`field_header` 在
///   Positional 模式消费 0 字节。
/// - 手段 / Method：分别用 `MpFormat::named()` / `positional()` 编码，再用
///   `MpDecoder` + `UserDecodeState` 以 1 字节输入解码。
/// - 判断 / Assert：两种模式都解回原值。
#[test]
fn decode_named_and_positional_one_byte_input_() {
    let value = sample_();
    for mode in [StructMode::Named, StructMode::Positional] {
        let bytes = encode_(&value, &mut MpFormat::new(mode));
        let mut decoder = MpDecoder::new();
        let mut context = v02_app::decode_core::DecodeCtx::new(&mut decoder);
        let mut source = Cursor::new(&bytes);
        let decoded = decode_sync(UserDecodeState::new(), &mut context, &mut source, 1)
            .expect("1 字节输入解码应当成功");
        assert_eq!(decoded, value);
    }
}

/// 测试 `NeedMore` 可以消费部分字节，而不是要求完整字段。
/// Test that `NeedMore` may consume partial bytes instead of requiring a whole
/// field.
///
/// - 测试目标 / Goal：1 字节 ring 下状态机能逐步推进；`NeedMore` 的
///   `consumed` 可以大于 0。
/// - 手段 / Method：手动逐字节喂入，统计 `NeedMore` 次数与消费量。
/// - 判断 / Assert：至少出现一次 `NeedMore`，且最终 `finish` 得到值。
#[test]
fn decode_need_more_can_consume_partial_bytes_() {
    let value = sample_();
    let bytes = encode_(&value, &mut MpFormat::positional());
    let mut decoder = MpDecoder::new();
    let mut context = v02_app::decode_core::DecodeCtx::new(&mut decoder);
    let mut state = UserDecodeState::new();
    let mut input = Vec::new();
    let mut need_more = 0usize;
    let mut partial_consumed = false;
    for byte in &bytes {
        input.push(*byte);
        match state.step(&mut context, &input).expect("step 不应失败") {
            DecodeStep::NeedMore { consumed, .. } => {
                need_more += 1;
                if consumed > 0 {
                    partial_consumed = true;
                }
                input.drain(..consumed);
            }
            DecodeStep::Done { consumed } => {
                input.drain(..consumed);
                let decoded = state.finish(&mut context).expect("finish 不应失败");
                assert_eq!(decoded, value);
                assert!(need_more > 0, "应当出现 NeedMore");
                assert!(partial_consumed, "NeedMore 应当消费部分字节");
                return;
            }
        }
    }
    panic!("输入耗尽仍未完成");
}

/// 测试 buffex ring 容量 1 的异步解码。
/// Test async decoding with a buffex ring capacity of one.
///
/// - 测试目标 / Goal：异步驱动只负责 read 1 字节；核心状态机不变。
/// - 手段 / Method：`tokio::io::duplex` 写端发送已编码字节；读端用容量 1 的
///   `BuffRead` 包装，循环 `ByteRead::read` 喂给 `UserDecodeState::step`。
/// - 判断 / Assert：异步解码结果与原值一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decode_buffex_one_byte_ring_() {
    let value = sample_();
    let bytes = encode_(&value, &mut MpFormat::positional());
    let (write_device, read_device) = tokio::io::duplex(64 * 1024);
    let writer = BuffWrite::<_, DefaultAllocConfig>::try_new(write_device, 1, DefaultAllocConfig)
        .expect("容量 1 的 buffex 写端应当合法");
    let reader = BuffRead::<_, DefaultAllocConfig>::try_new(read_device, 1, DefaultAllocConfig)
        .expect("容量 1 的 buffex 读端应当合法");
    let mut writer = BuffexWriter::new(writer);
    let mut reader = BuffexReader::new(reader);
    let mut decoder = MpDecoder::new();
    let mut context = v02_app::decode_core::DecodeCtx::new(&mut decoder);
    let mut state = UserDecodeState::new();
    let write_task = async {
        let mut remaining = &bytes[..];
        while !remaining.is_empty() {
            let moved = writer.write(remaining).await.expect("buffex write 应当成功");
            remaining = &remaining[moved..];
        }
        let mut inner = writer.into_inner();
        inner.flush_async().await.expect("flush 应当成功");
        inner.close_async().await.expect("close 应当成功");
    };
    let read_task = async {
        let mut input = Vec::new();
        let mut chunk = [0u8; 1];
        loop {
            let read = reader.read(&mut chunk).await.expect("buffex read 应当成功");
            input.extend_from_slice(&chunk[..read]);
            match state.step(&mut context, &input).expect("step 不应失败") {
                DecodeStep::Done { consumed } => {
                    input.drain(..consumed);
                    return state.finish(&mut context).expect("finish 不应失败");
                }
                DecodeStep::NeedMore { consumed, .. } => {
                    input.drain(..consumed);
                }
            }
        }
    };
    let ((), decoded) = tokio::join!(write_task, read_task);
    assert_eq!(decoded, value);
}
