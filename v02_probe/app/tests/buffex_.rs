//! 用 `buffex.rs` 的异步体系驱动同一个 sans-io 核心。
//!
//! 本文件回答一个具体问题：同步的 `std::io::Read/Write` 与异步的
//! `abs_buff::TrBuffRead/TrBuffWrite` 如何共用同一个 `Encode`/`Decode` 核心。
//!
//! 结构：
//!
//! 1. 类型/格式核心（`MpEncoder` / `MpDecoder` / `BuffexUser`）完全同步；
//! 2. 同步驱动用 `std::io::Cursor`；
//! 3. 异步驱动用 `buffex_tokio_adapt::{BuffRead, BuffWrite}`，底层是
//!    `tokio::io::duplex`；
//! 4. 两个驱动都调用同一个 `to_frame` / `from_slice`，因此字节格式与状态机
//!    完全一致。

use std::io::Cursor;

use abs_buff::{
    Demand, TrBuffRead, TrBuffWrite,
    buffer::{TrSegmMut, TrSegmRef},
    x_deps::abs_cancel::{NonCancellableToken, TrMayCancel},
};
use buffex_tokio_adapt::{BuffRead, BuffWrite, DefaultAllocConfig};
use v02_app::{
    arena::BumpArena,
    driver::{from_frame, from_slice, to_frame, write_frame_sync},
    mini_mp::MpError,
};
use v02_derive::{Decode, Encode};

#[derive(Debug, Encode, Decode)]
struct BuffexUser<'a> {
    id: u64,
    name: abs_str::str_alloc::String<&'a BumpArena>,
    tags: Vec<u32, &'a BumpArena>,
}

fn sample_<'a>(arena: &'a BumpArena) -> BuffexUser<'a> {
    let mut tags = Vec::new_in(arena);
    tags.push(5);
    tags.push(6);
    BuffexUser {
        id: 42,
        name: abs_str::str_alloc::String::from_str_in("buffex", arena),
        tags,
    }
}

/// 把全部字节写入 `TrBuffWrite`：借段 → `move_items_from` → drop 提交。
async fn write_all_buffex_<W>(writer: &mut W, mut bytes: &[u8]) -> Result<(), MpError>
where
    W: TrBuffWrite<u8>,
{
    while !bytes.is_empty() {
        let demand = Demand::no_more_than(bytes.len());
        let mut result = writer
            .write_async(&demand)
            .may_cancel_with(NonCancellableToken::new())
            .await;
        let moved = match result.as_mut().pick_left() {
            Some(segment) => segment.move_items_from(bytes),
            None => 0,
        };
        if moved == 0 {
            let message = result
                .pick_right()
                .map(|error| error.to_string())
                .unwrap_or_else(|| "write_async returned no segment".to_string());
            return Err(MpError::new(format_args!("buffex write failed: {message}")));
        }
        bytes = &bytes[moved..];
    }
    Ok(())
}

/// 从 `TrBuffRead` 读满 `dst`：借段 → `move_items_to` → drop 提交。
async fn read_exact_buffex_<R>(reader: &mut R, mut dst: &mut [u8]) -> Result<(), MpError>
where
    R: TrBuffRead<u8>,
{
    while !dst.is_empty() {
        let demand = Demand::no_more_than(dst.len());
        let moved = {
            let mut result = reader
                .read_async(&demand)
                .may_cancel_with(NonCancellableToken::new())
                .await;
            match result.as_mut().pick_left() {
                Some(segment) => segment.move_items_to(&mut dst[..]),
                None => 0,
            }
        };
        if moved == 0 {
            return Err(MpError::new("buffex read returned no segment"));
        }
        dst = &mut dst[moved..];
    }
    Ok(())
}

/// 测试同一个核心同时被 `std::io` 同步驱动与 buffex 异步驱动运行。
/// Test that one core is driven by both the `std::io` sync driver and the
/// buffex async driver.
///
/// - 测试目标 / Goal：`MpEncoder` / `MpDecoder` / derive 生成的
///   `Encode`/`Decode` 不感知 I/O；同步 `Cursor` 与异步 `BuffRead`/`BuffWrite`
///   产生/消费完全相同的帧。
/// - 手段 / Method：
///   1. 用核心 `to_frame` 编码，另用 `std::io::Cursor` + `write_frame_sync`
///      编码，断言两者字节相同；
///   2. 把同一帧通过 buffex 的 `BuffWrite` 借段写入，`flush_async` 后由
///      `BuffRead` 借段读出；
///   3. 读出的负载交给同一个 `from_slice` / `MpDecoder` 解码。
/// - 判断 / Assert：同步与异步字节一致，解码字段一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffex_async_and_std_io_share_one_core_() {
    let encode_arena = BumpArena::new();
    let value = sample_(&encode_arena);
    let frame = to_frame(&value).expect("核心编码应当成功");

    // 同步驱动：std::io::Write。
    let mut cursor = Cursor::new(Vec::<u8>::new());
    write_frame_sync(&mut cursor, &value).expect("std::io 同步写应当成功");
    let sync_frame = cursor.into_inner();
    assert_eq!(sync_frame, frame, "同步 std::io 与核心编码字节应当一致");

    // 异步驱动：buffex 的 TrBuffWrite / TrBuffRead。
    let (write_device, read_device) = tokio::io::duplex(64 * 1024);
    let mut writer =
        BuffWrite::<_, DefaultAllocConfig>::try_new(write_device, 4096, DefaultAllocConfig)
            .expect("写端容量应当合法");
    let mut reader =
        BuffRead::<_, DefaultAllocConfig>::try_new(read_device, 4096, DefaultAllocConfig)
            .expect("读端容量应当合法");
    let decode_arena = BumpArena::new();

    let write_task = async {
        write_all_buffex_(&mut writer, &frame)
            .await
            .expect("buffex 异步写应当成功");
        writer.flush_async().await.expect("buffex flush 应当成功");
        writer.close_async().await.expect("buffex close 应当成功");
    };
    let read_task = async {
        let mut len_bytes = [0u8; 4];
        read_exact_buffex_(&mut reader, &mut len_bytes)
            .await
            .expect("buffex 异步读长度应当成功");
        let len = u32::from_be_bytes(len_bytes) as usize;
        let mut body = vec![0u8; len];
        read_exact_buffex_(&mut reader, &mut body)
            .await
            .expect("buffex 异步读负载应当成功");
        let decoded: BuffexUser<'_> = from_slice(&body, &decode_arena)
            .expect("同一核心解码应当成功");
        decoded
    };
    let ((), decoded) = tokio::join!(write_task, read_task);
    assert_eq!(decoded.id, 42);
    assert_eq!(core::ops::Deref::deref(&decoded.name), "buffex");
    assert_eq!(&decoded.tags[..], &[5, 6]);
}

/// 测试 buffex 读端与核心 `from_frame` 的组合。
/// Test combining the buffex read side with the core `from_frame`.
///
/// - 测试目标 / Goal：即使帧由异步源提供，核心仍按完整帧解码。
/// - 手段 / Method：buffex 读满整个帧（长度 + 负载），再调用 `from_frame`。
/// - 判断 / Assert：字段一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffex_async_frame_to_core_from_frame_() {
    let encode_arena = BumpArena::new();
    let value = sample_(&encode_arena);
    let frame = to_frame(&value).expect("核心编码应当成功");
    let (write_device, read_device) = tokio::io::duplex(64 * 1024);
    let mut writer =
        BuffWrite::<_, DefaultAllocConfig>::try_new(write_device, 4096, DefaultAllocConfig)
            .expect("写端容量应当合法");
    let mut reader =
        BuffRead::<_, DefaultAllocConfig>::try_new(read_device, 4096, DefaultAllocConfig)
            .expect("读端容量应当合法");
    let decode_arena = BumpArena::new();
    let write_task = async {
        write_all_buffex_(&mut writer, &frame)
            .await
            .expect("buffex 异步写应当成功");
        writer.flush_async().await.expect("buffex flush 应当成功");
    };
    let read_task = async {
        let mut received = vec![0u8; frame.len()];
        read_exact_buffex_(&mut reader, &mut received)
            .await
            .expect("buffex 异步读整帧应当成功");
        let decoded: BuffexUser<'_> = from_frame(&received, &decode_arena)
            .expect("from_frame 解码应当成功");
        decoded
    };
    let ((), decoded) = tokio::join!(write_task, read_task);
    assert_eq!(decoded.id, 42);
    assert_eq!(core::ops::Deref::deref(&decoded.name), "buffex");
}
