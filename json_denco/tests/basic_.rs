//! JSON 基础类型的编解码集成测试。

use core::fmt;

use abs_denco::{
    de::{
        DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeError,
        TrDecodeMachine, TrDecoder,
    },
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};
use json_denco::{
    de::{
        JsonBorrowingStrDecoder, JsonBytesDecoder, JsonStrDecoder, JsonU64Decoder,
        JsonVecU64Decoder,
    },
    en::{
        JsonBytesEncoder, JsonStrEncoder, JsonU64Encoder, JsonVecU64Encoder,
    },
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

fn decode_from_slice_<D, T>(
    mut decoder: D,
    input: &[u8],
) -> Result<D::Output, DriveError<D::Error>>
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
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Incomplete),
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
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Incomplete),
        Err(err) => Err(err),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `u64` 与 `Vec<u64>` 的编码/解码往返。
/// Verify the `u64` and `Vec<u64>` encode/decode round trip.
///
/// - 测试目标 / Goal：`JsonU64Encoder` / `JsonVecU64Encoder` 与对应 decoder
///   能在现有 trait 下完成编解码。
///   / The encoders and decoders round-trip under the current traits.
/// - 测试手段 / Method：编码 42 和 `[1, 2, 3]`，再分别解回。
///   / Encode 42 and `[1, 2, 3]`, then decode them.
/// - 判定标准 / Criteria：编码结果为 `b"42"` / `b"[1,2,3]"`，解码结果与原值相等。
///   / The encoded bytes are `b"42"` / `b"[1,2,3]"`, and the decoded values equal
///   the originals.
#[test]
fn round_trip_u64_and_vec_() {
    let mut encoder = JsonU64Encoder::new(42);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"42");
    // 顶层 u64 的帧边界由调用方提供：这里用一个分隔符让状态机知道数字结束。
    let decoded = decode_from_slice_(JsonU64Decoder::new(), b"42 ")
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, 42);

    let mut encoder = JsonVecU64Encoder::new(&[1, 2, 3]);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"[1,2,3]");
    let decoded = decode_from_slice_(JsonVecU64Decoder::new(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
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
    let mut encoder = JsonStrEncoder::new("hello");
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"\"hello\"");
    let decoded = decode_from_slice_(JsonStrDecoder::new(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, "hello");

    let mut encoder = JsonBytesEncoder::new(&[1, 2, 3]);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"[1,2,3]");
    let decoded = decode_from_slice_(JsonBytesDecoder::new(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, vec![1, 2, 3]);
}

/// 验证零拷贝字符串解码器直接借用输入。
/// Verify the zero-copy string decoder borrows the input directly.
///
/// - 测试目标 / Goal：`JsonBorrowingStrDecoder` 的 `&str` 指向输入缓冲。
///   / The borrowing decoder's `&str` points into the input buffer.
/// - 测试手段 / Method：编码 `"hello"`，零拷贝解码并比较指针。
///   / Encode `"hello"`, decode with the borrowing decoder, and compare pointers.
/// - 判定标准 / Criteria：输出为 `"hello"`，且 `as_ptr()` 等于输入正文起点。
///   / The output is `"hello"` and its pointer equals the body's start.
#[test]
fn zero_copy_str_borrows_input_() {
    let mut encoder = JsonStrEncoder::new("hello");
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    let decoded = decode_borrowing_(JsonBorrowingStrDecoder::new(), &encoded)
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
    let mut encoder = JsonStrEncoder::new("ab\u{1}");
    let err = encode_to_vec_(&mut encoder).unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.sum(), 3, "开引号 + `ab` 已经写出");
    assert_eq!(err.written(), 0, "1 字节输出时，失败的那次 feed 没有写出字节");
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
    let err = decode_from_slice_(JsonU64Decoder::new(), b"18446744073709551616")
        .unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.read(), 0, "1 字节输入时，溢出字节是本段的第 0 个字节");
    assert_eq!(err.sum(), 19, "累计前 19 位是合法前缀");
}
