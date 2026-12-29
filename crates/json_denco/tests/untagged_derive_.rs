//! derive 自动化 untagged enum 的 JSON 字节级测试。

use std::vec::Vec;

use abs_denco::{
    allocator::Global,
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::TrMessageDecoder,
};
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};

/// 可 untagged 的联合：整数重叠（u16/u32）+ String + Bytes + Unit。
#[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
enum Key {
    Num(u16),
    Wide(u32),
    Text(abs_str::String<Global>),
    Bytes(Vec<u8>),
    Unit,
}

fn config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

fn encode_1b_<T, E>(mut encoder: E) -> Vec<u8>
where
    T: ?Sized,
    E: TrEncoder<T>,
{
    let mut out = Vec::new();
    let mut window = [0u8; 1usize];
    let mut machine = encoder.machine();
    loop {
        match machine.feed(&mut window) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                out.extend_from_slice(&window[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, .. }) => {
                out.extend_from_slice(&window[..written]);
                return out;
            }
            Err(error) => panic!("编码失败：{error:?}"),
        }
    }
}

/// 1 字节窗口解码；数字 token 需要尾部空格作为边界。
fn decode_1b_<P: TrMessageDecoder>(parser: P, bytes: &[u8]) -> P::Output {
    let mut decoder = JsonDecoder::new(parser, config_());
    let mut consumed = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            assert!(consumed < bytes.len(), "输入提前耗尽");
            let end = (consumed + 1usize).min(bytes.len());
            match machine.feed(&bytes[consumed..end]) {
                Ok(DecodeMachineStatus::Progress { read, .. }) => {
                    assert!(read > 0usize, "输入未耗尽时必须前进");
                    consumed += read;
                }
                Ok(DecodeMachineStatus::Success { .. }) => break,
                Err(error) => panic!("解码失败：{error:?}"),
            }
        }
    }
    decoder
        .try_into_output()
        .map_err(|_| ())
        .expect("应能取出输出")
}

/// 验证 eligible enum 在 JSON 上默认无 tag 编码与往返。
/// Verify eligible enums encode tagless JSON by default and round-trip.
///
/// - 目标 / Goal：JSON wire 是裸 payload（数字 / 字符串 / 数组 / null），不是
///   `["Variant", payload]`。
///   / JSON wire is the bare payload (number / string / array / null), not
///   `["Variant", payload]`.
/// - 手段 / Method：1 字节输出窗口编码并断言文本；数字解码时在尾部补空格。
///   / Encode with a one-byte output window and assert the text; append a
///   trailing space when decoding numbers.
/// - 判定 / Criteria：文本与预期一致，1 字节窗口解回原值。
///   / Text matches and the one-byte-window decode recovers the value.
#[test]
fn auto_untagged_json_encodes_bare_payload_() {
    let cases: [(Key, &[u8]); 5] = [
        (Key::Num(300u16), b"300"),
        (Key::Wide(70_000u32), b"70000"),
        (
            Key::Text(abs_str::String::from_str_in("x", Global)),
            b"\"x\"",
        ),
        (Key::Bytes(vec![1u8, 2u8]), b"[1,2]"),
        (Key::Unit, b"null"),
    ];
    for (key, expected) in cases {
        let encoded = {
            let config = config_();
            encode_1b_::<Key, _>(JsonEncoder::new(key.denco_encoder(&config.message), config))
        };
        assert_eq!(encoded, expected, "key={key:?}");
        let mut bytes = encoded.clone();
        bytes.push(b' ');
        let decoded = decode_1b_(Key::denco_decoder(&config_().message), &bytes);
        assert_eq!(decoded, key, "1 字节窗口往返失败");
    }
}

/// 验证 JSON 整数重叠按值收敛到具体 variant。
/// Verify JSON integer overlaps converge to a concrete variant by value.
///
/// - 目标 / Goal：300 → `Num`，70000 → `Wide`。
///   / 300 → `Num`, 70000 → `Wide`.
/// - 手段 / Method：解码带尾部空格的 `300 ` / `70000 `。
///   / Decode `300 ` / `70000 ` with a trailing space.
/// - 判定 / Criteria：分别得到 `Num(300)`、`Wide(70000)`。
///   / They yield `Num(300)` and `Wide(70000)`.
#[test]
fn overlapping_integer_variants_converge_by_value_() {
    assert_eq!(
        decode_1b_(Key::denco_decoder(&config_().message), b"300 "),
        Key::Num(300u16)
    );
    assert_eq!(
        decode_1b_(Key::denco_decoder(&config_().message), b"70000 "),
        Key::Wide(70_000u32)
    );
}
