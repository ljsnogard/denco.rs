//! 条件互操作测试（feature `serde-interop`）：`mp_denco` wire 与 `rmp-serde`（rmp） 的双向互操作。
//!
//! Conditional interop tests (feature `serde-interop`): bidirectional wire
//! interoperability between `mp_denco` and `rmp-serde`（rmp）.
//!
//! - 目标 / Goal：在「足够简单的系统」范围内，验证 denco 的 MP wire 与
//!   `rmp_serde::to_vec`/`to_vec_named` 的双向互操作，并如实记录三种 struct 布局
//!   （Array / MapName / MapTag）与 enum / Bytes / Option 表示等差异。
//!   / Within a "sufficiently simple system", verify bidirectional MP wire
//!   interoperability with `rmp_serde::to_vec`/`to_vec_named`, and record the
//!   differences of the three struct layouts (Array / MapName / MapTag) plus
//!   enum / Bytes / Option representations.
//! - 手段 / Method：同一类型同时 derive denco 与 serde；1 字节窗口与整块窗口驱动
//!   denco 产品机，与 rmp 的通用编码/命名编码逐字节/按值比较；不兼容项手工拼
//!   wire 定位。
//!   / Derive both crates on the same types; drive the denco machines with 1-byte
//!   and full windows; compare bytes/values with rmp's compact and named
//!   encodings; locate incompatibilities with hand-built wire.
//! - 判定 / Criteria：兼容路径断言字节相等或值相等；不兼容路径断言实际观察到的
//!   错误，不做猜测。
//!   / Compatible paths assert byte/value equality; incompatible paths assert the
//!   observed errors, never guesses.

//!
//! # 运行方式 / How to run
//!
//! 默认关闭：`serde` 生态语义只在条件互操作测试里验证，常规测试面不依赖它：
//! `cargo test -p mp_denco --features serde-interop --test serde_interop_ --offline`
//!
//! 已知缺陷修复后保留为常规回归（原先的 `#[ignore]` 已移除），不再有忽略用例。

#![cfg(feature = "serde-interop")]

use std::collections::BTreeMap;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::OptionRepr,
};
use denco_derive::{Decode, Encode};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig, MpMessageDecodeKind, MpVariantRepr};
use serde::{Deserialize, Serialize};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 整块输出窗口的同步编码（对照 wire 用）。
/// Sync encode with a full output window (for wire comparison).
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

/// 十六进制打印（wire 证据用）。
/// Hex formatting (for wire evidence).
fn hex_(bytes: &[u8]) -> String {
    let mut out = String::new();
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
        out.push(' ');
    }
    out
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 配置
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// MP Array 布局默认配置（默认即 `OptionRepr::Null`，对齐 rmp 默认 struct→array
/// 与 `None→nil`）。
/// MP Array layout default config (already `OptionRepr::Null`, aligned with
/// rmp's struct->array and `None->nil`).
fn mp_array_() -> MpFormatConfig {
    MpFormatConfig::array_default()
}

/// MP MapName 布局 + `OptionRepr::Null`（对齐 `rmp_serde::to_vec_named`）。
/// MP MapName layout + `OptionRepr::Null` (aligned with
/// `rmp_serde::to_vec_named`).
fn mp_map_name_() -> MpFormatConfig {
    MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null)
}

/// MP MapTag 布局 + `OptionRepr::Null`（u16 tag key，预期 rmp 不兼容）。
/// MP MapTag layout + `OptionRepr::Null` (u16 tag keys; rmp is expected to be
/// incompatible).
fn mp_map_tag_() -> MpFormatConfig {
    MpFormatConfig::map_tag_default().with_option_repr(OptionRepr::Null)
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

/// `Vec<u8>`（denco 映射 Bytes → MP bin）。
/// `Vec<u8>` (denco maps it to Bytes -> MP bin).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
struct BytesHolder {
    data: Vec<u8>,
}

/// 同一字段用 `serde_bytes` 走 MP bin 的 serde 侧类型。
/// serde-side type whose field uses `serde_bytes` (MP bin).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct BytesSerde {
    #[serde(with = "serde_bytes")]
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

/// denco 的 enum wire 表示（`[u16 variant tag, payload]`）。
/// denco's enum wire representation (`[u16 variant tag, payload]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
enum Kind {
    Unit,
    Num(u64),
    Pair(u64, bool),
    Named { id: u64, tags: Vec<u64> },
}

/// 字段顺序与 `Simple` 相反的 serde 类型（构造乱序名字 map）。
/// A serde-only type whose declaration order is the reverse of `Simple` (builds
/// a re-ordered name map).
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

/// `Simple` 的超集（构造含未知字段的名字 map）。
/// A superset of `Simple` (builds a name map with an unknown field).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SimpleExtra {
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
    extra: u8,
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

/// 手工拼出的 array 布局 `Simple`（全最小表示，MP 规范）。
/// Hand-built array-layout `Simple` (all minimal representations, canonical MP).
fn handcraft_simple_() -> Vec<u8> {
    let mut out = vec![0x9cu8];
    out.extend_from_slice(&[0xcc, 0xc8]); // u8_f = 200
    out.extend_from_slice(&[0xcd, 0xea, 0x60]); // u16_f = 60000
    out.extend_from_slice(&[0xce, 0xee, 0x6b, 0x28, 0x00]); // u32_f
    out.extend_from_slice(&[0xcf, 0x7c, 0xe6, 0x6c, 0x50, 0xe2, 0x84, 0x00, 0x00]); // u64_f
    out.extend_from_slice(&[0xd2, 0xff, 0xfe, 0x1d, 0xc0]); // i32_f
    out.extend_from_slice(&[0xd3, 0x83, 0x19, 0x93, 0xaf, 0x1d, 0x7c, 0x00, 0x00]); // i64_f
    out.extend_from_slice(&[0xca, 0x3f, 0xc0, 0x00, 0x00]); // f32_f = 1.5
    out.extend_from_slice(&[0xcb, 0x40, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]); // f64_f = 2.25
    out.push(0xc3); // bool_f = true
    out.extend_from_slice(&[0xa2, b'h', b'i']); // text = "hi"
    out.push(0x07); // opt = Some(7)
    out.extend_from_slice(&[0x93, 0x01, 0x02, 0x03]); // items = [1,2,3]
    out
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 兼容路径（可声称 serde 兼容）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 Array 布局 + Null 表示与 `rmp_serde::to_vec` 的 wire 双向兼容。
/// Verify Array layout + Null repr is wire-compatible with
/// `rmp_serde::to_vec` in both directions.
///
/// - 目标 / Goal：denco 的 array 布局字节与 rmp 默认 struct→array 编码完全一致；
///   双向解码得到等价值。
///   / denco array-layout bytes equal rmp's default struct->array encoding; both
///   directions decode to equal values.
/// - 手段 / Method：整块/1 字节窗口编码 `Simple`，与 `rmp_serde::to_vec` 比较，
///   再做双向 1 字节窗口解码。
///   / Encode `Simple` with full/1-byte windows, compare with
///   `rmp_serde::to_vec`, then cross-decode with 1-byte windows.
/// - 判定 / Criteria：三种窗口字节相等；双向解码等于原值。
///   / All windowed bytes are equal; cross-decoding returns the original value.
#[test]
fn mp_array_layout_matches_rmp_() {
    let config = mp_array_();
    let value = simple_();
    let full = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Simple>(&mut encoder)
    };
    let streamed = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_1byte_::<_, Simple>(&mut encoder)
    };
    let rmp = rmp_serde::to_vec(&value).expect("rmp 编码不应失败");
    println!("ARRAY denco = {}", hex_(&full));
    println!("ARRAY rmp   = {}", hex_(&rmp));
    assert_eq!(full, rmp, "Array 布局必须与 rmp to_vec 逐字节一致");
    assert_eq!(streamed, rmp, "1 字节窗口必须产出同一 wire");
    assert_eq!(
        rmp_serde::from_slice::<Simple>(&full).expect("rmp 解 denco"),
        value
    );
    assert_eq!(
        decode_1byte_::<_, Simple>(
            MpDecoder::new(Simple::denco_decoder(&config.message), config),
            &rmp
        )
        .expect("denco 解 rmp"),
        value
    );
}

/// 验证 MapName 布局 + Null 表示与 `rmp_serde::to_vec_named` 的 wire 双向兼容。
/// Verify MapName layout + Null repr is wire-compatible with
/// `rmp_serde::to_vec_named` in both directions.
///
/// - 目标 / Goal：denco 的 field-name map 字节与 rmp 命名编码完全一致。
///   / denco's field-name map bytes equal rmp's named encoding.
/// - 手段 / Method：整块窗口编码 `Simple`，与 `to_vec_named` 比较并双向解码。
///   / Encode `Simple` with a full window, compare with `to_vec_named` and
///   cross-decode.
/// - 判定 / Criteria：字节相等；双向解码等于原值。
///   / Bytes are equal; cross-decoding returns the original value.
#[test]
fn mp_map_name_layout_matches_rmp_() {
    let config = mp_map_name_();
    let value = simple_();
    let denco = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Simple>(&mut encoder)
    };
    let rmp = rmp_serde::to_vec_named(&value).expect("rmp 编码不应失败");
    assert_eq!(denco, rmp, "MapName 布局必须与 rmp to_vec_named 逐字节一致");
    assert_eq!(
        rmp_serde::from_slice::<Simple>(&denco).expect("rmp 解 denco"),
        value
    );
    assert_eq!(
        decode_1byte_::<_, Simple>(
            MpDecoder::new(Simple::denco_decoder(&config.message), config),
            &rmp
        )
        .expect("denco 解 rmp"),
        value
    );
}

/// 验证嵌套 struct、`Option<用户类型>`、自由 map、`Vec<用户类型>` 的双向互操作。
/// Verify nested structs, `Option<user type>`, free maps and `Vec<user type>`
/// interoperate in both directions.
///
/// - 目标 / Goal：Array 与 MapName 两种布局下，嵌套/容器形态都与 rmp 一致。
///   / Under both Array and MapName layouts, nested/container shapes match rmp.
/// - 手段 / Method：对 `Nested`（Some/None）、`MapHolder`、`VecHolder` 做整块编码
///   比较与双向解码。
///   / Full-window encode compare and cross-decode for `Nested` (Some/None),
///   `MapHolder` and `VecHolder`.
/// - 判定 / Criteria：字节相等；双向解码等于原值。
///   / Bytes are equal; cross-decoding returns the original values.
#[test]
fn mp_nested_map_vec_() {
    let array = mp_array_();
    let map_name = mp_map_name_();
    for value in [
        nested_(),
        Nested {
            inner: simple_(),
            opt: None,
        },
    ] {
        for config in [array, map_name] {
            let denco = {
                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                encode_full_::<_, Nested>(&mut encoder)
            };
            let rmp = if config.layout == mp_denco::message::MpStructLayout::Array {
                rmp_serde::to_vec(&value)
            } else {
                rmp_serde::to_vec_named(&value)
            }
            .expect("rmp 编码不应失败");
            assert_eq!(denco, rmp, "Nested 在 {:?} 布局下必须一致", config.layout);
            assert_eq!(
                decode_1byte_::<_, Nested>(
                    MpDecoder::new(Nested::denco_decoder(&config.message), config),
                    &rmp
                )
                .expect("denco 解 rmp"),
                value
            );
        }
    }

    let map_value = MapHolder {
        map: BTreeMap::from([(String::from("b"), 2u64), (String::from("a"), 1u64)]),
    };
    let rmp_array = rmp_serde::to_vec(&map_value).expect("rmp 编码");
    let rmp_named = rmp_serde::to_vec_named(&map_value).expect("rmp 编码");
    for (config, rmp) in [(array, rmp_array), (map_name, rmp_named)] {
        let denco = {
            let generator = map_value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_full_::<_, MapHolder>(&mut encoder)
        };
        assert_eq!(
            denco, rmp,
            "自由 map 内层表示与布局无关，外层 struct 跟随 {:?}",
            config.layout
        );
        assert_eq!(
            decode_1byte_::<_, MapHolder>(
                MpDecoder::new(MapHolder::denco_decoder(&config.message), config),
                &rmp
            )
            .expect("denco 解 rmp"),
            map_value
        );
    }

    let vec_value = VecHolder {
        items: vec![simple_(), simple_()],
    };
    let rmp_array = rmp_serde::to_vec(&vec_value).expect("rmp 编码");
    let rmp_named = rmp_serde::to_vec_named(&vec_value).expect("rmp 编码");
    let denco_array = {
        let generator = vec_value.denco_encoder(&array.message);
        let mut encoder = MpEncoder::new(generator, array);
        encode_full_::<_, VecHolder>(&mut encoder)
    };
    let denco_named = {
        let generator = vec_value.denco_encoder(&map_name.message);
        let mut encoder = MpEncoder::new(generator, map_name);
        encode_full_::<_, VecHolder>(&mut encoder)
    };
    assert_eq!(denco_array, rmp_array, "Vec<struct> 在 Array 布局下一致");
    assert_eq!(denco_named, rmp_named, "Vec<struct> 在 MapName 布局下一致");
}

/// 验证 `Vec<u8>` 与 rmp 的 bin / 数字数组的关系。
/// Verify how `Vec<u8>` relates to rmp's bin and number-array encodings.
///
/// - 目标 / Goal：denco `Vec<u8>` 是 MP bin（`0xc4`），与 `serde_bytes` 编码逐字节
///   一致；rmp 默认的 `Vec<u8>` 是数字数组（不兼容 denco 解码）。
///   / denco `Vec<u8>` is MP bin (`0xc4`), byte-identical to `serde_bytes`; rmp's
///   default `Vec<u8>` is a number array (denco cannot decode it).
/// - 手段 / Method：比较 denco / rmp 默认 / rmp `serde_bytes` 三种 wire，并做双向
///   解码。
///   / Compare denco / rmp-default / rmp-`serde_bytes` wires and cross-decode.
/// - 判定 / Criteria：denco 与 `serde_bytes` 字节相等且双向互通；rmp 默认数字
///   数组喂给 denco 报错；denco 的 bin 恰好能被 serde 侧宽松接收（单向）。
///   / denco and `serde_bytes` bytes are equal and interoperate both ways; the
///   rmp default number array errors on denco; denco's bin happens to be accepted
///   leniently by the serde side (one-way).
#[test]
fn mp_vec_u8_bin_() {
    let config = mp_array_();
    let value = BytesHolder {
        data: vec![1u8, 2u8, 255u8],
    };
    let denco = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, BytesHolder>(&mut encoder)
    };
    let serde_bytes = BytesSerde {
        data: vec![1u8, 2u8, 255u8],
    };
    let rmp_bytes = rmp_serde::to_vec(&serde_bytes).expect("rmp 编码");
    let rmp_default = rmp_serde::to_vec(&value).expect("rmp 编码");
    println!("BYTES denco      = {}", hex_(&denco));
    println!("BYTES rmp default= {}", hex_(&rmp_default));
    println!("BYTES rmp bytes  = {}", hex_(&rmp_bytes));
    assert_eq!(denco, rmp_bytes, "denco Bytes 与 serde_bytes 的 bin 一致");
    assert_eq!(
        denco,
        vec![0x91u8, 0xc4, 0x03, 1u8, 2u8, 255u8],
        "denco 写 bin8 + payload"
    );
    assert_eq!(
        rmp_serde::from_slice::<BytesSerde>(&denco).expect("serde_bytes 解 denco 的 bin"),
        serde_bytes
    );
    assert_eq!(
        decode_1byte_::<_, BytesHolder>(
            MpDecoder::new(BytesHolder::denco_decoder(&config.message), config),
            &rmp_bytes
        )
        .expect("denco 解 serde_bytes 的 bin"),
        value
    );

    // rmp 默认把 Vec<u8> 写成数字数组，denco 期待 bin → 不兼容。
    assert_ne!(rmp_default, denco, "rmp 默认 Vec<u8> 是数字数组");
    let error = decode_1byte_::<_, BytesHolder>(
        MpDecoder::new(BytesHolder::denco_decoder(&config.message), config),
        &rmp_default,
    )
    .expect_err("denco 不能读数字数组作为 Bytes");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(mp_denco::MpDecodeKind::InvalidTag)
    );

    // 反向：denco 的 bin 会被 serde 默认 Vec<u8> 宽松接收（rmp 反序列化器行为）。
    let lenient: BytesHolder = rmp_serde::from_slice(&denco).expect("rmp 把 bin 宽松解成 Vec<u8>");
    assert_eq!(lenient, value);
}

/// 验证 `char` 与浮点（含 NaN / ±Inf）的 wire 与 rmp 一致。
/// Verify `char` and floats (including NaN / ±Inf) match rmp on the wire.
///
/// - 目标 / Goal：char 写 MP str；f32/f64 分别写 `0xca`/`0xcb`；NaN 位模式一致。
///   / char writes an MP str; f32/f64 write `0xca`/`0xcb`; NaN bit patterns
///   match.
/// - 手段 / Method：逐值比较 denco / rmp 字节，并做双向解码（NaN 用 `is_nan`）。
///   / Compare denco / rmp bytes per value and cross-decode (NaN via `is_nan`).
/// - 判定 / Criteria：char 与有限/极端浮点字节完全一致；NaN 字节一致且两侧都
///   解出 NaN。
///   / char and finite/extreme floats are byte-identical; NaN bytes match and
///   both sides decode NaN.
#[test]
fn mp_char_and_float_wire_() {
    let config = mp_array_();
    for c in ['中', '"', '\n'] {
        let value = CharHolder { c };
        let denco = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_full_::<_, CharHolder>(&mut encoder)
        };
        let rmp = rmp_serde::to_vec(&value).expect("rmp 编码");
        assert_eq!(denco, rmp, "char {c:?} 的 MP wire 必须一致");
        assert_eq!(
            decode_1byte_::<_, CharHolder>(
                MpDecoder::new(CharHolder::denco_decoder(&config.message), config),
                &rmp
            )
            .expect("denco 解 rmp"),
            value
        );
    }
    for value in [
        FloatPair {
            a: 1.5f64,
            b: 1.5f32,
        },
        FloatPair {
            a: 1e300f64,
            b: 1e30f32,
        },
    ] {
        let denco = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_full_::<_, FloatPair>(&mut encoder)
        };
        let rmp = rmp_serde::to_vec(&value).expect("rmp 编码");
        assert_eq!(denco, rmp, "浮点 wire 必须一致（无文本格式问题）");
        assert_eq!(
            decode_1byte_::<_, FloatPair>(
                MpDecoder::new(FloatPair::denco_decoder(&config.message), config),
                &rmp
            )
            .expect("denco 解 rmp"),
            value
        );
    }

    let nan = FloatPair {
        a: f64::NAN,
        b: f32::NAN,
    };
    let denco = {
        let generator = nan.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, FloatPair>(&mut encoder)
    };
    let rmp = rmp_serde::to_vec(&nan).expect("rmp 编码");
    assert_eq!(denco, rmp, "NaN 位模式必须一致");
    let decoded = decode_1byte_::<_, FloatPair>(
        MpDecoder::new(FloatPair::denco_decoder(&config.message), config),
        &rmp,
    )
    .expect("denco 解 rmp 的 NaN");
    assert!(decoded.a.is_nan() && decoded.b.is_nan());
    let decoded = rmp_serde::from_slice::<FloatPair>(&denco).expect("rmp 解 denco 的 NaN");
    assert!(decoded.a.is_nan() && decoded.b.is_nan());
}

/// 验证最小宽度整数：两侧都写 MP 最小表示，字节完全一致。
/// Verify minimal-width integers: both sides write minimal MP representations and
/// bytes are identical.
///
/// - 目标 / Goal：小值（fixint/uint8）与各种宽度整数取最小表示，正好与 rmp 相同。
///   / Small values (fixint/uint8) and all integer widths use minimal
///   representations, matching rmp exactly.
/// - 手段 / Method：用一组小值 `Simple` 比较 denco / rmp 字节并双向解码。
///   / Compare denco / rmp bytes for a small-valued `Simple` and cross-decode.
/// - 判定 / Criteria：字节相等；双向解码等于原值。
///   / Bytes are equal; cross-decoding returns the original value.
#[test]
fn mp_minimal_int_wire_() {
    let config = mp_array_();
    let value = Simple {
        u8_f: 1u8,
        u16_f: 2u16,
        u32_f: 3u32,
        u64_f: 4u64,
        i32_f: -1i32,
        i64_f: -2i64,
        ..simple_()
    };
    let denco = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Simple>(&mut encoder)
    };
    let rmp = rmp_serde::to_vec(&value).expect("rmp 编码");
    assert_eq!(denco, rmp, "小整数的最小表示必须一致");
    assert_eq!(
        decode_1byte_::<_, Simple>(
            MpDecoder::new(Simple::denco_decoder(&config.message), config),
            &rmp
        )
        .expect("denco 解 rmp"),
        value
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 不兼容 / 差异路径（如实记录实际行为）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 enum 表示不兼容：denco 写 `[u16 tag, payload]`，rmp 写 `{name: payload}`。
/// Verify enum representations are incompatible: denco writes
/// `[u16 tag, payload]` while rmp writes `{name: payload}`.
///
/// - 目标 / Goal：记录两种 enum wire 形状与双向互解失败事实。
///   / Record both enum wire shapes and the bidirectional interop failures.
/// - 手段 / Method：编码四种 variant，打印字节；把 denco 字节喂给 rmp、把 rmp 字节
///   喂给 denco。
///   / Encode all four variants and print bytes; feed denco bytes to rmp and rmp
///   bytes to denco.
/// - 判定 / Criteria：denco 以 fixarray(2) 开始，rmp 以 fixmap(1)+variant 名开始；
///   两个方向都失败。
///   / denco starts with fixarray(2); rmp starts with fixmap(1)+variant name; both
///   directions fail.
#[test]
fn mp_enum_incompatible_() {
    let config = mp_array_();
    for value in [
        Kind::Unit,
        Kind::Num(42u64),
        Kind::Pair(1u64, true),
        Kind::Named {
            id: 7u64,
            tags: vec![1u64, 2u64],
        },
    ] {
        let denco = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_full_::<_, Kind>(&mut encoder)
        };
        let rmp = rmp_serde::to_vec(&value).expect("rmp 编码");
        let rmp_named = rmp_serde::to_vec_named(&value).expect("rmp 编码");
        println!(
            "ENUM {value:?}: denco={} rmp={} rmp_named={}",
            hex_(&denco),
            hex_(&rmp),
            hex_(&rmp_named)
        );
        assert_eq!(denco[0], 0x92u8, "denco enum 是 2 元数组");
        assert_eq!(denco[1], 0xcdu8, "denco variant tag 是固定宽度 u16（0xcd）");
        // rmp/serde 外部标签：unit variant 写成裸 variant 名字符串，其余写成单键
        // map `{variant: payload}`。
        assert!(
            rmp[0] == 0x81u8 || (0xa0u8..=0xbfu8).contains(&rmp[0]),
            "rmp enum 是单键 map 或裸 variant 名字符串"
        );
        let error =
            rmp_serde::from_slice::<Kind>(&denco).expect_err("rmp 不能解 denco 的 enum 数组表示");
        println!("rmp error: {error:?}");
        let error = decode_1byte_::<_, Kind>(
            MpDecoder::new(Kind::denco_decoder(&config.message), config),
            &rmp,
        )
        .expect_err("denco 不能解 rmp 的名字 map 表示");
        assert_eq!(
            error.kind(),
            MpMessageDecodeKind::Token(mp_denco::MpDecodeKind::InvalidTag)
        );
    }
}

/// 验证 MapTag 布局不兼容：u16 tag key 的 map 无法与 rmp 互通。
/// Verify the MapTag layout is incompatible: a map with u16 tag keys does not
/// interoperate with rmp.
///
/// - 目标 / Goal：记录 MapTag wire（fixmap + `0xcd` u16 key）与两个方向的失败。
///   / Record the MapTag wire (fixmap + `0xcd` u16 keys) and the failures in both
///   directions.
/// - 手段 / Method：编码 `Simple`（MapTag），与 rmp 解；再把 rmp 的命名/位置字节
///   喂给 MapTag parser。
///   / Encode `Simple` with MapTag and feed it to rmp; feed rmp's named/array
///   bytes to the MapTag parser.
/// - 判定 / Criteria：wire 以 `0x8c 0xcd` 开始；rmp 解失败；denco MapTag 解 rmp
///   的两种编码都失败。
///   / The wire starts with `0x8c 0xcd`; rmp fails to decode; the MapTag parser
///   fails on both rmp encodings.
#[test]
fn mp_map_tag_incompatible_() {
    let config = mp_map_tag_();
    let value = simple_();
    let denco = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Simple>(&mut encoder)
    };
    println!("MAPTAG denco = {}", hex_(&denco));
    assert_eq!(&denco[..2], &[0x8cu8, 0xcdu8]);
    // 第一个字段名 `u8_f` 的 FNV u16 tag = 0x4239（schema 算法），随后是 u8=200。
    assert_eq!(&denco[2..6], &[0x42u8, 0x39, 0xcc, 0xc8]);

    let error =
        rmp_serde::from_slice::<Simple>(&denco).expect_err("rmp 不能把 u16 tag key 当作字段名");
    println!("rmp from maptag error: {error:?}");

    let rmp_named = rmp_serde::to_vec_named(&value).expect("rmp 编码");
    let error = decode_1byte_::<_, Simple>(
        MpDecoder::new(Simple::denco_decoder(&config.message), config),
        &rmp_named,
    )
    .expect_err("MapTag 不能读名字 map");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(mp_denco::MpDecodeKind::InvalidTag)
    );

    let rmp_array = rmp_serde::to_vec(&value).expect("rmp 编码");
    let error = decode_1byte_::<_, Simple>(
        MpDecoder::new(Simple::denco_decoder(&config.message), config),
        &rmp_array,
    )
    .expect_err("MapTag 不能读位置数组");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(mp_denco::MpDecodeKind::InvalidTag)
    );
}

/// 验证 `OptionRepr` 的既有差异（MapName+Absent）与 Array 默认配置的 nil 占位。
/// Verify the recorded `OptionRepr` divergence (MapName+Absent) and the Array
/// default nil placeholder.
///
/// - 目标 / Goal：MapName+Absent 省略 `None` 是**既有差异而非缺陷**：serde 仍可解
///   （缺失 Option→None），denco 不认显式 nil；Array 布局默认配置的
///   `option_repr` 必须是 `Null`（设计文档「MP Array = Fixed + Null」），`None`
///   写 nil 占位，denco 自解往返、与 rmp 的 array wire 双向一致。
///   / MapName+Absent omitting `None` is a **recorded divergence, not a defect**:
///   serde still decodes it (missing Option -> `None`) while denco rejects an
///   explicit nil. The Array default config must use `Null` (per the design doc
///   "MP Array = Fixed + Null"), `None` writes a nil placeholder, and denco
///   round-trips / interoperates with rmp's array wire in both directions.
/// - 手段 / Method：先对 None 值用 MapName+Absent 编码、分别用 rmp/denco 解码；
///   再用 Array 默认配置对 None/Some 两个样本整块编码，与 `rmp_serde::to_vec`
///   逐字节比较并双向 1 字节窗口解码。
///   / Encode a `None` value under MapName+Absent and decode with rmp/denco; then
///   encode `None`/`Some` samples with the Array default, compare byte-wise with
///   `rmp_serde::to_vec` and cross-decode through 1-byte windows.
/// - 判定 / Criteria：MapName+Absent → serde Ok(None)；显式 nil → denco 报
///   `InvalidTag`；Array 默认 → `option_repr == Null`、opt 位置在 None 样本写
///   `0xc0`、在 Some 样本写正常值，None/Some 两条 wire 都与 rmp 逐字节一致且
///   双向解码等于原值（MapName+Absent 差异记录保留）。
///   / MapName+Absent -> serde Ok(None); explicit nil -> denco `InvalidTag`; Array
///   default -> `option_repr == Null`, the `opt` position holds `0xc0` for the
///   `None` sample and a normal value for the `Some` sample, both wires match rmp
///   byte-wise and cross-decode to the original values (the MapName+Absent
///   divergence record is kept).
#[test]
fn mp_option_repr_divergence_() {
    let value = Simple {
        opt: None,
        ..simple_()
    };
    let absent_map = MpFormatConfig::map_name_default();
    assert_eq!(absent_map.message.option_repr, OptionRepr::Absent);
    let denco_absent_map = {
        let generator = value.denco_encoder(&absent_map.message);
        let mut encoder = MpEncoder::new(generator, absent_map);
        encode_full_::<_, Simple>(&mut encoder)
    };
    let from_denco: Simple =
        rmp_serde::from_slice(&denco_absent_map).expect("serde 把缺失 Option 解为 None");
    assert_eq!(from_denco, value);

    let rmp_named = rmp_serde::to_vec_named(&value).expect("rmp 编码");
    let error = decode_1byte_::<_, Simple>(
        MpDecoder::new(Simple::denco_decoder(&absent_map.message), absent_map),
        &rmp_named,
    )
    .expect_err("MapName+Absent 不认显式 nil");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(mp_denco::MpDecodeKind::InvalidTag)
    );

    // Array 布局默认配置：`None` 必须显式写 nil 占位（0xc0），与 rmp 一致。
    let array = MpFormatConfig::array_default();
    assert_eq!(
        array.message.option_repr,
        OptionRepr::Null,
        "Array 默认配置必须是 Null（Fixed + Null）"
    );
    let none_sample = Simple {
        opt: None,
        ..simple_()
    };
    let some_sample = simple_();
    let encode_array = |sample: &Simple| -> Vec<u8> {
        let generator = sample.denco_encoder(&array.message);
        let mut encoder = MpEncoder::new(generator, array);
        encode_full_::<_, Simple>(&mut encoder)
    };
    let none_wire = encode_array(&none_sample);
    let some_wire = encode_array(&some_sample);
    // 两个样本只差 `opt` 一个字段（`None`=nil 1 字节、`Some(7)`=fixint 1 字节），
    // 因此 wire 等长且只有一个字节不同——该位置就是 `opt` 的 nil 占位。
    let diff_positions: Vec<usize> = (0usize..none_wire.len())
        .filter(|index| none_wire[*index] != some_wire[*index])
        .collect();
    assert_eq!(
        diff_positions.len(),
        1usize,
        "None/Some 样本只应差 opt 一个字节"
    );
    let opt_position = diff_positions[0];
    assert_eq!(none_wire[opt_position], 0xc0u8, "None 必须写 nil 占位");
    assert_eq!(some_wire[opt_position], 0x07u8, "Some(7) 必须写 fixint 7");
    for sample in [none_sample, some_sample] {
        let denco = encode_array(&sample);
        let rmp = rmp_serde::to_vec(&sample).expect("rmp 编码不应失败");
        assert_eq!(denco, rmp, "Array 默认配置必须与 rmp to_vec 逐字节一致");
        assert_eq!(
            rmp_serde::from_slice::<Simple>(&denco).expect("serde 解 denco 的 array wire"),
            sample
        );
        assert_eq!(
            decode_1byte_::<_, Simple>(
                MpDecoder::new(Simple::denco_decoder(&array.message), array),
                &rmp
            )
            .expect("denco 解 rmp 的 array wire"),
            sample
        );
    }
}

/// 验证整数/浮点宽度的宽松性：两侧都接受「窄表示装宽目标」，都拒绝越界。
/// Verify integer/float width leniency: both sides accept a narrower
/// representation for a wider target and reject out-of-range values.
///
/// - 目标 / Goal：denco 的 MP 叶子解码按目标范围/float 提升而非 wire tag 严格匹配，
///   与 rmp 的宽松策略一致；越界两侧都报错。
///   / denco's MP leaf decoding is target-range/float-promotion based rather than
///   strict on the wire tag, matching rmp's leniency; out-of-range values error
///   on both sides.
/// - 手段 / Method：在手工 array wire 上把 f64 槽写成 f32、f32 槽写成 f64、u8 槽
///   写成 uint16（200 与 300），分别用两侧解码。
///   / On hand-built array wire, write the f64 slot as f32, the f32 slot as f64
///   and the u8 slot as uint16 (200 and 300), then decode on both sides.
/// - 判定 / Criteria：可容纳/可提升的情形两侧都成功且值相等；越界情形两侧都失败。
///   / Fitting/promotable cases succeed on both sides with equal values;
///   out-of-range cases fail on both sides.
#[test]
fn mp_width_leniency_() {
    let config = mp_array_();
    let base = handcraft_simple_();
    assert_eq!(
        rmp_serde::from_slice::<Simple>(&base).expect("rmp 解手工 wire"),
        decode_1byte_::<_, Simple>(
            MpDecoder::new(Simple::denco_decoder(&config.message), config),
            &base
        )
        .expect("denco 解手工 wire")
    );

    // (a) f64 槽写成 f32(2.25)：目标 f64，f32 可精确提升。
    let mut f64_as_f32 = base.clone();
    let f64_start = 1usize + 2 + 3 + 5 + 9 + 5 + 9 + 5;
    f64_as_f32.splice(
        f64_start..f64_start + 9usize,
        [0xca, 0x40, 0x10, 0x00, 0x00],
    );
    assert_eq!(
        rmp_serde::from_slice::<Simple>(&f64_as_f32)
            .expect("rmp 提升 f32→f64")
            .f64_f,
        2.25f64
    );
    assert_eq!(
        decode_1byte_::<_, Simple>(
            MpDecoder::new(Simple::denco_decoder(&config.message), config),
            &f64_as_f32
        )
        .expect("denco 提升 f32→f64")
        .f64_f,
        2.25f64
    );

    // (b) f32 槽写成 f64(1.5)：目标 f32，值可精确收窄。
    let mut f32_as_f64 = base.clone();
    let f32_start = 1usize + 2 + 3 + 5 + 9 + 5 + 9;
    f32_as_f64.splice(
        f32_start..f32_start + 5usize,
        [0xcb, 0x3f, 0xf8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    );
    assert_eq!(
        rmp_serde::from_slice::<Simple>(&f32_as_f64)
            .expect("rmp 收窄 f64→f32")
            .f32_f,
        1.5f32
    );
    assert_eq!(
        decode_1byte_::<_, Simple>(
            MpDecoder::new(Simple::denco_decoder(&config.message), config),
            &f32_as_f64
        )
        .expect("denco 收窄 f64→f32")
        .f32_f,
        1.5f32
    );

    // (c) u8 槽写成 uint16(200)：值在范围内，两侧都接受非最小表示。
    let mut u8_wide = base.clone();
    u8_wide.splice(1usize..3usize, [0xcd, 0x00, 0xc8]);
    assert_eq!(
        rmp_serde::from_slice::<Simple>(&u8_wide)
            .expect("rmp 接受非最小整数")
            .u8_f,
        200u8
    );
    assert_eq!(
        decode_1byte_::<_, Simple>(
            MpDecoder::new(Simple::denco_decoder(&config.message), config),
            &u8_wide
        )
        .expect("denco 接受非最小整数")
        .u8_f,
        200u8
    );

    // (d) u8 槽写成 uint16(300)：越界，两侧都拒绝。
    let mut u8_oob = base;
    u8_oob.splice(1usize..3usize, [0xcd, 0x01, 0x2c]);
    assert!(
        rmp_serde::from_slice::<Simple>(&u8_oob).is_err(),
        "rmp 拒绝 u8 越界"
    );
    let error = decode_1byte_::<_, Simple>(
        MpDecoder::new(Simple::denco_decoder(&config.message), config),
        &u8_oob,
    )
    .expect_err("denco 拒绝 u8 越界");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(mp_denco::MpDecodeKind::OutOfRange)
    );
}

/// 验证字段顺序与未知字段策略的差异（MapName 布局）。
/// Verify field-order and unknown-field policy divergences (MapName layout).
///
/// - 目标 / Goal：`OrderPolicy::Any` 下 denco 接受 rmp 名字 map 的任意字段顺序；
///   serde 忽略未知字段，denco 的 `UnknownPolicy::Error` 报 `UnknownField`。
///   / Under `OrderPolicy::Any` denco accepts any field order in rmp's name map;
///   serde ignores unknown fields while denco's `UnknownPolicy::Error` reports
///   `UnknownField`.
/// - 手段 / Method：用字段顺序相反的 serde 类型与超集 serde 类型生成 rmp 命名
///   wire，分别喂给 denco。
///   / Generate rmp named wire from a reversed-order serde type and a superset
///   serde type, then feed both to denco.
/// - 判定 / Criteria：乱序 wire 解出等价值；未知字段 denco 报 `UnknownField`、
///   serde 成功。
///   / The re-ordered wire decodes equally; the unknown field yields
///   `UnknownField` on denco and succeeds on serde.
#[test]
fn mp_field_order_and_unknown_() {
    let config = mp_map_name_();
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
    let rev_bytes = rmp_serde::to_vec_named(&rev).expect("rmp 编码");
    assert_eq!(
        decode_1byte_::<_, Simple>(
            MpDecoder::new(Simple::denco_decoder(&config.message), config),
            &rev_bytes
        )
        .expect("OrderPolicy::Any 必须接受乱序字段"),
        value
    );

    let extra = SimpleExtra {
        u8_f: value.u8_f,
        u16_f: value.u16_f,
        u32_f: value.u32_f,
        u64_f: value.u64_f,
        i32_f: value.i32_f,
        i64_f: value.i64_f,
        f32_f: value.f32_f,
        f64_f: value.f64_f,
        bool_f: value.bool_f,
        text: value.text.clone(),
        opt: value.opt,
        items: value.items.clone(),
        extra: 9u8,
    };
    let extra_bytes = rmp_serde::to_vec_named(&extra).expect("rmp 编码");
    assert!(
        rmp_serde::from_slice::<Simple>(&extra_bytes).is_ok(),
        "serde 默认忽略未知字段"
    );
    let error = decode_1byte_::<_, Simple>(
        MpDecoder::new(Simple::denco_decoder(&config.message), config),
        &extra_bytes,
    )
    .expect_err("denco UnknownPolicy::Error 必须拒绝未知字段");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Message(abs_denco::message::TrMessageError::UnknownField)
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// MP 无 Tag variant 兼容表示（MpVariantRepr）与 rmp-serde 的语义互解
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Named` variant 的 payload（serde 侧对照类型，字段顺序与 denco 一致）。
/// The `Named` variant payload (serde-side counterpart with the same field
/// order as denco).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct NamedPayload {
    id: u64,
    tags: Vec<u64>,
}

/// 带显式整数索引的 enum（`IndexMin` 互操作测试用）。
/// An enum with explicit integer indices (for the `IndexMin` interop tests).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Encode, Decode)]
enum IndexedKind {
    #[denco(tag = 0)]
    Unit,
    #[denco(tag = 1)]
    Num(u64),
    #[denco(tag = 2)]
    Pair(u64, bool),
    #[denco(tag = 3)]
    Named { id: u64, tags: Vec<u64> },
}

fn indexed_named_() -> IndexedKind {
    IndexedKind::Named {
        id: 7u64,
        tags: vec![1u64, 2u64],
    }
}

fn named_payload_() -> NamedPayload {
    NamedPayload {
        id: 7u64,
        tags: vec![1u64, 2u64],
    }
}

/// 验证 `array_compat()`（Array + Null + NameArray）与 rmp 元组表示双向互解。
/// Verify `array_compat()` (Array + Null + NameArray) interoperates with rmp
/// tuple representations in both directions.
///
/// - 目标 / Goal：`NameArray` 的 enum wire 就是 `(String, payload)` 元组；rmp
///   对同名元组的编码逐字节一致，双向解码得到等价值。这是「语义互解」的最低
///   成本路径（rmp 原生 enum 是 `{name: [payload]}`，形状不同）。
///   / The `NameArray` enum wire is exactly a `(String, payload)` tuple; rmp's
///   encoding of the same tuple is byte-identical and both directions decode to
///   equal values. This is the cheapest "semantic interop" path (rmp's native
///   enum is `{name: [payload]}`, a different shape).
/// - 手段 / Method：用派生 enum `Kind` 的四个 variant，分别与 rmp 的同类元组
///   （unit 用 `()`、tuple variant 用嵌套元组）比较字节并交叉解码。
///   / For all four variants of the derived `Kind`, compare bytes with the
///   matching rmp tuple (unit uses `()`, tuple variants use nested tuples) and
///   cross-decode.
/// - 判定 / Criteria：denco 字节 == rmp 元组字节；denco 解 rmp 字节、rmp 解
///   denco 字节都得到等价值。
///   / denco bytes == rmp tuple bytes; denco decodes rmp bytes and rmp decodes
///   denco bytes to equal values.
#[test]
fn mp_name_array_compat_rmp_tuple_() {
    let config = MpFormatConfig::array_compat();
    let cases: Vec<(Kind, Vec<u8>)> = vec![
        (
            Kind::Unit,
            rmp_serde::to_vec(&("Unit", ())).expect("rmp 编码"),
        ),
        (
            Kind::Num(42u64),
            rmp_serde::to_vec(&("Num", 42u64)).expect("rmp 编码"),
        ),
        (
            Kind::Pair(1u64, true),
            rmp_serde::to_vec(&("Pair", (1u64, true))).expect("rmp 编码"),
        ),
        (
            Kind::Named {
                id: 7u64,
                tags: vec![1u64, 2u64],
            },
            rmp_serde::to_vec(&("Named", (7u64, vec![1u64, 2u64]))).expect("rmp 编码"),
        ),
    ];
    for (value, rmp_bytes) in cases {
        let denco_bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_full_::<_, Kind>(&mut encoder)
        };
        println!(
            "NAMEARRAY {:?}: {} / rmp {}",
            value,
            hex_(&denco_bytes),
            hex_(&rmp_bytes)
        );
        assert_eq!(
            denco_bytes, rmp_bytes,
            "NameArray 必须与 rmp 元组逐字节一致"
        );

        let decoded = decode_1byte_::<_, Kind>(
            MpDecoder::new(Kind::denco_decoder(&config.message), config),
            &rmp_bytes,
        )
        .expect("denco 必须能解 rmp 元组");
        assert_eq!(decoded, value);
    }

    // rmp 侧按语义把 denco 字节解成元组。
    // rmp decodes denco bytes into tuples semantically.
    let unit_bytes = {
        let generator = Kind::Unit.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Kind>(&mut encoder)
    };
    let unit: (String, ()) = rmp_serde::from_slice(&unit_bytes).expect("rmp 解 unit 元组");
    assert_eq!(unit, (String::from("Unit"), ()));

    let num_bytes = {
        let generator = Kind::Num(42u64).denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Kind>(&mut encoder)
    };
    let num: (String, u64) = rmp_serde::from_slice(&num_bytes).expect("rmp 解 newtype 元组");
    assert_eq!(num, (String::from("Num"), 42u64));
}

/// 验证 `map_name_compat()`（MapName + Null + NameArray）与 rmp `to_vec_named`
/// 的 struct-variant payload 互解。
/// Verify `map_name_compat()` (MapName + Null + NameArray) interoperates with
/// rmp `to_vec_named` for a struct-variant payload.
///
/// - 目标 / Goal：`MapName` 布局下 struct variant 的 payload 是名字 map
///   `{"id":7,"tags":[1,2]}`，与 rmp `to_vec_named` 对同名 serde struct 的编码
///   逐字节一致。
///   / Under the `MapName` layout a struct variant's payload is a name map
///   `{"id":7,"tags":[1,2]}`, byte-identical to rmp `to_vec_named` of a serde
///   struct with the same fields.
/// - 手段 / Method：分别用 denco `map_name_compat()` 与 rmp
///   `to_vec_named(&("Named", NamedPayload))` 编码同一个值并双向解码。
///   / Encode the same value with denco `map_name_compat()` and rmp
///   `to_vec_named(&("Named", NamedPayload))`, then cross-decode.
/// - 判定 / Criteria：字节一致；双向解码得到等价值。
///   / Bytes are equal; both directions decode to equal values.
#[test]
fn mp_map_name_compat_rmp_named_() {
    let config = MpFormatConfig::map_name_compat();
    let value = Kind::Named {
        id: 7u64,
        tags: vec![1u64, 2u64],
    };
    let denco_bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Kind>(&mut encoder)
    };
    let rmp_bytes = rmp_serde::to_vec_named(&("Named", named_payload_())).expect("rmp 命名编码");
    println!(
        "MAPNAME-COMPAT Named: {} / rmp {}",
        hex_(&denco_bytes),
        hex_(&rmp_bytes)
    );
    assert_eq!(
        denco_bytes, rmp_bytes,
        "MapName + NameArray 必须与 rmp to_vec_named 逐字节一致"
    );

    let rmp_value: (String, NamedPayload) =
        rmp_serde::from_slice(&denco_bytes).expect("rmp 解名字 map payload");
    assert_eq!(rmp_value, (String::from("Named"), named_payload_()));

    let decoded = decode_1byte_::<_, Kind>(
        MpDecoder::new(Kind::denco_decoder(&config.message), config),
        &rmp_bytes,
    )
    .expect("denco 必须能解 rmp 命名字节");
    assert_eq!(decoded, value);
}

/// 验证 `IndexMin` 与 rmp 的「整数索引 + payload」元组双向互解。
/// Verify `IndexMin` interoperates with rmp "integer index + payload" tuples in
/// both directions.
///
/// - 目标 / Goal：`IndexMin` 的 enum wire 是 `(u32 索引, payload)` 元组（索引用
///   显式 `#[denco(tag = N)]`），与 rmp 对 `(index, payload)` 元组的编码逐字节
///   一致；对端按整数 enum 处理即可。
///   / The `IndexMin` enum wire is an `(u32 index, payload)` tuple (index from
///   explicit `#[denco(tag = N)]`), byte-identical to rmp's encoding of
///   `(index, payload)` tuples; peers can treat it as an integer enum.
/// - 手段 / Method：对 `IndexedKind` 的四个 variant 分别与 rmp 同类元组比较字节
///   并交叉解码。
///   / For all four `IndexedKind` variants compare bytes with the matching rmp
///   tuple and cross-decode.
/// - 判定 / Criteria：denco 字节 == rmp 元组字节；双向解码得到等价值。
///   / denco bytes == rmp tuple bytes; both directions decode to equal values.
#[test]
fn mp_index_min_compat_rmp_tuple_() {
    let config = MpFormatConfig::array_default().with_variant_repr(MpVariantRepr::IndexMin);
    let cases: Vec<(IndexedKind, Vec<u8>)> = vec![
        (
            IndexedKind::Unit,
            rmp_serde::to_vec(&(0u32, ())).expect("rmp 编码"),
        ),
        (
            IndexedKind::Num(42u64),
            rmp_serde::to_vec(&(1u32, 42u64)).expect("rmp 编码"),
        ),
        (
            IndexedKind::Pair(1u64, true),
            rmp_serde::to_vec(&(2u32, (1u64, true))).expect("rmp 编码"),
        ),
        (
            indexed_named_(),
            rmp_serde::to_vec(&(3u32, (7u64, vec![1u64, 2u64]))).expect("rmp 编码"),
        ),
    ];
    for (value, rmp_bytes) in cases {
        let denco_bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_full_::<_, IndexedKind>(&mut encoder)
        };
        println!(
            "INDEXMIN {:?}: {} / rmp {}",
            value,
            hex_(&denco_bytes),
            hex_(&rmp_bytes)
        );
        assert_eq!(denco_bytes, rmp_bytes, "IndexMin 必须与 rmp 元组逐字节一致");

        let decoded = decode_1byte_::<_, IndexedKind>(
            MpDecoder::new(IndexedKind::denco_decoder(&config.message), config),
            &rmp_bytes,
        )
        .expect("denco 必须能解 rmp 索引元组");
        assert_eq!(decoded, value);
    }

    // rmp 侧按语义把 denco 字节解成 `(u32, payload)` 元组。
    // rmp decodes denco bytes into `(u32, payload)` tuples semantically.
    let named_value = indexed_named_();
    let named_bytes = {
        let generator = named_value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, IndexedKind>(&mut encoder)
    };
    let named: (u32, (u64, Vec<u64>)) =
        rmp_serde::from_slice(&named_bytes).expect("rmp 解索引元组");
    assert_eq!(named, (3u32, (7u64, vec![1u64, 2u64])));
}
