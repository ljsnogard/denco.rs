//! 端到端编码流水线：derive 风格状态机 → 格式 token → 1 字节驱动 → IO。

use std::{
    io::Cursor,
    string::ToString,
    time::Duration,
    vec::Vec,
};

use buffex_tokio_adapt::{BuffWrite, DefaultAllocConfig};
use v02_app::{
    layered_core::{encode_sync, EncodeCtx, EncodeState, EncodeStep, MpFormat, UserState},
    step_core::{StreamUser, StreamUserDecoder},
    stream_core::{BuffexWriter, ByteWrite},
};

fn sample_() -> v02_app::layered_core::User {
    v02_app::layered_core::User {
        id: 0x0102_0304,
        name: "layered".to_string(),
        tags: vec![4, 5, 6],
    }
}

/// 测试 derive 风格状态机在 1 字节输出下完成结构体编码。
/// Test a derive-style state machine encoding a struct with one-byte output.
///
/// - 测试目标 / Goal：字段状态机、格式 token、`EncodeCtx`、驱动四层契约可协同；
///   `User` 的 `id` / `name` / `tags` 都通过子状态机推进。
/// - 手段 / Method：`encode_sync(&user, &mut MpFormat, &mut Vec, 1)`。
/// - 判断 / Assert：输出可被同一个 Step 解码器解回。
#[test]
fn layered_encode_one_byte_output_() {
    let value = sample_();
    let mut bytes = Vec::new();
    encode_sync(&value, &mut MpFormat, &mut Cursor::new(&mut bytes), 1)
        .expect("1 字节输出应当成功");
    let decoded = v02_app::step_core::decode_sync(
        &mut StreamUserDecoder::new(),
        &mut Cursor::new(&bytes),
        1,
    )
    .expect("解码应当成功");
    assert_eq!(
        decoded,
        StreamUser {
            id: value.id,
            name: value.name,
            tags: value.tags,
        }
    );
}

/// 测试同一个字段状态机被 buffex ring 容量 1 的异步驱动运行。
/// Test the same field state machine under a buffex async driver with ring
/// capacity one.
///
/// - 测试目标 / Goal：异步驱动只做 `NeedOutput` 到 buffex 段的搬运，状态机不变。
/// - 手段 / Method：`BuffWrite` 容量 1，`BuffexWriter` 包装；`UserState::step`
///   仍用 1 字节 `out`。
/// - 判断 / Assert：异步编码字节与同步编码字节完全一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layered_encode_buffex_one_byte_() {
    let value = sample_();
    let mut sync_bytes = Vec::new();
    encode_sync(&value, &mut MpFormat, &mut Cursor::new(&mut sync_bytes), 1)
        .expect("同步编码应当成功");

    let (write_device, mut read_device) = tokio::io::duplex(64 * 1024);
    let writer = BuffWrite::<_, DefaultAllocConfig>::try_new(write_device, 1, DefaultAllocConfig)
        .expect("容量 1 的 buffex 写端应当合法");
    let mut writer = BuffexWriter::new(writer);
    let mut format = MpFormat;
    let mut context = EncodeCtx::new(&mut format);
    let mut state = UserState::new(&value);
    let mut out = [0u8; 1];
    let write_task = async {
        loop {
            match state.step(&mut context, &mut out).expect("step 不应失败") {
                EncodeStep::Done { written } => {
                    write_all_(&mut writer, &out[..written]).await;
                    break;
                }
                EncodeStep::NeedOutput { written, .. } => {
                    write_all_(&mut writer, &out[..written]).await;
                }
            }
        }
        let mut inner = writer.into_inner();
        inner.flush_async().await.expect("flush 应当成功");
        inner.close_async().await.expect("close 应当成功");
    };
    let read_task = async {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        read_device
            .read_to_end(&mut bytes)
            .await
            .expect("读取 buffex 输出应当成功");
        bytes
    };
    let ((), async_bytes) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(write_task, read_task)
    })
    .await
    .expect("buffex 编码应当在 5 秒内完成");
    assert_eq!(async_bytes, sync_bytes, "异步编码字节应与同步一致");
    assert!(!sync_bytes.is_empty(), "同步编码应当非空");
}

async fn write_all_<W: ByteWrite>(writer: &mut W, bytes: &[u8]) {
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let moved = writer.write(remaining).await.expect("buffex write 应当成功");
        assert!(moved > 0, "buffex write 不应零进展");
        remaining = &remaining[moved..];
    }
}
