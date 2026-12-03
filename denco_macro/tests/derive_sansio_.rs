//! 派生宏生成的用户类型状态机在 JSON 与 MessagePack 上的往返测试。

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodable, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodable, TrEncodeMachine, TrEncoder},
};
use abs_str::String;
use denco_macro::{Decode, Encode};
use json_denco::{de::JsonDecodeCtx, en::JsonEncodeCtx};
use mp_denco::{de::MpDecodeCtx, en::MpEncodeCtx};
use std::{alloc::Global, vec::Vec};

/// 派生宏测试用的用户类型：字段覆盖本轮闭集。
#[derive(Debug, PartialEq, Eq, Encode, Decode)]
struct Sample {
    id: u64,
    name: String<Global>,
    data: Vec<u8, Global>,
}

fn sample_() -> Sample {
    Sample {
        id: 42u64,
        name: String::from_str_in("hello", Global),
        data: vec![1u8, 2u8, 3u8],
    }
}

fn encode_1byte_<E, T>(encoder: &mut E) -> Vec<u8>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1usize];
        match machine.feed(&mut tx).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                assert!(written > 0usize, "1 字节窗口下编码必须前进");
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

fn decode_1byte_<D, T>(mut decoder: D, bytes: &[u8]) -> Result<D::Output, D::Error>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    {
        let mut machine = decoder.machine();
        let mut pos = 0usize;
        loop {
            let end = (pos + 1usize).min(bytes.len());
            match machine.feed(&bytes[pos..end])? {
                DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && end < bytes.len() {
                        panic!("输入未耗尽时解码必须前进");
                    }
                    pos += read;
                }
                DecodeMachineStatus::Success { .. } => break,
            }
        }
    }
    Ok(decoder
        .try_into_output()
        .unwrap_or_else(|_| panic!("Success 后必须能取走输出")))
}

/// 验证派生宏生成的 JSON 编解码器在 1 字节窗口下往返。
/// Verify the derive-generated JSON codecs round-trip with a 1-byte window.
///
/// - 测试目标 / Goal：`#[derive(Encode, Decode)]` 生成的对象只依赖
///   `JsonEncodeCtx` / `JsonDecodeCtx`，不需要任何手写状态机代码。
///   / The derived objects depend only on the JSON contexts and need no
///   handwritten state machine.
/// - 测试手段 / Method：编码与解码窗口都固定为 1 字节。
///   / Both encode and decode windows are one byte.
/// - 判定标准 / Criteria：编码字节等于紧凑 JSON，解码结果等于原值。
///   / The bytes equal compact JSON and decoding returns the original value.
#[test]
fn derive_json_roundtrip_1byte_() {
    let sample = sample_();
    let bytes = encode_1byte_(&mut Sample::encode(&sample, JsonEncodeCtx::new()));
    assert_eq!(
        bytes.as_slice(),
        br#"{"id":42,"name":"hello","data":[1,2,3]}"#
    );
    let decoded = decode_1byte_(Sample::decode(JsonDecodeCtx::new()), &bytes)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, sample);
}

/// 验证派生宏生成的 MessagePack 编解码器在 1 字节窗口下往返。
/// Verify the derive-generated MessagePack codecs round-trip with a 1-byte window.
///
/// - 测试目标 / Goal：同一份派生代码换成 `MpEncodeCtx` / `MpDecodeCtx` 后按
///   位置模式工作，derive 代码里没有出现 MP 类型。
///   / The same derived code works with the MP contexts in positional mode and
///   contains no MP type names.
/// - 测试手段 / Method：编码与解码窗口都固定为 1 字节。
///   / Both encode and decode windows are one byte.
/// - 判定标准 / Criteria：编码字节等于 fixarray(3) + fixint + fixstr + bin8，
///   解码结果等于原值。
///   / The bytes equal fixarray(3) + fixint + fixstr + bin8 and decoding returns
///   the original value.
#[test]
fn derive_mp_roundtrip_1byte_() {
    let sample = sample_();
    let bytes = encode_1byte_(&mut Sample::encode(&sample, MpEncodeCtx::new()));
    let expected = [
        0x93u8, 0x2a, 0xa5, b'h', b'e', b'l', b'l', b'o', 0xc4, 0x03, 0x01, 0x02, 0x03,
    ];
    assert_eq!(bytes.as_slice(), &expected[..]);
    let decoded = decode_1byte_(Sample::decode(MpDecodeCtx::new()), &bytes)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, sample);
}

/// 验证派生宏生成的 JSON 解码错误被重定位到绝对输入偏移。
/// Verify a derived JSON decode error is rebased to the absolute input offset.
///
/// - 测试目标 / Goal：父状态机的 `rebase_decode` 与子 token 的窗口内偏移配合
///   正确。
///   / The parent's `rebase_decode` composes correctly with child window offsets.
/// - 测试手段 / Method：把合法 JSON 的最后一个 `}` 改成 `x`，1 字节窗口解码。
///   / Replace the final `}` with `x` and decode one byte at a time.
/// - 判定标准 / Criteria：返回 `Err`，`sum` 等于非法字节之前的字节数。
///   / The result is `Err` with `sum` equal to the byte count before the bad byte.
#[test]
fn derive_json_error_offset_is_rebased_() {
    let sample = sample_();
    let mut bytes = encode_1byte_(&mut Sample::encode(&sample, JsonEncodeCtx::new()));
    let last = bytes.len() - 1usize;
    bytes[last] = b'x';
    let err =
        decode_1byte_(Sample::decode(JsonDecodeCtx::new()), &bytes).expect_err("非法结尾必须失败");
    assert_eq!(err.sum(), last);
}

/// 验证派生宏生成的 MessagePack 长度不匹配错误被重定位。
/// Verify a derived MessagePack length-mismatch error is rebased.
///
/// - 测试目标 / Goal：array 头声明的条目数与结构体字段数不一致时失败，偏移
///   指向长度头之后。
///   / A mismatch between the array length and field count fails at the byte
///   after the header.
/// - 测试手段 / Method：把 fixarray(3) 的 `0x93` 改成 `0x94`，1 字节窗口解码。
///   / Change `0x93` to `0x94` and decode one byte at a time.
/// - 判定标准 / Criteria：返回 `Err`，`sum` 等于 1（长度头之后）。
///   / The result is `Err` with `sum == 1` (after the header).
#[test]
fn derive_mp_length_mismatch_is_rebased_() {
    let sample = sample_();
    let mut bytes = encode_1byte_(&mut Sample::encode(&sample, MpEncodeCtx::new()));
    bytes[0] = 0x94u8;
    let err =
        decode_1byte_(Sample::decode(MpDecodeCtx::new()), &bytes).expect_err("长度不匹配必须失败");
    assert_eq!(err.sum(), 1usize);
}
