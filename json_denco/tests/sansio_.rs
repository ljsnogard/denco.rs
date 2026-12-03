//! 同步与异步驱动共用同一个编解码状态机的集成测试。
//!
//! 这里的驱动只负责「向设备借窗口 / 提交消费量」，状态推进全部交给
//! `json_denco` 的 EncodeMachine / DecodeMachine。同步与异步两侧使用完全相同的
//! encoder/decoder 与 machine 类型，因此测试能直接验证 sans-io 核心没有为两种
//! 执行模型分叉。

use core::{fmt, mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};

use abs_buff::{
    Demand, SliceBuffRead, SliceBuffWrite, TrBuffRead, TrBuffTryRead, TrBuffTryWrite, TrBuffWrite,
    buffer::{TrSegmMut, TrSegmRef},
    error::TrTaggedError,
};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};
use json_denco::{
    de::{BytesDecoder, StrDecoder, U64Decoder, VecU64Decoder},
    en::{BytesEncoder, StrEncoder, U64Encoder, VecU64Encoder},
};
use std::{
    io::{BufReader, Write},
    vec::Vec,
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动层错误
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Debug)]
enum DriveError<TyMachineErr, TyIoErr> {
    Machine(TyMachineErr),
    Io(TyIoErr),
    Contract,
}

impl<TyMachineErr, TyIoErr> fmt::Display for DriveError<TyMachineErr, TyIoErr>
where
    TyMachineErr: fmt::Display,
    TyIoErr: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine(err) => write!(f, "状态机错误：{err}"),
            Self::Io(err) => write!(f, "设备错误：{err}"),
            Self::Contract => f.write_str("状态机违反了窗口消费契约"),
        }
    }
}

impl<TyMachineErr, TyIoErr> std::error::Error for DriveError<TyMachineErr, TyIoErr>
where
    TyMachineErr: std::error::Error + 'static,
    TyIoErr: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Machine(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Contract => None,
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 同步驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn encode_sync_<E, T, W>(
    encoder: &mut E,
    writer: &mut W,
) -> Result<usize, DriveError<E::Error, std::io::Error>>
where
    E: TrEncoder<T>,
    T: ?Sized,
    W: Write,
{
    let mut machine = encoder.machine();
    let mut buff = [0u8; 64usize];
    let mut pending = 0usize;
    loop {
        match machine.feed(&mut buff[pending..]) {
            Ok(EncodeMachineStatus::Progress { written, needed: _ }) => {
                pending += written;
                if pending == buff.len() {
                    writer.write_all(&buff[..pending]).map_err(DriveError::Io)?;
                    pending = 0;
                }
            }
            Ok(EncodeMachineStatus::Success { written, sum }) => {
                pending += written;
                writer.write_all(&buff[..pending]).map_err(DriveError::Io)?;
                return Ok(sum);
            }
            Err(err) => {
                let written = err.written();
                if pending + written > buff.len() {
                    return Err(DriveError::Contract);
                }
                pending += written;
                writer.write_all(&buff[..pending]).map_err(DriveError::Io)?;
                return Err(DriveError::Machine(err));
            }
        }
    }
}

fn decode_sync_<D, T, R>(
    mut decoder: D,
    reader: &mut R,
) -> Result<D::Output, DriveError<D::Error, std::io::Error>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: std::io::BufRead,
{
    let mut machine = decoder.machine();
    let outcome = loop {
        let window = reader.fill_buf().map_err(DriveError::Io)?;
        let window_len = window.len();
        if window_len == 0 {
            break Err(DriveError::Contract);
        }
        match machine.feed(window) {
            Ok(st) => {
                let read = st.read_count();
                if read > window_len {
                    break Err(DriveError::Contract);
                }
                reader.consume(read);
                if matches!(st, DecodeMachineStatus::Success { .. }) {
                    break Ok(());
                }
                if read == 0 {
                    break Err(DriveError::Contract);
                }
            }
            Err(err) => {
                let read = err.read();
                if read > window_len {
                    break Err(DriveError::Contract);
                }
                reader.consume(read);
                break Err(DriveError::Machine(err));
            }
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Contract),
        Err(err) => Err(err),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 异步驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

async fn encode_async_<E, T, W, C>(
    encoder: &mut E,
    writer: &mut W,
    cancel: C,
) -> Result<usize, DriveError<E::Error, <W as TrBuffTryWrite<u8>>::Err>>
where
    E: TrEncoder<T>,
    T: ?Sized,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
{
    let mut machine = encoder.machine();
    let mut st = machine.status().map_err(DriveError::Machine)?;
    loop {
        if let Some(needed) = st.needed_count() {
            // `needed == 0` 表示状态机不确定还需要多少，此时向设备借尽可能
            // 大的窗口；否则按提示借，避免无谓的小段轮询。
            let demand = match needed {
                0 => Demand::no_more_than(usize::MAX),
                needed => Demand::no_more_than(needed),
            };
            let mut x = writer
                .write_async(&demand)
                .may_cancel_with(cancel.child_token())
                .await;
            if let Some(segm) = x.as_mut().pick_left() {
                'segm_loop: while let Some(dst_segm) = segm.first_segm_mut() {
                    let mut buff = dst_segm.into_manual_commit();
                    let tx = unsafe {
                        let p = &mut buff.deref_mut()[0] as *mut MaybeUninit<u8> as *mut u8;
                        &mut *slice_from_raw_parts_mut(p, buff.len())
                    };
                    match machine.feed(tx) {
                        Ok(next) => {
                            st = next;
                            let _ = unsafe { buff.commit_unchecked(st.written_count()) };
                            if st.total_consumed().is_some() {
                                break 'segm_loop;
                            }
                        }
                        Err(err) => {
                            let written = err.written();
                            if written > buff.len() {
                                let _ = unsafe { buff.commit_unchecked(0usize) };
                                return Err(DriveError::Contract);
                            }
                            let _ = unsafe { buff.commit_unchecked(written) };
                            return Err(DriveError::Machine(err));
                        }
                    }
                }
            }
            if let Some(err) = x.pick_right()
                && err.err_tag().should_terminate()
            {
                return Err(DriveError::Io(err));
            }
        }
        if let Some(consumed) = st.total_consumed() {
            return Ok(consumed);
        }
    }
}

async fn decode_async_<D, T, R, C>(
    mut decoder: D,
    reader: &mut R,
    cancel: C,
) -> Result<D::Output, DriveError<D::Error, <R as TrBuffTryRead<u8>>::Err>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
{
    let mut machine = decoder.machine();
    let mut st = machine.status().map_err(DriveError::Machine)?;
    let outcome = 'drive: loop {
        if matches!(st, DecodeMachineStatus::Success { .. }) {
            break Ok(());
        }
        let demand = match st.needed_count() {
            Some(needed) if needed > 0 => Demand::no_more_than(needed),
            _ => Demand::no_more_than(usize::MAX),
        };
        let mut x = reader
            .read_async(&demand)
            .may_cancel_with(cancel.child_token())
            .await;
        if let Some(segm) = x.as_mut().pick_left() {
            let mut fed = 0usize;
            let mut consumed = 0usize;
            while let Some(piece) = segm.first_segm_ref() {
                let manual = piece.into_manual_commit();
                let piece_len = manual.len();
                match machine.feed(&manual[..]) {
                    Ok(next) => {
                        st = next;
                        let read = st.read_count();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Err(DriveError::Contract);
                        }
                        let _ = manual.commit(read);
                        fed += piece_len;
                        consumed += read;
                        if !matches!(st, DecodeMachineStatus::Progress { .. }) {
                            break;
                        }
                    }
                    Err(err) => {
                        let read = err.read();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Err(DriveError::Contract);
                        }
                        let _ = manual.commit(read);
                        break 'drive Err(DriveError::Machine(err));
                    }
                }
            }
            if fed > 0 && consumed == 0 && matches!(st, DecodeMachineStatus::Progress { .. }) {
                break 'drive Err(DriveError::Contract);
            }
        }
        if let Some(err) = x.pick_right()
            && err.err_tag().should_terminate()
            && matches!(st, DecodeMachineStatus::Progress { .. })
        {
            break 'drive Err(DriveError::Io(err));
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Contract),
        Err(err) => Err(err),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试工具
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0..1024usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 1024 次轮询内仍未就绪");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 字符串编解码在同步与异步驱动下共用同一状态机并得到相同结果。
/// Verify JSON string codecs share one machine across sync and async drivers.
///
/// - 测试目标 / Goal：`StrEncoder` / `StrDecoder` 不区分同步异步；两种驱动只是
///   窗口来源不同。
///   / The same `StrEncoder` / `StrDecoder` work with both driver families.
/// - 测试手段 / Method：同步侧用 `std::io::Write` + `BufReader`，异步侧用
///   `abs_buff::TrBuffWrite` / `TrBuffRead`，两侧都编码/解码 `"hello"`。
///   / Use `Write` + `BufReader` on the sync side and `TrBuffWrite` / `TrBuffRead`
///   on the async side, encoding/decoding `"hello"`.
/// - 判定标准 / Criteria：两侧编码字节完全相同，解码文本都等于 `"hello"`。
///   / Both sides produce identical bytes and decode to `"hello"`.
#[test]
fn str_sync_async_share_machine_() {
    let mut sync_encoder = StrEncoder::new("hello");
    let mut sync_out = Vec::new();
    encode_sync_(&mut sync_encoder, &mut sync_out).unwrap_or_else(|err| panic!("{err}"));

    let mut async_encoder = StrEncoder::new("hello");
    let mut async_buf = [0u8; 64];
    let mut async_writer = SliceBuffWrite::new(&mut async_buf[..]);
    let sum = block_on_(encode_async_(
        &mut async_encoder,
        &mut async_writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(&async_buf[..sum], sync_out.as_slice());

    let mut sync_reader = BufReader::with_capacity(2usize, sync_out.as_slice());
    let sync_text =
        decode_sync_(StrDecoder::new(), &mut sync_reader).unwrap_or_else(|err| panic!("{err}"));

    let mut async_reader = SliceBuffRead::new(sync_out.as_slice());
    let async_text = block_on_(decode_async_(
        StrDecoder::new(),
        &mut async_reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(&*sync_text, "hello");
    assert_eq!(&*async_text, "hello");
}

/// 验证 JSON `[u64]` 的父子状态机在同步与异步驱动下都能正确推进。
/// Verify the JSON `[u64]` parent/child machines work with both drivers.
///
/// - 测试目标 / Goal：容器状态机反复推进子状态机的路径不依赖 IO 模型。
///   / The container machine's repeated child-machine advancement is IO-agnostic.
/// - 测试手段 / Method：同步 `Vec` + `BufReader`，异步 `&mut [u8]` +
///   `SliceBuffRead`，两侧编解码 `[1,2,3]`。
///   / Encode/decode `[1,2,3]` with sync `Vec` + `BufReader` and async
///   `&mut [u8]` + `SliceBuffRead`.
/// - 判定标准 / Criteria：两侧字节与元素都等于预期。
///   / Both sides produce the expected bytes and elements.
#[test]
fn vec_u64_sync_async_share_machine_() {
    let values = [1u64, 2, 3];

    let mut sync_encoder = VecU64Encoder::new(&values);
    let mut sync_out = Vec::new();
    encode_sync_(&mut sync_encoder, &mut sync_out).unwrap_or_else(|err| panic!("{err}"));

    let mut async_encoder = VecU64Encoder::new(&values);
    let mut async_buf = [0u8; 64];
    let mut async_writer = SliceBuffWrite::new(&mut async_buf[..]);
    let sum = block_on_(encode_async_(
        &mut async_encoder,
        &mut async_writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(&async_buf[..sum], sync_out.as_slice());

    let mut sync_reader = BufReader::with_capacity(1usize, sync_out.as_slice());
    let sync_values =
        decode_sync_(VecU64Decoder::new(), &mut sync_reader).unwrap_or_else(|err| panic!("{err}"));

    let mut async_reader = SliceBuffRead::new(sync_out.as_slice());
    let async_values = block_on_(decode_async_(
        VecU64Decoder::new(),
        &mut async_reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(&sync_values[..], &values);
    assert_eq!(&async_values[..], &values);
}

/// 验证 JSON `u64` 标量在同步与异步驱动下共用同一状态机。
/// Verify JSON `u64` shares one machine across sync and async drivers.
///
/// - 测试目标 / Goal：标量编码器的完成态与解码器的帧边界行为在两种驱动下一致。
///   / The scalar encoder completion and decoder frame boundary agree across
///   both drivers.
/// - 测试手段 / Method：同步 `Vec` + `BufReader`，异步 `SliceBuffWrite` +
///   `SliceBuffRead`；JSON 解码器需要一个分隔符，所以两侧都在 `42` 后补一个空格。
///   / Use sync `Vec` + `BufReader` and async slice devices; append one space
///   because the JSON decoder needs a delimiter after `42`.
/// - 判定标准 / Criteria：两侧编码字节一致，解码值都等于 `42`。
///   / Both sides produce identical bytes and decode to `42`.
#[test]
fn u64_sync_async_share_machine_() {
    let mut sync_encoder = U64Encoder::new(42);
    let mut sync_out = Vec::new();
    encode_sync_(&mut sync_encoder, &mut sync_out).unwrap_or_else(|err| panic!("{err}"));
    sync_out.push(b' ');

    let mut async_encoder = U64Encoder::new(42);
    let mut async_buf = [0u8; 16];
    let mut async_writer = SliceBuffWrite::new(&mut async_buf[..]);
    let sum = block_on_(encode_async_(
        &mut async_encoder,
        &mut async_writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err}"));
    async_buf[sum] = b' ';

    assert_eq!(&async_buf[..sum], &sync_out[..sum]);

    let mut sync_reader = BufReader::with_capacity(1usize, sync_out.as_slice());
    let sync_value =
        decode_sync_(U64Decoder::new(), &mut sync_reader).unwrap_or_else(|err| panic!("{err}"));

    let mut async_reader = SliceBuffRead::new(&async_buf[..sum + 1]);
    let async_value = block_on_(decode_async_(
        U64Decoder::new(),
        &mut async_reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(sync_value, 42);
    assert_eq!(async_value, 42);
}

/// 验证 JSON `[u8]` 数字数组在同步与异步驱动下共用同一状态机。
/// Verify the JSON `[u8]` numeric array shares one machine across both drivers.
///
/// - 测试目标 / Goal：`u8` 转换与父数组推进路径不依赖 IO 模型。
///   / The `u8` conversion and parent array advancement are IO-agnostic.
/// - 测试手段 / Method：两侧编解码 `[1,2,3]`。
///   / Encode/decode `[1,2,3]` on both sides.
/// - 判定标准 / Criteria：两侧字节与元素都等于预期。
///   / Both sides produce the expected bytes and elements.
#[test]
fn bytes_sync_async_share_machine_() {
    let values = [1u8, 2, 3];

    let mut sync_encoder = BytesEncoder::new(&values);
    let mut sync_out = Vec::new();
    encode_sync_(&mut sync_encoder, &mut sync_out).unwrap_or_else(|err| panic!("{err}"));

    let mut async_encoder = BytesEncoder::new(&values);
    let mut async_buf = [0u8; 64];
    let mut async_writer = SliceBuffWrite::new(&mut async_buf[..]);
    let sum = block_on_(encode_async_(
        &mut async_encoder,
        &mut async_writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(&async_buf[..sum], sync_out.as_slice());

    let mut sync_reader = BufReader::with_capacity(1usize, sync_out.as_slice());
    let sync_values =
        decode_sync_(BytesDecoder::new(), &mut sync_reader).unwrap_or_else(|err| panic!("{err}"));

    let mut async_reader = SliceBuffRead::new(sync_out.as_slice());
    let async_values = block_on_(decode_async_(
        BytesDecoder::new(),
        &mut async_reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(&sync_values[..], &values);
    assert_eq!(&async_values[..], &values);
}
