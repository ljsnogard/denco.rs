//! 1 字节缓冲实验：同一个流式核心，用 std::io 与 buffex 两种 sink 驱动。

use std::vec::Vec;

use buffex_tokio_adapt::{BuffRead, BuffWrite, DefaultAllocConfig};
use v02_app::{
    driver::block_on,
    stream_core::{
        BuffexReader, BuffexWriter, StdIoReader, StdIoWriter, StreamDecode, StreamEncode, StreamUser,
    },
};

fn sample_() -> StreamUser {
    StreamUser {
        id: 0x0102_0304,
        name: "streaming".into(),
        tags: vec![7, 8, 9],
    }
}

/// 测试同步 `std::io` 在每次最多 1 字节时的流式往返。
/// Test a streaming round-trip over sync `std::io` with at most one byte per
/// call.
///
/// - 测试目标 / Goal：核心不要求输出/输入缓冲容纳完整值；`StdIoWriter` /
///   `StdIoReader` 每次只移动 1 字节，编解码仍能完成。
/// - 手段 / Method：`Vec<u8>` 作为 sink/source，最大片段长度设为 1，
///   用 `block_on` 驱动同一份 `StreamEncode` / `StreamDecode`。
/// - 判断 / Assert：解码结果与原值一致。
#[test]
fn sync_std_io_one_byte_buffer_() {
    let value = sample_();
    let mut bytes = Vec::new();
    {
        let mut sink = StdIoWriter::new(&mut bytes, 1);
        block_on(value.encode(&mut sink)).expect("1 字节 sink 编码应当成功");
    }
    assert!(bytes.len() > 1, "测试值应当远大于 1 字节");
    let mut source = StdIoReader::new(&bytes[..], 1);
    let decoded = block_on(StreamUser::decode(&mut source)).expect("1 字节 source 解码应当成功");
    assert_eq!(decoded, value);
}

/// 测试 buffex ring 容量为 1 时的异步流式往返。
/// Test an async streaming round-trip with a buffex ring capacity of one.
///
/// - 测试目标 / Goal：异步 buffex 驱动的 `BuffWrite` / `BuffRead` 也可以只借
///   1 字节段；核心不依赖整值缓冲。
/// - 手段 / Method：`tokio::io::duplex` 两端分别构造容量为 1 的
///   `BuffWrite` / `BuffRead`，包装成 `BuffexWriter` / `BuffexReader`，
///   并发驱动同一个 `StreamUser` 编解码。
/// - 判断 / Assert：解码结果与原值一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_buffex_one_byte_buffer_() {
    let value = sample_();
    let (write_device, read_device) = tokio::io::duplex(64 * 1024);
    let writer = BuffWrite::<_, DefaultAllocConfig>::try_new(write_device, 1, DefaultAllocConfig)
        .expect("容量 1 的 buffex 写端应当合法");
    let reader = BuffRead::<_, DefaultAllocConfig>::try_new(read_device, 1, DefaultAllocConfig)
        .expect("容量 1 的 buffex 读端应当合法");
    let mut writer = BuffexWriter::new(writer);
    let mut reader = BuffexReader::new(reader);

    let write_task = async {
        value
            .encode(&mut writer)
            .await
            .expect("容量 1 的 buffex 异步编码应当成功");
        let mut inner = writer.into_inner();
        inner.flush_async().await.expect("buffex flush 应当成功");
        inner.close_async().await.expect("buffex close 应当成功");
    };
    let read_task = async {
        StreamUser::decode(&mut reader)
            .await
            .expect("容量 1 的 buffex 异步解码应当成功")
    };
    let ((), decoded) = tokio::join!(write_task, read_task);
    assert_eq!(decoded, value);
}
