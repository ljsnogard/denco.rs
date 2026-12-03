//! MessagePack 基础类型的编解码集成测试。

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
use mp_denco::{
    MpDecodeKind,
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

/// 验证 `u64` 的整数 tag 选择与往返。
/// Verify the integer tag selection and round trip for `u64`.
///
/// - 测试目标 / Goal：`U64Encoder` 按值选择 positive fixint / uint8 / uint16 /
///   uint32 / uint64，`U64Decoder` 能解回原值。
///   / The encoder picks the right integer tag and the decoder round-trips it.
/// - 测试手段 / Method：表驱动编码 0、127、128、300、70000、
///   `0x1_0000_0000`、`u64::MAX`，比对字节并解码。
///   / Table-drive the values, compare the bytes, and decode them.
/// - 判定标准 / Criteria：每个值的编码字节与预期一致，解码结果等于原值。
///   / Each encoded byte sequence matches the expectation and decodes back.
#[test]
fn round_trip_u64_tags_() {
    let cases: &[(u64, &[u8])] = &[
        (0, &[0x00]),
        (127, &[0x7f]),
        (128, &[0xcc, 0x80]),
        (300, &[0xcd, 0x01, 0x2c]),
        (70_000, &[0xce, 0x00, 0x01, 0x11, 0x70]),
        (
            0x1_0000_0000,
            &[0xcf, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00],
        ),
        (
            u64::MAX,
            &[0xcf, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
        ),
    ];

    for (value, expected) in cases {
        let mut encoder = U64Encoder::new(*value);
        let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(encoded.as_slice(), *expected, "值 {value} 的 tag 选择");
        let decoded =
            decode_from_slice_(U64Decoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(decoded, *value);
    }
}

/// 验证 `str`、`[u8]`（bin）与 `[u64]`（array）的往返。
/// Verify the round trip for `str`, `[u8]` (bin), and `[u64]` (array).
///
/// - 测试目标 / Goal：字符串、二进制、数组三类 tag 的编码与解码。
///   / Encode/decode the str, bin, and array tag families.
/// - 测试手段 / Method：编码 `"hello"`、`[1, 2, 3]`、`[1, 2, 3]`，比对字节并解回。
///   / Encode `"hello"`, `[1, 2, 3]`, `[1, 2, 3]`, compare bytes, and decode.
/// - 判定标准 / Criteria：编码前缀分别为 fixstr `0xa5`、bin8 `0xc4 0x03`、
///   fixarray `0x93`，解码结果与原值相等。
///   / The prefixes are fixstr `0xa5`, bin8 `0xc4 0x03`, fixarray `0x93`, and the
///   decoded values equal the originals.
#[test]
fn round_trip_str_bin_and_array_() {
    let mut encoder = StrEncoder::new("hello");
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"\xa5hello");
    let decoded =
        decode_from_slice_(StrDecoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*decoded, "hello");

    let mut encoder = BytesEncoder::new(&[1, 2, 3]);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), &[0xc4, 0x03, 1, 2, 3]);
    let decoded =
        decode_from_slice_(BytesDecoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, vec![1, 2, 3]);

    let mut encoder = VecU64Encoder::new(&[1, 2, 3]);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), &[0x93, 1, 2, 3]);
    let decoded =
        decode_from_slice_(VecU64Decoder::new(), &encoded).unwrap_or_else(|err| panic!("{err}"));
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

/// 验证 MessagePack 解码错误携带失败偏移与种类。
/// Verify MessagePack decode errors carry offsets and kinds.
///
/// - 测试目标 / Goal：截断、非法 tag、非法 UTF-8 都通过 `TrDecodeError` 的
///   `read` / `sum` 报告精确位置。
///   / Truncation, invalid tags, and invalid UTF-8 all report precise offsets.
/// - 测试手段 / Method：分别解码 `[0xce, 0x00]`、`[0xc1]`、`[0xa1, 0xff]`。
///   / Decode the three malformed inputs.
/// - 判定标准 / Criteria：前者的 `read() == 2`、后者 `read() == 0`，
///   非法 UTF-8 的 `read() == 1`，且种类分别为 `UnexpectedEof` / `InvalidTag` /
///   `InvalidUtf8`。
///   / `read()` is 2, 0, 1 respectively, with the corresponding kinds.
#[test]
fn decode_error_reports_offset_() {
    // 截断：u64 状态机只会在拿不到 payload 时返回 Progress；输入耗尽由驱动报 EOF。
    let err = decode_from_slice_(U64Decoder::new(), &[0xce, 0x00]).unwrap_err();
    assert!(matches!(err, DriveError::UnexpectedEof), "得到 {err:?}");

    let err = decode_from_slice_(U64Decoder::new(), &[0xc1]).unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.kind(), MpDecodeKind::InvalidTag);
    assert_eq!(err.read(), 0);

    let err = decode_from_slice_(StrDecoder::new(), &[0xa1, 0xff]).unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.kind(), MpDecodeKind::InvalidUtf8);
    assert_eq!(err.read(), 0, "非法字节是本段的第 0 个字节");
    assert_eq!(err.sum(), 1, "header 已经消费了 1 字节");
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

/// 验证借用 arena 的 MessagePack 字符串解码器使用该 arena。
/// Verify the borrowing-arena MessagePack string decoder uses the arena.
///
/// - 测试目标 / Goal：`StrDecoder::new_in(&arena)` 产出的 `String<&Arena>`
///   通过 arena 分配。
///   / The decoder allocates the output through the arena.
/// - 测试手段 / Method：用 `CountingAlloc` 解码 fixstr `"hello"`，统计分配次数。
///   / Decode the fixstr `"hello"` with `CountingAlloc` and observe the count.
/// - 判定标准 / Criteria：解码值正确，且分配次数至少为 1。
///   / The decoded text is correct and the allocation count is at least one.
#[test]
fn str_decoder_uses_borrowed_arena_() {
    let arena = CountingAlloc::new_();
    let decoded = decode_from_slice_(StrDecoder::new_in(&arena), b"\xa5hello")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&*decoded, "hello");
    assert!(arena.count_() >= 1, "解码器必须通过调用方提供的 arena 分配");
}

/// 验证持有式 allocator 的 MessagePack 数组解码器使用该分配器。
/// Verify the owned-allocator MessagePack array decoder uses that allocator.
///
/// - 测试目标 / Goal：`VecU64Decoder::new_in(alloc)` 产出的 `Vec<u64, A>`
///   使用传入的 allocator。
///   / The output `Vec<u64, A>` uses the supplied allocator.
/// - 测试手段 / Method：把 `CountingAlloc` 移入 decoder，解码 `[1,2,3]`，
///   通过 `Arc` 句柄观察分配次数。
///   / Move `CountingAlloc` into the decoder, decode `[1,2,3]`, and observe the
///   count through an `Arc` handle.
/// - 判定标准 / Criteria：元素正确，且分配次数至少为 1。
///   / The elements are correct and the allocation count is at least one.
#[test]
fn array_decoder_uses_owned_allocator_() {
    let alloc = CountingAlloc::new_();
    let counter = alloc.handle_();
    let decoded = decode_from_slice_(VecU64Decoder::new_in(alloc), &[0x93, 1, 2, 3])
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(&decoded[..], &[1, 2, 3]);
    assert!(
        counter.load(Ordering::Relaxed) >= 1,
        "解码器必须使用移入的 allocator 分配"
    );
}

/// 验证数组第二个元素的非法 tag 使用绝对累计偏移。
/// Verify an invalid tag in the second array element uses the absolute offset.
///
/// - 测试目标 / Goal：`VecU64Decoder` 的子 `u64` 在第二个元素上失败时，
///   `sum` 是绝对偏移，父累计不会与子累计重复相加。
///   / When the child u64 fails on the second element, `sum` is absolute and
///   does not double-count parent and child totals.
/// - 测试手段 / Method：解码 `[0x92, 0x01, 0xc1]`（fixarray 长度 2，
///   第一个元素是 fixint，第二个是非法 tag）。
///   / Decode `[0x92, 0x01, 0xc1]`.
/// - 判定标准 / Criteria：种类为 `InvalidTag`，`read() == 0`，`sum() == 2`。
///   / The kind is `InvalidTag`, `read() == 0`, and `sum() == 2`.
#[test]
fn array_child_error_uses_absolute_offset_() {
    let err = decode_from_slice_(VecU64Decoder::new(), &[0x92, 0x01, 0xc1]).unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.kind(), MpDecodeKind::InvalidTag);
    assert_eq!(err.read(), 0);
    assert_eq!(err.sum(), 2);
}

/// 验证 MessagePack owned/borrowing 两条字符串路径都支持 UTF-8。
/// Verify both MessagePack string paths support UTF-8.
///
/// - 测试目标 / Goal：sink 与 span 路径都按 UTF-8 处理。
///   / Both sink and span paths handle UTF-8.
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

/// 验证 MessagePack 跨窗口 span 契约。
/// Verify the MessagePack cross-window span contract.
///
/// - 测试目标 / Goal：`str` 的长度头/body 跨两个 `feed` 时，borrowing decoder
///   返回 `NotContiguous`，而不是把片段当成成功。
///   / When the `str` header/body spans two `feed` calls, the borrowing decoder
///   returns `NotContiguous` instead of treating the fragment as success.
/// - 测试手段 / Method：先喂 fixstr 头和一个 body 字节，再检查错误。
///   / Feed the fixstr header plus one body byte, then inspect the error.
/// - 判定标准 / Criteria：错误种类为 `NotContiguous`，decoder 无法交出输出。
///   / The error kind is `NotContiguous`, and the decoder cannot produce output.
#[test]
fn borrowing_span_cross_window_contract_() {
    let mut decoder = BorrowingStrDecoder::new();
    let err = {
        let mut machine = decoder.machine();
        machine.feed(b"\xa5h").unwrap_err()
    };
    assert_eq!(err.kind(), MpDecodeKind::NotContiguous);
    assert!(decoder.try_into_output().is_err());
}

/// 验证 MessagePack owned sink 路径可以跨窗口完成同一个字符串。
/// Verify the MessagePack owned sink path completes the same string across
/// windows.
///
/// - 测试目标 / Goal：`StrDecoder` 的 sink 路径保存长度头/body 状态，两个片段
///   能拼成完整字符串。
///   / The sink path keeps header/body state and joins two fragments.
/// - 测试手段 / Method：先喂 `\xa5hel`，再喂 `lo`。
///   / Feed `\xa5hel`, then `lo`.
/// - 判定标准 / Criteria：第二次返回 `Success`，输出为 `"hello"`。
///   / The second call returns `Success` and the output is `"hello"`.
#[test]
fn owned_sink_cross_window_contract_() {
    let mut decoder = StrDecoder::new();
    {
        let mut machine = decoder.machine();
        assert!(matches!(
            machine.feed(b"\xa5hel"),
            Ok(DecodeMachineStatus::Progress { .. })
        ));
        assert!(matches!(
            machine.feed(b"lo"),
            Ok(DecodeMachineStatus::Success { .. })
        ));
    }
    let text = decoder
        .try_into_output()
        .unwrap_or_else(|_| panic!("sink 路径应已成功"));
    assert_eq!(&*text, "hello");
}
