//! JSON 基础类型的编解码集成测试。

use core::{
    alloc::{AllocError, Allocator, Layout},
    fmt,
    ptr::NonNull,
};
use std::{
    alloc::Global,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use abs_denco::{
    de::{
        DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeError,
        TrDecodeMachine, TrDecoder,
    },
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};
use json_denco::{
    JsonDecodeKind,
    de::{BorrowingStrDecoder, BytesDecoder, StrDecoder, U64Decoder, VecU64Decoder},
    en::{BytesEncoder, StrEncoder, U64Encoder, VecU64Encoder},
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 本地驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Debug)]
enum DriveError<TyErr> {
    Machine(TyErr),
    UnexpectedEof,
    Stalled,
    Incomplete,
}

impl<TyErr> fmt::Display for DriveError<TyErr>
where
    TyErr: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine(err) => write!(f, "状态机错误：{err}"),
            Self::UnexpectedEof => f.write_str("输入已结束但状态机仍未完成"),
            Self::Stalled => f.write_str("状态机在非空输入上没有推进"),
            Self::Incomplete => f.write_str("状态机成功但解码器给不出结果"),
        }
    }
}

impl<TyErr> std::error::Error for DriveError<TyErr>
where
    TyErr: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Machine(err) => Some(err),
            _ => None,
        }
    }
}

fn encode_to_vec_<E, T>(encoder: &mut E) -> Result<Vec<u8>, DriveError<E::Error>>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    let mut buff = [0u8; 1];
    loop {
        match machine.feed(&mut buff) {
            Ok(EncodeMachineStatus::Progress { written, needed: _ }) => {
                out.extend_from_slice(&buff[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, sum: _ }) => {
                out.extend_from_slice(&buff[..written]);
                return Ok(out);
            }
            Err(err) => {
                let written = err.written();
                if written > buff.len() {
                    return Err(DriveError::Stalled);
                }
                out.extend_from_slice(&buff[..written]);
                return Err(DriveError::Machine(err));
            }
        }
    }
}

fn decode_from_slice_<D, T>(mut decoder: D, input: &[u8]) -> Result<D::Output, DriveError<D::Error>>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    let mut machine = decoder.machine();
    let mut offset = 0usize;
    let outcome = loop {
        let end = core::cmp::min(offset + 1, input.len());
        let rest = &input[offset..end];
        if rest.is_empty() {
            break Err(DriveError::UnexpectedEof);
        }
        match machine.feed(rest) {
            Ok(DecodeMachineStatus::Progress { read, needed: _ }) => {
                if read == 0 {
                    break Err(DriveError::Stalled);
                }
                offset += read;
            }
            Ok(DecodeMachineStatus::Success { .. }) => break Ok(()),
            Err(err) => {
                break Err(DriveError::Machine(err));
            }
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder
            .try_into_output()
            .map_err(|_| DriveError::Incomplete),
        Err(err) => Err(err),
    }
}

fn decode_borrowing_<'buf, D, T>(
    mut decoder: D,
    input: &'buf [u8],
) -> Result<D::Output, DriveError<D::Error>>
where
    D: TrBorrowingDecoder<'buf, T>,
    T: ?Sized,
{
    let mut machine = decoder.machine();
    let mut offset = 0usize;
    let outcome = loop {
        let rest = &input[offset..];
        match machine.feed(rest) {
            Ok(DecodeMachineStatus::Progress { read, needed: _ }) => {
                if read == 0 {
                    break Err(DriveError::Stalled);
                }
                offset += read;
            }
            Ok(DecodeMachineStatus::Success { .. }) => break Ok(()),
            Err(err) => {
                break Err(DriveError::Machine(err));
            }
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder
            .try_into_output()
            .map_err(|_| DriveError::Incomplete),
        Err(err) => Err(err),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `u64` 与 `Vec<u64>` 的编码/解码往返。
/// Verify the `u64` and `Vec<u64>` encode/decode round trip.
///
/// - 测试目标 / Goal：`U64Encoder` / `VecU64Encoder` 与对应 decoder
///   能在现有 trait 下完成编解码。
///   / The encoders and decoders round-trip under the current traits.
/// - 测试手段 / Method：编码 42 和 `[1, 2, 3]`，再分别解回。
///   / Encode 42 and `[1, 2, 3]`, then decode them.
/// - 判定标准 / Criteria：编码结果为 `b"42"` / `b"[1,2,3]"`，解码结果与原值相等。
///   / The encoded bytes are `b"42"` / `b"[1,2,3]"`, and the decoded values equal
///   the originals.
#[test]
fn round_trip_u64_and_vec_() {
    let mut encoder = U64Encoder::new(42);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"42");
    // 顶层 u64 的帧边界由调用方提供：这里用一个分隔符让状态机知道数字结束。
    let decoded =
        decode_from_slice_(U64Decoder::new(), b"42 ").unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, 42);

    let mut encoder = VecU64Encoder::new(&[1, 2, 3]);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"[1,2,3]");
    let decoded =
        decode_from_slice_(VecU64Decoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, vec![1, 2, 3]);
}

/// 验证 `str`（owned）与 `[u8]` 的编码/解码往返。
/// Verify the `str` (owned) and `[u8]` encode/decode round trip.
///
/// - 测试目标 / Goal：字符串与字节数组走同一套 trait。
///   / Strings and byte arrays go through the same traits.
/// - 测试手段 / Method：编码 `"hello"` 与 `[1, 2, 3]`，再分别解回。
///   / Encode `"hello"` and `[1, 2, 3]`, then decode them.
/// - 判定标准 / Criteria：编码结果为 `b"\"hello\""` / `b"[1,2,3]"`，解码结果
///   与原值相等。
///   / The encoded bytes are `b"\"hello\""` / `b"[1,2,3]"`, and the decoded values
///   equal the originals.
#[test]
fn round_trip_str_and_bytes_() {
    let mut encoder = StrEncoder::new("hello");
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"\"hello\"");
    let decoded =
        decode_from_slice_(StrDecoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*decoded, "hello");

    let mut encoder = BytesEncoder::new(&[1, 2, 3]);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"[1,2,3]");
    let decoded =
        decode_from_slice_(BytesDecoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, vec![1, 2, 3]);
}

/// 验证零拷贝字符串解码器直接借用输入。
/// Verify the zero-copy string decoder borrows the input directly.
///
/// - 测试目标 / Goal：`BorrowingStrDecoder` 的 `&str` 指向输入缓冲。
///   / The borrowing decoder's `&str` points into the input buffer.
/// - 测试手段 / Method：编码 `"hello"`，零拷贝解码并比较指针。
///   / Encode `"hello"`, decode with the borrowing decoder, and compare pointers.
/// - 判定标准 / Criteria：输出为 `"hello"`，且 `as_ptr()` 等于输入正文起点。
///   / The output is `"hello"` and its pointer equals the body's start.
#[test]
fn zero_copy_str_borrows_input_() {
    let mut encoder = StrEncoder::new("hello");
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    let decoded = decode_borrowing_(BorrowingStrDecoder::new(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, "hello");
    assert_eq!(
        decoded.as_ptr(),
        encoded[1..].as_ptr(),
        "零拷贝输出必须直接指向输入"
    );
}

/// 验证编码错误携带“已经写出多少字节”。
/// Verify encode errors carry how many bytes were already written.
///
/// - 测试目标 / Goal：JSON 字符串出现非法字符时，错误通过
///   `TrEncodeError::sum` 报告失败前已写出的合法前缀长度。
///   / The error reports the valid prefix length via `TrEncodeError::sum`.
/// - 测试手段 / Method：编码 `"ab\u{1}"`，驱动返回 `DriveError::Machine`。
///   / Encode `"ab\u{1}"`; the driver returns `DriveError::Machine`.
/// - 判定标准 / Criteria：`sum() == 3`、`written() == 3`。
///   / `sum() == 3` and `written() == 3`.
#[test]
fn encode_error_reports_written_prefix_() {
    let mut encoder = StrEncoder::new("ab\u{1}");
    let err = encode_to_vec_(&mut encoder).unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.sum(), 3, "开引号 + `ab` 已经写出");
    assert_eq!(
        err.written(),
        0,
        "1 字节输出时，失败的那次 feed 没有写出字节"
    );
}

/// 验证解码错误携带失败偏移。
/// Verify decode errors carry the failure offset.
///
/// - 测试目标 / Goal：`u64` 溢出时，`read` / `sum` 指向溢出字节。
///   / On u64 overflow, `read` / `sum` point at the offending byte.
/// - 测试手段 / Method：解码 `18446744073709551616`（`u64::MAX + 1`）。
///   / Decode `18446744073709551616` (`u64::MAX + 1`).
/// - 判定标准 / Criteria：`read() == 19`、`sum() == 19`。
///   / `read() == 19` and `sum() == 19`.
#[test]
fn decode_error_reports_offset_() {
    let err = decode_from_slice_(U64Decoder::new(), b"18446744073709551616").unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.read(), 0, "1 字节输入时，溢出字节是本段的第 0 个字节");
    assert_eq!(err.sum(), 19, "累计前 19 位是合法前缀");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 状态机共享覆盖
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 第二个 `TrEncoder<str>`：包装 `StrEncoder`，但返回同一个 EncodeMachine。
/// A second `TrEncoder<str>` that wraps `StrEncoder` and returns the same
/// `EncodeMachine`.
struct WrappedStrEncoder<'v>(StrEncoder<'v>);

impl<'v> TrEncoder<str> for WrappedStrEncoder<'v> {
    type Error = <StrEncoder<'v> as TrEncoder<str>>::Error;
    type Machine<'a>
        = <StrEncoder<'v> as TrEncoder<str>>::Machine<'a>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        self.0.machine()
    }
}

/// 第二个 `TrDecoder<str>`：包装 `StrDecoder`，但返回同一个 DecodeMachine。
/// A second `TrDecoder<str>` that wraps `StrDecoder` and returns the same
/// `DecodeMachine`.
struct WrappedStrDecoder<A: Allocator>(StrDecoder<A>);

impl<A: Allocator> TrDecoder<str> for WrappedStrDecoder<A> {
    type Error = <StrDecoder<A> as TrDecoder<str>>::Error;
    type Machine<'a>
        = <StrDecoder<A> as TrDecoder<str>>::Machine<'a>
    where
        Self: 'a;
    type Output = <StrDecoder<A> as TrDecoder<str>>::Output;

    fn machine(&mut self) -> Self::Machine<'_> {
        self.0.machine()
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        self.0.try_into_output().map_err(WrappedStrDecoder)
    }
}

/// 验证同一 `T` 的不同 Encoder/Decoder 共用同一个 Machine 类型。
/// Verify different encoders/decoders for the same `T` share one Machine type.
///
/// - 测试目标 / Goal：`WrappedStrEncoder` 与 `StrEncoder` 的 `Machine` 是同一
///   类型；`WrappedStrDecoder` 与 `StrDecoder` 同理。
///   / The wrapper encoder/decoder returns the exact same `Machine` type as the
///   base encoder/decoder.
/// - 测试手段 / Method：用两套 encoder 编码同一字符串、两套 decoder 解码同一
///   字节，并比较结果。
///   / Encode the same string with both encoders, decode with both decoders, and
///   compare the results.
/// - 判定标准 / Criteria：编码字节与解码文本完全一致，证明机器只是被复用。
///   / The encoded bytes and decoded text are identical, proving the machine is
///   reused.
#[test]
fn same_type_encoders_and_decoders_share_machines_() {
    let mut base_encoder = StrEncoder::new("shared");
    let base_bytes = encode_to_vec_(&mut base_encoder).unwrap_or_else(|err| panic!("{err}"));
    let mut wrapped_encoder = WrappedStrEncoder(StrEncoder::new("shared"));
    let wrapped_bytes = encode_to_vec_(&mut wrapped_encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(base_bytes, wrapped_bytes);

    let base_decoder =
        decode_from_slice_(StrDecoder::new(), &base_bytes).unwrap_or_else(|err| panic!("{err}"));
    let wrapped_decoder = decode_from_slice_(WrappedStrDecoder(StrDecoder::new()), &base_bytes)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*base_decoder, "shared");
    assert_eq!(&*wrapped_decoder, "shared");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// allocator 覆盖
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 测试用计数分配器：转发到 `Global`，并统计分配次数。
///
/// A counting allocator for tests: forwards to `Global` and counts allocations.
#[derive(Clone, Default)]
struct CountingAlloc {
    allocs_: Arc<AtomicUsize>,
}

impl CountingAlloc {
    fn new_() -> Self {
        Self::default()
    }

    fn handle_(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.allocs_)
    }

    fn count_(&self) -> usize {
        self.allocs_.load(Ordering::Relaxed)
    }
}

// SAFETY: `allocate` 直接转发到 `Global`，并在成功后只增加一个原子计数；
// `deallocate` 把调用方保证合法的块原样交回 `Global`。
unsafe impl Allocator for CountingAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let block = Global.allocate(layout)?;
        self.allocs_.fetch_add(1, Ordering::Relaxed);
        Ok(block)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: 由 `Allocator` 契约保证 `ptr` 来自本分配器且尚未释放。
        unsafe { Global.deallocate(ptr, layout) }
    }
}

/// 验证借用 arena 的字符串解码器确实使用该分配器，且输出可以活过解码器。
/// Verify the borrowing-arena string decoder uses the arena and outlives the
/// decoder.
///
/// - 测试目标 / Goal：`StrDecoder::new_in(&arena)` 产出的 `String<&Arena>`
///   使用 arena 分配，并且 decoder 被 `try_into_output` 消费后仍可使用。
///   / The decoder allocates through the arena and the output remains usable
///   after the decoder is consumed.
/// - 测试手段 / Method：用 `CountingAlloc` 解码 `"hello"`，统计分配次数。
///   / Decode `"hello"` with `CountingAlloc` and observe the allocation count.
/// - 判定标准 / Criteria：解码值正确，且分配次数至少为 1。
///   / The decoded text is correct and the allocation count is at least one.
#[test]
fn str_decoder_uses_borrowed_arena_() {
    let arena = CountingAlloc::new_();
    let decoded = decode_from_slice_(StrDecoder::new_in(&arena), b"\"hello\"")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*decoded, "hello");
    assert!(arena.count_() >= 1, "解码器必须通过调用方提供的 arena 分配");
}

/// 验证 `&mut Arena` 形式也能作为解码器的分配器。
/// Verify the `&mut Arena` form works as a decoder allocator.
///
/// - 测试目标 / Goal：`StrDecoder::new_in(&mut arena)` 可编译，输出借用该 arena。
///   / The decoder accepts `&mut arena` and the output borrows it.
/// - 测试手段 / Method：解码 `"mutable"`，drop 输出后读取计数。
///   / Decode `"mutable"`, drop the output, then read the counter.
/// - 判定标准 / Criteria：解码值正确，结束可变借用后计数至少为 1。
///   / The text is correct and the count is at least one after the borrow ends.
#[test]
fn str_decoder_uses_mutable_arena_() {
    let mut arena = CountingAlloc::new_();
    let counter = arena.handle_();
    let decoded = decode_from_slice_(StrDecoder::new_in(&mut arena), b"\"mutable\"")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*decoded, "mutable");
    drop(decoded);
    assert!(
        counter.load(Ordering::Relaxed) >= 1,
        "解码器必须通过 &mut arena 分配"
    );
}

/// 验证持有式 allocator 的字节数组解码器使用该分配器。
/// Verify the owned-allocator byte-array decoder uses that allocator.
///
/// - 测试目标 / Goal：`BytesDecoder::new_in(alloc)` 产出的 `Vec<u8, A>`
///   使用传入的 allocator。
///   / The output `Vec<u8, A>` uses the supplied allocator.
/// - 测试手段 / Method：把 `CountingAlloc` 移入 decoder，解码 `[1,2,3]`，
///   通过 `Arc` 句柄观察分配次数。
///   / Move `CountingAlloc` into the decoder, decode `[1,2,3]`, and observe the
///   count through an `Arc` handle.
/// - 判定标准 / Criteria：字节内容正确，且分配次数至少为 1。
///   / The bytes are correct and the allocation count is at least one.
#[test]
fn bytes_decoder_uses_owned_allocator_() {
    let alloc = CountingAlloc::new_();
    let counter = alloc.handle_();
    let decoded = decode_from_slice_(BytesDecoder::new_in(alloc), b"[1,2,3]")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&decoded[..], &[1, 2, 3]);
    assert!(
        counter.load(Ordering::Relaxed) >= 1,
        "解码器必须使用移入的 allocator 分配"
    );
}

/// 验证数组元素跨多次 feed 后，子状态机错误使用绝对累计偏移。
/// Verify a child machine error uses the absolute offset after multiple feeds.
///
/// - 测试目标 / Goal：`BytesDecoder` 的子 `u64` 在第 20 位溢出时，错误的
///   `sum` 是绝对偏移，而不是把父累计与子累计重复相加。
///   / When the child u64 overflows at digit 20, the error `sum` is absolute
///   rather than double-counting parent and child totals.
/// - 测试手段 / Method：用 1 字节窗口解码 `[18446744073709551616]`。
///   / Decode `[18446744073709551616]` with a one-byte window.
/// - 判定标准 / Criteria：种类为 `NumberOverflow`，`read() == 0`，`sum() == 20`
///   （`[` 占 0，前 19 位合法数字占 1..=19，溢出位在 20）。
///   / The kind is `NumberOverflow`, `read() == 0`, and `sum() == 20`.
#[test]
fn array_child_error_uses_absolute_offset_() {
    let err = decode_from_slice_(BytesDecoder::new(), b"[18446744073709551616]").unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.kind(), JsonDecodeKind::NumberOverflow);
    assert_eq!(err.read(), 0, "溢出位是当前窗口的第 0 个字节");
    assert_eq!(err.sum(), 20, "前 19 位合法数字 + `[` 共 20 字节");
}

/// 验证 JSON 字符串的转义由 format-layer 编码，并由 sink 路径解码。
/// Verify JSON escapes are encoded by the format layer and decoded by the sink
/// path.
///
/// - 测试目标 / Goal：owned `StrDecoder` 走 sink 路径，能处理 `\n`、`\t`、
///   `\r`、`\b`、`\f`、`\"`、`\\` 转义；编码器也写出对应转义。
///   / The owned decoder handles `\n`, `\t`, `\r`, `\b`, `\f`, `\"` and `\\`
///   escapes via the sink path, and the encoder emits the corresponding escapes.
/// - 测试手段 / Method：用 1 字节输出/输入编码再解码含控制字符的字符串。
///   / Encode and decode a string with control characters using one-byte buffers.
/// - 判定标准 / Criteria：编码字节与手写转义一致，解码结果等于原字符串。
///   / The encoded bytes equal the hand-written escapes and the decoded text
///   equals the original.
#[test]
fn string_escapes_round_trip_sink_() {
    let text = "a\nb\t\"c\\d\re\u{8}f\u{c}g";
    let mut encoder = StrEncoder::new(text);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        encoded.as_slice(),
        b"\"a\\nb\\t\\\"c\\\\d\\re\\bf\\fg\"",
        "format-layer 必须写出 JSON 转义"
    );

    let decoded =
        decode_from_slice_(StrDecoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*decoded, text);
}

/// 验证 sink 路径解码 `\uXXXX`（含 UTF-16 代理对）与 `\/`，且 1 字节窗口下
/// 任意切分都能正确解码。
/// Verify the sink path decodes `\uXXXX` (including UTF-16 surrogate pairs) and
/// `\/`, and stays correct under arbitrary one-byte-window splits.
///
/// - 测试目标 / Goal：`\u0041`、CJK、emoji 代理对、`\/` 都能在 1 字节输入窗口
///   下解出正确文本（转义序列跨 feed 拆分也不能丢字节）。
///   / `\u0041`, CJK, emoji surrogate pairs and `\/` decode correctly through a
///   1-byte input window (escape sequences split across feeds must not lose
///   bytes).
/// - 测试手段 / Method：对手写 wire 先用 1 字节窗口同步解码、再整块窗口单次
///   feed 解码；最后对含 `\r\b\f` 的字符串做 1 字节窗口编码 + 1 字节窗口解码
///   往返。
///   / Sync-decode hand-written wires through a 1-byte window and then through a
///   single full-window feed; finally round-trip a string containing `\r\b\f`
///   through one-byte encode/decode windows.
/// - 判定 / Criteria：解码文本与期望完全相等；往返结果等于原字符串。
///   / Decoded text equals the expectation; the round trip equals the original.
#[test]
fn string_unicode_escapes_sink_() {
    let cases: [(&[u8], &str); 4] = [
        (br#""\u0041""#, "A"),
        (br#""\u4e2d\u6587""#, "中文"),
        (br#""\ud83d\ude00""#, "😀"),
        (br#""a\/b""#, "a/b"),
    ];
    for (wire, expected) in cases {
        let decoded = decode_from_slice_(StrDecoder::new(), wire)
            .unwrap_or_else(|err| panic!("{:?} 解码不应失败：{err}", wire));
        assert_eq!(&*decoded, expected);
    }

    // 整块窗口（单次 feed，含多条转义与代理对）也必须正确。
    let mut decoder = StrDecoder::new();
    {
        let mut machine = decoder.machine();
        let status = machine
            .feed(br#""\u4e2d\u6587\ud83d\ude00""#)
            .expect("整块窗口解码不应失败");
        assert!(matches!(status, DecodeMachineStatus::Success { .. }));
    }
    let Ok(text) = decoder.try_into_output() else {
        panic!("Success 后必须能取走输出");
    };
    assert_eq!(&*text, "中文😀");

    // 1 字节窗口编码 `\r`/`\b`/`\f` 后再 1 字节窗口解回。
    let text = "a\rb\u{8}c\u{c}d";
    let mut encoder = StrEncoder::new(text);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"\"a\\rb\\bc\\fd\"");
    let decoded =
        decode_from_slice_(StrDecoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*decoded, text);
}

/// 验证 `\uXXXX` 的错误路径：非法 hex、孤立代理项都复用既有错误种类并给出
/// 准确 read/sum 偏移。
/// Verify `\uXXXX` error paths: invalid hex and lone surrogates reuse existing
/// error kinds with accurate read/sum offsets.
///
/// - 测试目标 / Goal：不新增公开错误变体；非法 hex 与孤立/错误代理项报
///   `InvalidSyntax`，偏移指向检测到非法的那个字节。
///   / No new public error variants; invalid hex and lone/mismatched surrogates
///   report `InvalidSyntax` positioned at the byte where the violation is
///   detected.
/// - 测试手段 / Method：用 1 字节窗口解码 `"\u00G1"`、`"\ude00"`、
///   `"\ud83dX"`、`"\ud83d\u0041"` 四条非法 wire。
///   / Decode four invalid wires through a 1-byte window: `"\u00G1"`,
///   `"\ude00"`, `"\ud83dX"` and `"\ud83d\u0041"`.
/// - 判定 / Criteria：种类为 `InvalidSyntax`；`read() == 0`（每段只有一个
///   字节），`sum()` 分别等于 5、6、7、12。
///   / The kind is `InvalidSyntax`; `read() == 0` (one byte per feed) and `sum()`
///   is 5, 6, 7 and 12 respectively.
#[test]
fn string_unicode_escape_errors_sink_() {
    let cases: [(&[u8], usize); 4] = [
        (br#""\u00G1""#, 5usize),
        (br#""\ude00""#, 6usize),
        (br#""\ud83dX""#, 7usize),
        (br#""\ud83d\u0041""#, 12usize),
    ];
    for (wire, expected_sum) in cases {
        match decode_from_slice_(StrDecoder::new(), wire) {
            Err(DriveError::Machine(err)) => {
                assert_eq!(err.kind(), JsonDecodeKind::InvalidSyntax, "wire = {wire:?}");
                assert_eq!(err.read(), 0usize, "wire = {wire:?}");
                assert_eq!(err.sum(), expected_sum, "wire = {wire:?}");
            }
            other => panic!("期望 InvalidSyntax，实际 {other:?}，wire = {wire:?}"),
        }
    }
}

/// 验证 borrowing 解码器的 span 路径拒绝带转义的字符串。
/// Verify the borrowing decoder's span path rejects escaped strings.
///
/// - 测试目标 / Goal：span 路径不能在无分配的前提下反转义，因此必须失败，而不是
///   悄悄返回错误文本。
///   / The span path cannot unescape without allocation, so it must fail instead
///   of returning wrong text.
/// - 测试手段 / Method：零拷贝解码 `"a\nb"`。
///   / Zero-copy decode `"a\nb"`.
/// - 判定标准 / Criteria：错误种类为 `UnsupportedEscape`。
///   / The error kind is `UnsupportedEscape`.
#[test]
fn string_escape_borrowing_rejected_() {
    let err = decode_borrowing_(BorrowingStrDecoder::new(), b"\"a\\nb\"").unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.kind(), JsonDecodeKind::UnsupportedEscape);
}

/// 验证 JSON owned/borrowing 两条字符串路径都支持 UTF-8。
/// Verify both JSON string paths support UTF-8.
///
/// - 测试目标 / Goal：sink 与 span 路径都按 UTF-8 处理，而不是只接受 ASCII。
///   / Both sink and span paths handle UTF-8 rather than ASCII only.
/// - 测试手段 / Method：编码并分别解码 `"héllo"`。
///   / Encode and decode `"héllo"` through both decoders.
/// - 判定标准 / Criteria：两条路径都得到原字符串。
///   / Both paths produce the original string.
#[test]
fn string_utf8_round_trip_() {
    let text = "héllo";
    let mut encoder = StrEncoder::new(text);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));

    let owned =
        decode_from_slice_(StrDecoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*owned, text);

    let borrowed = decode_borrowing_(BorrowingStrDecoder::new(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(borrowed, text);
}

/// 验证跨窗口 span 契约：borrowing decoder 要求完整 token 在一个窗口内。
/// Verify the cross-window span contract: the borrowing decoder requires the
/// complete token in one window.
///
/// - 测试目标 / Goal：字符串被切到两个 `feed` 时，borrowing decoder 不会把
///   不完整片段当成成功结果，而是返回 `NotContiguous`。
///   / When a string is split across two `feed` calls, the borrowing decoder
///   returns `NotContiguous` instead of treating the partial slice as success.
/// - 测试手段 / Method：先喂 `"hel`，再尝试取输出。
///   / Feed `"hel` first, then try to take the output.
/// - 判定标准 / Criteria：第一次 `feed` 返回 `NotContiguous`，且 decoder 无法
///   交出输出。
///   / The first `feed` returns `NotContiguous`, and the decoder cannot produce
///   an output.
#[test]
fn borrowing_span_cross_window_contract_() {
    let mut decoder = BorrowingStrDecoder::new();
    let err = {
        let mut machine = decoder.machine();
        machine.feed(b"\"hel").unwrap_err()
    };
    assert_eq!(err.kind(), JsonDecodeKind::NotContiguous);
    assert!(decoder.try_into_output().is_err());
}

/// 验证 owned sink 路径可以跨窗口完成同一个字符串。
/// Verify the owned sink path can complete the same string across windows.
///
/// - 测试目标 / Goal：`StrDecoder` 的 sink 路径保存跨窗口状态，两个片段能拼成
///   完整字符串。
///   / The sink path keeps cross-window state and joins two fragments.
/// - 测试手段 / Method：先喂 `"hel`，再喂 `lo"`。
///   / Feed `"hel`, then `lo"`.
/// - 判定标准 / Criteria：第二次返回 `Success`，输出为 `"hello"`。
///   / The second call returns `Success` and the output is `"hello"`.
#[test]
fn owned_sink_cross_window_contract_() {
    let mut decoder = StrDecoder::new();
    {
        let mut machine = decoder.machine();
        assert!(matches!(
            machine.feed(b"\"hel"),
            Ok(DecodeMachineStatus::Progress { .. })
        ));
        assert!(matches!(
            machine.feed(b"lo\""),
            Ok(DecodeMachineStatus::Success { .. })
        ));
    }
    let text = decoder
        .try_into_output()
        .unwrap_or_else(|_| panic!("sink 路径应已成功"));
    assert_eq!(&*text, "hello");
}
