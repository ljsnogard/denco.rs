//! 自定义 map key（叶子形状用户类型）的 derive 支持（issue #22）。
//!
//! 覆盖：
//! * 无 tag 叶子 enum key（`u16 | str`）在 `BTreeMap` / `HashMap` 中的 MP 往返；
//! * 带 allocator 参数的 key（`String<A>`）经父机 provider 解码；
//! * JSON 在解码与编码两侧都报 `UnsupportedMapKey`；
//! * 既有 String / 整数 key 不受影响（回归）。
//!
//! Custom map keys (leaf-shaped user types) for derive (issue #22).
//!
//! Covers: MessagePack round-trips for untagged `u16 | str` keys in `BTreeMap` /
//! `HashMap`, allocator-parameterised keys decoded through the parent provider, JSON
//! rejecting both directions with `UnsupportedMapKey`, and the existing String /
//! integer keys staying unchanged.

use std::{
    alloc::Global,
    collections::{BTreeMap, HashMap},
};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_derive::{Decode, Encode};
use json_denco::{
    JsonEncodeKind,
    message::{JsonDecoder, JsonEncoder, JsonFormatConfig, JsonMessageDecodeKind},
};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 头键形状：`u16 | str` 的无 tag 联合（对应 `mptp_wire::U16OrStr`）。
///
/// A header-key shape: an untagged `u16 | str` union.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Decode, Encode)]
enum Key {
    /// 数字形态。
    Num(u16),
    /// 字符串形态。
    Text(abs_str::String<Global>),
}

/// allocator 参数化的 key：字符串由 `A` 分配（验证 provider 解码路径）。
///
/// An allocator-parameterised key whose strings are allocated by `A`.
#[derive(Clone, Debug, Decode, Encode)]
enum KeyAlloc<A: core::alloc::Allocator> {
    /// 数字形态。
    Num(u16),
    /// 字符串形态。
    Text(abs_str::String<A>),
}

impl<A: core::alloc::Allocator> PartialEq for KeyAlloc<A> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (KeyAlloc::Num(left), KeyAlloc::Num(right)) => left == right,
            (KeyAlloc::Text(left), KeyAlloc::Text(right)) => {
                core::borrow::Borrow::<str>::borrow(left)
                    == core::borrow::Borrow::<str>::borrow(right)
            }
            _ => false,
        }
    }
}

impl<A: core::alloc::Allocator> Eq for KeyAlloc<A> {}

impl<A: core::alloc::Allocator> PartialOrd for KeyAlloc<A> {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<A: core::alloc::Allocator> Ord for KeyAlloc<A> {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        match (self, other) {
            (KeyAlloc::Num(left), KeyAlloc::Num(right)) => left.cmp(right),
            (KeyAlloc::Num(_), KeyAlloc::Text(_)) => core::cmp::Ordering::Less,
            (KeyAlloc::Text(_), KeyAlloc::Num(_)) => core::cmp::Ordering::Greater,
            (KeyAlloc::Text(left), KeyAlloc::Text(right)) => {
                core::borrow::Borrow::<str>::borrow(left)
                    .cmp(core::borrow::Borrow::<str>::borrow(right))
            }
        }
    }
}

/// 使用自定义 key 的 `BTreeMap`。
///
/// A `BTreeMap` keyed by the custom key type.
#[derive(Debug, PartialEq, Decode, Encode)]
struct KeyedMap {
    map: BTreeMap<Key, u64>,
}

/// 使用 allocator key 的 `BTreeMap`：map 用默认 allocator，key 用 `A`。
///
/// A `BTreeMap` whose key uses `A` while the map itself uses the default allocator.
#[derive(Debug, Decode, Encode)]
struct AllocKeyedMap<A: core::alloc::Allocator> {
    map: BTreeMap<KeyAlloc<A>, u64>,
}

/// 使用自定义 key 的 `HashMap`（验证 `Eq + Hash` 路径）。
///
/// A `HashMap` keyed by the custom key type (exercises `Eq + Hash`).
#[derive(Debug, PartialEq, Decode, Encode)]
struct HashedKeyedMap {
    map: HashMap<Key, u64>,
}

/// 只有内置 leaf key 的对照 struct（回归）。
///
/// A control struct with built-in leaf keys only (regression).
#[derive(Debug, PartialEq, Decode, Encode)]
struct LeafKeyedMap {
    numbers: BTreeMap<u16, u64>,
    names: BTreeMap<abs_str::String<Global>, u64>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 构造 MP 格式配置。
/// Build the MP format config.
fn mp_config_() -> MpFormatConfig {
    MpFormatConfig::map_tag_default()
}

/// 构造 JSON 格式配置。
/// Build the JSON format config.
fn json_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// 1 字节输出窗口的同步编码，返回错误而不是 panic。
/// Encode through a one-byte output window, returning errors instead of panicking.
fn encode_all_<T, E>(mut encoder: impl TrEncoder<T, Error = E>) -> Result<Vec<u8>, E>
where
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    let mut guard = 0usize;
    loop {
        guard += 1usize;
        assert!(guard < 100_000usize, "编码疑似死循环");
        let mut tx = [0u8; 1usize];
        match machine.feed(&mut tx)? {
            EncodeMachineStatus::Progress { written, .. } => {
                assert!(written > 0usize, "1 字节窗口下编码必须前进");
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return Ok(out);
            }
        }
    }
}

/// 1 字节输入窗口的同步解码，返回错误而不是 panic。
/// Decode through a one-byte input window, returning errors instead of panicking.
fn decode_all_<D, T>(mut decoder: D, bytes: &[u8]) -> Result<D::Output, D::Error>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    {
        let mut machine = decoder.machine();
        let mut pos = 0usize;
        let mut guard = 0usize;
        loop {
            guard += 1usize;
            assert!(guard < 100_000usize, "解码疑似死循环 at pos={pos}");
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
    decoder
        .try_into_output()
        .map_err(|_| panic!("Success 后必须能取走输出"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `u16 | str` 自定义 key 在 MP 下往返，且 key 不带变体标签。
/// Verify the untagged `u16 | str` custom key round-trips in MP without a tag.
///
/// - 目标 / Goal：`BTreeMap<Key, u64>` 的两种 key 形态都能往返；`Key::Num` 的
///   wire 就是一个 MP 整数，没有 enum 包裹或 variant tag。
///   / Both key forms round-trip in `BTreeMap<Key, u64>`, and `Key::Num` is written
///   as a bare MP integer without an enum wrapper or variant tag.
/// - 手段 / Method：用 `denco_encoder` / `denco_decoder` 做 1 字节窗口编码与解码；
///   另外单独编码 `Key::Num(7)` 检查字节。
///   / Encode / decode through one-byte windows with `denco_encoder` /
///   `denco_decoder`, and encode `Key::Num(7)` alone to inspect the bytes.
/// - 判定 / Criteria：往返结果相等；`Key::Num(7)` 的字节为 `[0x07]`。
///   / The round-trip equals the input and `Key::Num(7)` encodes to `[0x07]`.
#[test]
fn custom_key_mp_round_trip_() {
    let config = mp_config_();
    let mut map = BTreeMap::new();
    map.insert(Key::Num(7u16), 11u64);
    map.insert(
        Key::Text(abs_str::String::from_str_in("x-custom", Global)),
        12u64,
    );
    let value = KeyedMap { map };

    let encoded =
        encode_all_::<KeyedMap, _>(MpEncoder::new(value.denco_encoder(&config.message), config))
            .expect("MP 编码自定义 key 应成功");
    let decoded = decode_all_::<_, KeyedMap>(
        MpDecoder::new(KeyedMap::denco_decoder(&mp_config_().message), mp_config_()),
        &encoded,
    )
    .expect("MP 解码自定义 key 应成功");
    assert_eq!(decoded, value);

    let bare = encode_all_::<Key, _>(MpEncoder::new(
        Key::Num(7u16).denco_encoder(&mp_config_().message),
        mp_config_(),
    ))
    .expect("MP 编码单个 key 应成功");
    assert_eq!(bare, std::vec![0x07u8], "数字 key 不应带 enum 包裹 / tag");
}

/// 验证带 allocator 参数的 key 经父机 provider 解码。
/// Verify an allocator-parameterised key decodes through the parent provider.
///
/// - 目标 / Goal：`AllocKeyedMap<A>` 的字符串 key 由 `denco_decoder_in` 传入的
///   allocator 构造，往返成立。
///   / The textual key of `AllocKeyedMap<A>` is allocated by the allocator passed to
///   `denco_decoder_in`, and the round-trip holds.
/// - 手段 / Method：`A = Global`，用 `denco_encoder` / `denco_decoder_in` 做 1 字节
///   窗口往返。
///   / With `A = Global`, round-trip through one-byte windows using `denco_encoder`
///   / `denco_decoder_in`.
/// - 判定 / Criteria：解码结果与输入相等，且字符串 key 内容完整。
///   / The decoded value equals the input and the textual key is intact.
#[test]
fn allocator_key_mp_round_trip_() {
    let config = mp_config_();
    let mut map = BTreeMap::new();
    map.insert(KeyAlloc::Num(9u16), 1u64);
    map.insert(
        KeyAlloc::Text(abs_str::String::from_str_in("k", Global)),
        2u64,
    );
    let value = AllocKeyedMap::<Global> { map };

    let encoded = encode_all_::<AllocKeyedMap<Global>, _>(MpEncoder::new(
        value.denco_encoder(&config.message),
        config,
    ))
    .expect("MP 编码 allocator key 应成功");
    let decoded = decode_all_::<_, AllocKeyedMap<Global>>(
        MpDecoder::new(
            AllocKeyedMap::<Global>::denco_decoder_in(Global, &mp_config_().message),
            mp_config_(),
        ),
        &encoded,
    )
    .expect("MP 解码 allocator key 应成功");
    // `Global` 不实现 `PartialEq`，这里按 entry 比较而不是整体 `assert_eq!`。
    assert_eq!(decoded.map.len(), 2usize);
    assert_eq!(decoded.map.get(&KeyAlloc::Num(9u16)), Some(&1u64));
    let text = KeyAlloc::Text(abs_str::String::from_str_in("k", Global));
    assert_eq!(decoded.map.get(&text), Some(&2u64));
}

/// 验证自定义 key 可用于 `HashMap`（`Eq + Hash` 约束路径）。
/// Verify the custom key works in `HashMap` (the `Eq + Hash` bound path).
///
/// - 目标 / Goal：`HashMap<Key, u64>` 的 MP 往返成立。
///   / `HashMap<Key, u64>` round-trips through MessagePack.
/// - 手段 / Method：插入数字与字符串 key，做 1 字节窗口编码与解码。
///   / Insert numeric and textual keys, then encode and decode via one-byte windows.
/// - 判定 / Criteria：解码结果与输入相等。
///   / The decoded value equals the input.
#[test]
fn hashmap_custom_key_mp_round_trip_() {
    let config = mp_config_();
    let mut map = HashMap::new();
    map.insert(Key::Num(3u16), 30u64);
    map.insert(
        Key::Text(abs_str::String::from_str_in("name", Global)),
        31u64,
    );
    let value = HashedKeyedMap { map };

    let encoded = encode_all_::<HashedKeyedMap, _>(MpEncoder::new(
        value.denco_encoder(&config.message),
        config,
    ))
    .expect("MP 编码 HashMap 自定义 key 应成功");
    let decoded = decode_all_::<_, HashedKeyedMap>(
        MpDecoder::new(
            HashedKeyedMap::denco_decoder(&mp_config_().message),
            mp_config_(),
        ),
        &encoded,
    )
    .expect("MP 解码 HashMap 自定义 key 应成功");
    assert_eq!(decoded, value);
}

/// 验证 JSON 编码侧对无 tag 联合 key 报 `UnsupportedMapKey`。
/// Verify JSON encoding rejects untagged union keys with `UnsupportedMapKey`.
///
/// - 目标 / Goal：JSON 对象 key 恒为字符串，联合 key 无法无损表达，编码必须报错
///   而不是写出不可解码的 JSON。
///   / JSON object keys are always strings, so a union key cannot be represented
///   losslessly; encoding must fail rather than write undecodable JSON.
/// - 手段 / Method：用 `JsonEncoder` 编码 `KeyedMap`，读取错误种类。
///   / Encode `KeyedMap` with `JsonEncoder` and inspect the error kind.
/// - 判定 / Criteria：错误种类为 `JsonEncodeKind::UnsupportedMapKey`。
///   / The error kind is `JsonEncodeKind::UnsupportedMapKey`.
#[test]
fn json_encode_rejects_union_key_() {
    let config = json_config_();
    let mut map = BTreeMap::new();
    map.insert(Key::Num(7u16), 1u64);
    let value = KeyedMap { map };

    let error = encode_all_::<KeyedMap, _>(JsonEncoder::new(
        value.denco_encoder(&config.message),
        config,
    ))
    .expect_err("JSON 编码联合 key 必须报错");
    assert_eq!(error.kind(), JsonEncodeKind::UnsupportedMapKey);
}

/// 验证 JSON 解码侧对无 tag 联合 key 报 `UnsupportedMapKey`。
/// Verify JSON decoding rejects untagged union keys with `UnsupportedMapKey`.
///
/// - 目标 / Goal：`"7"` 在 JSON 里既可能是整数 7 也可能是字符串 `"7"`，解码不能
///   隐式选择；必须在读到 key 时报错。
///   / `"7"` may be the integer 7 or the string `"7"`, so decoding must not choose
///   implicitly and must fail at the key position.
/// - 手段 / Method：把 `{"map":{"7":1}}` 喂给 `KeyedMap` 的 JSON decoder。
///   / Feed `{"map":{"7":1}}` to the JSON decoder of `KeyedMap`.
/// - 判定 / Criteria：错误种类为 `JsonMessageDecodeKind::UnsupportedMapKey`。
///   / The error kind is `JsonMessageDecodeKind::UnsupportedMapKey`.
#[test]
fn json_decode_rejects_union_key_() {
    let config = json_config_();
    let error = decode_all_::<_, KeyedMap>(
        JsonDecoder::new(KeyedMap::denco_decoder(&config.message), config),
        br#"{"map":{"7":1}}"#,
    )
    .expect_err("JSON 解码联合 key 必须报错");
    assert_eq!(error.kind(), JsonMessageDecodeKind::UnsupportedMapKey);
}

/// 验证内置 String / 整数 key 的语义与 wire 不变。
/// Verify built-in String / integer keys keep their semantics and wire shape.
///
/// - 目标 / Goal：`BTreeMap<u16, u64>` 与 `BTreeMap<String, u64>` 在 JSON 与 MP 下
///   仍可往返（自定义 key 的改动不回归内置 key）。
///   / `BTreeMap<u16, u64>` and `BTreeMap<String, u64>` still round-trip in JSON and
///   MP; the custom-key change does not regress built-in keys.
/// - 手段 / Method：同一 struct 分别走 JSON 与 MP 的 1 字节窗口往返。
///   / Round-trip the same struct through JSON and MP with one-byte windows.
/// - 判定 / Criteria：两次解码结果都等于输入。
///   / Both decoded values equal the input.
#[test]
fn leaf_keys_unchanged_() {
    let mut numbers = BTreeMap::new();
    numbers.insert(7u16, 70u64);
    let mut names = BTreeMap::new();
    names.insert(abs_str::String::from_str_in("x-custom", Global), 71u64);
    let value = LeafKeyedMap { numbers, names };

    let mp_config = mp_config_();
    let mp_bytes = encode_all_::<LeafKeyedMap, _>(MpEncoder::new(
        value.denco_encoder(&mp_config.message),
        mp_config,
    ))
    .expect("内置 key 的 MP 编码应成功");
    let mp_back = decode_all_::<_, LeafKeyedMap>(
        MpDecoder::new(
            LeafKeyedMap::denco_decoder(&mp_config_().message),
            mp_config_(),
        ),
        &mp_bytes,
    )
    .expect("内置 key 的 MP 解码应成功");
    assert_eq!(mp_back, value);

    let json_config = json_config_();
    let json_bytes = encode_all_::<LeafKeyedMap, _>(JsonEncoder::new(
        value.denco_encoder(&json_config.message),
        json_config,
    ))
    .expect("内置 key 的 JSON 编码应成功");
    let json_back = decode_all_::<_, LeafKeyedMap>(
        JsonDecoder::new(
            LeafKeyedMap::denco_decoder(&json_config_().message),
            json_config_(),
        ),
        &json_bytes,
    )
    .expect("内置 key 的 JSON 解码应成功");
    assert_eq!(json_back, value);
}
