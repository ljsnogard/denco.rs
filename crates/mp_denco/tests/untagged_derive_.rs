//! derive 自动化 untagged enum 的字节级测试。
//!
//! 默认 auto：eligible enum 直接写 payload（无 enum 头 / variant tag）；
//! 显式 `#[denco(tagged)]` 保留 tagged 表示。

use std::vec::Vec;

use abs_denco::{
    allocator::Global,
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::TrMessageDecoder,
};
use denco_derive::{Decode, Encode};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

/// 可 untagged 的联合：整数重叠（u16/u32）+ String + Vec<u8> + Unit。
#[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
enum Key {
    Num(u16),
    Wide(u32),
    Text(abs_str::String<Global>),
    Bytes(Vec<u8>),
    Unit,
}

fn config_() -> MpFormatConfig {
    MpFormatConfig::map_tag_default()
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

fn decode_1b_<P: TrMessageDecoder>(parser: P, bytes: &[u8]) -> P::Output {
    let mut decoder = MpDecoder::new(parser, config_());
    let mut consumed = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            assert!(consumed < bytes.len(), "输入提前耗尽");
            match machine.feed(&bytes[consumed..consumed + 1usize]) {
                Ok(status) => match status {
                    DecodeMachineStatus::Progress { read, .. } => {
                        assert_eq!(read, 1usize, "1 字节窗口应消费 1 字节");
                        consumed += read;
                    }
                    DecodeMachineStatus::Success { read, .. } => {
                        assert_eq!(read, 1usize, "1 字节窗口应消费 1 字节");
                        break;
                    }
                },
                Err(error) => panic!("解码失败：{error:?}"),
            }
        }
    }
    decoder
        .try_into_output()
        .map_err(|_| ())
        .expect("应能取出输出")
}

fn encode_key_(key: &Key) -> Vec<u8> {
    let config = config_();
    encode_1b_::<Key, _>(MpEncoder::new(key.denco_encoder(&config.message), config))
}

fn decode_key_(bytes: &[u8]) -> Key {
    decode_1b_(Key::denco_decoder(&config_().message), bytes)
}

/// 验证 eligible enum 默认无 tag 编码与往返。
/// Verify eligible enums encode without tags by default and round-trip.
///
/// - 目标 / Goal：`Num` / `Wide` / `Text` / `Bytes` / `Unit` 的 wire 就是裸
///   payload，没有 enum 包裹或 variant tag。
///   / `Num`/`Wide`/`Text`/`Bytes`/`Unit` wire is the bare payload with no enum
///   wrapper or variant tag.
/// - 手段 / Method：1 字节输出窗口编码，断言逐字节；再用 1 字节输入窗口解回。
///   / Encode with a one-byte output window and assert bytes; decode back with a
///   one-byte input window.
/// - 判定 / Criteria：字节与预期一致，解回的值相等。
///   / Bytes match and the decoded value equals the input.
#[test]
fn auto_untagged_encodes_bare_payload_() {
    let cases: [(Key, &[u8]); 5] = [
        (Key::Num(300u16), &[0xcd, 0x01, 0x2c]),
        (Key::Wide(70_000u32), &[0xce, 0x00, 0x01, 0x11, 0x70]),
        (
            Key::Text(abs_str::String::from_str_in("x", Global)),
            &[0xa1, b'x'],
        ),
        (Key::Bytes(vec![1u8, 2u8]), &[0xc4, 0x02, 0x01, 0x02]),
        (Key::Unit, &[0xc0]),
    ];
    for (key, expected) in cases {
        let encoded = encode_key_(&key);
        assert_eq!(encoded, expected, "key={key:?}");
        let decoded = decode_key_(&encoded);
        assert_eq!(decoded, key, "1 字节窗口往返失败");
    }
}

/// 验证整数重叠按值收敛到具体 variant。
/// Verify overlapping integer kinds converge to a concrete variant by value.
///
/// - 目标 / Goal：`u16` / `u32` 两个 variant 由 token 层按值收敛：300 → `Num`，
///   70000 → `Wide`。
///   / `u16`/`u32` variants converge by value: 300 → `Num`, 70000 → `Wide`.
/// - 手段 / Method：解码 `uint16(300)` 与 `uint32(70000)`。
///   / Decode `uint16(300)` and `uint32(70000)`.
/// - 判定 / Criteria：分别得到 `Num(300)`、`Wide(70000)`。
///   / They yield `Num(300)` and `Wide(70000)`.
#[test]
fn overlapping_integer_variants_converge_by_value_() {
    assert_eq!(decode_key_(&[0xcd, 0x01, 0x2c]), Key::Num(300u16));
    assert_eq!(
        decode_key_(&[0xce, 0x00, 0x01, 0x11, 0x70]),
        Key::Wide(70_000u32)
    );
}

/// 显式 `#[denco(tagged)]` 的对照 enum。
#[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
#[denco(tagged)]
enum TaggedKey {
    Num(u16),
    Text(abs_str::String<Global>),
}

/// 不可 untagged 的 enum：两个 variant 映射到同一个 TokenKind。
#[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
enum DuplicateKind {
    A(u16),
    B(u16),
}

/// 不可 untagged 的 enum：String 与 Char 在 wire 上不可区分。
#[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
enum TextOrChar {
    Text(abs_str::String<Global>),
    Char(char),
}

/// 显式 `#[denco(untagged)]` 的 enum（与 auto 等价，不可行时编译错误）。
#[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
#[denco(untagged)]
enum ExplicitKey {
    A(u16),
    B(u32),
}

/// 带 allocator 参数的 untagged enum（验证 `denco_decoder_in`）。
#[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
enum GenericKey<A: ::core::alloc::Allocator> {
    Num(u16),
    Text(abs_str::String<A>),
}

/// 含 untagged enum 元素的容器。
#[derive(Clone, Debug, PartialEq, Eq, Decode, Encode)]
struct Keys {
    items: Vec<Key>,
}

/// 验证 `#[denco(tagged)]` 强制保留 enum 包裹 / variant tag。
/// Verify `#[denco(tagged)]` keeps the enum wrapper / variant tag.
///
/// - 目标 / Goal：同类形状在显式 tagged 下仍以 `fixarray2` 开头。
///   / The same shape still starts with `fixarray2` when explicitly tagged.
/// - 手段 / Method：编码 `TaggedKey::Num(300)` 并断言首字节不是裸整数。
///   / Encode `TaggedKey::Num(300)` and assert the first byte is not a bare
///   integer.
/// - 判定 / Criteria：首字节为 `0x92`，且 1 字节窗口往返成功。
///   / The first byte is `0x92` and the one-byte-window round-trip succeeds.
#[test]
fn explicit_tagged_keeps_wrapper_() {
    let config = config_();
    let encoded = {
        let key = TaggedKey::Num(300u16);
        encode_1b_::<TaggedKey, _>(MpEncoder::new(key.denco_encoder(&config.message), config))
    };
    assert_eq!(encoded[0usize], 0x92, "显式 tagged 应以 fixarray2 开头");
    let decoded = decode_1b_(TaggedKey::denco_decoder(&config.message), &encoded);
    assert_eq!(decoded, TaggedKey::Num(300u16));
}

/// 验证不可 untagged 的 enum 自动退回 tagged。
/// Verify ineligible enums fall back to tagged automatically.
///
/// - 目标 / Goal：重复 kind、`String|Char` 等不可判定集合不会被自动 untagged。
///   / Duplicate kinds and `String|Char` etc. are not auto-untagged.
/// - 手段 / Method：编码 `DuplicateKind::A(1)` 与 `TextOrChar::Char('x')`，
///   断言首字节是 `0x92`（enum 包裹）并往返。
///   / Encode `DuplicateKind::A(1)` and `TextOrChar::Char('x')`, assert the first
///   byte is `0x92` (enum wrapper) and round-trip.
/// - 判定 / Criteria：首字节均为 `0x92`，解码结果等于原值。
///   / First bytes are `0x92` and decoded values equal the inputs.
#[test]
fn ineligible_enums_fall_back_to_tagged_() {
    let config = config_();
    let dup = {
        let value = DuplicateKind::A(1u16);
        encode_1b_::<DuplicateKind, _>(MpEncoder::new(value.denco_encoder(&config.message), config))
    };
    assert_eq!(dup[0usize], 0x92, "重复 kind 应退回 tagged");
    assert_eq!(
        decode_1b_(DuplicateKind::denco_decoder(&config.message), &dup),
        DuplicateKind::A(1u16)
    );

    let mixed = {
        let value = TextOrChar::Char('x');
        encode_1b_::<TextOrChar, _>(MpEncoder::new(value.denco_encoder(&config.message), config))
    };
    assert_eq!(mixed[0usize], 0x92, "String|Char 应退回 tagged");
    assert_eq!(
        decode_1b_(TextOrChar::denco_decoder(&config.message), &mixed),
        TextOrChar::Char('x')
    );
}

/// 验证显式 `#[denco(untagged)]` 与 auto 生成同样的裸 payload。
/// Verify explicit `#[denco(untagged)]` emits the same bare payload as auto.
///
/// - 目标 / Goal：显式标记不会退回 tagged，也不额外写标签。
///   / The explicit marker neither falls back to tagged nor adds a tag.
/// - 手段 / Method：编码 `ExplicitKey::A(5)` 与 `B(70000)`。
///   / Encode `ExplicitKey::A(5)` and `B(70000)`.
/// - 判定 / Criteria：字节分别是裸 `05` 与 `ce 00 01 11 70`。
///   / Bytes are bare `05` and `ce 00 01 11 70`.
#[test]
fn explicit_untagged_matches_auto_wire_() {
    let config = config_();
    let a = {
        let value = ExplicitKey::A(5u16);
        encode_1b_::<ExplicitKey, _>(MpEncoder::new(value.denco_encoder(&config.message), config))
    };
    assert_eq!(a, vec![0x05]);
    let b = {
        let value = ExplicitKey::B(70_000u32);
        encode_1b_::<ExplicitKey, _>(MpEncoder::new(value.denco_encoder(&config.message), config))
    };
    assert_eq!(b, vec![0xce, 0x00, 0x01, 0x11, 0x70]);
}

/// 验证带 allocator 参数的 untagged enum 走 `denco_decoder_in`。
/// Verify an allocator-generic untagged enum works through `denco_decoder_in`.
///
/// - 目标 / Goal：`String<A>` payload 的分配经调用方 allocator。
///   / `String<A>` payload allocation goes through the caller's allocator.
/// - 手段 / Method：`Global` 作为 allocator 实例，编码/解码 `Text("x")`。
///   / Use `Global` as the allocator instance and encode/decode `Text("x")`.
/// - 判定 / Criteria：wire 是裸 `a1 78`，1 字节窗口解回 `Text("x")`。
///   / The wire is bare `a1 78` and the one-byte window decodes `Text("x")`.
#[test]
fn allocator_generic_untagged_uses_decoder_in_() {
    let config = config_();
    let value = GenericKey::<Global>::Text(abs_str::String::from_str_in("x", Global));
    let encoded = encode_1b_::<GenericKey<Global>, _>(MpEncoder::new(
        value.denco_encoder(&config.message),
        config,
    ));
    assert_eq!(encoded, vec![0xa1, b'x']);
    let decoder = GenericKey::<Global>::denco_decoder_in(Global, &config.message);
    let decoded: GenericKey<Global> = decode_1b_(decoder, &encoded);
    match decoded {
        GenericKey::Text(text) => assert_eq!(&*text, "x"),
        other => panic!("期望 Text，实际 {other:?}"),
    }
}

/// 验证 untagged enum 作为容器元素时仍按裸 payload 编解码。
/// Verify untagged enums as container elements still use bare payloads.
///
/// - 目标 / Goal：父机的 `Vec<Key>` 元素位置直接走 `Key` 的 untagged 子机。
///   / The parent `Vec<Key>` element position delegates to `Key`'s untagged
///   child machine.
/// - 手段 / Method：编码 `items = [Num(7), Text("x"), Unit]` 并 1 字节窗口往返。
///   / Encode `items = [Num(7), Text("x"), Unit]` and round-trip through a
///   one-byte window.
/// - 判定 / Criteria：编码以 `fixarray(3)` 开头、元素无 tag；解码结果相等。
///   / Encoding starts with `fixarray(3)` with tagless elements; decoding
///   recovers the value.
#[test]
fn vec_of_untagged_enums_roundtrip_() {
    let config = config_();
    let value = Keys {
        items: vec![
            Key::Num(7u16),
            Key::Text(abs_str::String::from_str_in("x", Global)),
            Key::Unit,
        ],
    };
    let encoded =
        encode_1b_::<Keys, _>(MpEncoder::new(value.denco_encoder(&config.message), config));
    assert!(
        encoded.contains(&0x93u8),
        "items 应编码为一个三元素序列：{encoded:02x?}"
    );
    let decoded = decode_1b_(Keys::denco_decoder(&config.message), &encoded);
    assert_eq!(decoded, value);
}
