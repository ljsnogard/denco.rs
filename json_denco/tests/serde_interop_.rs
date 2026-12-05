//! 条件互操作测试（feature `serde-interop`）：`json_denco` wire 与 `serde_json` 的双向互操作。
//!
//! Conditional interop tests (feature `serde-interop`): bidirectional wire
//! interoperability between `json_denco` and `serde_json`.
//!
//! - 目标 / Goal：在「足够简单的系统」（标量 / String / Option / Vec / 嵌套 struct /
//!   map）范围内，证明 denco 编出的 JSON 能被 `serde_json` 解回等价值、`serde_json`
//!   编出的 JSON 能被 denco 解回等价值，并如实记录差异项。
//!   / Within a "sufficiently simple system" (scalars / String / Option / Vec /
//!   nested structs / maps), prove denco JSON decodes with `serde_json` and vice
//!   versa, and record every divergence truthfully.
//! - 手段 / Method：同一类型同时 derive denco 与 serde；用 1 字节窗口与整块窗口
//!   驱动 denco 产品机，与 `serde_json::to_vec`/`from_slice` 逐字节/按值比较。
//!   / Derive both denco and serde on the same types; drive the denco machines with
//!   1-byte and full windows and compare bytes/values against
//!   `serde_json::to_vec`/`from_slice`.
//! - 判定 / Criteria：兼容路径断言字节相等或值相等；不兼容路径断言实际观察到的
//!   错误，不做猜测。
//!   / Compatible paths assert byte/value equality; incompatible paths assert the
//!   observed errors, never guesses.

//!
//! # 运行方式 / How to run
//!
//! 默认关闭：`serde` 生态语义只在条件互操作测试里验证，常规测试面不依赖它：
//! `cargo test -p json_denco --features serde-interop --test serde_interop_ --offline`
//!
//! 已知缺陷用例标了 `#[ignore]`（文件末尾），修复对应缺陷后移除 ignore。

#![cfg(feature = "serde-interop")]

use std::collections::BTreeMap;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy},
};
use denco_macro::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use serde::{Deserialize, Serialize};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 整块输出窗口的同步编码（对照 wire 用，规避流式窗口边界）。
/// Sync encode with a full output window (for wire comparison; avoids streaming
/// window boundaries).
fn encode_full_<E, T>(encoder: &mut E) -> Vec<u8>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1024usize];
        match machine.feed(&mut tx).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

/// 尝试整块窗口编码，把机器错误原样返回。
/// Try a full-window encode, returning the machine error unchanged.
fn try_encode_full_<E, T>(mut encoder: E) -> Result<Vec<u8>, <E as TrEncoder<T>>::Error>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1024usize];
        match machine.feed(&mut tx)? {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return Ok(out);
            }
        }
    }
}

/// 1 字节输出窗口的同步编码。
/// Sync encode with a 1-byte output window.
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

/// 1 字节输入窗口的同步解码。
/// Sync decode with a 1-byte input window.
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
    decoder
        .try_into_output()
        .map_err(|_| panic!("Success 后必须能取走输出"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 配置
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `OptionRepr::Null`（对齐 serde 的 `None -> null`）。
/// `OptionRepr::Null` (aligned with serde's `None -> null`).
fn json_null_config_() -> JsonFormatConfig {
    JsonFormatConfig::new(MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Null,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 全标量 + String + Option + Vec。
/// All scalars + String + Option + Vec.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
struct Simple {
    u8_f: u8,
    u16_f: u16,
    u32_f: u32,
    u64_f: u64,
    i32_f: i32,
    i64_f: i64,
    f32_f: f32,
    f64_f: f64,
    bool_f: bool,
    text: String,
    opt: Option<u64>,
    items: Vec<u64>,
}

/// 嵌套用户类型 + `Option<用户类型>`。
/// Nested user type + `Option<user type>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
struct Nested {
    inner: Simple,
    opt: Option<Simple>,
}

/// 自由 map。
/// Free map.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
struct MapHolder {
    map: BTreeMap<String, u64>,
}

/// `Vec<用户类型>`。
/// `Vec<user type>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
struct VecHolder {
    items: Vec<Simple>,
}

/// `Vec<u8>`（denco 映射 Bytes）。
/// `Vec<u8>` (denco maps it to Bytes).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
struct BytesHolder {
    data: Vec<u8>,
}

/// `char`。
/// `char`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
struct CharHolder {
    c: char,
}

/// 两种浮点。
/// Both float widths.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
struct FloatPair {
    a: f64,
    b: f32,
}

/// denco 的 enum wire 表示。
/// denco's enum wire representation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
enum Kind {
    Unit,
    Num(u64),
    Pair(u64, bool),
    Named { id: u64, tags: Vec<u64> },
}

/// 字段顺序与 `Simple` 相反的 serde 类型（仅用于构造乱序 map 文本）。
/// A serde-only type whose declaration order is the reverse of `Simple` (used to
/// build a re-ordered map text).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SimpleRev {
    items: Vec<u64>,
    opt: Option<u64>,
    text: String,
    bool_f: bool,
    f64_f: f64,
    f32_f: f32,
    i64_f: i64,
    i32_f: i32,
    u64_f: u64,
    u32_f: u32,
    u16_f: u16,
    u8_f: u8,
}

fn simple_() -> Simple {
    Simple {
        u8_f: 200u8,
        u16_f: 60_000u16,
        u32_f: 4_000_000_000u32,
        u64_f: 9_000_000_000_000_000_000u64,
        i32_f: -123_456i32,
        i64_f: -9_000_000_000_000_000_000i64,
        f32_f: 1.5f32,
        f64_f: 2.25f64,
        bool_f: true,
        // 结尾不是转义字符，1 字节窗口可安全使用。
        // The value does not end with an escape character, so a 1-byte window
        // is safe.
        text: String::from("hi\"\\\n世界"),
        opt: Some(7u64),
        items: vec![1u64, 2u64, 3u64],
    }
}

fn nested_() -> Nested {
    Nested {
        inner: simple_(),
        opt: Some(simple_()),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 兼容路径（可声称 serde 兼容）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证标量 / String / Option / Vec struct 的 JSON wire 与 serde_json 完全一致。
/// Verify the JSON wire of a scalar/String/Option/Vec struct is byte-identical to
/// serde_json.
///
/// - 目标 / Goal：`Simple` 的整块窗口 denco 编码字节等于 `serde_json::to_vec`；
///   双向解码都得到等价值。
///   / Full-window denco bytes for `Simple` equal `serde_json::to_vec`; both
///   directions decode to equal values.
/// - 手段 / Method：同一类型同时 derive denco 与 serde，整块窗口编码后逐字节比较，
///   再做两个方向的反序列化。
///   / Derive both crates on one type, encode with a full window, compare bytes,
///   then deserialize in both directions.
/// - 判定 / Criteria：字节完全相等；`serde_json::from_slice` 与 denco 1 字节窗口
///   解码都得到原值。
///   / Bytes are equal; `serde_json::from_slice` and the denco 1-byte-window
///   decode both return the original value.
#[test]
fn json_struct_wire_matches_serde_() {
    let config = json_null_config_();
    let value = simple_();
    let denco_bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_full_::<_, Simple>(&mut encoder)
    };
    let serde_bytes = serde_json::to_vec(&value).expect("serde_json 编码不应失败");
    assert_eq!(
        String::from_utf8_lossy(&denco_bytes),
        String::from_utf8_lossy(&serde_bytes),
        "denco 与 serde_json 的 JSON 文本必须一致"
    );
    println!("SIMPLE_JSON: {}", String::from_utf8_lossy(&denco_bytes));
    assert_eq!(denco_bytes, serde_bytes, "字段顺序/整数字面量/转义必须一致");

    let from_denco: Simple =
        serde_json::from_slice(&denco_bytes).expect("serde_json 必须能解 denco 的 JSON");
    assert_eq!(from_denco, value);

    let decoded = decode_1byte_::<_, Simple>(
        JsonDecoder::new(Simple::denco_decoder(&config.message), config),
        &serde_bytes,
    )
    .expect("denco 必须能解 serde_json 的 JSON");
    assert_eq!(decoded, value);
}

/// 验证 1 字节窗口的 denco 编码与整块窗口一致，且仍与 serde_json 互通。
/// Verify 1-byte-window denco encoding matches the full-window bytes and still
/// interoperates with serde_json.
///
/// - 目标 / Goal：流式（1 字节窗口）编码不改变 wire；双方仍可互解。
///   / Streaming (1-byte window) encoding does not change the wire; the two
///   sides still interoperate.
/// - 手段 / Method：同一 `Simple` 分别用 1 字节与整块窗口编码，再各自与
///   `serde_json` 互解。
///   / Encode the same `Simple` with 1-byte and full windows, then
///   cross-deserialize with `serde_json`.
/// - 判定 / Criteria：两种窗口字节相等；互解得到原值。
///   / Both windows produce equal bytes; cross-decoding returns the value.
#[test]
fn json_1byte_stream_matches_serde_() {
    let config = json_null_config_();
    let value = simple_();
    let full = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_full_::<_, Simple>(&mut encoder)
    };
    let streamed = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, Simple>(&mut encoder)
    };
    assert_eq!(streamed, full, "1 字节窗口必须产出同一 wire");
    let serde_bytes = serde_json::to_vec(&value).expect("serde_json 编码不应失败");
    assert_eq!(streamed, serde_bytes);
    let decoded = decode_1byte_::<_, Simple>(
        JsonDecoder::new(Simple::denco_decoder(&config.message), config),
        &serde_bytes,
    )
    .expect("1 字节窗口解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证嵌套 struct 与 `Option<用户类型>`（Some/None）的双向互操作。
/// Verify nested structs and `Option<user type>` (Some/None) interoperate.
///
/// - 目标 / Goal：嵌套对象与 `null` 表示在同构 schema 下双向等价。
///   / Nested objects and `null` representations are bidirectionally equivalent
///   under an isomorphic schema.
/// - 手段 / Method：对 `opt = Some(..)` 与 `opt = None` 两个样本做整块窗口编码并
///   与 `serde_json` 互解。
///   / Encode both `opt = Some(..)` and `opt = None` samples with a full window
///   and cross-deserialize with `serde_json`.
/// - 判定 / Criteria：字节相等；双向解码等于原值。
///   / Bytes are equal; both decode directions return the original values.
#[test]
fn json_nested_option_struct_() {
    let config = json_null_config_();
    for value in [
        nested_(),
        Nested {
            inner: simple_(),
            opt: None,
        },
    ] {
        let denco_bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_full_::<_, Nested>(&mut encoder)
        };
        let serde_bytes = serde_json::to_vec(&value).expect("serde_json 编码不应失败");
        assert_eq!(denco_bytes, serde_bytes);
        assert_eq!(
            serde_json::from_slice::<Nested>(&denco_bytes).expect("serde_json 解码"),
            value
        );
        assert_eq!(
            decode_1byte_::<_, Nested>(
                JsonDecoder::new(Nested::denco_decoder(&config.message), config),
                &serde_bytes
            )
            .expect("denco 解码"),
            value
        );
    }
}

/// 验证自由 map 与 `Vec<用户类型>` 的双向互操作。
/// Verify free maps and `Vec<user type>` interoperate.
///
/// - 目标 / Goal：JSON object ↔ `BTreeMap`、JSON array ↔ `Vec<struct>` 双向等价。
///   / JSON objects ↔ `BTreeMap` and JSON arrays ↔ `Vec<struct>` are equivalent in
///   both directions.
/// - 手段 / Method：整块窗口 denco 编码与 `serde_json` 编码逐字节比较，再互解。
///   / Compare full-window denco bytes with `serde_json` byte-for-byte, then
///   cross-decode.
/// - 判定 / Criteria：字节相等；双向解码等于原值。
///   / Bytes are equal; both decode directions return the original values.
#[test]
fn json_map_and_vec_() {
    let config = json_null_config_();
    let map_value = MapHolder {
        map: BTreeMap::from([(String::from("b"), 2u64), (String::from("a"), 1u64)]),
    };
    let map_denco = {
        let generator = map_value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_full_::<_, MapHolder>(&mut encoder)
    };
    let map_serde = serde_json::to_vec(&map_value).expect("serde_json 编码");
    assert_eq!(map_denco, map_serde);
    assert_eq!(
        serde_json::from_slice::<MapHolder>(&map_denco).expect("serde_json 解码"),
        map_value
    );
    assert_eq!(
        decode_1byte_::<_, MapHolder>(
            JsonDecoder::new(MapHolder::denco_decoder(&config.message), config),
            &map_serde
        )
        .expect("denco 解码"),
        map_value
    );

    let vec_value = VecHolder {
        items: vec![simple_(), simple_()],
    };
    let vec_denco = {
        let generator = vec_value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_full_::<_, VecHolder>(&mut encoder)
    };
    let vec_serde = serde_json::to_vec(&vec_value).expect("serde_json 编码");
    assert_eq!(vec_denco, vec_serde);
    assert_eq!(
        serde_json::from_slice::<VecHolder>(&vec_denco).expect("serde_json 解码"),
        vec_value
    );
    assert_eq!(
        decode_1byte_::<_, VecHolder>(
            JsonDecoder::new(VecHolder::denco_decoder(&config.message), config),
            &vec_serde
        )
        .expect("denco 解码"),
        vec_value
    );
}

/// 验证 `Vec<u8>`（denco Bytes）与 serde `Vec<u8>` 在 JSON 下互通。
/// Verify `Vec<u8>` (denco Bytes) interoperates with serde `Vec<u8>` in JSON.
///
/// - 目标 / Goal：JSON 中两者都写成数字数组，故双向兼容。
///   / Both write a number array in JSON, so they are bidirectionally compatible.
/// - 手段 / Method：`BytesHolder` 整块窗口编码与 `serde_json` 比较并互解。
///   / Compare full-window `BytesHolder` bytes with `serde_json` and cross-decode.
/// - 判定 / Criteria：字节相等（`[1,2,255]` 数字数组）；双向解码等于原值。
///   / Bytes are equal (a `[1,2,255]` number array); both directions decode.
#[test]
fn json_vec_u8_matches_serde_() {
    let config = json_null_config_();
    let value = BytesHolder {
        data: vec![1u8, 2u8, 255u8],
    };
    let denco_bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_full_::<_, BytesHolder>(&mut encoder)
    };
    let serde_bytes = serde_json::to_vec(&value).expect("serde_json 编码");
    assert_eq!(denco_bytes, serde_bytes);
    assert_eq!(denco_bytes, br#"{"data":[1,2,255]}"#);
    assert_eq!(
        serde_json::from_slice::<BytesHolder>(&denco_bytes).expect("serde_json 解码"),
        value
    );
    assert_eq!(
        decode_1byte_::<_, BytesHolder>(
            JsonDecoder::new(BytesHolder::denco_decoder(&config.message), config),
            &serde_bytes
        )
        .expect("denco 解码"),
        value
    );
}

/// 验证 `char` 的双向互操作（含需要转义的字符）。
/// Verify `char` interoperability (including characters that need escaping).
///
/// - 目标 / Goal：denco 把 `char` 写成 1 字符 JSON 字符串，与 serde 一致。
///   / denco writes `char` as a one-character JSON string, matching serde.
/// - 手段 / Method：对 `'中'`、`'"'`、`'\n'` 三个值整块窗口编码并互解。
///   / Encode `'中'`, `'"'`, `'\n'` with a full window and cross-decode.
/// - 判定 / Criteria：字节相等；双向解码等于原值。
///   / Bytes are equal; both decode directions return the original char.
#[test]
fn json_char_matches_serde_() {
    let config = json_null_config_();
    for c in ['中', '"', '\n'] {
        let value = CharHolder { c };
        let denco_bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_full_::<_, CharHolder>(&mut encoder)
        };
        let serde_bytes = serde_json::to_vec(&value).expect("serde_json 编码");
        assert_eq!(denco_bytes, serde_bytes, "char {c:?} 的 JSON 文本必须一致");
        assert_eq!(
            serde_json::from_slice::<CharHolder>(&denco_bytes).expect("serde_json 解码"),
            value
        );
        assert_eq!(
            decode_1byte_::<_, CharHolder>(
                JsonDecoder::new(CharHolder::denco_decoder(&config.message), config),
                &serde_bytes
            )
            .expect("denco 解码"),
            value
        );
    }
}

/// 验证字段乱序与未知字段策略的差异。
/// Verify re-ordered fields and the unknown-field policy divergence.
///
/// - 目标 / Goal：`OrderPolicy::Any` 下 denco 与 serde 都接受乱序字段；serde 默认
///   忽略未知字段，而 denco 的 `UnknownPolicy::Error` 报 `UnknownField`。
///   / Under `OrderPolicy::Any` both accept re-ordered fields; serde ignores
///   unknown fields by default while denco's `UnknownPolicy::Error` reports
///   `UnknownField`.
/// - 手段 / Method：用字段顺序相反的 serde 类型构造文本喂给 denco；再在合法文本
///   末尾加未知字段分别解码。
///   / Feed a re-ordered text built by the reversed serde type to denco; append an
///   unknown field and decode on both sides.
/// - 判定 / Criteria：乱序文本两侧都解出等价值；未知字段 serde 成功、denco 报
///   `UnknownField`。
///   / Re-ordered text decodes equally on both sides; the unknown field succeeds
///   on serde and yields `UnknownField` on denco.
#[test]
fn json_field_order_and_unknown_() {
    let config = json_null_config_();
    let value = simple_();
    let rev = SimpleRev {
        items: value.items.clone(),
        opt: value.opt,
        text: value.text.clone(),
        bool_f: value.bool_f,
        f64_f: value.f64_f,
        f32_f: value.f32_f,
        i64_f: value.i64_f,
        i32_f: value.i32_f,
        u64_f: value.u64_f,
        u32_f: value.u32_f,
        u16_f: value.u16_f,
        u8_f: value.u8_f,
    };
    let rev_bytes = serde_json::to_vec(&rev).expect("serde_json 编码");
    let decoded = decode_1byte_::<_, Simple>(
        JsonDecoder::new(Simple::denco_decoder(&config.message), config),
        &rev_bytes,
    )
    .expect("OrderPolicy::Any 必须接受乱序字段");
    assert_eq!(decoded, value);
    assert_eq!(
        serde_json::from_slice::<Simple>(&rev_bytes).expect("serde_json 解码"),
        value
    );

    let mut unknown = serde_json::to_vec(&value).expect("serde_json 编码");
    assert_eq!(unknown.pop(), Some(b'}'));
    unknown.extend_from_slice(b",\"extra\":1}");
    let error = decode_1byte_::<_, Simple>(
        JsonDecoder::new(Simple::denco_decoder(&config.message), config),
        &unknown,
    )
    .expect_err("denco UnknownPolicy::Error 必须拒绝未知字段");
    assert_eq!(
        error.kind(),
        json_denco::message::JsonMessageDecodeKind::Message(
            abs_denco::message::TrMessageError::UnknownField
        )
    );
    assert!(
        serde_json::from_slice::<Simple>(&unknown).is_ok(),
        "serde 默认忽略未知字段"
    );
}

/// 验证整数宽度的严格性差异：双方都做范围检查，且都接受整数字面量给浮点字段。
/// Verify integer-width strictness: both range-check, and both accept an integer
/// literal for a float field.
///
/// - 目标 / Goal：`u8 = 300` 两侧都拒绝；`f64 = 2`（整数文本）两侧都接受。
///   / `u8 = 300` is rejected on both sides; `f64 = 2` (integer text) is accepted
///   on both sides.
/// - 手段 / Method：手工 JSON 文本分别喂给 denco 与 serde_json。
///   / Feed hand-written JSON texts to denco and serde_json.
/// - 判定 / Criteria：越界两侧报错；整数给浮点两侧解出 `2.0`。
///   / Out-of-range errors on both sides; the integer literal decodes to `2.0` on
///   both sides.
#[test]
fn json_integer_strictness_() {
    let config = json_null_config_();
    let out_of_range = br#"{"u8_f":300,"u16_f":60000,"u32_f":4000000000,"u64_f":9000000000000000000,"i32_f":-123456,"i64_f":-9000000000000000000,"f32_f":1.5,"f64_f":2.25,"bool_f":true,"text":"hi","opt":7,"items":[1]}"#;
    assert!(
        decode_1byte_::<_, Simple>(
            JsonDecoder::new(Simple::denco_decoder(&config.message), config),
            out_of_range
        )
        .is_err(),
        "denco 必须拒绝 u8 越界"
    );
    assert!(
        serde_json::from_slice::<Simple>(out_of_range).is_err(),
        "serde_json 必须拒绝 u8 越界"
    );

    let int_for_float = br#"{"u8_f":200,"u16_f":60000,"u32_f":4000000000,"u64_f":9000000000000000000,"i32_f":-123456,"i64_f":-9000000000000000000,"f32_f":1.5,"f64_f":2,"bool_f":true,"text":"hi","opt":7,"items":[1]}"#;
    let denco_value = decode_1byte_::<_, Simple>(
        JsonDecoder::new(Simple::denco_decoder(&config.message), config),
        int_for_float,
    )
    .expect("denco 接受整数文本给浮点字段");
    assert_eq!(denco_value.f64_f, 2.0f64);
    let serde_value: Simple = serde_json::from_slice(int_for_float).expect("serde_json 接受");
    assert_eq!(serde_value.f64_f, 2.0f64);
}

/// 验证浮点文本：常值字节一致，极端量级文本不同但语义互通。
/// Verify float text: common values are byte-identical, extreme magnitudes differ
/// textually yet interoperate semantically.
///
/// - 目标 / Goal：denco 用 Rust `Display`（最短往返、不用指数），`serde_json` 用
///   ryu（必要时指数）；`0.1`/`1.5` 文本一致，`1e300`/`1e-7`/`-0.0` 文本不同但
///   双方都能解回同一 f64。
///   / denco uses Rust `Display` (shortest round-trip, no exponent) while
///   `serde_json` uses ryu (exponent when needed); `0.1`/`1.5` texts match,
///   `1e300`/`1e-7`/`-0.0` texts differ but both sides decode the same f64.
/// - 手段 / Method：对若干 f64 值分别用两侧编码，比较文本，并做双向解码。
///   / Encode several f64 values on both sides, compare texts, cross-decode.
/// - 判定 / Criteria：常值文本相等；极端值文本不同但双向解码得到同一值。
///   / Common values produce equal texts; extreme values differ textually but
///   decode to the same value in both directions.
#[test]
fn json_float_text_and_semantics_() {
    let config = json_null_config_();
    for (a, b) in [
        (0.1f64, 0.1f32),
        (1.5f64, 1.5f32),
        (1e300f64, 1e30f32),
        (1e-7f64, 1e-7f32),
    ] {
        let value = FloatPair { a, b };
        let denco_bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_full_::<_, FloatPair>(&mut encoder)
        };
        let serde_bytes = serde_json::to_vec(&value).expect("serde_json 编码");
        if a == 0.1f64 || a == 1.5f64 {
            assert_eq!(denco_bytes, serde_bytes, "常规浮点文本必须一致");
        }
        // 文本可能不同（指数 vs 展开），但语义必须互通。
        assert_eq!(
            serde_json::from_slice::<FloatPair>(&denco_bytes).expect("serde_json 解 denco"),
            value,
            "serde_json 必须解出同一浮点值"
        );
        assert_eq!(
            decode_1byte_::<_, FloatPair>(
                JsonDecoder::new(FloatPair::denco_decoder(&config.message), config),
                &serde_bytes
            )
            .expect("denco 解 serde_json"),
            value,
            "denco 必须解出同一浮点值"
        );
    }

    // 明确记录文本差异（指数 vs 展开）。
    let extreme = FloatPair {
        a: 1e300f64,
        b: 1e30f32,
    };
    let denco_text = {
        let generator = extreme.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_full_::<_, FloatPair>(&mut encoder)
    };
    let serde_text = serde_json::to_vec(&extreme).expect("serde_json 编码");
    assert_ne!(
        denco_text, serde_text,
        "极端量级文本必然不同（展开 vs 指数）"
    );
    assert!(denco_text.len() > 300usize, "denco 用展开十进制（无指数）");
    println!(
        "FLOAT_EXTREME denco={} serde={}",
        String::from_utf8_lossy(&denco_text),
        String::from_utf8_lossy(&serde_text)
    );
    let serde_text = String::from_utf8_lossy(&serde_text).into_owned();
    assert!(
        serde_text.contains("1e+300") && serde_text.contains("1e+30"),
        "serde_json 用指数文本：{serde_text}"
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 不兼容 / 差异路径（如实记录实际行为）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 enum 表示不兼容：denco 写 `["Variant",payload]`，serde 写外部标签。
/// Verify enum representations are incompatible: denco writes
/// `["Variant",payload]` while serde writes an externally tagged form.
///
/// - 目标 / Goal：记录两侧 enum wire 的确切形状与互解失败事实。
///   / Record the exact enum wire shapes on both sides and the interop failures.
/// - 手段 / Method：对四种 variant 编码观察文本；再把 denco 文本喂给 serde、把
///   serde 文本喂给 denco。
///   / Encode all four variants and observe the text; then feed denco text to
///   serde and serde text to denco.
/// - 判定 / Criteria：denco 文本为 2 元数组；serde 文本为 `"Unit"` /
///   `{"Num":42}` 等；两个方向都失败。
///   / denco text is a two-element array; serde text is `"Unit"` /
///   `{"Num":42}` etc.; both directions fail.
#[test]
fn json_enum_incompatible_() {
    let config = json_null_config_();
    let cases = [
        (Kind::Unit, "[\"Unit\",null]", "\"Unit\""),
        (Kind::Num(42u64), "[\"Num\",42]", "{\"Num\":42}"),
        (
            Kind::Pair(1u64, true),
            "[\"Pair\",[1,true]]",
            "{\"Pair\":[1,true]}",
        ),
        (
            Kind::Named {
                id: 7u64,
                tags: vec![1u64, 2u64],
            },
            "[\"Named\",{\"id\":7,\"tags\":[1,2]}]",
            "{\"Named\":{\"id\":7,\"tags\":[1,2]}}",
        ),
    ];
    for (value, denco_text, serde_text) in cases {
        let denco_bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_full_::<_, Kind>(&mut encoder)
        };
        let serde_bytes = serde_json::to_vec(&value).expect("serde_json 编码");
        println!(
            "ENUM denco={} serde={}",
            String::from_utf8_lossy(&denco_bytes),
            String::from_utf8_lossy(&serde_bytes)
        );
        assert_eq!(String::from_utf8_lossy(&denco_bytes), denco_text);
        assert_eq!(String::from_utf8_lossy(&serde_bytes), serde_text);
        assert!(
            serde_json::from_slice::<Kind>(&denco_bytes).is_err(),
            "serde 不能解 denco 的 enum 数组表示"
        );
        let denco_error = decode_1byte_::<_, Kind>(
            JsonDecoder::new(Kind::denco_decoder(&config.message), config),
            &serde_bytes,
        )
        .expect_err("denco 不能解 serde 的外部标签表示");
        println!("denco enum error kind: {:?}", denco_error.kind());
    }
}

/// 验证 `OptionRepr::Absent` 的对照：serde 可读 denco 的缺省，但 denco 不认
/// serde 的显式 `null`。
/// Verify the `OptionRepr::Absent` contrast: serde can read denco's omitted field,
/// but denco rejects serde's explicit `null`.
///
/// - 目标 / Goal：denco Absent 编码省略 None 字段，serde 把缺失 `Option` 解为
///   `None`（单向兼容）；serde 的 `null` 在 denco Absent 下是语法错误。
///   / denco Absent omits `None` fields and serde decodes the missing `Option` as
///   `None` (one-way compatible); serde's `null` is a syntax error under denco
///   Absent.
/// - 手段 / Method：Absent 配置编码 `opt = None` 的 `Simple`，分别与 serde 互解。
///   / Encode `Simple` with `opt = None` under Absent and cross-decode with serde.
/// - 判定 / Criteria：serde 解得 `None`；denco 解 serde 文本报错（记录 kind）。
///   / serde decodes `None`; denco errors on the serde text (record the kind).
#[test]
fn json_absent_contrast_() {
    let absent = JsonFormatConfig::compact_default();
    let value = Simple {
        opt: None,
        ..simple_()
    };
    let denco_bytes = {
        let generator = value.denco_encoder(&absent.message);
        let mut encoder = JsonEncoder::new(generator, absent);
        encode_full_::<_, Simple>(&mut encoder)
    };
    assert!(
        !String::from_utf8_lossy(&denco_bytes).contains("\"opt\""),
        "Absent 下 None 字段必须省略"
    );
    let from_denco: Simple =
        serde_json::from_slice(&denco_bytes).expect("serde 把缺失 Option 解为 None");
    assert_eq!(from_denco, value);

    let serde_bytes = serde_json::to_vec(&value).expect("serde_json 编码");
    assert!(
        String::from_utf8_lossy(&serde_bytes).contains("\"opt\":null"),
        "serde 的 None 写 null"
    );
    let error = decode_1byte_::<_, Simple>(
        JsonDecoder::new(Simple::denco_decoder(&absent.message), absent),
        &serde_bytes,
    )
    .expect_err("denco Absent 不认显式 null");
    println!("denco absent error kind: {:?}", error.kind());

    // Null 配置可以读 serde 的文本（真正的双向兼容配置）。
    let null_config = json_null_config_();
    let decoded = decode_1byte_::<_, Simple>(
        JsonDecoder::new(Simple::denco_decoder(&null_config.message), null_config),
        &serde_bytes,
    )
    .expect("OptionRepr::Null 下双向兼容");
    assert_eq!(decoded, value);
}

/// 记录流式窗口缺陷：字符串以转义字符结尾时，1 字节窗口编码会丢失最后一个转义。
/// Record a streaming-window defect: a string ending with an escacped character
/// loses the last escape when encoded through a 1-byte window.
///
/// - 目标 / Goal：这是**缺陷证据**（不是期望行为）：整块窗口 wire 正确，1 字节
///   窗口会丢掉字符串末尾转义序列（`StrEncoder` 的 pending 转义在 `Close` 阶段
///   未被冲刷）。
///   / This is **defect evidence** (not expected behavior): the full-window wire is
///   correct while the 1-byte window drops the trailing escape sequence (the
///   `StrEncoder` pending escape is not flushed in the `Close` stage).
/// - 手段 / Method：`text = "abc\n"` 分别用整块与 1 字节窗口编码，再交给
///   `serde_json` 解码。
///   / Encode `text = "abc\n"` with a full and a 1-byte window, then decode with
///   `serde_json`.
/// - 判定 / Criteria：整块窗口正确（文本含 `\n` 转义）；1 字节窗口字节不同且
///   serde 解出的字符串丢掉末尾换行。
///   / The full window is correct (text contains the `\n` escape); the 1-byte
///   window differs and serde decodes a string missing the trailing newline.
// 已知缺陷（2026-12-05 定级，未修复）：JSON 流式窗口在字符串以转义字符
// 结尾时会丢失末尾转义（`json_denco/src/en/str_.rs` 的 `Close` 未冲刷
// pending 转义）。修复后移除 ignore，并把断言改为「整块与 1 字节窗口一致」。
#[test]
#[ignore = "已知缺陷：JSON 流式窗口末尾转义丢失（修复后移除 ignore）"]
fn json_stream_trailing_escape_defect_() {
    let config = json_null_config_();
    let value = Simple {
        text: String::from("abc\n"),
        ..simple_()
    };
    let full = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_full_::<_, Simple>(&mut encoder)
    };
    assert!(
        String::from_utf8_lossy(&full).contains(r#""text":"abc\n""#),
        "整块窗口必须写出换行转义"
    );
    assert_eq!(
        serde_json::from_slice::<Simple>(&full).expect("整块窗口应可解"),
        value
    );

    let streamed = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, Simple>(&mut encoder)
    };
    assert_ne!(streamed, full, "缺陷：1 字节窗口产出不同 wire");
    assert!(
        String::from_utf8_lossy(&streamed).contains(r#""text":"abc""#),
        "缺陷：末尾转义序列被丢弃"
    );
    let decoded: Simple =
        serde_json::from_slice(&streamed).expect("缺陷产物仍是合法 JSON，只是值被截断");
    assert_eq!(decoded.text, "abc", "缺陷：末尾换行丢失");
}

/// 验证 NaN / ±Inf：denco 拒绝编码，serde_json 改写为 `null`。
/// Verify NaN / ±Inf: denco refuses to encode while serde_json rewrites them as
/// `null`.
///
/// - 目标 / Goal：denco 报 `UnsupportedFloat`；`serde_json` 写出 `null`（有损）
///   且自己也无法解回。记录这一差异。
///   / denco reports `UnsupportedFloat`; `serde_json` writes `null` (lossy) and
///   cannot decode it back. Record this divergence.
/// - 手段 / Method：分别编码含 NaN 的 `FloatPair`，再尝试回解 serde 的文本。
///   / Encode a `FloatPair` containing NaN on both sides, then try to decode the
///   serde text.
/// - 判定 / Criteria：denco 返回 `UnsupportedFloat`；serde 文本是 `{"a":null,..}`
///   且回解失败。
///   / denco returns `UnsupportedFloat`; the serde text is `{"a":null,..}` and
///   decoding it back fails.
#[test]
fn json_nan_behavior_() {
    let config = json_null_config_();
    let value = FloatPair {
        a: f64::NAN,
        b: 1.5f32,
    };
    let generator = value.denco_encoder(&config.message);
    let encoder = JsonEncoder::new(generator, config);
    let error = match try_encode_full_::<_, FloatPair>(encoder) {
        Ok(bytes) => panic!("NaN 必须被拒绝，实际写出 {bytes:?}"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), json_denco::JsonEncodeKind::UnsupportedFloat);
    // 差异点：serde_json 把非有限浮点写成 `null`（有损），denco 直接拒绝。
    let serde_bytes = serde_json::to_vec(&value).expect("serde_json 不拒绝 NaN，而是写 null");
    println!("SERDE_NAN_JSON: {}", String::from_utf8_lossy(&serde_bytes));
    assert!(
        String::from_utf8_lossy(&serde_bytes).contains(r#"{"a":null,"b":1.5}"#),
        "serde_json 的 NaN wire 是 null"
    );
    assert!(
        serde_json::from_slice::<FloatPair>(&serde_bytes).is_err(),
        "serde_json 自己也无法把 null 解回 f64"
    );
}
