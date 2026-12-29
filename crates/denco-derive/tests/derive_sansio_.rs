//! `denco_derive` derive 生成物的端到端测试（阶段 D-①：具名 struct）。
//!
//! 用真实 MP / JSON 产品机 + format wrapper，验证：
//!
//! * 1 字节窗口同步编码/解码（三种 MP 布局 + JSON）；
//! * 真实异步驱动与同步字节一致；
//! * 属性（rename/alias/tag/default/skip、tag_width、入口改名）生效；
//! * schema 语义错误（缺字段）由 parser 报 `TrMessageError`。

use std::{alloc::Global, rc::Rc, sync::Arc};

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{OptionRepr, TrMessageError},
};
use abs_str::String as AbsString;
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig, JsonMessageDecodeKind};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

#[path = "../../json_denco/tests/support/mod.rs"]
mod support;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 阶段 D-① 覆盖的字段形态：u64 / 可缺省 str / bytes / leaf Vec /
/// `Option<Vec<u64>>`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Sample {
    id: u64,
    name: Option<abs_str::String<Global>>,
    data: Vec<u8>,
    tags: Vec<u64>,
    opt_tags: Option<Vec<u64>>,
}

/// 覆盖 rename/alias/tag/default/skip 与入口改名的测试类型。
#[derive(Debug, PartialEq, Encode, Decode)]
#[denco(tag_width = "u32", decoder = "parse_attrs", encoder = "write_attrs")]
struct Attrs {
    #[denco(rename = "renamed", alias = "legacy")]
    value: u64,
    #[denco(tag = 7u32)]
    explicit: u64,
    #[denco(default)]
    fallback: u64,
    #[denco(skip)]
    ignored: Option<u64>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// FNV-1a32 + salt rehash（与 schema 算法一致，测试内自包含）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 在已有 hash 上继续吸收字节。
fn fnv1a32_update_(hash: u32, bytes: &[u8]) -> u32 {
    let mut hash = hash;
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193u32);
    }
    hash
}

/// 计算 FNV-1a32。
fn fnv1a32_(bytes: &[u8]) -> u32 {
    fnv1a32_update_(0x811c_9dc5u32, bytes)
}

/// 按 schema 算法解析一组名字的 u16 tag。
fn resolve_tags16_(names: &[&str]) -> Vec<u32> {
    let mask = 0xffffu32;
    let mut assigned: Vec<Option<u32>> = vec![None; names.len()];
    for (index, name) in names.iter().enumerate() {
        let base = fnv1a32_(name.as_bytes());
        let mut salt = 0u32;
        loop {
            let candidate = if salt == 0u32 {
                base & mask
            } else {
                let hash = fnv1a32_update_(base, &[0x1fu8]);
                fnv1a32_update_(hash, &salt.to_be_bytes()) & mask
            };
            if !assigned.contains(&Some(candidate)) {
                assigned[index] = Some(candidate);
                break;
            }
            salt += 1u32;
        }
    }
    assigned.into_iter().map(|tag| tag.unwrap()).collect()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 1 字节输出窗口的同步编码。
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

/// 把 async future 在栈上轮询到就绪。
fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0usize..16384usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 16384 次轮询内仍未就绪");
}

/// 真实异步编码（wrapper → `TrEncoder`）。
fn encode_async_bytes_<T, E>(mut encoder: E) -> Vec<u8>
where
    E: TrEncoder<T>,
{
    let mut buf = [0u8; 256usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(support::encode_async_::<_, T, _, _>(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步编码失败：{error:?}"));
    buf[..sum].to_vec()
}

/// 真实异步解码（JSON wrapper，1 字节 demand）。
fn decode_async_bytes_<P: abs_denco::message::TrMessageDecoder>(
    parser: P,
    config: JsonFormatConfig,
    bytes: &[u8],
) -> P::Output {
    let mut reader = SliceBuffRead::new(bytes);
    let decoder = JsonDecoder::new(parser, config);
    block_on_(support::decode_async_(
        decoder,
        &mut reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步解码失败：{error:?}"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 样例与 config
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 构造所有字段都出现的样例。
fn sample_full_() -> Sample {
    Sample {
        id: 42u64,
        name: Some(AbsString::from_str_in("hello", Global)),
        data: vec![1u8, 2u8, 3u8],
        tags: vec![7u64, 8u64],
        opt_tags: Some(vec![9u64]),
    }
}

/// JSON 紧凑配置（Absent）。
fn json_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// MP MapTag u16 配置（Absent）。
fn mp_map_tag_config_() -> MpFormatConfig {
    MpFormatConfig::map_tag_default()
}

/// MP Array 位置布局 + Null 表示（位置布局需要所有字段占位）。
fn mp_array_config_() -> MpFormatConfig {
    MpFormatConfig::array_default().with_option_repr(OptionRepr::Null)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 1 字节窗口编码字节与解码往返。
/// Verify JSON 1-byte-window encoded bytes and decode round-trip.
///
/// - 目标 / Goal：derive 生成的 JSON 入口产出紧凑对象，并能解回原值。
///   / The derived JSON entry emits a compact object and decodes it back.
/// - 手段 / Method：用 `JsonEncoder`/`JsonDecoder` wrapper 与 1 字节窗口驱动
///   `Sample` 的编码与解码。
///   / Drive `Sample` encoding/decoding through the JSON wrappers with 1-byte
///   windows.
/// - 判定 / Criteria：字节等于声明顺序的紧凑 JSON；解码结果等于原值。
///   / Bytes equal the declared-order compact JSON; decoding returns the value.
#[test]
fn derive_json_roundtrip_1byte_() {
    let sample = sample_full_();
    let config = json_config_();
    let bytes = {
        let generator = sample.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, Sample>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"id":42,"name":"hello","data":[1,2,3],"tags":[7,8],"opt_tags":[9]}"#
    );
    let parser = Sample::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, Sample>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP MapTag 布局（u16 key）的 1 字节窗口往返与精确字节。
/// Verify MP MapTag (u16 keys) 1-byte-window round-trip and exact bytes.
///
/// - 目标 / Goal：derive 的字段 tag/schema 与 MP 产品机约定一致。
///   / The derived field tags/schema match the MP product machine contract.
/// - 手段 / Method：用 `MpFormatConfig::map_tag_default()` 编码，再逐字节与
///   FNV tag 常量拼出的期望 wire 比较。
///   / Encode with `map_tag_default()` and compare against wire built from FNV
///   tag constants.
/// - 判定 / Criteria：wire 完全一致；解码结果等于原值。
///   / The wire matches exactly and decoding returns the value.
#[test]
fn derive_mp_map_tag_roundtrip_1byte_() {
    let sample = sample_full_();
    let config = mp_map_tag_config_();
    let tags = resolve_tags16_(&["id", "name", "data", "tags", "opt_tags"]);
    let mut expected = vec![0x85u8];
    let push_tag = |expected: &mut Vec<u8>, tag: u32| {
        let bytes = (tag as u16).to_be_bytes();
        expected.extend_from_slice(&[0xcd, bytes[0], bytes[1]]);
    };
    push_tag(&mut expected, tags[0]);
    expected.push(0x2a);
    push_tag(&mut expected, tags[1]);
    expected.extend_from_slice(&[0xa5, b'h', b'e', b'l', b'l', b'o']);
    push_tag(&mut expected, tags[2]);
    expected.extend_from_slice(&[0xc4, 0x03, 1, 2, 3]);
    push_tag(&mut expected, tags[3]);
    expected.extend_from_slice(&[0x92, 0x07, 0x08]);
    push_tag(&mut expected, tags[4]);
    expected.extend_from_slice(&[0x91, 0x09]);
    let bytes = {
        let generator = sample.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_1byte_::<_, Sample>(&mut encoder)
    };
    assert_eq!(bytes, expected);
    let parser = Sample::denco_decoder(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, Sample>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP Array 位置布局（`OptionRepr::Null`）的 1 字节窗口往返。
/// Verify MP Array positional layout (`OptionRepr::Null`) 1-byte round-trip.
///
/// - 目标 / Goal：位置布局下 parser 按 `FieldKey::Index` 与 `NeedValue` /
///   `NeedSeqBeginOrNull` 正确收齐字段。
///   / Under positional layout the parser collects fields via
///   `FieldKey::Index` and the value/seq actions.
/// - 手段 / Method：用 array 布局 + null 表示编码 `Sample`，再 1 字节解码。
///   / Encode `Sample` with array layout + null repr, then decode 1 byte at a time.
/// - 判定 / Criteria：wire 以 fixarray(5) 开始；解码结果等于原值。
///   / Wire starts with fixarray(5); decoding returns the value.
#[test]
fn derive_mp_array_roundtrip_1byte_() {
    let sample = sample_full_();
    let config = mp_array_config_();
    let bytes = {
        let generator = sample.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_1byte_::<_, Sample>(&mut encoder)
    };
    assert_eq!(bytes.first(), Some(&0x95u8));
    let parser = Sample::denco_decoder(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, Sample>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 Absent 语义：`None` 字段不写 key；解码缺省得到 `None`。
/// Verify Absent semantics: `None` fields omit keys and decode back to `None`.
///
/// - 目标 / Goal：JSON/MP 的 `Option` 字段在 `OptionRepr::Absent` 下缺省。
///   / `Option` fields are absent under `OptionRepr::Absent`.
/// - 手段 / Method：把 `name`/`opt_tags` 设为 None，JSON 编码后解码。
///   / Set `name`/`opt_tags` to None, encode as JSON and decode.
/// - 判定 / Criteria：JSON 中没有对应 key；解码结果等于原值。
///   / JSON has no such keys and decoding returns the value.
#[test]
fn derive_absent_option_roundtrip_() {
    let sample = Sample {
        id: 1u64,
        name: None,
        data: Vec::new(),
        tags: Vec::new(),
        opt_tags: None,
    };
    let config = json_config_();
    let bytes = {
        let generator = sample.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, Sample>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"id":1,"data":[],"tags":[]}"#);
    let parser = Sample::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, Sample>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 rename/alias/tag/default/skip 与入口改名属性。
/// Verify rename/alias/tag/default/skip and custom entry names.
///
/// - 目标 / Goal：属性进入 schema：解码接受别名、编码写规范名；显式 tag 生效；
///   default 缺省可用；skip 字段不出现；入口方法名可覆盖。
///   / Attributes shape the schema: decoding accepts aliases, encoding writes
///   canonical names, explicit tags apply, defaults fill missing fields, skipped
///   fields disappear, and entry names can be overridden.
/// - 手段 / Method：手写 JSON（含改名 + 别名、缺 default 字段、含无关 key 会被
///   拒绝），调用 `parse_attrs`/`write_attrs` 编译出的入口。
///   / Hand-write JSON with renamed + aliased keys and a missing default field,
///   then call the compiled `parse_attrs`/`write_attrs` entries.
/// - 判定 / Criteria：解码得到默认值；编码写出规范名与显式 tag 无关的 JSON 字段。
///   / Decoding fills defaults; encoding writes canonical names.
#[test]
fn derive_attrs_() {
    let json = br#"{"legacy":3,"explicit":4}"#;
    let config = json_config_();
    let parser = Attrs::parse_attrs(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, Attrs>(decoder, json).expect("解码不应失败");
    assert_eq!(
        decoded,
        Attrs {
            value: 3u64,
            explicit: 4u64,
            fallback: 0u64,
            ignored: None,
        }
    );
    let config = json_config_();
    let bytes = {
        let generator = decoded.write_attrs(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, Attrs>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"renamed":3,"explicit":4,"fallback":0}"#
    );
}

/// 验证 schema 语义错误：缺必需字段由 parser 报 `MissingField`。
/// Verify schema error: a missing required field is reported as `MissingField`.
///
/// - 目标 / Goal：缺字段在 `StructEnd` 处被 parser 检出，而不是 token 层错误。
///   / Missing fields are detected by the parser at `StructEnd`.
/// - 手段 / Method：解码缺少 `id` 的 JSON 对象。
///   / Decode a JSON object without `id`.
/// - 判定 / Criteria：错误 kind 是 `Message(MissingField)`。
///   / The error kind is `Message(MissingField)`.
#[test]
fn derive_missing_field_() {
    let config = json_config_();
    let parser = Sample::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let error =
        decode_1byte_::<_, Sample>(decoder, br#"{"data":[1]}"#).expect_err("缺必需字段必须失败");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::MissingField)
    );
}

/// 验证真实异步驱动与同步 1 字节窗口产出相同字节与相同解码结果。
/// Verify the real async driver matches the sync 1-byte window.
///
/// - 目标 / Goal：同一份派生状态机同时服务同步与异步驱动。
///   / The same derived state machine serves sync and async drivers.
/// - 手段 / Method：JSON 同步编码后，用 `SliceBuffWrite`/`SliceBuffRead` 异步
///   再编码一次；异步解码同步字节。
///   / Encode JSON synchronously, encode again asynchronously with
///   `SliceBuffWrite`/`SliceBuffRead`, then decode the sync bytes asynchronously.
/// - 判定 / Criteria：异步字节等于同步字节；异步解码结果等于原值。
///   / Async bytes equal sync bytes; async decoding returns the value.
#[test]
fn derive_sync_async_share_machine_() {
    let sample = sample_full_();
    let config = json_config_();
    let sync_bytes = {
        let generator = sample.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, Sample>(&mut encoder)
    };
    let async_bytes = encode_async_bytes_::<Sample, _>({
        let generator = sample.denco_encoder(&config.message);
        JsonEncoder::new(generator, config)
    });
    assert_eq!(async_bytes, sync_bytes);
    let decoded = decode_async_bytes_(Sample::denco_decoder(&config.message), config, &sync_bytes);
    assert_eq!(decoded, sample);
}

/// 验证 MP MapName 布局在 raw 产品机上与 derive parser 协作（1 字节窗口）。
/// Verify the MP MapName layout works with the derived parser (1-byte windows).
///
/// - 目标 / Goal：derive parser 同时接受 `FieldKey::Name`（MP MapName / JSON）。
///   / The derived parser accepts `FieldKey::Name` (MP MapName / JSON).
/// - 手段 / Method：用 MapName 配置编码 `Sample`，再 1 字节解码。
///   / Encode `Sample` with MapName config, then decode 1 byte at a time.
/// - 判定 / Criteria：解码结果等于原值。
///   / Decoding returns the value.
#[test]
fn derive_mp_map_name_roundtrip_() {
    let sample = sample_full_();
    let config = MpFormatConfig::map_name_default();
    let bytes = {
        let generator = sample.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_1byte_::<_, Sample>(&mut encoder)
    };
    let parser = Sample::denco_decoder(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, Sample>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, sample);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 阶段 D-②：enum 四种 variant
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// enum 四种 variant 形态的派生类型。
#[derive(Debug, PartialEq, Encode, Decode)]
enum Kind {
    Unit,
    Num(u64),
    Pair(u64, bool),
    Named { id: u64, tags: Vec<u64> },
}

/// 用 `Kind::Num(42)` 覆盖 newtype。
fn kind_num_() -> Kind {
    Kind::Num(42u64)
}

/// 用 `Kind::Pair(1, true)` 覆盖 tuple。
fn kind_pair_() -> Kind {
    Kind::Pair(1u64, true)
}

/// 用 `Kind::Named { id: 7, tags: [1, 2] }` 覆盖 struct variant。
fn kind_named_() -> Kind {
    Kind::Named {
        id: 7u64,
        tags: vec![1u64, 2u64],
    }
}

/// 构造 enum 变体名对应的 MP u16 tag。
fn kind_variant_tags_() -> Vec<u32> {
    resolve_tags16_(&["Unit", "Num", "Pair", "Named"])
}

/// 构造 enum struct variant 字段名对应的 MP u16 tag。
fn kind_named_field_tags_() -> Vec<u32> {
    resolve_tags16_(&["id", "tags"])
}

/// 把 u16 tag 写成 MP 固定宽度 key（`0xcd` + 2B）。
fn push_u16_tag_(out: &mut Vec<u8>, tag: u32) {
    let bytes = (tag as u16).to_be_bytes();
    out.extend_from_slice(&[0xcd, bytes[0], bytes[1]]);
}

/// 验证 JSON 下 enum 四种 variant 的 wire 文本与解码往返。
/// Verify the JSON wire text of all four enum variant shapes and round-trip.
///
/// - 目标 / Goal：enum 统一编码成 2 元数组 `["VariantName", payload]`。
///   / Enums encode uniformly as a two-element array `["VariantName", payload]`.
/// - 手段 / Method：分别编码四种 payload 形态并用 1 字节窗口解码。
///   / Encode each payload shape and decode it with 1-byte windows.
/// - 判定 / Criteria：文本与预期完全一致；解码结果等于原值。
///   / Text matches exactly and decoding returns the original value.
#[test]
fn derive_enum_json_roundtrip_() {
    let config = json_config_();
    let cases: Vec<(Kind, &[u8])> = vec![
        (Kind::Unit, br#"["Unit",null]"#.as_slice()),
        (kind_num_(), br#"["Num",42]"#.as_slice()),
        (kind_pair_(), br#"["Pair",[1,true]]"#.as_slice()),
        (
            kind_named_(),
            br#"["Named",{"id":7,"tags":[1,2]}]"#.as_slice(),
        ),
    ];
    for (value, expected) in cases {
        let bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_1byte_::<_, Kind>(&mut encoder)
        };
        assert_eq!(bytes.as_slice(), expected);
        let parser = Kind::denco_decoder(&config.message);
        let decoder = JsonDecoder::new(parser, config);
        let decoded = decode_1byte_::<_, Kind>(decoder, &bytes).expect("解码不应失败");
        assert_eq!(decoded, value);
    }
}

/// 验证 MP 下 enum 四种 variant 的精确 wire 与解码往返。
/// Verify the exact MP wire of all four enum variant shapes and round-trip.
///
/// - 目标 / Goal：enum 写成 `[variant_tag, payload]` 2 元数组，variant tag 用
///   固定宽度 u16；struct variant 字段 tag 与 variant tag 同宽度。
///   / Enums are written as `[variant_tag, payload]` with fixed-width u16 variant
///   tags; struct-variant field tags use the same width.
/// - 手段 / Method：用 `map_tag_default()` 编码，逐字节与手算 wire 比较。
///   / Encode with `map_tag_default()` and compare byte-by-byte with hand-built
///   wire.
/// - 判定 / Criteria：四种 payload 的 wire 全部一致；解码结果等于原值。
///   / All four payload wires match and decoding returns the original values.
#[test]
fn derive_enum_mp_roundtrip_() {
    let config = mp_map_tag_config_();
    let variants = kind_variant_tags_();
    let fields = kind_named_field_tags_();
    let mut unit_wire = vec![0x92u8];
    push_u16_tag_(&mut unit_wire, variants[0]);
    unit_wire.push(0xc0);
    let mut num_wire = vec![0x92u8];
    push_u16_tag_(&mut num_wire, variants[1]);
    num_wire.push(0x2a);
    let mut pair_wire = vec![0x92u8];
    push_u16_tag_(&mut pair_wire, variants[2]);
    pair_wire.extend_from_slice(&[0x92, 0x01, 0xc3]);
    let mut named_wire = vec![0x92u8];
    push_u16_tag_(&mut named_wire, variants[3]);
    named_wire.push(0x82);
    push_u16_tag_(&mut named_wire, fields[0]);
    named_wire.push(0x07);
    push_u16_tag_(&mut named_wire, fields[1]);
    named_wire.extend_from_slice(&[0x92, 0x01, 0x02]);
    let cases: Vec<(Kind, Vec<u8>)> = vec![
        (Kind::Unit, unit_wire),
        (kind_num_(), num_wire),
        (kind_pair_(), pair_wire),
        (kind_named_(), named_wire),
    ];
    for (value, expected) in cases {
        let bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_1byte_::<_, Kind>(&mut encoder)
        };
        assert_eq!(bytes, expected);
        let parser = Kind::denco_decoder(&config.message);
        let decoder = MpDecoder::new(parser, config);
        let decoded = decode_1byte_::<_, Kind>(decoder, &bytes).expect("解码不应失败");
        assert_eq!(decoded, value);
    }
}

/// 验证 enum variant 的 rename/alias 属性。
/// Verify the rename/alias attributes on enum variants.
///
/// - 目标 / Goal：编码写规范名；解码接受规范名与别名。
///   / Encoding writes canonical names while decoding accepts canonical names
///   and aliases.
/// - 手段 / Method：手写含别名 `"number"` 的 JSON 解码，再用规范名 `"num"` 编码。
///   / Decode JSON using the alias `"number"`, then encode with canonical `"num"`.
/// - 判定 / Criteria：解码成功；编码文本使用规范名。
///   / Decoding succeeds and the encoded text uses the canonical name.
#[test]
fn derive_enum_variant_rename_alias_() {
    #[derive(Debug, PartialEq, Encode, Decode)]
    enum Named {
        #[denco(rename = "num", alias = "number")]
        Num(u64),
        Unit,
    }
    let config = json_config_();
    let parser = Named::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, Named>(decoder, br#"["number",5]"#).expect("别名解码不应失败");
    assert_eq!(decoded, Named::Num(5u64));
    let bytes = {
        let generator = decoded.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, Named>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"["num",5]"#);
}

/// 验证 enum 解码遇到未知 variant 报 `UnknownVariant`。
/// Verify an unknown enum variant is reported as `UnknownVariant`.
///
/// - 目标 / Goal：variant 名不匹配 schema 时由 parser 报语义错误。
///   / A non-matching variant name is reported by the parser.
/// - 手段 / Method：解码 `["Missing",null]`。
///   / Decode `["Missing",null]`.
/// - 判定 / Criteria：错误 kind 是 `Message(UnknownVariant)`。
///   / The error kind is `Message(UnknownVariant)`.
#[test]
fn derive_enum_unknown_variant_() {
    let config = json_config_();
    let parser = Kind::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let error = decode_1byte_::<_, Kind>(decoder, br#"["Missing",null]"#)
        .expect_err("未知 variant 必须失败");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::UnknownVariant)
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 阶段 D-③：嵌套用户类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 嵌套最内层类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedLeaf {
    id: u64,
    name: abs_str::String<Global>,
}

/// 嵌套中间层类型（字段是 `NestedLeaf`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedMid {
    leaf: NestedLeaf,
    flag: bool,
}

/// 嵌套 enum：newtype payload 是用户类型。
#[derive(Debug, PartialEq, Encode, Decode)]
enum NestedKind {
    Alone(u64),
    Wrapped(NestedLeaf),
}

/// tuple / struct variant 的 payload 含用户类型。
#[derive(Debug, PartialEq, Encode, Decode)]
enum NestedCombo {
    Pair(NestedLeaf, bool),
    Obj { leaf: NestedLeaf, n: u64 },
}

/// 构造最内层样例。
fn nested_leaf_() -> NestedLeaf {
    NestedLeaf {
        id: 5u64,
        name: AbsString::from_str_in("x", Global),
    }
}

/// 验证 struct 字段嵌套用户类型的 JSON/MP 往返与精确 wire。
/// Verify nested user types in struct fields round-trip with exact wire.
///
/// - 目标 / Goal：字段类型是用户类型时父机以静态子机组合，wire 上是嵌套容器。
///   / A user-type field is composed as a static child machine and appears as a
///   nested container on the wire.
/// - 手段 / Method：编码 `NestedMid`（JSON 与 MP MapTag），再用 1 字节窗口解码。
///   / Encode `NestedMid` (JSON and MP MapTag) then decode with 1-byte windows.
/// - 判定 / Criteria：JSON 文本符合嵌套对象；MP/JSON 解码结果等于原值。
///   / JSON text is the nested object; both decodes return the original value.
#[test]
fn derive_nested_struct_roundtrip_() {
    let value = NestedMid {
        leaf: nested_leaf_(),
        flag: true,
    };
    let json = json_config_();
    let json_bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedMid>(&mut encoder)
    };
    assert_eq!(
        json_bytes.as_slice(),
        br#"{"leaf":{"id":5,"name":"x"},"flag":true}"#
    );
    let parser = NestedMid::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, NestedMid>(decoder, &json_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, NestedMid>(&mut encoder)
    };
    let parser = NestedMid::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, NestedMid>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 enum newtype payload 与 struct 字段嵌套 enum 的往返。
/// Verify nested user types as enum newtype payloads and struct fields.
///
/// - 目标 / Goal：enum 的 newtype payload 是用户类型时同样走静态子机；struct
///   字段也可以是 enum。
///   / A user-type newtype payload uses a static child machine; struct fields can
///   also be enums.
/// - 手段 / Method：编码/解码 `NestedKind::Wrapped` 与含 enum 字段的结构
///   （通过 `NestedKind` 直接作为字段的专用类型）。
///   / Encode/decode `NestedKind::Wrapped`.
/// - 判定 / Criteria：JSON 文本为 `["Wrapped", {...}]`；解码结果等于原值。
///   / JSON text is `["Wrapped", {...}]`; decoding returns the value.
#[test]
fn derive_nested_enum_payload_roundtrip_() {
    type Holder = NestedKind;
    let value = NestedKind::Wrapped(nested_leaf_());
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, Holder>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"["Wrapped",{"id":5,"name":"x"}]"#);
    let parser = NestedKind::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, Holder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, Holder>(&mut encoder)
    };
    let parser = NestedKind::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, Holder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 tuple / struct variant payload 内嵌用户类型的往返。
/// Verify user types nested inside tuple and struct variant payloads.
///
/// - 目标 / Goal：tuple 元素与 struct variant 字段都可以是已派生用户类型。
///   / Tuple elements and struct-variant fields may be derived user types.
/// - 手段 / Method：分别编码 `NestedCombo::Pair` 与 `NestedCombo::Obj` 并解码。
///   / Encode/decode `NestedCombo::Pair` and `NestedCombo::Obj`.
/// - 判定 / Criteria：JSON 文本符合嵌套数组/对象；解码结果等于原值。
///   / JSON text is the nested array/object; decoding returns the value.
#[test]
fn derive_nested_variant_payload_roundtrip_() {
    let pair = NestedCombo::Pair(nested_leaf_(), true);
    let obj = NestedCombo::Obj {
        leaf: nested_leaf_(),
        n: 2u64,
    };
    let cases: Vec<(NestedCombo, &[u8])> = vec![
        (pair, br#"["Pair",[{"id":5,"name":"x"},true]]"#.as_slice()),
        (
            obj,
            br#"["Obj",{"leaf":{"id":5,"name":"x"},"n":2}]"#.as_slice(),
        ),
    ];
    let json = json_config_();
    for (value, expected) in cases {
        let bytes = {
            let generator = value.denco_encoder(&json.message);
            let mut encoder = JsonEncoder::new(generator, json);
            encode_1byte_::<_, NestedCombo>(&mut encoder)
        };
        assert_eq!(bytes.as_slice(), expected);
        let parser = NestedCombo::denco_decoder(&json.message);
        let decoder = JsonDecoder::new(parser, json);
        let decoded = decode_1byte_::<_, NestedCombo>(decoder, &bytes).expect("解码不应失败");
        assert_eq!(decoded, value);
    }
}

/// 验证两层嵌套与嵌套子机的真实异步驱动。
/// Verify two-level nesting and the real async driver for nested machines.
///
/// - 目标 / Goal：嵌套子机可以继续嵌套，且同一份生成物服务真实异步驱动。
///   / Nested machines may nest further and serve the real async driver.
/// - 手段 / Method：构造 `NestedMid` 的 JSON 字节，用异步编码/解码各跑一次。
///   / Build `NestedMid` JSON bytes and run async encode/decode once each.
/// - 判定 / Criteria：异步字节等于同步字节；异步解码结果等于原值。
///   / Async bytes equal sync bytes; async decoding returns the value.
#[test]
fn derive_nested_sync_async_() {
    let value = NestedMid {
        leaf: nested_leaf_(),
        flag: false,
    };
    let json = json_config_();
    let sync_bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedMid>(&mut encoder)
    };
    let async_bytes = encode_async_bytes_::<NestedMid, _>({
        let generator = value.denco_encoder(&json.message);
        JsonEncoder::new(generator, json)
    });
    assert_eq!(async_bytes, sync_bytes);
    let decoded = decode_async_bytes_(NestedMid::denco_decoder(&json.message), json, &sync_bytes);
    assert_eq!(decoded, value);
}

/// 验证嵌套结构缺字段时仍由内层 parser 报 `MissingField`。
/// Verify a missing field in a nested struct is still reported as `MissingField`.
///
/// - 目标 / Goal：嵌套错误透传父机，位置由外层产品机附加。
///   / Nested errors propagate through the parent machine and are located by the
///   outer product machine.
/// - 手段 / Method：解码缺少内层 `name` 的 JSON。
///   / Decode JSON whose inner struct lacks `name`.
/// - 判定 / Criteria：错误 kind 是 `Message(MissingField)`。
///   / The error kind is `Message(MissingField)`.
#[test]
fn derive_nested_missing_field_() {
    let json = json_config_();
    let parser = NestedMid::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let error = decode_1byte_::<_, NestedMid>(decoder, br#"{"leaf":{"id":5},"flag":true}"#)
        .expect_err("内层缺字段必须失败");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::MissingField)
    );
}

/// 跨模块使用的嵌套类型（验证用户类型路径解析与 pub 入口可见性）。
mod nested_module {
    use denco_derive::{Decode, Encode};
    use std::alloc::Global;

    /// 模块内的嵌套用户类型。
    #[derive(Debug, PartialEq, Encode, Decode)]
    pub struct ModuleInner {
        pub id: u64,
        pub label: abs_str::String<Global>,
    }
}

/// 引用跨模块类型的父类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct CrossModule {
    inner: nested_module::ModuleInner,
    tail: u64,
}

/// 验证跨模块嵌套用户类型可用于 struct 字段与 enum payload。
/// Verify cross-module nested user types work in struct fields and enum payloads.
///
/// - 目标 / Goal：derive 只看到类型路径即可构造子机；`denco_decoder` 是 `pub`
///   入口，跨模块调用无需命名私有生成物。
///   / Derive only needs the type path to construct child machines; the `pub`
///   entry is callable across modules without naming private generated types.
/// - 手段 / Method：编码/解码 `CrossModule`（其字段类型定义在子模块）。
///   / Encode/decode `CrossModule` whose field type is defined in a child module.
/// - 判定 / Criteria：JSON 文本与解码结果都符合预期。
///   / JSON text and decode result match expectations.
#[test]
fn derive_cross_module_nested_() {
    let value = CrossModule {
        inner: nested_module::ModuleInner {
            id: 11u64,
            label: AbsString::from_str_in("m", Global),
        },
        tail: 12u64,
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, CrossModule>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"inner":{"id":11,"label":"m"},"tail":12}"#
    );
    let parser = CrossModule::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, CrossModule>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P1 标量集合的 derive 映射
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 覆盖 P1 全部标量字段类型的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Scalars {
    a: u8,
    b: u16,
    c: u32,
    d: u64,
    e: u128,
    f: i8,
    g: i16,
    h: i32,
    i: i64,
    j: i128,
    k: f32,
    l: f64,
    m: bool,
    n: char,
    o: (),
}

/// 构造覆盖各标量边界值的样例。
fn scalars_() -> Scalars {
    Scalars {
        a: 200u8,
        b: 300u16,
        c: 70_000u32,
        d: 42u64,
        e: u128::MAX,
        f: -33i8,
        g: -300i16,
        h: -70_000i32,
        i: -42i64,
        j: i128::MIN,
        k: 1.5f32,
        l: 0.1f64,
        m: true,
        n: 'x',
        o: (),
    }
}

/// 验证 derive 把 P1 标量类型映射到正确的 `TokenKind`/wire 形态。
/// Verify derive maps P1 scalar types to the correct `TokenKind`/wire shape.
///
/// - 目标 / Goal：每个 Rust 标量字段的 JSON 文本与 MP 编码符合
///   `2026-12-05-scalar-type-set.md` 的 wire 映射（十进制整数、浮点文本、
///   bool 字面量、单标量字符串、null/nil、MP bin16 大端/补码）。
///   / Each scalar field's JSON text and MP encoding follow the documented wire
///   mapping.
/// - 手段 / Method：编码 `Scalars` 后比较 JSON 文本的关键片段与 MP 局部字节，
///   再用两种格式解码回原值。
///   / Encode `Scalars`, compare JSON text and selected MP bytes, then decode
///   back with both formats.
/// - 判定 / Criteria：JSON 文本完全一致；MP 关键字节（u8/i8/bin16/float/char/
///   nil）符合映射；两种格式解码结果都等于原值。
///   / JSON text matches exactly; selected MP bytes follow the mapping; both
///   decodes return the original value.
#[test]
fn derive_scalar_field_mapping_() {
    let value = scalars_();
    let json = json_config_();
    let json_bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, Scalars>(&mut encoder)
    };
    let expected = concat!(
        r#"{"a":200,"b":300,"c":70000,"d":42,"#,
        r#""e":340282366920938463463374607431768211455,"#,
        r#""f":-33,"g":-300,"h":-70000,"i":-42,"#,
        r#""j":-170141183460469231731687303715884105728,"#,
        r#""k":1.5,"l":0.1,"m":true,"n":"x","o":null}"#,
    );
    assert_eq!(json_bytes.as_slice(), expected.as_bytes());
    let parser = Scalars::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, Scalars>(decoder, &json_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, Scalars>(&mut encoder)
    };
    // u8 200 → uint8；i8 -33 → int8；i128::MIN → bin8(16) 补码；f32 1.5 → 0xca；
    // char 'x' → fixstr 1；() → nil。
    assert!(
        mp_bytes
            .windows(2usize)
            .any(|window| window == [0xcc, 0xc8])
    );
    assert!(
        mp_bytes
            .windows(2usize)
            .any(|window| window == [0xd0, 0xdf])
    );
    assert!(
        mp_bytes
            .windows(2usize)
            .any(|window| window == [0xc4, 0x10])
    );
    assert!(
        mp_bytes
            .windows(5usize)
            .any(|window| window == [0xca, 0x3f, 0xc0, 0x00, 0x00])
    );
    assert!(
        mp_bytes
            .windows(2usize)
            .any(|window| window == [0xa1, b'x'])
    );
    assert!(mp_bytes.contains(&0xc0u8));
    let parser = Scalars::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, Scalars>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：Option<用户类型>
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// struct 字段为 `Option<用户类型>` 的派生类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OptHolder {
    head: u64,
    inner: Option<NestedLeaf>,
    tail: bool,
}

/// struct variant 字段为 `Option<用户类型>` 的派生 enum。
#[derive(Debug, PartialEq, Encode, Decode)]
enum OptKind {
    Empty,
    Holder { inner: Option<NestedLeaf>, n: u64 },
}

/// JSON null 表示（`OptionRepr::Null`）配置。
fn json_null_config_() -> JsonFormatConfig {
    use abs_denco::message::{DuplicatePolicy, MessageConfig, OrderPolicy, UnknownPolicy};
    JsonFormatConfig::new(MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Null,
    })
}

/// 验证 struct 字段 `Option<用户类型>` 在 Absent/Null 两种表示下的往返。
/// Verify `Option<user type>` struct fields under both Absent and Null reprs.
///
/// - 目标 / Goal：父机用子机 `start()` 的 begin 动作改写为 `...OrNull`，显式
///   null 解为 `None`，容器解为 `Some`；编码方向 None 省略或写 null。
///   / The parent rewrites the child's begin action into `...OrNull`; explicit
///   null decodes to `None`, a container to `Some`; encoding omits or writes null.
/// - 手段 / Method：对 `Some`/`None` 两种取值，分别用 JSON/MP 的 Absent 与
///   Null 配置编码并 1 字节窗口解码。
///   / For `Some`/`None`, encode with JSON/MP in Absent and Null configs and
///   decode with 1-byte windows.
/// - 判定 / Criteria：Absent 时 None 字段不出现；Null 时出现 null/nil；解码结果
///   等于原值。
///   / Under Absent the `None` field is omitted; under Null it is null/nil;
///   decoding returns the original value.
#[test]
fn derive_option_user_type_() {
    let some = OptHolder {
        head: 1u64,
        inner: Some(nested_leaf_()),
        tail: true,
    };
    let none = OptHolder {
        head: 2u64,
        inner: None,
        tail: false,
    };
    // Absent：None 字段省略。
    let json = json_config_();
    for (value, expected) in [
        (
            &some,
            br#"{"head":1,"inner":{"id":5,"name":"x"},"tail":true}"#.as_slice(),
        ),
        (&none, br#"{"head":2,"tail":false}"#.as_slice()),
    ] {
        let bytes = {
            let generator = value.denco_encoder(&json.message);
            let mut encoder = JsonEncoder::new(generator, json);
            encode_1byte_::<_, OptHolder>(&mut encoder)
        };
        assert_eq!(bytes.as_slice(), expected);
        let parser = OptHolder::denco_decoder(&json.message);
        let decoder = JsonDecoder::new(parser, json);
        let decoded = decode_1byte_::<_, OptHolder>(decoder, &bytes).expect("解码不应失败");
        assert_eq!(&decoded, value);
    }
    // Null：None 字段写 null / nil。
    let json = json_null_config_();
    let bytes = {
        let generator = none.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OptHolder>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"head":2,"inner":null,"tail":false}"#);
    let parser = OptHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, OptHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, none);
    // MP Null 表示。
    let mp = mp_map_tag_config_().with_option_repr(OptionRepr::Null);
    for value in [&some, &none] {
        let bytes = {
            let generator = value.denco_encoder(&mp.message);
            let mut encoder = MpEncoder::new(generator, mp);
            encode_1byte_::<_, OptHolder>(&mut encoder)
        };
        let parser = OptHolder::denco_decoder(&mp.message);
        let decoder = MpDecoder::new(parser, mp);
        let decoded = decode_1byte_::<_, OptHolder>(decoder, &bytes).expect("解码不应失败");
        assert_eq!(&decoded, value);
    }
}

/// 验证 enum struct variant 字段 `Option<用户类型>` 的往返。
/// Verify `Option<user type>` fields inside struct variant payloads.
///
/// - 目标 / Goal：struct variant 的字段分派与槽类型对 Option 用户类型同样生效。
///   / Struct-variant field dispatch and slots work for optional user types.
/// - 手段 / Method：对 `Holder { inner: Some/None }` 用 JSON Absent 配置编码/解码。
///   / Encode/decode `Holder { inner: Some/None }` with JSON Absent config.
/// - 判定 / Criteria：None 时 payload 对象省略 `inner`；解码结果等于原值。
///   / The payload object omits `inner` when None; decoding returns the value.
#[test]
fn derive_option_user_type_in_variant_() {
    let some = OptKind::Holder {
        inner: Some(nested_leaf_()),
        n: 3u64,
    };
    let none = OptKind::Holder {
        inner: None,
        n: 4u64,
    };
    let json = json_config_();
    for (case, (value, expected)) in [
        (
            &some,
            br#"["Holder",{"inner":{"id":5,"name":"x"},"n":3}]"#.as_slice(),
        ),
        (&none, br#"["Holder",{"n":4}]"#.as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        let bytes = {
            let generator = value.denco_encoder(&json.message);
            let mut encoder = JsonEncoder::new(generator, json);
            encode_1byte_::<_, OptKind>(&mut encoder)
        };
        assert_eq!(bytes.as_slice(), expected, "case {case} wire");
        let parser = OptKind::denco_decoder(&json.message);
        let decoder = JsonDecoder::new(parser, json);
        let decoded = decode_1byte_::<_, OptKind>(decoder, &bytes)
            .unwrap_or_else(|error| panic!("case {case} 解码失败: {error:?}"));
        assert_eq!(&decoded, value);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：Vec<用户类型>
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 元素为嵌套用户类型的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct VecHolder {
    head: u64,
    items: Vec<NestedLeaf>,
    opt_items: Option<Vec<NestedLeaf>>,
    maybe_items: Vec<Option<NestedLeaf>>,
}

/// 验证 `Vec<用户类型>` / `Vec<Option<用户类型>>` / `Option<Vec<用户类型>>`
/// 的 JSON/MP 往返与精确 wire。
/// Verify user-type sequences and optional user-type sequences for JSON/MP.
///
/// - 目标 / Goal：元素位置用 `ElemKind` 表达嵌套容器；每个元素刷新子机，元素
///   Option 的显式 null 发 `TokenEvent::Null` 并解为 `None`。
///   / Element positions use `ElemKind`; each element refreshes the child machine;
///   explicit null elements emit `TokenEvent::Null` and decode to `None`.
/// - 手段 / Method：构造含全部三种序列字段的样例，JSON/MP Absent 编码后 1 字节
///   窗口解码；另用 JSON Null 表示验证 None 序列写 null。
///   / Build a sample with all three sequence fields, encode with JSON/MP Absent,
///   decode with 1-byte windows; also verify Null repr writes null.
/// - 判定 / Criteria：JSON 文本完全一致；MP/JSON 解码结果等于原值；异步与同步
///   字节一致。
///   / JSON text matches; decodes return the value; async matches sync.
#[test]
fn derive_vec_user_type_() {
    let value = VecHolder {
        head: 1u64,
        items: vec![
            NestedLeaf {
                id: 10u64,
                name: AbsString::from_str_in("a", Global),
            },
            NestedLeaf {
                id: 11u64,
                name: AbsString::from_str_in("b", Global),
            },
        ],
        opt_items: None,
        maybe_items: vec![
            Some(NestedLeaf {
                id: 12u64,
                name: AbsString::from_str_in("c", Global),
            }),
            None,
        ],
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"head":1,"items":[{"id":10,"name":"a"},{"id":11,"name":"b"}],"#,
            r#""maybe_items":[{"id":12,"name":"c"},null]}"#,
        )
        .as_bytes()
    );
    let parser = VecHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    // 真实异步与同步一致。
    let async_bytes = encode_async_bytes_::<VecHolder, _>({
        let generator = value.denco_encoder(&json.message);
        JsonEncoder::new(generator, json)
    });
    assert_eq!(async_bytes, bytes);
    let async_decoded = decode_async_bytes_(VecHolder::denco_decoder(&json.message), json, &bytes);
    assert_eq!(async_decoded, value);

    // MP MapTag 往返。
    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, VecHolder>(&mut encoder)
    };
    let parser = VecHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, VecHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    // JSON Null 表示：None 序列写 null。
    let json = json_null_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecHolder>(&mut encoder)
    };
    assert!(
        bytes
            .windows(8usize)
            .any(|window| window == b"\"opt_items\":null"[..8].as_ref()
                || window == b"\"opt_items\":null"[..8].as_ref())
    );
    let parser = VecHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：定长数组 [T; N]
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 含定长数组字段的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Arrays {
    head: u64,
    bytes: [u8; 3],
    nums: [u64; 2],
    empty: [u64; 0],
    tail: bool,
}

/// 验证 `[T; N]` 字段的定长数组 wire 与往返（含 N = 0）。
/// Verify fixed-size array fields round-trip, including N = 0.
///
/// - 目标 / Goal：数组按定长 arity 编解码；解码要求 MP count 恰为 N；`[T; 0]`
///   写成空数组。
///   / Arrays are encoded/decoded with fixed arity; MP count must equal N;
///   `[T; 0]` is an empty array.
/// - 手段 / Method：JSON/MP 编码 `Arrays` 后 1 字节窗口解码，并断言 JSON 文本。
///   / Encode `Arrays` as JSON/MP, decode with 1-byte windows, assert JSON text.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both decodes return the value.
#[test]
fn derive_array_fields_() {
    let value = Arrays {
        head: 1u64,
        bytes: [1u8, 2u8, 3u8],
        nums: [7u64, 8u64],
        empty: [],
        tail: true,
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, Arrays>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"head":1,"bytes":[1,2,3],"nums":[7,8],"empty":[],"tail":true}"#
    );
    let parser = Arrays::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, Arrays>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, Arrays>(&mut encoder)
    };
    let parser = Arrays::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, Arrays>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    // 数组长度不符（MP count 与 N 不同）报 CountMismatch。
    let mut wrong = mp_bytes.clone();
    // 找到 bytes 字段的数组头 `0x93` 改为 `0x92`（第一个 0x93 即 bytes 的 fixarray(3)）。
    let position = wrong
        .iter()
        .position(|byte| *byte == 0x93u8)
        .expect("wire 中应存在 fixarray(3)");
    wrong[position] = 0x92u8;
    let parser = Arrays::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let error = decode_1byte_::<_, Arrays>(decoder, &wrong).expect_err("数组长度不符必须失败");
    assert_eq!(
        error.kind(),
        mp_denco::message::MpMessageDecodeKind::Message(TrMessageError::CountMismatch)
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2 缺口：Option<数组> 与 Option<包装容器 / owned 切片>
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 可选容器字段：`Option<[T; N]>` / `Option<Box<T>>` / `Option<Box<[T]>>` 等。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OptionalContainers {
    maybe_array: Option<[u64; 2]>,
    maybe_bytes_array: Option<[u8; 3]>,
    maybe_box_leaf: Option<Box<u64>>,
    maybe_box_user: Option<Box<NestedLeaf>>,
    maybe_arc_bytes: Option<Arc<[u8]>>,
    maybe_box_slice: Option<Box<[u64]>>,
    maybe_rc_user_slice: Option<Rc<[NestedLeaf]>>,
    maybe_vec_user: Option<Vec<NestedLeaf>>,
}

/// 构造全部为 `Some` 的可选容器样例。
fn optional_containers_full_() -> OptionalContainers {
    OptionalContainers {
        maybe_array: Some([7u64, 8u64]),
        maybe_bytes_array: Some([1u8, 2u8, 3u8]),
        maybe_box_leaf: Some(Box::new(9u64)),
        maybe_box_user: Some(Box::new(NestedLeaf {
            id: 10u64,
            name: AbsString::from_str_in("a", Global),
        })),
        maybe_arc_bytes: Some(Arc::from(vec![4u8, 5u8])),
        maybe_box_slice: Some(vec![6u64, 7u64].into_boxed_slice()),
        maybe_rc_user_slice: Some(Rc::from(vec![NestedLeaf {
            id: 11u64,
            name: AbsString::from_str_in("b", Global),
        }])),
        maybe_vec_user: Some(vec![NestedLeaf {
            id: 12u64,
            name: AbsString::from_str_in("c", Global),
        }]),
    }
}

/// 构造全部为 `None` 的可选容器样例。
fn optional_containers_empty_() -> OptionalContainers {
    OptionalContainers {
        maybe_array: None,
        maybe_bytes_array: None,
        maybe_box_leaf: None,
        maybe_box_user: None,
        maybe_arc_bytes: None,
        maybe_box_slice: None,
        maybe_rc_user_slice: None,
        maybe_vec_user: None,
    }
}

/// 验证 `Option<容器>` 家族的 JSON/MP 往返（Absent 与 Null 两种表示）。
/// Verify the `Option<container>` family round-trips in JSON/MP (Absent and Null).
///
/// - 目标 / Goal：`Option<[T; N]>` 解码复用 `NeedSeqBeginOrNull`（数组头即
///   seq 头）、`Option<包装容器>` 复用内层 leaf/容器析取、owned 切片复用
///   `NeedSeqBeginOrNull`；`None` 在 Absent 下省略、Null 下写显式 null。
///   / `Option<[T; N]>` decoding reuses `NeedSeqBeginOrNull` (array header is a
///   seq header), wrapped containers reuse the inner leaf/container disjunction,
///   and owned slices reuse `NeedSeqBeginOrNull`; `None` is omitted under Absent
///   and written as explicit null under Null.
/// - 手段 / Method：对全 `Some` 与全 `None` 两个样例分别用 JSON Absent、JSON
///   Null、MP MapTag Absent 编码，断言 JSON 文本后 1 字节窗口解码回原值。
///   / Encode the all-`Some` and all-`None` samples with JSON Absent, JSON Null
///   and MP MapTag Absent, assert the JSON text, then decode back with 1-byte
///   windows.
/// - 判定 / Criteria：JSON 文本与声明顺序/表示法一致；三种配置解码结果都等于
///   原值。
///   / The JSON text matches declaration order and repr; all three configs decode
///   back to the original value.
#[test]
fn derive_option_containers_() {
    let full = optional_containers_full_();
    let empty = optional_containers_empty_();

    // JSON Absent：None 字段省略。
    let json = json_config_();
    let full_bytes = {
        let generator = full.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OptionalContainers>(&mut encoder)
    };
    assert_eq!(
        full_bytes.as_slice(),
        concat!(
            r#"{"maybe_array":[7,8],"maybe_bytes_array":[1,2,3],"maybe_box_leaf":9,"#,
            r#""maybe_box_user":{"id":10,"name":"a"},"maybe_arc_bytes":[4,5],"#,
            r#""maybe_box_slice":[6,7],"#,
            r#""maybe_rc_user_slice":[{"id":11,"name":"b"}],"#,
            r#""maybe_vec_user":[{"id":12,"name":"c"}]}"#,
        )
        .as_bytes()
    );
    let parser = OptionalContainers::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, OptionalContainers>(decoder, &full_bytes).expect("全 Some 解码不应失败");
    assert_eq!(decoded, full);

    let empty_bytes = {
        let generator = empty.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OptionalContainers>(&mut encoder)
    };
    assert_eq!(empty_bytes.as_slice(), b"{}");
    let parser = OptionalContainers::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, OptionalContainers>(decoder, &empty_bytes)
        .expect("全 None 解码不应失败");
    assert_eq!(decoded, empty);

    // JSON Null：None 字段写显式 null。
    let json = json_null_config_();
    let empty_bytes = {
        let generator = empty.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OptionalContainers>(&mut encoder)
    };
    for key in [
        "maybe_array",
        "maybe_bytes_array",
        "maybe_box_leaf",
        "maybe_box_user",
        "maybe_arc_bytes",
        "maybe_box_slice",
        "maybe_rc_user_slice",
        "maybe_vec_user",
    ] {
        let needle = format!(r#""{key}":null"#);
        assert!(
            empty_bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes()),
            "JSON Null 表示下 {key} 应写成 null：{}",
            String::from_utf8_lossy(&empty_bytes),
        );
    }
    let parser = OptionalContainers::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, OptionalContainers>(decoder, &empty_bytes)
        .expect("Null 表示的 None 解码不应失败");
    assert_eq!(decoded, empty);

    // MP MapTag Absent 往返。
    let mp = mp_map_tag_config_();
    for value in [full, empty] {
        let mp_bytes = {
            let generator = value.denco_encoder(&mp.message);
            let mut encoder = MpEncoder::new(generator, mp);
            encode_1byte_::<_, OptionalContainers>(&mut encoder)
        };
        let parser = OptionalContainers::denco_decoder(&mp.message);
        let decoder = MpDecoder::new(parser, mp);
        let decoded =
            decode_1byte_::<_, OptionalContainers>(decoder, &mp_bytes).expect("MP 解码不应失败");
        assert_eq!(decoded, value);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：切片编码（&[T] / &mut [T]）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 含切片字段的派生类型（只 derive Encode；切片解码属 P3）。
#[derive(Debug, PartialEq, Encode)]
struct SliceEnc<'a> {
    data: &'a [u8],
    n: u64,
}

/// 验证 `&[T]` 字段的编码（从借用输入直接写序列）。
/// Verify encoding of `&[T]` fields from borrowed input.
///
/// - 目标 / Goal：切片编码复用序列写出（JSON 数组 / MP array），长度来自切片；
///   不需要 allocator（借用输入）。
///   / Slice encoding reuses sequence writing (JSON array / MP array); length
///   comes from the slice and no allocator is needed.
/// - 手段 / Method：用 JSON/MP encoder 1 字节窗口编码 `SliceEnc`。
///   / Encode `SliceEnc` through JSON/MP encoders with 1-byte windows.
/// - 判定 / Criteria：JSON 文本完全一致；MP 字节以 map 头开始且包含 bin/uint。
///   / JSON text matches; MP bytes start with a map header and contain the value.
#[test]
fn derive_slice_encode_() {
    let value = SliceEnc {
        data: &[1u8, 2u8, 3u8],
        n: 9u64,
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, SliceEnc<'_>>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"data":[1,2,3],"n":9}"#);
    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, SliceEnc<'_>>(&mut encoder)
    };
    assert_eq!(mp_bytes.first(), Some(&0x82u8));
    // data 是 `&[u8]`，映射 Bytes（MP bin8）：0xc4 0x03 01 02 03。
    assert!(
        mp_bytes
            .windows(5usize)
            .any(|window| window == [0xc4, 0x03, 0x01, 0x02, 0x03])
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：owned 切片容器 Box/Rc/Arc<[T], A>
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 含 `Box<[u8]>` / `Rc<[u64]>` / `Arc<[u32]>` 字段的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OwnedSlices {
    bytes: Box<[u8]>,
    nums: std::rc::Rc<[u64]>,
    arcs: std::sync::Arc<[u32]>,
}

/// 验证 owned 切片容器按 Bytes/数组 wire 编解码并往返。
/// Verify owned slice containers encode/decode as Bytes/array and round-trip.
///
/// - 目标 / Goal：`Box<[u8]>` 映射 Bytes（JSON 数字数组/MP bin）；`Rc<[u64]>`、
///   `Arc<[u32]>` 按元素序列数组表示；解码用 `Default` allocator 重建容器。
///   / `Box<[u8]>` maps Bytes; `Rc<[u64]>` / `Arc<[u32]>` map element arrays;
///   decoding rebuilds the containers with the default allocator.
/// - 手段 / Method：JSON/MP 编码后 1 字节窗口解码，并断言 JSON 文本。
///   / Encode as JSON/MP, decode with 1-byte windows, assert JSON text.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both decodes return the value.
#[test]
fn derive_owned_slice_containers_() {
    let value = OwnedSlices {
        bytes: vec![1u8, 2u8, 3u8].into_boxed_slice(),
        nums: vec![7u64, 8u64].into(),
        arcs: vec![9u32, 10u32].into(),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OwnedSlices>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"bytes":[1,2,3],"nums":[7,8],"arcs":[9,10]}"#
    );
    let parser = OwnedSlices::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, OwnedSlices>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, OwnedSlices>(&mut encoder)
    };
    assert!(
        mp_bytes
            .windows(5usize)
            .any(|window| window == [0xc4, 0x03, 0x01, 0x02, 0x03])
    );
    let parser = OwnedSlices::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, OwnedSlices>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：allocator 投影（具体 allocator 字段 + allocator 泛型用户类型）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

use core::alloc::{AllocError, Allocator, Layout};
use std::ptr::NonNull;

/// 委托 `Global` 的测试 allocator（验证 `A: Allocator + Default` 投影）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TestAlloc;

unsafe impl Allocator for TestAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        Global.allocate(layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        unsafe { Global.deallocate(ptr, layout) }
    }
}

impl Default for TestAlloc {
    fn default() -> Self {
        TestAlloc
    }
}

/// 字段直接写具体 allocator 的类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct AllocConcrete {
    data: Vec<u8, TestAlloc>,
    nums: Vec<u64, TestAlloc>,
    boxed: Box<[u32], TestAlloc>,
}

/// allocator 泛型用户类型（解码侧要求 `Default`，编码侧只需 `Allocator`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct AllocGeneric<A: Allocator + Default> {
    data: Vec<u8, A>,
    nums: Vec<u64, A>,
    names: Vec<abs_str::String<A>, A>,
    title: abs_str::String<A>,
    maybe: Option<Vec<u64, A>>,
}

/// allocator 泛型 + 用户类型元素的序列。
#[derive(Debug, PartialEq, Encode, Decode)]
struct AllocVecUser<A: Allocator + Default> {
    items: Vec<NestedLeaf, A>,
    maybe_items: Vec<Option<NestedLeaf>, A>,
}

/// 验证具体 allocator 字段的 JSON 往返。
/// Verify concrete-allocator fields round-trip through JSON.
///
/// - 目标 / Goal：`Vec<u8, A>` 走 Bytes、`Vec<u64, A>` 走序列、
///   `Box<[u32], A>` 走 owned 切片；解码用 `A::default()` 重建容器。
///   / `Vec<u8, A>` maps Bytes, `Vec<u64, A>` a sequence, `Box<[u32], A>` an owned
///   slice; decoding rebuilds containers with `A::default()`.
/// - 手段 / Method：用 JSON encoder/decoder 1 字节窗口编解码 `AllocConcrete`。
///   / Encode/decode `AllocConcrete` through JSON wrappers with 1-byte windows.
/// - 判定 / Criteria：JSON 文本与声明顺序一致；解码结果等于原值。
///   / JSON text matches declaration order; decoding returns the value.
#[test]
fn derive_allocator_concrete_fields_() {
    let value = AllocConcrete {
        data: {
            let mut vec = Vec::new_in(TestAlloc);
            vec.extend_from_slice(&[1u8, 2u8, 3u8]);
            vec
        },
        nums: {
            let mut vec = Vec::new_in(TestAlloc);
            vec.extend_from_slice(&[7u64, 8u64]);
            vec
        },
        boxed: {
            let mut vec: Vec<u32, TestAlloc> = Vec::new_in(TestAlloc);
            vec.extend_from_slice(&[9u32, 10u32]);
            vec.into()
        },
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, AllocConcrete>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"data":[1,2,3],"nums":[7,8],"boxed":[9,10]}"#
    );
    let parser = AllocConcrete::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, AllocConcrete>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 allocator 泛型用户类型的 JSON/MP 往返与显式 allocator 选择。
/// Verify allocator-generic user types round-trip and select the allocator.
///
/// - 目标 / Goal：生成的 parser/generator 按用户声明的 `A` 参数化，输出原类型
///   `AllocGeneric<TestAlloc>`；`Vec<u8, A>` 的 Bytes 分配用 `A::default()`。
///   / Generated machines are parameterized by the user's `A` and output the
///   original type; Bytes allocation uses `A::default()`.
/// - 手段 / Method：以 `AllocGeneric::<TestAlloc>` 为类型参数，用 JSON/MP 的
///   1 字节窗口编码后再解码。
///   / Specify `AllocGeneric::<TestAlloc>` and encode/decode with JSON/MP
///   1-byte windows.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both formats decode back to the value.
#[test]
fn derive_allocator_generic_user_type_() {
    let value = AllocGeneric::<TestAlloc> {
        data: {
            let mut vec = Vec::new_in(TestAlloc);
            vec.extend_from_slice(&[4u8, 5u8]);
            vec
        },
        nums: {
            let mut vec = Vec::new_in(TestAlloc);
            vec.extend_from_slice(&[11u64]);
            vec
        },
        names: {
            let mut vec = Vec::new_in(TestAlloc);
            vec.push(AbsString::from_str_in("a", TestAlloc));
            vec.push(AbsString::from_str_in("b", TestAlloc));
            vec
        },
        title: AbsString::from_str_in("t", TestAlloc),
        maybe: None,
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, AllocGeneric<TestAlloc>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"data":[4,5],"nums":[11],"names":["a","b"],"title":"t"}"#
    );
    let parser = AllocGeneric::<TestAlloc>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, AllocGeneric<TestAlloc>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, AllocGeneric<TestAlloc>>(&mut encoder)
    };
    let parser = AllocGeneric::<TestAlloc>::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded =
        decode_1byte_::<_, AllocGeneric<TestAlloc>>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 allocator 泛型 + 用户类型元素序列（`Vec<Inner, A>`）的往返。
/// Verify allocator-generic sequences of user types (`Vec<Inner, A>`).
///
/// - 目标 / Goal：`ElemKind` 子机路径与显式 allocator 的 `Vec` 构造组合可用；
///   `Vec<Option<Inner>, A>` 的 null 元素仍解为 `None`。
///   / The `ElemKind` child-machine path combines with explicit-allocator `Vec`
///   construction; null elements in `Vec<Option<Inner>, A>` decode to `None`.
/// - 手段 / Method：JSON 编码后 1 字节窗口解码 `AllocVecUser<TestAlloc>`。
///   / Encode as JSON and decode `AllocVecUser<TestAlloc>` with 1-byte windows.
/// - 判定 / Criteria：JSON 文本一致；解码结果等于原值。
///   / JSON text matches; decoding returns the value.
#[test]
fn derive_allocator_vec_user_type_() {
    let value = AllocVecUser::<TestAlloc> {
        items: {
            let mut vec = Vec::new_in(TestAlloc);
            vec.push(nested_leaf_());
            vec
        },
        maybe_items: {
            let mut vec = Vec::new_in(TestAlloc);
            vec.push(::core::option::Option::None);
            vec.push(::core::option::Option::Some(nested_leaf_()));
            vec
        },
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, AllocVecUser<TestAlloc>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"items":[{"id":5,"name":"x"}],"#,
            r#""maybe_items":[null,{"id":5,"name":"x"}]}"#,
        )
        .as_bytes()
    );
    let parser = AllocVecUser::<TestAlloc>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, AllocVecUser<TestAlloc>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：其余序列 / 集合容器（VecDeque / LinkedList / BinaryHeap / BTreeSet）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

use std::collections::{BTreeSet, BinaryHeap, LinkedList, VecDeque};

/// 含其余序列/集合容器的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct SeqContainers {
    deque: VecDeque<u64>,
    list: LinkedList<u64>,
    set: BTreeSet<u64>,
    opt_deque: VecDeque<Option<u64>>,
}

/// 可 Ord 的用户类型（`BTreeSet` 元素要求 `Ord`）。
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Encode, Decode)]
struct SetItem {
    id: u64,
    tag: u64,
}

/// 含用户类型元素的其余容器。
#[derive(Debug, PartialEq, Encode, Decode)]
struct SeqUserContainers {
    users: VecDeque<NestedLeaf>,
    set_users: BTreeSet<SetItem>,
}

/// 验证 `VecDeque` / `LinkedList` / `BTreeSet`（leaf 元素与 Option 元素）的
/// JSON/MP 往返与 wire。
/// Verify leaf/optional-element `VecDeque` / `LinkedList` / `BTreeSet` round-trip.
///
/// - 目标 / Goal：这些容器与 `Vec` 共用「未知长度序列」协议；解码按容器
///   `new()` + `push_back`/`insert` 重建，集合自动去重。
///   / These containers share the unknown-length sequence protocol with `Vec`;
///   decoding rebuilds them via `new()` + `push_back`/`insert`, with set dedup.
/// - 手段 / Method：构造含四类字段的样例，JSON/MP 1 字节窗口编码后解码。
///   / Build a sample with all four fields, encode and decode with JSON/MP
///   1-byte windows.
/// - 判定 / Criteria：JSON 文本与元素顺序一致；两种格式解码结果等于原值
///   （`BTreeSet` 按有序迭代写出）。
///   / JSON text matches element order; both formats decode back to the value
///   (`BTreeSet` is emitted in sorted iteration order).
#[test]
fn derive_seq_containers_() {
    let value = SeqContainers {
        deque: VecDeque::from([1u64, 2u64, 3u64]),
        list: LinkedList::from([4u64, 5u64]),
        set: BTreeSet::from([9u64, 7u64, 8u64]),
        opt_deque: VecDeque::from([Some(6u64), None, Some(10u64)]),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, SeqContainers>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"deque":[1,2,3],"list":[4,5],"set":[7,8,9],"#,
            r#""opt_deque":[6,null,10]}"#,
        )
        .as_bytes()
    );
    let parser = SeqContainers::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, SeqContainers>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, SeqContainers>(&mut encoder)
    };
    let parser = SeqContainers::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, SeqContainers>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证其余容器以用户类型为元素（`VecDeque<Inner>` / `BTreeSet<Inner>`）。
/// Verify other containers with user-type elements.
///
/// - 目标 / Goal：`ElemKind` 子机路径可用于非 `Vec` 序列容器；集合元素要求
///   用户类型本身实现 `Ord`（测试类型已派生）。
///   / The `ElemKind` child-machine path works for non-`Vec` sequences; set
///   elements require the user type to implement `Ord` (derived here).
/// - 手段 / Method：JSON 编码解码 `SeqUserContainers`。
///   / Encode/decode `SeqUserContainers` as JSON.
/// - 判定 / Criteria：JSON 文本一致；解码结果等于原值。
///   / JSON text matches; decoding returns the value.
#[test]
fn derive_seq_user_containers_() {
    let value = SeqUserContainers {
        users: VecDeque::from([nested_leaf_()]),
        set_users: BTreeSet::from([SetItem {
            id: 2u64,
            tag: 3u64,
        }]),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, SeqUserContainers>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"users":[{"id":5,"name":"x"}],"#,
            r#""set_users":[{"id":2,"tag":3}]}"#,
        )
        .as_bytes()
    );
    let parser = SeqUserContainers::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, SeqUserContainers>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 `BinaryHeap` 作为序列容器的编解码（元素顺序按堆内部顺序，不保证还原）。
/// Verify `BinaryHeap` sequence encoding/decoding (order not preserved).
///
/// - 目标 / Goal：`BinaryHeap` 的 wire 是序列、解码按元素重建堆；不要求迭代
///   顺序相等。
///   / `BinaryHeap` wire is a sequence and decoding rebuilds the heap; iteration
///   order is not required to match.
/// - 手段 / Method：JSON 编码 `BinaryHeap<u64>` 字段后解码，比较排序后的元素。
///   / Encode a `BinaryHeap<u64>` field as JSON, decode it, compare sorted
///   elements.
/// - 判定 / Criteria：编码是长度 3 的数组；解码后排序元素与原始集合一致。
///   / The wire is a length-3 array; sorted decoded elements equal the original
///   set.
#[test]
fn derive_binary_heap_() {
    #[derive(Debug, Encode, Decode)]
    struct HeapHolder {
        heap: BinaryHeap<u64>,
        tail: bool,
    }

    let value = HeapHolder {
        heap: BinaryHeap::from([3u64, 1u64, 2u64]),
        tail: true,
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, HeapHolder>(&mut encoder)
    };
    let text = core::str::from_utf8(&bytes).expect("JSON 必须是 UTF-8");
    assert!(text.contains(r#""heap":[3,1,2]"#) || text.contains(r#""heap":[3,2,1]"#));
    let parser = HeapHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, HeapHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded.tail, value.tail);
    let mut original: Vec<u64> = value.heap.into_iter().collect();
    let mut roundtrip: Vec<u64> = decoded.heap.into_iter().collect();
    original.sort_unstable();
    roundtrip.sort_unstable();
    assert_eq!(original, roundtrip);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：数组 / 切片 / owned 切片的用户类型元素
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 含定长数组用户类型元素（含 `N = 0`）的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ArrayUserHolder {
    items: [NestedLeaf; 2],
    empty: [NestedLeaf; 0],
}

/// 含 owned 切片用户类型元素的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OwnedSliceUserHolder {
    boxed: Box<[NestedLeaf]>,
}

/// 含借入切片用户类型元素的派生结构体（只编码）。
#[derive(Debug, PartialEq, Encode)]
struct SliceUserEnc<'a> {
    items: &'a [NestedLeaf],
}

/// 验证 `[Inner; N]` 的定长数组编解码（含 N = 0）。
/// Verify fixed-size arrays of user types, including N = 0.
///
/// - 目标 / Goal：数组按定长 arity 编解码，每个位置由独立子机解码；空数组
///   直接 `SeqBegin/SeqEnd`。
///   / Arrays encode/decode with fixed arity, each position decoded by its own
///   child machine; empty arrays use `SeqBegin/SeqEnd` directly.
/// - 手段 / Method：JSON/MP 1 字节窗口编码解码 `ArrayUserHolder`。
///   / Encode/decode `ArrayUserHolder` with 1-byte JSON/MP windows.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both formats decode back to the value.
#[test]
fn derive_array_user_type_() {
    let value = ArrayUserHolder {
        items: [nested_leaf_(), nested_leaf_()],
        empty: [],
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArrayUserHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"items":[{"id":5,"name":"x"},{"id":5,"name":"x"}],"#,
            r#""empty":[]}"#,
        )
        .as_bytes()
    );
    let parser = ArrayUserHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, ArrayUserHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, ArrayUserHolder>(&mut encoder)
    };
    let parser = ArrayUserHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, ArrayUserHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 `Box<[Inner]>` 的 owned 切片用户类型元素编解码。
/// Verify owned slices with user-type elements.
///
/// - 目标 / Goal：owned 切片容器先累积 `Vec<Inner>` 再转入容器；编码按元素
///   逐个委托子 generator。
///   / Owned slice containers accumulate `Vec<Inner>` then convert into the
///   container; encoding delegates each element to a child generator.
/// - 手段 / Method：JSON/MP 1 字节窗口编码解码 `OwnedSliceUserHolder`。
///   / Encode/decode `OwnedSliceUserHolder` with 1-byte JSON/MP windows.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both formats decode back to the value.
#[test]
fn derive_owned_slice_user_type_() {
    let value = OwnedSliceUserHolder {
        boxed: vec![nested_leaf_()].into_boxed_slice(),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OwnedSliceUserHolder>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"boxed":[{"id":5,"name":"x"}]}"#);
    let parser = OwnedSliceUserHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, OwnedSliceUserHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, OwnedSliceUserHolder>(&mut encoder)
    };
    let parser = OwnedSliceUserHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded =
        decode_1byte_::<_, OwnedSliceUserHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 `&[Inner]` 借入切片的用户类型元素编码（解码属 P3）。
/// Verify encoding of borrowed slices with user-type elements.
///
/// - 目标 / Goal：切片编码按元素逐个委托子 generator，不需要 allocator。
///   / Slice encoding delegates each element to a child generator and needs no
///   allocator.
/// - 手段 / Method：用 JSON/MP encoder 1 字节窗口编码 `SliceUserEnc`。
///   / Encode `SliceUserEnc` with JSON/MP 1-byte windows.
/// - 判定 / Criteria：JSON 文本一致；MP 以 map 头开始且包含嵌套 struct 字节。
///   / JSON text matches; MP starts with a map header and contains nested
///   struct bytes.
#[test]
fn derive_slice_user_encode_() {
    let items = [nested_leaf_()];
    let value = SliceUserEnc { items: &items };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, SliceUserEnc<'_>>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"items":[{"id":5,"name":"x"}]}"#);
    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, SliceUserEnc<'_>>(&mut encoder)
    };
    assert_eq!(mp_bytes.first(), Some(&0x81u8));
    assert!(mp_bytes.len() > 4usize);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：自由 map（BTreeMap<K, V>）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

use std::collections::BTreeMap;

/// 含自由 map 字段的派生结构体（String / 整数 key；leaf / 用户类型 value）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MapHolder {
    counts: BTreeMap<abs_str::String<Global>, u64>,
    by_id: BTreeMap<u64, NestedLeaf>,
    ints: BTreeMap<i64, u64>,
    empty: BTreeMap<u64, u64>,
}

/// 验证 `BTreeMap<K, V>` 的 JSON/MP 往返与精确 wire。
/// Verify `BTreeMap<K, V>` JSON/MP round-trip and exact wire.
///
/// - 目标 / Goal：map 用自由 key 协议读写；JSON key 只能是字符串（整数 key
///   格式化/解析为十进制），MP 是普通 map；空 map 写 `{}`/fixmap(0)。
///   / Maps use the free-key protocol; JSON keys are strings (integer keys are
///   formatted/parsed as decimal), MP uses a normal map; empty maps write
///   `{}`/fixmap(0).
/// - 手段 / Method：构造含 String / u64 / i64 key、leaf 与用户类型 value 的
///   `MapHolder`，JSON/MP 1 字节窗口编码后解码。
///   / Build a `MapHolder` with String/u64/i64 keys and leaf/user-type values,
///   encode and decode with JSON/MP 1-byte windows.
/// - 判定 / Criteria：JSON 文本按 key 有序迭代；两种格式解码结果等于原值。
///   / JSON text follows sorted key iteration; both formats decode back to the
///   value.
#[test]
fn derive_btree_map_() {
    let value = MapHolder {
        counts: {
            let mut map = BTreeMap::new();
            map.insert(AbsString::from_str_in("b", Global), 2u64);
            map.insert(AbsString::from_str_in("a", Global), 1u64);
            map
        },
        by_id: {
            let mut map = BTreeMap::new();
            map.insert(7u64, nested_leaf_());
            map
        },
        ints: {
            let mut map = BTreeMap::new();
            map.insert(-2i64, 3u64);
            map.insert(1i64, 4u64);
            map
        },
        empty: BTreeMap::new(),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, MapHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"counts":{"a":1,"b":2},"by_id":{"7":{"id":5,"name":"x"}},"#,
            r#""ints":{"-2":3,"1":4},"empty":{}}"#,
        )
        .as_bytes()
    );
    let parser = MapHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, MapHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, MapHolder>(&mut encoder)
    };
    let parser = MapHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, MapHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：std 集合（HashSet / HashMap）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

use std::collections::{HashMap, HashSet};

/// 可选自由 map 字段（`Option<BTreeMap>` / `Option<HashMap>` / 内联序列 value）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OptionalMaps {
    maybe_leaf: Option<BTreeMap<u64, u64>>,
    maybe_nested: Option<BTreeMap<u64, Vec<u64>>>,
    maybe_user: Option<HashMap<u64, NestedLeaf>>,
}

/// 构造全部为 `Some` 的可选 map 样例。
fn optional_maps_full_() -> OptionalMaps {
    let mut maybe_leaf = BTreeMap::new();
    maybe_leaf.insert(1u64, 2u64);
    let mut maybe_nested = BTreeMap::new();
    maybe_nested.insert(3u64, vec![4u64, 5u64]);
    let mut maybe_user = HashMap::new();
    maybe_user.insert(
        6u64,
        NestedLeaf {
            id: 7u64,
            name: AbsString::from_str_in("x", Global),
        },
    );
    OptionalMaps {
        maybe_leaf: Some(maybe_leaf),
        maybe_nested: Some(maybe_nested),
        maybe_user: Some(maybe_user),
    }
}

/// 构造全部为 `None` 的可选 map 样例。
fn optional_maps_empty_() -> OptionalMaps {
    OptionalMaps {
        maybe_leaf: None,
        maybe_nested: None,
        maybe_user: None,
    }
}

/// 验证 `Option<map>` 的 JSON/MP 往返（Absent / Null 两种表示）。
/// Verify `Option<map>` JSON/MP round-trips under Absent and Null.
///
/// - 目标 / Goal：解码在字段位置用 `NeedMapBeginOrNull` 区分显式 null 与 map
///   头；编码方向不需要新动作，`None` 在 Absent 下省略、Null 下写显式 null。
///   / Decoding distinguishes explicit null from a map header via
///   `NeedMapBeginOrNull`; encoding needs no new action, and `None` is omitted
///   under Absent while Null writes explicit null.
/// - 手段 / Method：对全 `Some` 与全 `None` 两个样例分别用 JSON Absent、JSON
///   Null、MP MapTag Absent 编码，断言 JSON 文本后 1 字节窗口解码回原值。
///   / Encode the all-`Some` and all-`None` samples with JSON Absent, JSON Null
///   and MP MapTag Absent, assert the JSON text, then decode with 1-byte windows.
/// - 判定 / Criteria：JSON 文本与声明顺序一致；三种配置解码结果等于原值。
///   / The JSON text matches declaration order; all three configs decode back to
///   the original value.
#[test]
fn derive_option_maps_() {
    let full = optional_maps_full_();
    let empty = optional_maps_empty_();

    // JSON Absent：None 字段省略。
    let json = json_config_();
    let full_bytes = {
        let generator = full.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OptionalMaps>(&mut encoder)
    };
    assert_eq!(
        full_bytes.as_slice(),
        br#"{"maybe_leaf":{"1":2},"maybe_nested":{"3":[4,5]},"maybe_user":{"6":{"id":7,"name":"x"}}}"#
    );
    let parser = OptionalMaps::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, OptionalMaps>(decoder, &full_bytes).expect("全 Some 解码不应失败");
    assert_eq!(decoded, full);

    let empty_bytes = {
        let generator = empty.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OptionalMaps>(&mut encoder)
    };
    assert_eq!(empty_bytes.as_slice(), b"{}");
    let parser = OptionalMaps::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, OptionalMaps>(decoder, &empty_bytes).expect("全 None 解码不应失败");
    assert_eq!(decoded, empty);

    // JSON Null：None 字段写显式 null。
    let json = json_null_config_();
    let empty_bytes = {
        let generator = empty.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, OptionalMaps>(&mut encoder)
    };
    for key in ["maybe_leaf", "maybe_nested", "maybe_user"] {
        let needle = format!(r#""{key}":null"#);
        assert!(
            empty_bytes
                .windows(needle.len())
                .any(|window| window == needle.as_bytes()),
            "JSON Null 表示下 {key} 应写成 null：{}",
            String::from_utf8_lossy(&empty_bytes),
        );
    }
    let parser = OptionalMaps::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, OptionalMaps>(decoder, &empty_bytes)
        .expect("Null 表示的 None 解码不应失败");
    assert_eq!(decoded, empty);

    // MP MapTag Absent 往返。
    let mp = mp_map_tag_config_();
    for value in [full, empty] {
        let mp_bytes = {
            let generator = value.denco_encoder(&mp.message);
            let mut encoder = MpEncoder::new(generator, mp);
            encode_1byte_::<_, OptionalMaps>(&mut encoder)
        };
        let parser = OptionalMaps::denco_decoder(&mp.message);
        let decoder = MpDecoder::new(parser, mp);
        let decoded =
            decode_1byte_::<_, OptionalMaps>(decoder, &mp_bytes).expect("MP 解码不应失败");
        assert_eq!(decoded, value);
    }
}

/// 含 std 集合容器的派生结构体（需要 std）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct HashHolder {
    set: HashSet<u64>,
    map: HashMap<u64, NestedLeaf>,
    str_map: HashMap<abs_str::String<Global>, u64>,
}

/// 验证 `HashSet` / `HashMap` 的 JSON/MP 往返（迭代顺序不确定）。
/// Verify `HashSet` / `HashMap` JSON/MP round-trip (iteration order unspecified).
///
/// - 目标 / Goal：std 集合复用「未知长度序列 / 自由 map」协议；解码用
///   `Default` 构造容器、`insert` 插入；编码顺序按容器迭代顺序。
///   / std collections reuse the unknown-length sequence / free-map protocols;
///   decoding constructs via `Default` and inserts; encoding follows iteration
///   order.
/// - 手段 / Method：单元素用例断言精确 JSON wire；多元素用例只断言
///   JSON/MP 1 字节窗口解码结果等于原值。
///   / Single-element cases assert exact JSON wire; multi-element cases only
///   assert JSON/MP 1-byte decode round-trips.
/// - 判定 / Criteria：单元素 JSON 文本一致；两种格式解码结果等于原值。
///   / Single-element JSON text matches; both formats decode back to the value.
#[test]
fn derive_std_collections_() {
    let single = HashHolder {
        set: HashSet::from([7u64]),
        map: HashMap::from([(3u64, nested_leaf_())]),
        str_map: HashMap::from([(AbsString::from_str_in("k", Global), 9u64)]),
    };
    let json = json_config_();
    let bytes = {
        let generator = single.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, HashHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"set":[7],"map":{"3":{"id":5,"name":"x"}},"#,
            r#""str_map":{"k":9}}"#,
        )
        .as_bytes()
    );
    let parser = HashHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, HashHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, single);

    let multi = HashHolder {
        set: HashSet::from([1u64, 2u64, 3u64]),
        map: HashMap::from([(1u64, nested_leaf_()), (2u64, nested_leaf_())]),
        str_map: HashMap::from([
            (AbsString::from_str_in("a", Global), 1u64),
            (AbsString::from_str_in("b", Global), 2u64),
        ]),
    };
    let bytes = {
        let generator = multi.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, HashHolder>(&mut encoder)
    };
    let parser = HashHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, HashHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, multi);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = multi.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, HashHolder>(&mut encoder)
    };
    let parser = HashHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, HashHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, multi);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：单值包装容器 Box/Rc/Arc<T>
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 含单值包装容器字段的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct WrappedHolder {
    boxed: Box<NestedLeaf>,
    num: std::rc::Rc<u64>,
    text: std::sync::Arc<abs_str::String<Global>>,
    boxed_num: Box<u64, TestAlloc>,
}

/// 验证 `Box<T>` / `Rc<T>` / `Arc<T>` 单值包装的编解码。
/// Verify single-value `Box<T>` / `Rc<T>` / `Arc<T>` wrappers.
///
/// - 目标 / Goal：包裹用户类型走子机后再包装；包裹 leaf 直接解出再包装；
///   `Box<T, A>` 解码用 `Box::new_in(A::default())`，编码解引用后借用。
///   / User-type wrappers decode through the child machine then wrap; leaf
///   wrappers decode the leaf then wrap; `Box<T, A>` uses
///   `Box::new_in(A::default())`, encoding borrows through the deref.
/// - 手段 / Method：JSON/MP 1 字节窗口编解码 `WrappedHolder`。
///   / Encode/decode `WrappedHolder` with JSON/MP 1-byte windows.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both formats decode back to the value.
#[test]
fn derive_wrapped_containers_() {
    let value = WrappedHolder {
        boxed: Box::new(nested_leaf_()),
        num: std::rc::Rc::new(7u64),
        text: std::sync::Arc::new(AbsString::from_str_in("hi", Global)),
        boxed_num: Box::new_in(9u64, TestAlloc),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, WrappedHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"boxed":{"id":5,"name":"x"},"num":7,"text":"hi","boxed_num":9}"#
    );
    let parser = WrappedHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, WrappedHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, WrappedHolder>(&mut encoder)
    };
    let parser = WrappedHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, WrappedHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2：嵌套容器（Vec<Vec<T>> / Vec<Option<Vec<T>>> / BTreeMap<K, Vec<T>>）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 含嵌套内联序列（leaf 内层）的派生结构体；覆盖空内层与可选外层字段。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedSeqHolder {
    matrix: Vec<Vec<u64>>,
    empty_rows: Vec<Vec<u64>>,
    opt_rows: Vec<Option<Vec<u64>>>,
    maybe_matrix: Option<Vec<Vec<u64>>>,
}

/// 含嵌套内联序列（用户类型内层）的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedSeqUserHolder {
    rows: Vec<Vec<NestedLeaf>>,
    maybe_rows: Vec<Option<Vec<NestedLeaf>>>,
}

/// 含 map 内联序列（`BTreeMap<K, Vec<T>>`）的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MapNestedSeqHolder {
    rows: BTreeMap<abs_str::String<Global>, Vec<u64>>,
    users: BTreeMap<u64, Vec<NestedLeaf>>,
    empty: BTreeMap<abs_str::String<Global>, Vec<u64>>,
}

/// 验证 `Vec<Vec<u64>>` / `Vec<Option<Vec<u64>>>` / `Option<Vec<Vec<u64>>>`
/// 的 JSON/MP 1 字节窗口编解码、空内层与精确 wire。
/// Verify leaf nested inline sequences: JSON/MP 1-byte round-trip, empty inner
/// sequences, optional outer elements/fields, exact wire.
///
/// - 目标 / Goal：外层序列元素位用 `ElemKind::Seq` 读内层数组头，内层元素用
///   同一 parser 枚举；`Option<Vec<T>>` 元素显式 null → `None`；空内层写
///   `[]`；`Option<Vec<Vec<T>>>` 字段在 Absent 下省略、Null 下写 null。
///   / The outer element position uses `ElemKind::Seq` to read the inner array
///   header and the same parser enumerates inner elements; `Option<Vec<T>>`
///   elements map an explicit null to `None`; empty inner sequences write `[]`;
///   `Option<Vec<Vec<T>>>` fields are absent under Absent and null under Null.
/// - 手段 / Method：构造含三层/四层字段的样例，JSON/MP 1 字节窗口编码后解码；
///   再断言 JSON 文本与由 FNV tag 拼出的 MP wire 完全一致，并单独验证可选外层
///   字段为 `None` 时 JSON 省略 key。
///   / Build a sample with these fields, encode/decode with JSON/MP 1-byte
///   windows; assert exact JSON text and the MP wire built from FNV tags, then
///   verify a `None` optional outer field omits its JSON key.
/// - 判定 / Criteria：编码字节与预期 wire 完全相等；两种格式解码结果等于原值。
///   / Encoded bytes equal the expected wire; both formats decode back to the
///   value.
#[test]
fn derive_nested_seq_leaf_() {
    let value = NestedSeqHolder {
        matrix: vec![vec![1u64, 2u64], Vec::new(), vec![3u64]],
        empty_rows: vec![Vec::new()],
        opt_rows: vec![None, Some(vec![4u64, 5u64])],
        maybe_matrix: Some(vec![vec![9u64], vec![10u64, 11u64]]),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedSeqHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"matrix":[[1,2],[],[3]],"empty_rows":[[]],"#,
            r#""opt_rows":[null,[4,5]],"maybe_matrix":[[9],[10,11]]}"#,
        )
        .as_bytes()
    );
    let parser = NestedSeqHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, NestedSeqHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let absent = NestedSeqHolder {
        matrix: vec![Vec::new()],
        empty_rows: Vec::new(),
        opt_rows: Vec::new(),
        maybe_matrix: None,
    };
    let absent_bytes = {
        let generator = absent.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedSeqHolder>(&mut encoder)
    };
    assert_eq!(
        absent_bytes.as_slice(),
        br#"{"matrix":[[]],"empty_rows":[],"opt_rows":[]}"#
    );
    let parser = NestedSeqHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, NestedSeqHolder>(decoder, &absent_bytes).expect("解码不应失败");
    assert_eq!(decoded, absent);

    // `OptionRepr::Null` 下可选外层字段写显式 null，解码走 `SeqBeginOrNull`。
    let null_config = JsonFormatConfig::new(abs_denco::message::MessageConfig {
        order: abs_denco::message::OrderPolicy::Any,
        unknown: abs_denco::message::UnknownPolicy::Error,
        duplicate: abs_denco::message::DuplicatePolicy::Error,
        option_repr: OptionRepr::Null,
    });
    let null_bytes = {
        let generator = absent.denco_encoder(&null_config.message);
        let mut encoder = JsonEncoder::new(generator, null_config);
        encode_1byte_::<_, NestedSeqHolder>(&mut encoder)
    };
    assert_eq!(
        null_bytes.as_slice(),
        br#"{"matrix":[[]],"empty_rows":[],"opt_rows":[],"maybe_matrix":null}"#
    );
    let parser = NestedSeqHolder::denco_decoder(&null_config.message);
    let decoder = JsonDecoder::new(parser, null_config);
    let decoded = decode_1byte_::<_, NestedSeqHolder>(decoder, &null_bytes).expect("解码不应失败");
    assert_eq!(decoded, absent);

    let mp = mp_map_tag_config_();
    let tags = resolve_tags16_(&["matrix", "empty_rows", "opt_rows", "maybe_matrix"]);
    let mut expected = vec![0x84u8];
    let push_tag = |expected: &mut Vec<u8>, tag: u32| {
        let tag_bytes = (tag as u16).to_be_bytes();
        expected.extend_from_slice(&[0xcd, tag_bytes[0], tag_bytes[1]]);
    };
    push_tag(&mut expected, tags[0]);
    expected.extend_from_slice(&[0x93, 0x92, 1, 2, 0x90, 0x91, 3]);
    push_tag(&mut expected, tags[1]);
    expected.extend_from_slice(&[0x91, 0x90]);
    push_tag(&mut expected, tags[2]);
    expected.extend_from_slice(&[0x92, 0xc0, 0x92, 4, 5]);
    push_tag(&mut expected, tags[3]);
    expected.extend_from_slice(&[0x92, 0x91, 9, 0x92, 10, 11]);
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, NestedSeqHolder>(&mut encoder)
    };
    assert_eq!(mp_bytes, expected);
    let parser = NestedSeqHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, NestedSeqHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证用户类型内层的 `Vec<Vec<Inner>>` / `Vec<Option<Vec<Inner>>>` 编解码。
/// Verify nested inline sequences with user-type inner elements.
///
/// - 目标 / Goal：内层用户类型元素复用子机槽（child slot + factory），子机
///   `Done` 后把输出推入内层缓冲；可选外层元素 `None` 写 null。
///   / Inner user-type elements reuse the child slot + factory; a finished child
///   is pushed into the inner buffer; an optional outer element `None` writes
///   null.
/// - 手段 / Method：JSON/MP 1 字节窗口编码解码含用户类型内层的样例，并断言
///   JSON 文本。
///   / Encode/decode a sample with user-type inner elements through JSON/MP
///   1-byte windows and assert the JSON text.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both formats decode back to the value.
#[test]
fn derive_nested_seq_user_() {
    let value = NestedSeqUserHolder {
        rows: vec![vec![nested_leaf_()], Vec::new()],
        maybe_rows: vec![None, Some(vec![nested_leaf_()])],
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedSeqUserHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"rows":[[{"id":5,"name":"x"}],[]],"#,
            r#""maybe_rows":[null,[{"id":5,"name":"x"}]]}"#,
        )
        .as_bytes()
    );
    let parser = NestedSeqUserHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, NestedSeqUserHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, NestedSeqUserHolder>(&mut encoder)
    };
    let parser = NestedSeqUserHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded =
        decode_1byte_::<_, NestedSeqUserHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 `BTreeMap<K, Vec<T>>` 的 JSON/MP 往返与精确 wire。
/// Verify `BTreeMap<K, Vec<T>>` JSON/MP round-trip and exact wire.
///
/// - 目标 / Goal：map entry 的 value 是内联序列：解码在 entry value 位置发
///   `NeedSeqBegin`，内层结束后插入 entry 并回到 `NeedEntryOrEnd`；编码用
///   `WriteEntryBegin` + 内层 `WriteSeq*` + `WriteEntryEnd`。
///   / Map entry values are inline sequences: decoding requests `NeedSeqBegin`
///   at the entry value position, inserts on inner completion, then returns to
///   `NeedEntryOrEnd`; encoding uses `WriteEntryBegin` + inner `WriteSeq*` +
///   `WriteEntryEnd`.
/// - 手段 / Method：构造 String / u64 key 与 leaf / 用户类型内层的 map 字段，
///   JSON/MP 1 字节窗口编码解码，并断言 JSON 文本。
///   / Build maps keyed by String/u64 with leaf/user-type inner sequences,
///   encode/decode with JSON/MP 1-byte windows and assert the JSON text.
/// - 判定 / Criteria：JSON 文本按 key 有序；两种格式解码结果等于原值。
///   / JSON text follows key order; both formats decode back to the value.
#[test]
fn derive_map_nested_seq_() {
    let value = MapNestedSeqHolder {
        rows: {
            let mut map = BTreeMap::new();
            map.insert(AbsString::from_str_in("a", Global), vec![1u64, 2u64]);
            map.insert(AbsString::from_str_in("b", Global), Vec::new());
            map
        },
        users: {
            let mut map = BTreeMap::new();
            map.insert(7u64, vec![nested_leaf_()]);
            map
        },
        empty: BTreeMap::new(),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, MapNestedSeqHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"rows":{"a":[1,2],"b":[]},"users":{"7":[{"id":5,"name":"x"}]},"#,
            r#""empty":{}}"#,
        )
        .as_bytes()
    );
    let parser = MapNestedSeqHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, MapNestedSeqHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, MapNestedSeqHolder>(&mut encoder)
    };
    let parser = MapNestedSeqHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, MapNestedSeqHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 含内层 enum 元素的嵌套序列（验证子机自身 `SeqEnd` 与内层序列结束的区分）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedSeqEnumHolder {
    rows: Vec<Vec<Kind>>,
}

/// 验证 `Vec<Vec<enum>>` 的 JSON/MP 往返（内层是 union，子机自身也要收
/// `SeqEnd`）。
/// Verify `Vec<Vec<enum>>` round-trip: the inner element is a union whose child
/// machine consumes its own `SeqEnd`, distinct from the inline sequence end.
///
/// - 目标 / Goal：内层用户类型是 enum 时，父机用 active 标记区分「子机自己的
///   union 结束」与「内层序列结束」，不能把子机的 `SeqEnd` 误判为序列结束。
///   / When the inner user type is an enum, the active flag distinguishes the
///   child's own union end from the inline sequence end.
/// - 手段 / Method：JSON/MP 1 字节窗口编码解码 `Vec<Vec<Kind>>`（含空内层）。
///   / Encode/decode `Vec<Vec<Kind>>` (including an empty inner row) with
///   JSON/MP 1-byte windows.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both formats decode back to the value.
#[test]
fn derive_nested_seq_enum_inner_() {
    let value = NestedSeqEnumHolder {
        rows: vec![vec![Kind::Num(42u64)], Vec::new()],
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedSeqEnumHolder>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"rows":[[["Num",42]],[]]}"#);
    let parser = NestedSeqEnumHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, NestedSeqEnumHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, NestedSeqEnumHolder>(&mut encoder)
    };
    let parser = NestedSeqEnumHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded =
        decode_1byte_::<_, NestedSeqEnumHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 回归：Vec<enum> / Box<[enum]> 解码（子机自身 SeqEnd 与外层 SeqEnd 的区分）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 作为序列元素的派生 enum（显式 tagged：本测试回归的是 tagged 子机的 SeqEnd）。
#[derive(Debug, PartialEq, Encode, Decode)]
#[denco(tagged)]
enum VecElem {
    A(u64),
    B,
}

/// 含 enum 元素序列的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct VecEnumHolder {
    items: Vec<VecElem>,
    boxed: Box<[VecElem]>,
}

/// 验证 `Vec<enum>` / `Box<[enum]>` 的编解码（回归：enum 自身 `SeqEnd` 不得被
/// 误判为外层序列结束）。
/// Verify `Vec<enum>` / `Box<[enum]>` round-trip (regression: the enum's own
/// `SeqEnd` must not be mistaken for the outer sequence end).
///
/// - 目标 / Goal：子机激活期间的事件全部归子机；外层 `SeqEnd` 只在
///   `SeqUserAwaitNext` 状态被消费。
///   / Events while the child is active belong to the child; the outer
///   `SeqEnd` is consumed only in the `SeqUserAwaitNext` state.
/// - 手段 / Method：JSON/MP 1 字节窗口编解码含两种 enum 元素与空序列的样例。
///   / Encode/decode a sample with both variants and an empty sequence through
///   JSON/MP 1-byte windows.
/// - 判定 / Criteria：JSON 文本一致；JSON/MP 解码结果等于原值。
///   / JSON text matches; JSON/MP decode back to the value.
#[test]
fn derive_vec_enum_elements_() {
    let value = VecEnumHolder {
        items: vec![VecElem::A(1u64), VecElem::B, VecElem::A(2u64)],
        boxed: vec![VecElem::B].into_boxed_slice(),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecEnumHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"items":[["A",1],["B",null],["A",2]],"boxed":[["B",null]]}"#
    );
    let parser = VecEnumHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecEnumHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, VecEnumHolder>(&mut encoder)
    };
    let parser = VecEnumHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, VecEnumHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    // 空序列。
    let empty = VecEnumHolder {
        items: Vec::new(),
        boxed: Vec::new().into_boxed_slice(),
    };
    let bytes = {
        let generator = empty.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecEnumHolder>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"items":[],"boxed":[]}"#);
    let parser = VecEnumHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecEnumHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, empty);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2 缺口④：enum payload 容器形态（newtype / tuple / struct variant）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// enum payload 容器测试用的用户类型元素。
#[derive(Clone, Debug, PartialEq, Encode, Decode)]
struct PayloadItem {
    id: u64,
}

/// 覆盖 newtype / tuple / struct variant 的 payload 容器形态。
#[derive(Debug, PartialEq, Encode, Decode)]
enum PayloadKind {
    /// newtype leaf 序列。
    Leaves(Vec<u64>),
    /// newtype 用户类型序列。
    Items(Vec<PayloadItem>),
    /// newtype 自由 map（leaf value）。
    Counts(BTreeMap<u64, u64>),
    /// newtype 自由 map（用户类型 value）。
    Rows(BTreeMap<u64, PayloadItem>),
    /// newtype 单值包装容器（leaf / 用户类型；Box / Rc / Arc）。
    Boxed(Box<u64>),
    BoxedItem(Box<PayloadItem>),
    RcLeaf(Rc<u64>),
    ArcItem(Arc<PayloadItem>),
    /// tuple 元素位置的容器。
    Pair(u64, Vec<u64>),
    TupleItems(Vec<PayloadItem>, BTreeMap<u64, u64>),
    /// struct variant 字段位置的容器（含 `Option<容器>` 的 None 边界）。
    Named {
        items: Vec<PayloadItem>,
        counts: BTreeMap<u64, u64>,
        maybe_items: Option<Vec<PayloadItem>>,
        maybe_counts: Option<BTreeMap<u64, u64>>,
    },
}

/// 构造 `Named` 全部容器字段为 `Some` / 非空的样例。
fn payload_kind_named_full_() -> PayloadKind {
    let mut counts = BTreeMap::new();
    counts.insert(2u64, 3u64);
    let mut maybe_counts = BTreeMap::new();
    maybe_counts.insert(5u64, 6u64);
    PayloadKind::Named {
        items: vec![PayloadItem { id: 1u64 }],
        counts,
        maybe_items: Some(vec![PayloadItem { id: 4u64 }]),
        maybe_counts: Some(maybe_counts),
    }
}

/// 构造 `Named` 容器字段为空集合 / `None` 的边界样例。
fn payload_kind_named_none_() -> PayloadKind {
    PayloadKind::Named {
        items: Vec::new(),
        counts: BTreeMap::new(),
        maybe_items: None,
        maybe_counts: None,
    }
}

/// 构造 JSON 精确文本与值的用例表（覆盖空集合 / 用户类型元素 / 包装容器）。
fn payload_kind_json_cases_() -> Vec<(PayloadKind, &'static [u8])> {
    let mut counts = BTreeMap::new();
    counts.insert(1u64, 2u64);
    counts.insert(3u64, 4u64);
    let mut rows = BTreeMap::new();
    rows.insert(5u64, PayloadItem { id: 6u64 });
    let mut tuple_map = BTreeMap::new();
    tuple_map.insert(1u64, 2u64);
    vec![
        (PayloadKind::Leaves(Vec::new()), br#"["Leaves",[]]"#.as_slice()),
        (
            PayloadKind::Leaves(vec![1u64, 2u64]),
            br#"["Leaves",[1,2]]"#.as_slice(),
        ),
        (PayloadKind::Items(Vec::new()), br#"["Items",[]]"#.as_slice()),
        (
            PayloadKind::Items(vec![PayloadItem { id: 5u64 }, PayloadItem { id: 6u64 }]),
            br#"["Items",[{"id":5},{"id":6}]]"#.as_slice(),
        ),
        (
            PayloadKind::Counts(BTreeMap::new()),
            br#"["Counts",{}]"#.as_slice(),
        ),
        (
            PayloadKind::Counts(counts),
            br#"["Counts",{"1":2,"3":4}]"#.as_slice(),
        ),
        (
            PayloadKind::Rows(rows),
            br#"["Rows",{"5":{"id":6}}]"#.as_slice(),
        ),
        (
            PayloadKind::Boxed(Box::new(7u64)),
            br#"["Boxed",7]"#.as_slice(),
        ),
        (
            PayloadKind::BoxedItem(Box::new(PayloadItem { id: 8u64 })),
            br#"["BoxedItem",{"id":8}]"#.as_slice(),
        ),
        (
            PayloadKind::RcLeaf(Rc::new(9u64)),
            br#"["RcLeaf",9]"#.as_slice(),
        ),
        (
            PayloadKind::ArcItem(Arc::new(PayloadItem { id: 10u64 })),
            br#"["ArcItem",{"id":10}]"#.as_slice(),
        ),
        (
            PayloadKind::Pair(9u64, vec![10u64, 11u64]),
            br#"["Pair",[9,[10,11]]]"#.as_slice(),
        ),
        (
            PayloadKind::TupleItems(vec![PayloadItem { id: 1u64 }], tuple_map),
            br#"["TupleItems",[[{"id":1}],{"1":2}]]"#.as_slice(),
        ),
        (
            payload_kind_named_full_(),
            br#"["Named",{"items":[{"id":1}],"counts":{"2":3},"maybe_items":[{"id":4}],"maybe_counts":{"5":6}}]"#
                .as_slice(),
        ),
        (
            payload_kind_named_none_(),
            br#"["Named",{"items":[],"counts":{}}]"#.as_slice(),
        ),
    ]
}

/// 验证 enum payload 容器形态在 JSON 下的精确文本与 1 字节窗口往返。
/// Verify enum payload container shapes: exact JSON text and 1-byte round-trip.
///
/// - 目标 / Goal：newtype / tuple / struct variant 的 payload 元素位置支持
///   `Vec<T>`（leaf / 用户类型）、自由 `map`、`Box<T>` 包装容器；struct variant
///   字段的 `Option<容器>` 为 `None` 时按 Absent 语义省略 key。
///   / Payload positions of newtype/tuple/struct variants support `Vec<T>`
///   (leaf/user type), free maps and `Box<T>` wrappers; a `None` optional
///   container field of a struct variant is absent under Absent semantics.
/// - 手段 / Method：对每个用例用派生入口 + `JsonEncoder` 1 字节窗口编码，
///   再用 `JsonDecoder` 1 字节窗口解码。
///   / Encode each case through the derived entry with a 1-byte `JsonEncoder`
///   window, then decode with a 1-byte `JsonDecoder` window.
/// - 判定 / Criteria：编码文本与预期完全一致；解码结果等于原值。
///   / Encoded text matches exactly and decoding returns the original value.
#[test]
fn derive_enum_payload_containers_json_() {
    let config = json_config_();
    for (value, expected) in payload_kind_json_cases_() {
        let bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_1byte_::<_, PayloadKind>(&mut encoder)
        };
        assert_eq!(bytes.as_slice(), expected, "JSON 文本不符：{value:?}");
        let parser = PayloadKind::denco_decoder(&config.message);
        let decoder = JsonDecoder::new(parser, config);
        let decoded = decode_1byte_::<_, PayloadKind>(decoder, &bytes).expect("解码不应失败");
        assert_eq!(decoded, value);
    }
}

/// 验证 enum payload 容器形态在 MP 下的 1 字节窗口往返与部分精确 wire。
/// Verify enum payload containers in MP: 1-byte round-trip and exact wire.
///
/// - 目标 / Goal：payload 容器在 MP MapTag 布局下按普通数组 / map / 值编码，
///   外层仍是 `[variant_tag, payload]` 2 元数组；空集合写空头。
///   / Payload containers use plain arrays/maps/values in MP MapTag layout
///   while the outer shape stays a `[variant_tag, payload]` two-element array;
///   empty collections write empty headers.
/// - 手段 / Method：用 `map_tag_default()` 编码全部用例并 1 字节解码；对
///   `Leaves` / `Pair` / `Counts` / `Named(空)` 逐字节与手算 wire 比较。
///   / Encode all cases with `map_tag_default()` and decode with 1-byte
///   windows; compare `Leaves` / `Pair` / `Counts` / empty `Named` byte-wise
///   against hand-built wire.
/// - 判定 / Criteria：手算 wire 完全一致；全部用例解码结果等于原值。
///   / Hand-built wire matches exactly; every case decodes back to its value.
#[test]
fn derive_enum_payload_containers_mp_() {
    let config = mp_map_tag_config_();
    let variant_tags = resolve_tags16_(&[
        "Leaves",
        "Items",
        "Counts",
        "Rows",
        "Boxed",
        "BoxedItem",
        "RcLeaf",
        "ArcItem",
        "Pair",
        "TupleItems",
        "Named",
    ]);
    let item_field_tags = resolve_tags16_(&["id"]);
    let named_field_tags = resolve_tags16_(&["items", "counts", "maybe_items", "maybe_counts"]);

    let mut counts = BTreeMap::new();
    counts.insert(1u64, 2u64);
    counts.insert(3u64, 4u64);

    // 手算 wire：`[tag, [1, 2]]`。
    let mut leaves_wire = vec![0x92u8];
    push_u16_tag_(&mut leaves_wire, variant_tags[0]);
    leaves_wire.extend_from_slice(&[0x92, 0x01, 0x02]);

    // 手算 wire：`[tag, [9, [10, 11]]]`。
    let mut pair_wire = vec![0x92u8];
    push_u16_tag_(&mut pair_wire, variant_tags[8]);
    pair_wire.extend_from_slice(&[0x92, 0x09, 0x92, 0x0a, 0x0b]);

    // 手算 wire：`[tag, {1: 2, 3: 4}]`。
    let mut counts_wire = vec![0x92u8];
    push_u16_tag_(&mut counts_wire, variant_tags[2]);
    counts_wire.extend_from_slice(&[0x82, 0x01, 0x02, 0x03, 0x04]);

    // 手算 wire：`[tag, {"items": [], "counts": {}}]`（None 字段 Absent）。
    let mut named_none_wire = vec![0x92u8];
    push_u16_tag_(&mut named_none_wire, variant_tags[10]);
    named_none_wire.push(0x82);
    push_u16_tag_(&mut named_none_wire, named_field_tags[0]);
    named_none_wire.push(0x90);
    push_u16_tag_(&mut named_none_wire, named_field_tags[1]);
    named_none_wire.push(0x80);

    let exact_cases: Vec<(PayloadKind, Vec<u8>)> = vec![
        (PayloadKind::Leaves(vec![1u64, 2u64]), leaves_wire),
        (PayloadKind::Pair(9u64, vec![10u64, 11u64]), pair_wire),
        (PayloadKind::Counts(counts), counts_wire),
        (payload_kind_named_none_(), named_none_wire),
    ];
    let mut all_cases: Vec<PayloadKind> = exact_cases
        .iter()
        .map(|(value, _)| match value {
            PayloadKind::Leaves(items) => PayloadKind::Leaves(items.clone()),
            PayloadKind::Pair(head, tail) => PayloadKind::Pair(*head, tail.clone()),
            PayloadKind::Counts(map) => PayloadKind::Counts(map.clone()),
            payload => match payload {
                PayloadKind::Named {
                    items,
                    counts,
                    maybe_items,
                    maybe_counts,
                } => PayloadKind::Named {
                    items: items.clone(),
                    counts: counts.clone(),
                    maybe_items: maybe_items.clone(),
                    maybe_counts: maybe_counts.clone(),
                },
                _ => payload_kind_named_none_(),
            },
        })
        .collect();
    all_cases.extend(
        payload_kind_json_cases_()
            .into_iter()
            .map(|(value, _)| value),
    );

    for value in all_cases {
        let bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_1byte_::<_, PayloadKind>(&mut encoder)
        };
        let parser = PayloadKind::denco_decoder(&config.message);
        let decoder = MpDecoder::new(parser, config);
        let decoded = decode_1byte_::<_, PayloadKind>(decoder, &bytes).expect("解码不应失败");
        assert_eq!(decoded, value);
    }

    for (value, expected) in exact_cases {
        let bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_1byte_::<_, PayloadKind>(&mut encoder)
        };
        assert_eq!(bytes, expected, "MP wire 不符：{value:?}");
    }

    // 用户类型元素子机的 wire：`[tag, [ {"id": 5} ]]`。
    let mut items_wire = vec![0x92u8];
    push_u16_tag_(&mut items_wire, variant_tags[1]);
    items_wire.push(0x91);
    items_wire.push(0x81);
    push_u16_tag_(&mut items_wire, item_field_tags[0]);
    items_wire.push(0x05);
    let value = PayloadKind::Items(vec![PayloadItem { id: 5u64 }]);
    let bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_1byte_::<_, PayloadKind>(&mut encoder)
    };
    assert_eq!(bytes, items_wire);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2 缺口⑤：map 作为序列元素（Vec<BTreeMap> / Vec<Option<map>>）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 含 `Vec<map>` / `Vec<Option<map>>` / `Option<Vec<map>>` 字段的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct VecMapHolder {
    leaf_rows: Vec<BTreeMap<u64, u64>>,
    user_rows: Vec<BTreeMap<u64, NestedLeaf>>,
    maybe_rows: Vec<Option<BTreeMap<u64, u64>>>,
    opt_leaf_rows: Option<Vec<BTreeMap<u64, u64>>>,
}

/// 构造容器全部非空 / 元素含 `None` 的样例。
fn vec_map_full_() -> VecMapHolder {
    let mut leaf_one = BTreeMap::new();
    leaf_one.insert(1u64, 2u64);
    let mut leaf_two = BTreeMap::new();
    leaf_two.insert(3u64, 4u64);
    let mut user_one = BTreeMap::new();
    user_one.insert(5u64, nested_leaf_());
    let mut maybe_some = BTreeMap::new();
    maybe_some.insert(1u64, 2u64);
    let mut opt_one = BTreeMap::new();
    opt_one.insert(7u64, 8u64);
    VecMapHolder {
        leaf_rows: vec![leaf_one, leaf_two],
        user_rows: vec![user_one],
        maybe_rows: vec![Some(maybe_some), None],
        opt_leaf_rows: Some(vec![opt_one]),
    }
}

/// 构造容器全部为空 / `None` 的边界样例。
fn vec_map_empty_() -> VecMapHolder {
    VecMapHolder {
        leaf_rows: Vec::new(),
        user_rows: Vec::new(),
        maybe_rows: Vec::new(),
        opt_leaf_rows: None,
    }
}

/// 构造 `Vec<Option<map>>` 只有一个显式 `None` 元素、外层序列为 `None` 的样例。
fn vec_map_null_() -> VecMapHolder {
    VecMapHolder {
        leaf_rows: Vec::new(),
        user_rows: Vec::new(),
        maybe_rows: vec![None],
        opt_leaf_rows: None,
    }
}

/// 验证 `Vec<map>` 系列字段在 JSON（Absent）与 MP MapTag 下的文本与 1 字节
/// 窗口往返（含精确 MP wire）。
/// Verify `Vec<map>` fields under JSON (Absent) and MP MapTag with 1-byte
/// windows, including exact MP wire.
///
/// - 目标 / Goal：序列元素是自由 map 时，解码用 `ElemKind::Map` 读元素 map
///   头并在同一 parser 内枚举 entry；leaf value 直接插入、用户类型 value 走
///   子机；`Vec<Option<map>>` 的元素 `None` 写成显式 null；外层 `Option<Vec>`
///   为 `None` 时按 Absent 省略字段；空容器写空头。
///   / A free-map sequence element is read via `ElemKind::Map` and its entries
///   are enumerated in the same parser (leaf values inserted directly, user
///   values routed through child machines). `None` elements become explicit
///   nulls, `None` optional outer sequences are absent, empty collections write
///   empty headers.
/// - 手段 / Method：编码 `VecMapHolder` 的满/空样例，JSON 断言精确文本，
///   MP 断言精确 wire 并用 1 字节窗口解码。
///   / Encode the full/empty `VecMapHolder`, assert exact JSON text, assert
///   exact MP wire, and decode through 1-byte windows.
/// - 判定 / Criteria：JSON 文本与 MP wire 与手算一致；解码结果等于原值。
///   / JSON text and MP wire match the hand-built expectation; decoding
///   returns the original value.
#[test]
fn derive_vec_map_() {
    let json = json_config_();
    let full = vec_map_full_();
    let full_json = {
        let generator = full.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecMapHolder>(&mut encoder)
    };
    assert_eq!(
        full_json.as_slice(),
        concat!(
            r#"{"leaf_rows":[{"1":2},{"3":4}],"#,
            r#""user_rows":[{"5":{"id":5,"name":"x"}}],"#,
            r#""maybe_rows":[{"1":2},null],"opt_leaf_rows":[{"7":8}]}"#,
        )
        .as_bytes()
    );
    let parser = VecMapHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecMapHolder>(decoder, &full_json).expect("解码不应失败");
    assert_eq!(decoded, full);

    let empty = vec_map_empty_();
    let empty_json = {
        let generator = empty.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecMapHolder>(&mut encoder)
    };
    assert_eq!(
        empty_json.as_slice(),
        br#"{"leaf_rows":[],"user_rows":[],"maybe_rows":[]}"#
    );
    let parser = VecMapHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecMapHolder>(decoder, &empty_json).expect("解码不应失败");
    assert_eq!(decoded, empty);

    // MP MapTag 精确 wire。
    let mp = mp_map_tag_config_();
    let field_tags = resolve_tags16_(&["leaf_rows", "user_rows", "maybe_rows", "opt_leaf_rows"]);
    let nested_tags = resolve_tags16_(&["id", "name"]);
    let mut full_wire = vec![0x84u8];
    push_u16_tag_(&mut full_wire, field_tags[0]);
    full_wire.extend_from_slice(&[0x92, 0x81, 0x01, 0x02, 0x81, 0x03, 0x04]);
    push_u16_tag_(&mut full_wire, field_tags[1]);
    full_wire.extend_from_slice(&[0x91, 0x81, 0x05, 0x82]);
    push_u16_tag_(&mut full_wire, nested_tags[0]);
    full_wire.push(0x05);
    push_u16_tag_(&mut full_wire, nested_tags[1]);
    full_wire.extend_from_slice(&[0xa1, 0x78]);
    push_u16_tag_(&mut full_wire, field_tags[2]);
    full_wire.extend_from_slice(&[0x92, 0x81, 0x01, 0x02, 0xc0]);
    push_u16_tag_(&mut full_wire, field_tags[3]);
    full_wire.extend_from_slice(&[0x91, 0x81, 0x07, 0x08]);
    let full_mp = {
        let generator = full.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, VecMapHolder>(&mut encoder)
    };
    assert_eq!(full_mp, full_wire);
    let parser = VecMapHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, VecMapHolder>(decoder, &full_mp).expect("解码不应失败");
    assert_eq!(decoded, full);

    // MP 空容器（`opt_leaf_rows` 为 None，Absent 省略第 4 个字段）。
    let mut empty_wire = vec![0x83u8];
    for tag in &field_tags[..3] {
        push_u16_tag_(&mut empty_wire, *tag);
        empty_wire.push(0x90);
    }
    let empty_mp = {
        let generator = empty.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, VecMapHolder>(&mut encoder)
    };
    assert_eq!(empty_mp, empty_wire);
    let parser = VecMapHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, VecMapHolder>(decoder, &empty_mp).expect("解码不应失败");
    assert_eq!(decoded, empty);
}

/// 验证 `Option` 采用显式 null 表示（JSON Null 与 MP MapTag + Null）时
/// `Vec<Option<map>>` 元素与 `Option<Vec<map>>` 字段的 1 字节窗口往返。
/// Verify 1-byte round-trips when `Option` uses explicit null representation
/// (JSON Null and MP MapTag + Null) for `Vec<Option<map>>` elements and
/// `Option<Vec<map>>` fields.
///
/// - 目标 / Goal：元素位置 `None` 消费 `TokenEvent::Null` 并 push `None`；
///   外层 `Option<Vec<map>>` 为 `None` 时写 null 而非省略字段。
///   / `None` element positions consume `TokenEvent::Null` and push `None`;
///   a `None` outer optional sequence writes null instead of being absent.
/// - 手段 / Method：用 Null 表示配置编码 `None` 边界样例并 1 字节解码，
///   同时断言 JSON 文本；再对满样例做 1 字节往返。
///   / Encode the `None` boundary sample with null representation and decode
///   through 1-byte windows, asserting the JSON text; also round-trip the full
///   sample.
/// - 判定 / Criteria：JSON 文本符合 null 表示；解码结果等于原值。
///   / JSON text matches the null representation and decoding returns the
///   original value.
#[test]
fn derive_vec_map_null_repr_() {
    let json = json_null_config_();
    let value = vec_map_null_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecMapHolder>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"leaf_rows":[],"user_rows":[],"maybe_rows":[null],"opt_leaf_rows":null}"#
    );
    let parser = VecMapHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecMapHolder>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let full = vec_map_full_();
    let full_bytes = {
        let generator = full.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecMapHolder>(&mut encoder)
    };
    let parser = VecMapHolder::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecMapHolder>(decoder, &full_bytes).expect("解码不应失败");
    assert_eq!(decoded, full);

    // MP：Null 表示下外层字段写 0xc0。
    let mp = mp_map_tag_config_().with_option_repr(OptionRepr::Null);
    let field_tags = resolve_tags16_(&["leaf_rows", "user_rows", "maybe_rows", "opt_leaf_rows"]);
    let mut wire = vec![0x84u8];
    push_u16_tag_(&mut wire, field_tags[0]);
    wire.push(0x90);
    push_u16_tag_(&mut wire, field_tags[1]);
    wire.push(0x90);
    push_u16_tag_(&mut wire, field_tags[2]);
    wire.extend_from_slice(&[0x91, 0xc0]);
    push_u16_tag_(&mut wire, field_tags[3]);
    wire.push(0xc0);
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, VecMapHolder>(&mut encoder)
    };
    assert_eq!(mp_bytes, wire);
    let parser = VecMapHolder::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, VecMapHolder>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 覆盖 `Vec<HashMap>` 与 `VecDeque<BTreeMap>`（其它序列容器）的派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct VecMapVariants {
    hash_rows: Vec<HashMap<u64, u64>>,
    deque_rows: VecDeque<BTreeMap<u64, u64>>,
}

/// 验证 `HashMap` / `VecDeque` 作为 map 序列容器时的往返。
/// Verify round-trips when `HashMap` / `VecDeque` carry map sequence elements.
///
/// - 目标 / Goal：map 元素复用同一个累积/插入状态机，不依赖具体外层容器；
///   `VecDeque` 的 push 与 `HashMap` 的 `default` 构造都走容器种类投影。
///   / Map elements reuse the same accumulate/insert state machine regardless
///   of the outer container; `VecDeque` pushing and `HashMap` default
///   construction both go through the container-kind projection.
/// - 手段 / Method：每个 map 只放一个 entry（避免 `HashMap` 迭代顺序不确定），
///   JSON 断言精确文本并用 1 字节窗口解码；MP 只断言往返。
///   / Put one entry per map (avoiding unstable `HashMap` iteration order),
///   assert exact JSON text and decode with 1-byte windows; for MP only assert
///   the round-trip.
/// - 判定 / Criteria：JSON 文本一致；两种格式解码结果等于原值。
///   / JSON text matches; both formats decode back to the original value.
#[test]
fn derive_vec_map_variants_() {
    let mut hash_one = HashMap::new();
    hash_one.insert(1u64, 2u64);
    let mut deque_one = BTreeMap::new();
    deque_one.insert(3u64, 4u64);
    let value = VecMapVariants {
        hash_rows: vec![hash_one, HashMap::new()],
        deque_rows: VecDeque::from(vec![deque_one]),
    };

    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecMapVariants>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"hash_rows":[{"1":2},{}],"deque_rows":[{"3":4}]}"#
    );
    let parser = VecMapVariants::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecMapVariants>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, VecMapVariants>(&mut encoder)
    };
    let parser = VecMapVariants::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, VecMapVariants>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P2 缺口⑥：容器嵌套深化（内层非 Vec / 内层 Option / map value 内联序列）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 内层容器一般化 + 内层元素 Option 的嵌套序列派生结构体。
///
/// `BinaryHeap` 不实现 `PartialEq`，因此该类型不派生 `PartialEq`，测试用
/// `nested_deep_eq_` 逐字段比较。
#[derive(Debug, Encode, Decode)]
struct NestedDeep {
    /// 内层 VecDeque（leaf）。
    deques: Vec<VecDeque<u64>>,
    /// 内层 VecDeque（用户类型）。
    user_deques: Vec<VecDeque<NestedLeaf>>,
    /// 内层 LinkedList。
    linked: Vec<LinkedList<u64>>,
    /// 内层 BTreeSet（编码按集合迭代顺序）。
    sets: Vec<BTreeSet<u64>>,
    /// 内层 BinaryHeap（单元素保证 wire 稳定）。
    heaps: Vec<BinaryHeap<u64>>,
    /// 内层元素 Option（leaf）。
    opt_elems: Vec<Vec<Option<u64>>>,
    /// 内层元素 Option（用户类型）。
    opt_user_elems: Vec<Vec<Option<NestedLeaf>>>,
}

/// map value 内联序列的内层容器一般化派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedMapDeep {
    deque_rows: BTreeMap<u64, VecDeque<u64>>,
    linked_rows: BTreeMap<u64, LinkedList<u64>>,
    opt_rows: BTreeMap<u64, Vec<Option<u64>>>,
    user_rows: BTreeMap<u64, VecDeque<NestedLeaf>>,
}

/// 既有 `Option<Vec<Vec<T>>>` / `Vec<Option<Vec<T>>>` 形态在 Null 表示下的
/// 回归派生结构体。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedOptionRepr {
    opt_outer: Option<Vec<Vec<u64>>>,
    opt_elem: Vec<Option<Vec<u64>>>,
}

/// 比较两个 `NestedDeep`（`BinaryHeap` 不实现 `PartialEq`，按排序后的元素
/// 序列比较）。
fn nested_deep_eq_(left: &NestedDeep, right: &NestedDeep) -> bool {
    let heap_view = |heaps: &[BinaryHeap<u64>]| -> Vec<Vec<u64>> {
        heaps
            .iter()
            .map(|heap| {
                let mut items: Vec<u64> = heap.iter().copied().collect();
                items.sort_unstable();
                items
            })
            .collect()
    };
    left.deques == right.deques
        && left.user_deques == right.user_deques
        && left.linked == right.linked
        && left.sets == right.sets
        && heap_view(&left.heaps) == heap_view(&right.heaps)
        && left.opt_elems == right.opt_elems
        && left.opt_user_elems == right.opt_user_elems
}

/// 构造嵌套深化满样例。
fn nested_deep_full_() -> NestedDeep {
    NestedDeep {
        deques: vec![VecDeque::from(vec![1u64, 2u64]), VecDeque::from(vec![3u64])],
        user_deques: vec![VecDeque::from(vec![nested_leaf_()])],
        linked: vec![LinkedList::from([4u64, 5u64])],
        sets: vec![BTreeSet::from([2u64, 1u64]), BTreeSet::from([3u64])],
        heaps: vec![BinaryHeap::from([6u64])],
        opt_elems: vec![vec![Some(1u64), None], vec![Some(2u64)]],
        opt_user_elems: vec![vec![Some(nested_leaf_()), None]],
    }
}

/// 构造 map value 内联序列满样例。
fn nested_map_deep_full_() -> NestedMapDeep {
    let mut deque_rows = BTreeMap::new();
    deque_rows.insert(1u64, VecDeque::from(vec![2u64, 3u64]));
    let mut linked_rows = BTreeMap::new();
    linked_rows.insert(4u64, LinkedList::from([5u64]));
    let mut opt_rows = BTreeMap::new();
    opt_rows.insert(6u64, vec![Some(7u64), None]);
    let mut user_rows = BTreeMap::new();
    user_rows.insert(8u64, VecDeque::from(vec![nested_leaf_()]));
    NestedMapDeep {
        deque_rows,
        linked_rows,
        opt_rows,
        user_rows,
    }
}

/// 验证内层非 `Vec` 容器、内层元素 `Option` 的 JSON 文本与 1 字节窗口往返。
/// Verify JSON text and 1-byte round-trips for non-`Vec` inner containers and
/// optional inner elements.
///
/// - 目标 / Goal：`NestedSeq` 的内层容器按 `SeqContainerKind` 投影（构造 /
///   push / 迭代），内层元素为 `Option` 时元素位 `allow_null`、`None` 写显式
///   null；map value 的内联序列同样支持。
///   / The inner container of `NestedSeq` is projected by `SeqContainerKind`
///   (construction, push, iteration); optional inner elements use element-level
///   `allow_null` and write explicit null for `None`. Map-value inline
///   sequences support the same.
/// - 手段 / Method：编码 `NestedDeep` / `NestedMapDeep` 满样例，断言精确 JSON
///   文本，再用 JSON 1 字节窗口解码。
///   / Encode full `NestedDeep` / `NestedMapDeep` samples, assert exact JSON
///   text, then decode through 1-byte JSON windows.
/// - 判定 / Criteria：JSON 文本与手算一致；解码结果等于原值。
///   / JSON text matches the hand-built expectation; decoding returns the value.
#[test]
fn derive_nested_deep_json_() {
    let json = json_config_();
    let value = nested_deep_full_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedDeep>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"deques":[[1,2],[3]],"#,
            r#""user_deques":[[{"id":5,"name":"x"}]],"#,
            r#""linked":[[4,5]],"#,
            r#""sets":[[1,2],[3]],"#,
            r#""heaps":[[6]],"#,
            r#""opt_elems":[[1,null],[2]],"#,
            r#""opt_user_elems":[[{"id":5,"name":"x"},null]]}"#,
        )
        .as_bytes()
    );
    let parser = NestedDeep::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, NestedDeep>(decoder, &bytes).expect("解码不应失败");
    assert!(nested_deep_eq_(&decoded, &value));

    let map_value = nested_map_deep_full_();
    let map_bytes = {
        let generator = map_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedMapDeep>(&mut encoder)
    };
    assert_eq!(
        map_bytes.as_slice(),
        concat!(
            r#"{"deque_rows":{"1":[2,3]},"linked_rows":{"4":[5]},"#,
            r#""opt_rows":{"6":[7,null]},"user_rows":{"8":[{"id":5,"name":"x"}]}}"#,
        )
        .as_bytes()
    );
    let parser = NestedMapDeep::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, NestedMapDeep>(decoder, &map_bytes).expect("解码不应失败");
    assert_eq!(decoded, map_value);
}

/// 验证嵌套深化的 MP 精确 wire 与 1 字节窗口往返。
/// Verify exact MP wire and 1-byte round-trips for deepened nesting.
///
/// - 目标 / Goal：内层集合 / 双端队列与 `Option` 内层元素在 MP 下与 JSON
///   同构（数组 + 显式 nil），wire 与手算一致。
///   / Inner collections / deques and optional inner elements are isomorphic
///   across MP and JSON (arrays + explicit nil), matching hand-built wire.
/// - 手段 / Method：用 `map_tag_default()` 编码 `NestedMapDeep` 并逐字节比较；
///   再编码 `NestedDeep`（含 BinaryHeap / 集合）并 1 字节往返。
///   / Encode `NestedMapDeep` with `map_tag_default()` and compare byte-wise;
///   encode `NestedDeep` (with BinaryHeap / sets) and round-trip via 1-byte
///   windows.
/// - 判定 / Criteria：`NestedMapDeep` wire 完全一致；两种类型的解码结果等于
///   原值。
///   / `NestedMapDeep` wire matches exactly; both decodes return the original
///   values.
#[test]
fn derive_nested_deep_mp_() {
    let mp = mp_map_tag_config_();
    let field_tags = resolve_tags16_(&["deque_rows", "linked_rows", "opt_rows", "user_rows"]);
    let nested_tags = resolve_tags16_(&["id", "name"]);
    let mut wire = vec![0x84u8];
    push_u16_tag_(&mut wire, field_tags[0]);
    wire.extend_from_slice(&[0x81, 0x01, 0x92, 0x02, 0x03]);
    push_u16_tag_(&mut wire, field_tags[1]);
    wire.extend_from_slice(&[0x81, 0x04, 0x91, 0x05]);
    push_u16_tag_(&mut wire, field_tags[2]);
    wire.extend_from_slice(&[0x81, 0x06, 0x92, 0x07, 0xc0]);
    push_u16_tag_(&mut wire, field_tags[3]);
    wire.extend_from_slice(&[0x81, 0x08, 0x91, 0x82]);
    push_u16_tag_(&mut wire, nested_tags[0]);
    wire.push(0x05);
    push_u16_tag_(&mut wire, nested_tags[1]);
    wire.extend_from_slice(&[0xa1, 0x78]);
    let map_value = nested_map_deep_full_();
    let bytes = {
        let generator = map_value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, NestedMapDeep>(&mut encoder)
    };
    assert_eq!(bytes, wire);
    let parser = NestedMapDeep::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, NestedMapDeep>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, map_value);

    let value = nested_deep_full_();
    let bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, NestedDeep>(&mut encoder)
    };
    let parser = NestedDeep::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, NestedDeep>(decoder, &bytes).expect("解码不应失败");
    assert!(nested_deep_eq_(&decoded, &value));

    // 空内层序列与空外层序列。
    let empty = NestedDeep {
        deques: Vec::new(),
        user_deques: Vec::new(),
        linked: Vec::new(),
        sets: Vec::new(),
        heaps: Vec::new(),
        opt_elems: vec![Vec::new()],
        opt_user_elems: vec![Vec::new()],
    };
    let bytes = {
        let generator = empty.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, NestedDeep>(&mut encoder)
    };
    let parser = NestedDeep::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, NestedDeep>(decoder, &bytes).expect("解码不应失败");
    assert!(nested_deep_eq_(&decoded, &empty));
}

/// 验证既有嵌套形态在 `OptionRepr::Null` 下仍可用（回归）。
/// Verify the existing nested shapes still work under `OptionRepr::Null`.
///
/// - 目标 / Goal：`Option<Vec<Vec<T>>>` 字段为 `None` 时写显式 null、
///   `Vec<Option<Vec<T>>>` 的元素 `None` 写 null，与内层容器一般化改动
///   不冲突。
///   / A `None` optional nested field writes explicit null and a `None` element
///   in `Vec<Option<Vec<T>>>` writes null, unaffected by the inner-container
///   generalization.
/// - 手段 / Method：用 `json_null_config_()` 与 MP MapTag + Null 编码，断言
///   JSON 文本并 1 字节往返；再用 Absent 配置断言字段省略。
///   / Encode with `json_null_config_()` and MP MapTag + Null, assert JSON text
///   and 1-byte round-trip; then use the Absent config and assert the field is
///   omitted.
/// - 判定 / Criteria：JSON 文本符合 null 表示 / 省略规则；解码结果等于原值。
///   / JSON text follows the null / omission rules; decoding returns the value.
#[test]
fn derive_nested_option_repr_() {
    let value = NestedOptionRepr {
        opt_outer: None,
        opt_elem: vec![None, Some(vec![1u64])],
    };
    let json = json_null_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, NestedOptionRepr>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"opt_outer":null,"opt_elem":[null,[1]]}"#
    );
    let parser = NestedOptionRepr::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, NestedOptionRepr>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_().with_option_repr(OptionRepr::Null);
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, NestedOptionRepr>(&mut encoder)
    };
    let parser = NestedOptionRepr::denco_decoder(&mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded = decode_1byte_::<_, NestedOptionRepr>(decoder, &mp_bytes).expect("解码不应失败");
    assert_eq!(decoded, value);

    let absent = json_config_();
    let absent_bytes = {
        let generator = value.denco_encoder(&absent.message);
        let mut encoder = JsonEncoder::new(generator, absent);
        encode_1byte_::<_, NestedOptionRepr>(&mut encoder)
    };
    assert_eq!(absent_bytes.as_slice(), br#"{"opt_elem":[null,[1]]}"#);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P3-1：生成物内部改用 allocator provider（旧入口零变化 + 隐藏入口）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 只实现 `Default`（**不**实现 `Clone`）的测试 allocator。
///
/// 用于验证 P3-1 之后旧入口 `denco_decoder` 的有效约束仍是
/// `A: Allocator + Default`，没有被迫新增 `Clone`（owned bump allocator 的既有
/// 用法不应被破坏）。
#[derive(Debug, Default, PartialEq, Eq)]
struct DefaultOnlyAlloc;

// 安全性：`DefaultOnlyAlloc` 只做 `Global` 的透明转发，`allocate` 返回的指针
// 与布局原样来自 `Global`，`deallocate` 再原样交还 `Global`；除此之外不持有
// 任何状态，因此满足 `Allocator` 的安全契约。
unsafe impl Allocator for DefaultOnlyAlloc {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        Global.allocate(layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // 安全性：`ptr` / `layout` 来自本 allocator 的 `allocate`（即 `Global`
        // 分配），按 `Allocator` 契约原样交还 `Global` 释放。
        unsafe { Global.deallocate(ptr, layout) }
    }
}

/// allocator 泛型用户类型：allocator 只要求 `Allocator + Default`（不要求
/// `Clone`），用于覆盖旧入口的兼容性约束。
#[derive(Debug, PartialEq, Encode, Decode)]
struct DefaultOnlyDecode<A: Allocator + Default> {
    data: Vec<u8, A>,
    nums: Vec<u64, A>,
    boxed: Box<[u32], A>,
}

/// 只要求 `A: Allocator`（无 `Default`）的 allocator 泛型用户类型。
///
/// 旧入口 `denco_decoder` 对它的 `A` 有 `Default` 约束（不会生成不可用的调用），
/// P3-1 新增的隐藏入口 `__denco_decoder_in_` 则可用 `A = &'static Global` 这类
/// 无 `Default` 的 arena handle。
// 不派生 `Debug` / `PartialEq`：内置 derive 会给 `A` 自身加 `A: PartialEq`
// 约束，而 `Global` / `&Global` 并不实现这些 trait；测试里按字段比较。
#[derive(Encode, Decode)]
struct HiddenAlloc<A: Allocator> {
    data: Vec<u8, A>,
    nums: Vec<u64, A>,
    title: abs_str::String<A>,
}

/// 断言隐藏入口的 provider 是泛型参数：任意
/// `P: AllocProvider<Global> + Clone` 都能驱动同一份生成物。
///
/// 该函数只用于编译期形状验证 + 测试内调用，不参与公开 API。
///
/// - 目标 / Goal：隐藏入口 `__denco_decoder_in_` 对 provider 类型泛型化。
///   / The hidden entry is generic over the provider type.
/// - 手段 / Method：把传入的 provider 原样转交给 `HiddenAlloc<Global>` 的隐藏入口。
///   / Forward the given provider to `HiddenAlloc<Global>`'s hidden entry.
/// - 判定 / Criteria：返回类型是 `TrMessageDecoder<Output = HiddenAlloc<Global>>`
///   的 opaque 类型（编译通过即证明形状）。
///   / The return type is an opaque `TrMessageDecoder<Output = HiddenAlloc<Global>>`.
fn hidden_decoder_generic_<P>(
    provider: P,
    config: &abs_denco::message::MessageConfig,
) -> impl abs_denco::message::TrMessageDecoder<Output = HiddenAlloc<Global>> + use<P>
where
    P: abs_denco::message::__alloc::AllocProvider<Global> + Clone,
{
    HiddenAlloc::<Global>::__denco_decoder_in_(provider, config)
}

/// 验证旧入口对「`Default` 但不 `Clone`」的 allocator 仍然可用。
/// Verify the old entry still works for a `Default`-but-not-`Clone` allocator.
///
/// - 目标 / Goal：P3-1 把生成物内部的 `<A as Default>::default()` 改成经 provider
///   取值后，旧入口 `denco_decoder` 的有效约束仍只有 `A: Allocator + Default`，
///   `Vec` / `Bytes` / owned 切片三类分配都能完成。
///   / After P3-1 routes allocations through a provider, the old entry still only
///   requires `A: Allocator + Default`; `Vec` / `Bytes` / owned-slice allocation
///   all work.
/// - 手段 / Method：以 `DefaultOnlyAlloc`（只实现 `Default`，未实现 `Clone`）为
///   `A`，JSON 1 字节窗口编码 `DefaultOnlyDecode` 后用旧入口解码。
///   / Encode `DefaultOnlyDecode<DefaultOnlyAlloc>` with JSON 1-byte windows and
///   decode it with the old entry.
/// - 判定 / Criteria：JSON 文本与声明顺序一致；解码结果等于原值。
///   / JSON text matches declaration order; decoding returns the value.
#[test]
fn derive_default_only_allocator_old_entry_() {
    let value = DefaultOnlyDecode::<DefaultOnlyAlloc> {
        data: {
            let mut buffer = Vec::new_in(DefaultOnlyAlloc);
            buffer.extend_from_slice(&[1u8, 2u8]);
            buffer
        },
        nums: {
            let mut buffer = Vec::new_in(DefaultOnlyAlloc);
            buffer.extend_from_slice(&[3u64]);
            buffer
        },
        boxed: {
            let mut buffer: Vec<u32, DefaultOnlyAlloc> = Vec::new_in(DefaultOnlyAlloc);
            buffer.extend_from_slice(&[4u32]);
            buffer.into()
        },
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, DefaultOnlyDecode<DefaultOnlyAlloc>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"data":[1,2],"nums":[3],"boxed":[4]}"#
    );
    let parser = DefaultOnlyDecode::<DefaultOnlyAlloc>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, DefaultOnlyDecode<DefaultOnlyAlloc>>(decoder, &bytes)
        .expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证隐藏入口搭配 `ValueProvider` / `DefaultProvider` 可用且形状可泛型化。
/// Verify the hidden entry works with `ValueProvider` / `DefaultProvider` and is
/// generic over the provider type.
///
/// - 目标 / Goal：P3-1 新增的 `#[doc(hidden)] __denco_decoder_in_(provider, config)`
///   能对「只有 `A: Allocator`」的 allocator 泛型用户类型工作：`A = &'static
///   Global`（无 `Default`）走 `ValueProvider`，`A = Global` 走 `DefaultProvider`；
///   并且 `P` 是真正的泛型参数（`hidden_decoder_generic_` 编译通过）。
///   / The hidden entry works for allocator-generic user types with only
///   `A: Allocator`: `A = &'static Global` (no `Default`) via `ValueProvider`, and
///   `A = Global` via `DefaultProvider`; `P` is a genuine generic parameter.
/// - 手段 / Method：分别构造 `HiddenAlloc<&'static Global>` / `HiddenAlloc<Global>`
///   的值，JSON 1 字节窗口编码后经隐藏入口（直接调用 / 泛型函数）解码。
///   / Build `HiddenAlloc<&'static Global>` / `HiddenAlloc<Global>` values, encode
///   with JSON 1-byte windows, then decode through the hidden entry (direct and
///   generic-helper calls).
/// - 判定 / Criteria：JSON 文本一致；两条路径的解码结果各自等于原值。
///   / JSON text matches; both decode paths return their original values.
#[test]
fn derive_hidden_provider_entry_() {
    let arena: &'static Global = &Global;
    let borrowed_value = HiddenAlloc::<&'static Global> {
        data: {
            let mut buffer = Vec::new_in(arena);
            buffer.extend_from_slice(&[5u8, 6u8]);
            buffer
        },
        nums: {
            let mut buffer = Vec::new_in(arena);
            buffer.extend_from_slice(&[10u64]);
            buffer
        },
        title: AbsString::from_str_in("隐藏入口", arena),
    };
    let json = json_config_();
    let bytes = {
        let generator = borrowed_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, HiddenAlloc<&'static Global>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        "{\"data\":[5,6],\"nums\":[10],\"title\":\"隐藏入口\"}".as_bytes()
    );
    // 隐藏入口 + ValueProvider（A = &'static Global，不实现 Default）。
    let parser = HiddenAlloc::<&'static Global>::__denco_decoder_in_(
        abs_denco::message::__alloc::ValueProvider(arena),
        &json.message,
    );
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, HiddenAlloc<&'static Global>>(decoder, &bytes)
        .expect("隐藏入口解码不应失败");
    assert_eq!(decoded.data.as_slice(), borrowed_value.data.as_slice());
    assert_eq!(decoded.nums.as_slice(), borrowed_value.nums.as_slice());
    let decoded_title: &str = decoded.title.as_ref();
    let expected_title: &str = borrowed_value.title.as_ref();
    assert_eq!(decoded_title, expected_title);

    // 隐藏入口 + DefaultProvider（A = Global）。
    let owned_value = HiddenAlloc::<Global> {
        data: {
            let mut buffer = Vec::new_in(Global);
            buffer.extend_from_slice(&[5u8, 6u8]);
            buffer
        },
        nums: {
            let mut buffer = Vec::new_in(Global);
            buffer.extend_from_slice(&[10u64]);
            buffer
        },
        title: AbsString::from_str_in("隐藏入口", Global),
    };
    let owned_bytes = {
        let generator = owned_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, HiddenAlloc<Global>>(&mut encoder)
    };
    assert_eq!(owned_bytes, bytes);
    // 泛型 provider 形状（`P: AllocProvider<Global> + Clone`）。
    let parser =
        hidden_decoder_generic_(abs_denco::message::__alloc::DefaultProvider, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, HiddenAlloc<Global>>(decoder, &owned_bytes)
        .expect("泛型 provider 解码不应失败");
    assert_eq!(decoded.data.as_slice(), owned_value.data.as_slice());
    assert_eq!(decoded.nums.as_slice(), owned_value.nums.as_slice());
    let decoded_title: &str = decoded.title.as_ref();
    let expected_title: &str = owned_value.title.as_ref();
    assert_eq!(decoded_title, expected_title);
}

/// allocator 泛型 enum：覆盖 enum 隐藏入口、payload 容器分配与 payload `String<A>`。
#[derive(Debug, PartialEq, Encode, Decode)]
enum AllocHiddenEnum<A: Allocator + Default> {
    /// struct variant，含 `Vec<u64, A>`（payload 序列容器）与 `String<A>`。
    Data {
        nums: Vec<u64, A>,
        title: abs_str::String<A>,
    },
    /// unit variant。
    Empty,
}

/// 验证 allocator 泛型 enum 的隐藏入口与旧入口结果一致。
/// Verify the hidden entry and the old entry agree for an allocator-generic enum.
///
/// - 目标 / Goal：P3-1 的 provider 穿透 enum 生成物：payload 序列容器用
///   provider 的 allocator 构造、payload `String<A>` 经 `from_str_in` 构造；隐藏
///   入口 `__denco_decoder_in_` 对 enum 同样可用，旧入口行为不变。
///   / P3-1 threads the provider through enum machines: payload sequence containers
///   allocate via the provider, payload `String<A>` is built with `from_str_in`;
///   the hidden entry works for enums too and the old entry is unchanged.
/// - 手段 / Method：以 `TestAlloc` 为 `A`，JSON 1 字节窗口编码
///   `AllocHiddenEnum::Data` 后分别用旧入口与隐藏入口（`ValueProvider`）解码。
///   / With `TestAlloc` as `A`, encode `AllocHiddenEnum::Data` through JSON
///   1-byte windows, then decode via the old entry and the hidden entry
///   (`ValueProvider`).
/// - 判定 / Criteria：JSON 文本与预期一致；两条路径的解码结果都等于原值。
///   / JSON text matches; both decode paths return the original value.
#[test]
fn derive_hidden_provider_enum_() {
    let value = AllocHiddenEnum::<TestAlloc>::Data {
        nums: {
            let mut buffer = Vec::new_in(TestAlloc);
            buffer.extend_from_slice(&[1u64, 2u64]);
            buffer
        },
        title: AbsString::from_str_in("enum", TestAlloc),
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, AllocHiddenEnum<TestAlloc>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"["Data",{"nums":[1,2],"title":"enum"}]"#
    );

    let parser = AllocHiddenEnum::<TestAlloc>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let old_decoded = decode_1byte_::<_, AllocHiddenEnum<TestAlloc>>(decoder, &bytes)
        .expect("旧入口解码不应失败");
    assert_eq!(old_decoded, value);

    let parser = AllocHiddenEnum::<TestAlloc>::__denco_decoder_in_(
        abs_denco::message::__alloc::ValueProvider(TestAlloc),
        &json.message,
    );
    let decoder = JsonDecoder::new(parser, json);
    let hidden_decoded = decode_1byte_::<_, AllocHiddenEnum<TestAlloc>>(decoder, &bytes)
        .expect("隐藏入口解码不应失败");
    assert_eq!(hidden_decoded, value);
}

/// 只含 allocator 泛型容器的子机类型（验证父类型把 provider 传给子机）。
#[derive(Encode, Decode)]
struct HiddenChild<A: Allocator> {
    nums: Vec<u64, A>,
}

/// 含 allocator 泛型子机的父类型（单值子机 + 工厂闭包子机）。
#[derive(Encode, Decode)]
struct HiddenOuter<A: Allocator> {
    child: HiddenChild<A>,
    items: Vec<HiddenChild<A>, A>,
}

/// 验证父 parser 经隐藏入口把 provider 传给 allocator 泛型子机。
/// Verify parent parsers forward the provider to allocator-generic child machines.
///
/// - 目标 / Goal：跨类型组合时，父类型只引用子类型的隐藏入口
///   `<Child<A>>::__denco_decoder_in_(provider.clone(), config)`：单值子机与
///   `Vec<子机>` 工厂闭包都必须拿到同一个 provider（`A = &'static Global` 无
///   `Default`，只能经 provider 分配）。
///   / When composing types, the parent only references the child's hidden entry
///   `<Child<A>>::__denco_decoder_in_(provider.clone(), config)`: both the
///   single-value child and the `Vec<child>` factory closure must receive the same
///   provider (`A = &'static Global` has no `Default`, so allocation can only go
///   through the provider).
/// - 手段 / Method：以 `&'static Global` 为 `A` 构造 `HiddenOuter`，JSON 1 字节
///   窗口编码后用隐藏入口 + `ValueProvider` 解码。
///   / Build a `HiddenOuter<&'static Global>`, encode with JSON 1-byte windows, then
///   decode through the hidden entry with `ValueProvider`.
/// - 判定 / Criteria：子机与工厂子机的 `nums` 内容、items 数量都与原值一致。
///   / The child's and factory child's `nums` contents and the item count match.
#[test]
fn derive_hidden_provider_nested_child_() {
    let arena: &'static Global = &Global;
    let value = HiddenOuter::<&'static Global> {
        child: HiddenChild::<&'static Global> {
            nums: {
                let mut buffer = Vec::new_in(arena);
                buffer.extend_from_slice(&[7u64]);
                buffer
            },
        },
        items: {
            let mut buffer = Vec::new_in(arena);
            buffer.push(HiddenChild::<&'static Global> {
                nums: {
                    let mut nums = Vec::new_in(arena);
                    nums.extend_from_slice(&[8u64, 9u64]);
                    nums
                },
            });
            buffer
        },
    };
    let json = json_config_();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, HiddenOuter<&'static Global>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"child":{"nums":[7]},"items":[{"nums":[8,9]}]}"#
    );
    let parser = HiddenOuter::<&'static Global>::__denco_decoder_in_(
        abs_denco::message::__alloc::ValueProvider(arena),
        &json.message,
    );
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, HiddenOuter<&'static Global>>(decoder, &bytes)
        .expect("嵌套子机隐藏入口解码不应失败");
    assert_eq!(decoded.child.nums.as_slice(), value.child.nums.as_slice());
    assert_eq!(decoded.items.len(), value.items.len());
    assert_eq!(
        decoded.items[0usize].nums.as_slice(),
        value.items[0usize].nums.as_slice()
    );
}
