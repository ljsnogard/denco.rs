//! MP「无 Tag」variant 表示（[`MpVariantRepr`]）的集成测试。
//!
//! 覆盖 `NameArray`（`["Variant", payload]`，unit 用 nil）与 `IndexMin`
//! （`[最小宽度整数索引, payload]`）两种 opt-in 表示 × enum 四种 variant 形态
//! （unit / newtype / tuple / struct）× struct 布局 `Array` / `MapName`：
//!
//! * 逐字节 wire 断言（手拼 MP 字节）；
//! * 1 字节输入/输出窗口与整块窗口的往返；
//! * 真实异步驱动（`tests/support`）与同步一致；
//! * 默认 `Tagged` 表示的既有 wire 不变；
//! * 解码错误路径（未知 variant 名 / 越界整数索引 / 未知索引 / 表示不匹配）；
//! * 未显式 `#[denco(tag = N)]` 时 `IndexMin` 仍用 FNV 截断值作为索引（只对
//!   denco 自身可预测）。
//!
//! Integration tests for the opt-in MP "no tag" variant representations
//! ([`MpVariantRepr`]): exact wire bytes, 1-byte and full windows, real async
//! drivers, unchanged default `Tagged` wire, and decode error paths.
//!
//! [`MpVariantRepr`]: mp_denco::message::MpVariantRepr

mod support;

use std::vec::Vec;

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::TrMessageError,
};
use denco_derive::{Decode, Encode};
use mp_denco::{
    MpDecodeKind,
    message::{
        MpDecoder, MpEncoder, MpEnumIdentity, MpFormatConfig, MpMessageDecodeKind, MpStructLayout,
        MpVariantRepr,
    },
};

use support::{decode_async_, encode_async_};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型（derive 生成与格式无关的动作序列）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// User types (derive emits format-independent action sequences)

/// 四种 variant 形态 + 显式整数索引（`#[denco(tag = N)]`）。
/// All four variant shapes plus explicit integer indices (`#[denco(tag = N)]`).
///
/// 索引 200 的 `Big` 用来验证 `IndexMin` 的「最小编码整数」：wire 上是
/// `0xcc 0xc8`（uint8），而不是固定的 u16。
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
enum FourShapes {
    /// unit variant：payload 是 nil。
    #[denco(tag = 0)]
    Unit,
    /// newtype variant（标量 payload）。
    #[denco(tag = 1)]
    Num(u64),
    /// tuple variant（定长数组 payload）。
    #[denco(tag = 2)]
    Pair(u64, bool),
    /// struct variant（payload 是字段容器）。
    #[denco(tag = 3)]
    Named { id: u64, tags: Vec<u64> },
    /// 索引 200 的 newtype variant：验证 `IndexMin` 的最小宽度整数。
    #[denco(tag = 200)]
    Big(u8),
}

/// struct 容器：验证 struct 布局（Array/MapName）× variant 表示的正交组合。
/// A struct container that combines struct layouts (Array/MapName) with variant
/// representations.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct Envelope {
    id: u64,
    kind: FourShapes,
}

/// 未显式索引的 enum：`IndexMin` 下索引值来自 FNV-1a 截断，只对 denco 自身可
/// 预测（跨语言消费必须显式 `#[denco(tag = N)]`）。
/// An enum without explicit indices: under `IndexMin` the index comes from
/// truncated FNV-1a and is only meaningful to denco itself (cross-language
/// consumers must use `#[denco(tag = N)]`).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[denco(tagged)]
enum NoExplicit {
    A,
    B(u64),
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（1 字节窗口 / 整块窗口 / 真实异步）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Drivers (1-byte window / full window / real async)

/// 整块输出窗口的同步编码。
/// Sync encode with a full output window.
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

/// 整块输入窗口的同步解码。
/// Sync decode with a full input window.
fn decode_full_<D, T>(mut decoder: D, bytes: &[u8]) -> Result<D::Output, D::Error>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    {
        let mut machine = decoder.machine();
        let mut pos = 0usize;
        loop {
            match machine.feed(&bytes[pos..])? {
                DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && pos < bytes.len() {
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

/// 轮询一个立即就绪的 future（`SliceBuffRead`/`SliceBuffWrite` 不挂起）。
/// Poll an immediately-ready future (`SliceBuffRead`/`SliceBuffWrite` never
/// suspend).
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

/// 真实异步编码（`tests/support` 驱动）。
/// Real async encode through the `tests/support` driver.
fn encode_async_bytes_<T, E>(encoder: &mut E) -> Vec<u8>
where
    E: TrEncoder<T>,
    T: ?Sized,
    E::Error: core::fmt::Debug,
{
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(encode_async_::<_, T, _, _>(
        encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .expect("异步编码不应失败");
    buf[..sum].to_vec()
}

/// 真实异步解码（`tests/support` 驱动）。
/// Real async decode through the `tests/support` driver.
fn decode_async_value_<T, D>(decoder: D, bytes: &[u8]) -> D::Output
where
    D: TrDecoder<T, Output = T>,
    D::Error: core::fmt::Debug,
{
    let mut reader = SliceBuffRead::new(bytes);
    block_on_(decode_async_::<_, T, _, _>(
        decoder,
        &mut reader,
        NonCancellableToken::new(),
    ))
    .expect("异步解码不应失败")
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// wire 手拼辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Hand-built wire helpers

/// fixstr 字节（测试名字都 ≤ 31 字节）。
/// fixstr bytes (all test names are 31 bytes or shorter).
fn fixedstr_(value: &str) -> Vec<u8> {
    assert!(value.len() <= 31usize, "测试只使用 fixstr");
    let mut bytes = Vec::with_capacity(value.len() + 1usize);
    bytes.push(0xa0u8 | value.len() as u8);
    bytes.extend_from_slice(value.as_bytes());
    bytes
}

/// `IndexMin` 的最小宽度无符号整数编码（fixint / uint8 / uint16 / uint32）。
/// Minimal-width unsigned integer encoding for `IndexMin`.
fn min_uint_(value: u32) -> Vec<u8> {
    if value <= 0x7fu32 {
        vec![value as u8]
    } else if value <= u32::from(u8::MAX) {
        vec![0xccu8, value as u8]
    } else if value <= u32::from(u16::MAX) {
        let bytes = (value as u16).to_be_bytes();
        vec![0xcdu8, bytes[0], bytes[1]]
    } else {
        let bytes = value.to_be_bytes();
        vec![0xceu8, bytes[0], bytes[1], bytes[2], bytes[3]]
    }
}

/// `[str(name), payload]`（`NameArray`）。
/// `[str(name), payload]` (`NameArray`).
fn name_array_wire_(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x92u8];
    out.extend_from_slice(&fixedstr_(name));
    out.extend_from_slice(payload);
    out
}

/// `[min_uint(index), payload]`（`IndexMin`）。
/// `[min_uint(index), payload]` (`IndexMin`).
fn index_min_wire_(index: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x92u8];
    out.extend_from_slice(&min_uint_(index));
    out.extend_from_slice(payload);
    out
}

/// `[u16 tag, payload]`（默认 `Tagged`）。
/// `[u16 tag, payload]` (default `Tagged`).
fn tagged_wire_(tag: u32, payload: &[u8]) -> Vec<u8> {
    let bytes = (tag as u16).to_be_bytes();
    let mut out = vec![0x92u8, 0xcdu8, bytes[0], bytes[1]];
    out.extend_from_slice(payload);
    out
}

/// 位置布局的 struct payload：`[field0, field1, ...]`。
/// Positional struct payload: `[field0, field1, ...]`.
fn struct_array_wire_(fields: &[Vec<u8>]) -> Vec<u8> {
    assert!(fields.len() <= 15usize, "测试只使用 fixarray");
    let mut out = vec![0x90u8 | fields.len() as u8];
    for field in fields {
        out.extend_from_slice(field);
    }
    out
}

/// 名字布局的 struct payload：`{name: value, ...}`。
/// Named struct payload: `{name: value, ...}`.
fn struct_map_wire_(fields: &[(&str, Vec<u8>)]) -> Vec<u8> {
    assert!(fields.len() <= 15usize, "测试只使用 fixmap");
    let mut out = vec![0x80u8 | fields.len() as u8];
    for (name, value) in fields {
        out.extend_from_slice(&fixedstr_(name));
        out.extend_from_slice(value);
    }
    out
}

/// unit variant 的 payload：nil。
/// Unit-variant payload: nil.
fn unit_payload_() -> Vec<u8> {
    vec![0xc0u8]
}

/// `Named { id: 7, tags: vec![1, 2] }` 的 payload（按 struct 布局）。
/// Payload of `Named { id: 7, tags: vec![1, 2] }` for the given struct layout.
fn named_payload_(layout: MpStructLayout) -> Vec<u8> {
    match layout {
        MpStructLayout::Array => struct_array_wire_(&[vec![0x07u8], vec![0x92u8, 0x01, 0x02]]),
        MpStructLayout::MapName => {
            struct_map_wire_(&[("id", vec![0x07u8]), ("tags", vec![0x92u8, 0x01, 0x02])])
        }
        MpStructLayout::MapTag => panic!("测试只覆盖 Array / MapName 布局"),
    }
}

/// `Envelope { id: 5, kind: <kind_wire> }` 的 wire（按 struct 布局）。
/// Wire of `Envelope { id: 5, kind: <kind_wire> }` for the given struct layout.
fn envelope_wire_(layout: MpStructLayout, kind_wire: &[u8]) -> Vec<u8> {
    match layout {
        MpStructLayout::Array => struct_array_wire_(&[vec![0x05u8], kind_wire.to_vec()]),
        MpStructLayout::MapName => {
            struct_map_wire_(&[("id", vec![0x05u8]), ("kind", kind_wire.to_vec())])
        }
        MpStructLayout::MapTag => panic!("测试只覆盖 Array / MapName 布局"),
    }
}

/// 按 struct 布局构造基础配置（`Array` 用固定顺序，`MapName` 用任意顺序）。
/// Build the base config for a struct layout (`Array` fixed order, `MapName` any
/// order).
fn base_config_(layout: MpStructLayout) -> MpFormatConfig {
    match layout {
        MpStructLayout::Array => MpFormatConfig::array_default(),
        MpStructLayout::MapName => MpFormatConfig::map_name_default(),
        MpStructLayout::MapTag => panic!("测试只覆盖 Array / MapName 布局"),
    }
}

/// 无 Tag 表示的配置：struct 布局 + variant 表示。
/// A no-tag config: struct layout + variant representation.
fn no_tag_config_(layout: MpStructLayout, repr: MpVariantRepr) -> MpFormatConfig {
    base_config_(layout).with_variant_repr(repr)
}

/// `Envelope { id: 5, kind }` 的样本值。
/// An `Envelope { id: 5, kind }` sample.
fn envelope_(kind: FourShapes) -> Envelope {
    Envelope { id: 5u64, kind }
}

/// 四种 variant 形态的样本值（显式索引 0/1/2/3/200）。
/// Sample values of the four shapes plus the explicit-index 200 case.
fn shapes_() -> Vec<FourShapes> {
    vec![
        FourShapes::Unit,
        FourShapes::Num(42u64),
        FourShapes::Pair(1u64, true),
        FourShapes::Named {
            id: 7u64,
            tags: vec![1u64, 2u64],
        },
        FourShapes::Big(9u8),
    ]
}

/// 期望的 enum wire（按表示与 struct 布局）。
/// Expected enum wire by representation and struct layout.
fn expected_kind_wire_(layout: MpStructLayout, repr: MpVariantRepr, kind: &FourShapes) -> Vec<u8> {
    let (index, name, payload) = match kind {
        FourShapes::Unit => (0u32, "Unit", unit_payload_()),
        FourShapes::Num(value) => (1u32, "Num", min_uint_(*value as u32)),
        FourShapes::Pair(left, right) => (
            2u32,
            "Pair",
            vec![0x92u8, *left as u8, if *right { 0xc3u8 } else { 0xc2u8 }],
        ),
        FourShapes::Named { .. } => (3u32, "Named", named_payload_(layout)),
        FourShapes::Big(value) => (200u32, "Big", vec![*value]),
    };
    match repr {
        MpVariantRepr::Tagged => tagged_wire_(index, &payload),
        MpVariantRepr::NameArray => name_array_wire_(name, &payload),
        MpVariantRepr::IndexMin => index_min_wire_(index, &payload),
    }
}

/// FNV-1a32（与 derive schema 的默认 tag 算法一致）。
/// FNV-1a32 (same default tag algorithm as derive's schema).
fn fnv1a32_(bytes: &[u8]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193u32);
    }
    hash
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// NameArray：精确 wire / 窗口 / 往返
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `NameArray` 下四种 variant 形态的精确 wire 与往返。
/// Verify the exact wire and round-trip of all four variant shapes under
/// `NameArray`.
///
/// - 目标 / Goal：enum wire 是 `[str("Variant"), payload]`；unit payload 是
///   nil；struct variant 的 payload 按 struct 布局写出（这里用 Array 布局）。
///   / Enum wire is `[str("Variant"), payload]`; unit payload is nil; a struct
///   variant's payload follows the struct layout (Array here).
/// - 手段 / Method：用 `array_default().with_variant_repr(NameArray)` 走 1 字节
///   与整块窗口编码，逐字节对比手拼 wire；再用两种窗口解码。
///   / Encode through 1-byte and full windows with
///   `array_default().with_variant_repr(NameArray)` and compare byte-by-byte with
///   hand-built wire; then decode with both windows.
/// - 判定 / Criteria：两种窗口的字节完全等于期望；解码结果等于原值。
///   / Both windows produce exactly the expected bytes; decoding returns the
///   original values.
#[test]
fn name_array_enum_wire_() {
    let config = no_tag_config_(MpStructLayout::Array, MpVariantRepr::NameArray);
    for value in shapes_() {
        let expected = expected_kind_wire_(MpStructLayout::Array, MpVariantRepr::NameArray, &value);

        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let full = encode_full_::<_, FourShapes>(&mut encoder);
        assert_eq!(full, expected, "NameArray 整块窗口 wire 不符：{value:?}");

        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let streamed = encode_1byte_::<_, FourShapes>(&mut encoder);
        assert_eq!(
            streamed, expected,
            "NameArray 1 字节窗口 wire 不符：{value:?}"
        );

        let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
        let decoded = decode_1byte_::<_, FourShapes>(decoder, &expected).expect("1 字节解码");
        assert_eq!(decoded, value);

        let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
        let decoded = decode_full_::<_, FourShapes>(decoder, &expected).expect("整块解码");
        assert_eq!(decoded, value);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// IndexMin：精确 wire / 最小编码 / 窗口 / 往返
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `IndexMin` 下四种 variant 形态的精确 wire 与往返。
/// Verify the exact wire and round-trip of all four variant shapes under
/// `IndexMin`.
///
/// - 目标 / Goal：enum wire 是 `[最小编码整数索引, payload]`；显式
///   `#[denco(tag = N)]` 决定索引；索引 200 用 uint8 `0xcc 0xc8` 而非 u16。
///   / Enum wire is `[minimal-width integer index, payload]`; the explicit
///   `#[denco(tag = N)]` decides the index; index 200 uses uint8 `0xcc 0xc8`
///   instead of u16.
/// - 手段 / Method：用 `array_default().with_variant_repr(IndexMin)` 走 1 字节
///   与整块窗口编码，逐字节对比手拼 wire；再用两种窗口解码。
///   / Encode through 1-byte and full windows with
///   `array_default().with_variant_repr(IndexMin)` and compare byte-by-byte with
///   hand-built wire; then decode with both windows.
/// - 判定 / Criteria：字节完全等于期望（含最小宽度整数）；解码结果等于原值。
///   / Bytes exactly match expectations (including minimal-width integers);
///   decoding returns the original values.
#[test]
fn index_min_enum_wire_() {
    let config = no_tag_config_(MpStructLayout::Array, MpVariantRepr::IndexMin);
    for value in shapes_() {
        let expected = expected_kind_wire_(MpStructLayout::Array, MpVariantRepr::IndexMin, &value);

        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let full = encode_full_::<_, FourShapes>(&mut encoder);
        assert_eq!(full, expected, "IndexMin 整块窗口 wire 不符：{value:?}");

        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let streamed = encode_1byte_::<_, FourShapes>(&mut encoder);
        assert_eq!(
            streamed, expected,
            "IndexMin 1 字节窗口 wire 不符：{value:?}"
        );

        let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
        let decoded = decode_1byte_::<_, FourShapes>(decoder, &expected).expect("1 字节解码");
        assert_eq!(decoded, value);

        let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
        let decoded = decode_full_::<_, FourShapes>(decoder, &expected).expect("整块解码");
        assert_eq!(decoded, value);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// struct 布局 × variant 表示矩阵（enum 独立编码）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 struct 布局（Array/MapName）× variant 表示（NameArray/IndexMin）矩阵。
/// Verify the struct-layout (Array/MapName) x variant-representation
/// (NameArray/IndexMin) matrix.
///
/// - 目标 / Goal：variant 表示与 struct 布局正交；四种 payload 形态（unit /
///   newtype / tuple / struct）在两种 struct 布局下都按配置编码：外层仍是
///   `[variant 标识, payload]`，struct variant 的 payload 容器按布局写 array
///   位置 / map 名字。
///   / Variant representation is orthogonal to struct layout: all four payload
///   shapes encode per config under both layouts; the outer shape stays
///   `[variant identity, payload]` and a struct variant's payload container
///   follows the layout (array positions / map names).
/// - 手段 / Method：对每种 `(layout, repr)` 组合、每种 variant 形态，比较 1 字节
///   与整块窗口的编码字节与手拼 wire，并用两种窗口解码。
///   / For every `(layout, repr)` combination and variant shape, compare 1-byte
///   and full-window bytes with hand-built wire, then decode with both windows.
/// - 判定 / Criteria：编码字节与布局语义一致；解码结果等于原值。
///   / Bytes match the layout semantics; decoded values equal the originals.
///
/// 注意 / Note：enum 直接编码（不嵌在 struct 中）是本矩阵的边界。含容器
/// payload（tuple / struct variant）的 enum 若再嵌进父 struct/容器，基线产品机
/// 解码即报 `UnexpectedToken`（默认 `Tagged` 与 JSON 同样复现，与本任务的
/// variant 表示改动无关）；嵌套场景见下方只覆盖 leaf payload 的
/// `nested_struct_leaf_payload_variants_`。
/// The enum is encoded standalone here. Nested container payloads (tuple /
/// struct variants) inside a parent struct/container already fail on the
/// baseline machine with `UnexpectedToken` (reproduces with default `Tagged` and
/// with JSON, unrelated to the variant-representation change); nested coverage
/// below uses leaf payloads only.
#[test]
fn struct_layout_variant_repr_matrix_() {
    let layouts = [MpStructLayout::Array, MpStructLayout::MapName];
    let reprs = [MpVariantRepr::NameArray, MpVariantRepr::IndexMin];
    for layout in layouts {
        for repr in reprs {
            let config = no_tag_config_(layout, repr);
            for value in shapes_() {
                let expected = expected_kind_wire_(layout, repr, &value);

                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                let full = encode_full_::<_, FourShapes>(&mut encoder);
                assert_eq!(
                    full, expected,
                    "矩阵整块 wire 不符：{layout:?}/{repr:?}/{value:?}"
                );

                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                let streamed = encode_1byte_::<_, FourShapes>(&mut encoder);
                assert_eq!(
                    streamed, expected,
                    "矩阵 1 字节 wire 不符：{layout:?}/{repr:?}/{value:?}"
                );

                let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
                let decoded =
                    decode_1byte_::<_, FourShapes>(decoder, &expected).unwrap_or_else(|error| {
                        panic!("矩阵 1 字节解码失败 {layout:?}/{repr:?}/{value:?}：{error:?}")
                    });
                assert_eq!(decoded, value);

                let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
                let decoded =
                    decode_full_::<_, FourShapes>(decoder, &expected).unwrap_or_else(|error| {
                        panic!("矩阵整块解码失败 {layout:?}/{repr:?}/{value:?}：{error:?}")
                    });
                assert_eq!(decoded, value);
            }
        }
    }
}

/// 验证嵌套在 struct 字段里的 unit/newtype variant 在两种表示与两种布局下往返。
/// Verify unit/newtype variants nested in a struct field round-trip under both
/// representations and both layouts.
///
/// - 目标 / Goal：variant 表示与 struct 布局正交到「enum 作为 struct 字段」的
///   真实嵌套场景；leaf payload 与 unit payload 不触发基线产品机的容器 payload
///   限制。
///   / Variant representation stays orthogonal to struct layout in the real
///   nested case (enum as a struct field); leaf and unit payloads do not hit the
///   baseline machine's container-payload limitation.
/// - 手段 / Method：对每种 `(layout, repr)` 组合与 Unit / Num / Big 形态，逐字节
///   对比 `Envelope` 的编码 wire，再用 1 字节与整块窗口解码。
///   / For every `(layout, repr)` combination with Unit / Num / Big shapes,
///   compare the `Envelope` wire byte-by-byte, then decode with 1-byte and full
///   windows.
/// - 判定 / Criteria：wire 符合布局 + 表示语义；解码结果等于原值。
///   / Wire matches the layout + representation semantics; decoded values equal
///   the originals.
#[test]
fn nested_struct_leaf_payload_variants_() {
    let layouts = [MpStructLayout::Array, MpStructLayout::MapName];
    let reprs = [MpVariantRepr::NameArray, MpVariantRepr::IndexMin];
    let leaf_shapes = [
        FourShapes::Unit,
        FourShapes::Num(42u64),
        FourShapes::Big(9u8),
    ];
    for layout in layouts {
        for repr in reprs {
            let config = no_tag_config_(layout, repr);
            for kind in &leaf_shapes {
                let value = envelope_(kind.clone());
                let kind_wire = expected_kind_wire_(layout, repr, kind);
                let expected = envelope_wire_(layout, &kind_wire);

                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                let streamed = encode_1byte_::<_, Envelope>(&mut encoder);
                assert_eq!(
                    streamed, expected,
                    "嵌套 wire 不符：{layout:?}/{repr:?}/{kind:?}"
                );

                let decoder = MpDecoder::new(Envelope::denco_decoder(&config.message), config);
                let decoded = decode_1byte_::<_, Envelope>(decoder, &expected).expect("1 字节解码");
                assert_eq!(decoded, value);

                let decoder = MpDecoder::new(Envelope::denco_decoder(&config.message), config);
                let decoded = decode_full_::<_, Envelope>(decoder, &expected).expect("整块解码");
                assert_eq!(decoded, value);
            }
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 默认 Tagged：既有 wire 不变
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 固定宽度 u16 tag key（`0xcd`+2B）的 wire 字节。
/// Fixed-width u16 tag key (`0xcd`+2B) wire bytes.
fn tagged_key_(tag: u32) -> Vec<u8> {
    let bytes = (tag as u16).to_be_bytes();
    vec![0xcdu8, bytes[0], bytes[1]]
}

/// 验证默认 `Tagged` 表示的 wire 与既有行为完全一致。
/// Verify the default `Tagged` representation keeps the existing wire.
///
/// - 目标 / Goal：`array_default()` / `map_tag_default()` 的 `variant` 仍是
///   `Tagged`；enum 仍写固定宽度 u16 tag（`0xcd`+2B），1 字节窗口、整块窗口与
///   异步驱动都不改变 wire。
///   / `array_default()` / `map_tag_default()` still use `Tagged`; enums still
///   write fixed-width u16 tags (`0xcd`+2B) and neither window size nor the
///   async driver changes the wire.
/// - 手段 / Method：对四种 variant 形态逐字节断言 `Tagged` wire；再用 1 字节
///   窗口与真实异步驱动解码；最后断言 `MapTag` 布局下 `Envelope` 的 wire。
///   / Assert the `Tagged` wire byte-by-byte for all shapes; decode with the
///   1-byte window and the real async driver; finally assert the `Envelope` wire
///   under the `MapTag` layout.
/// - 判定 / Criteria：wire 以 `0x92 0xcd` 开头且 tag/值符合显式 `#[denco(tag)]`；
///   解码/异步解码结果等于原值。
///   / Wire starts with `0x92 0xcd` and the tag/value match the explicit
///   `#[denco(tag)]`; sync/async decoding returns the original values.
#[test]
fn tagged_default_wire_unchanged_() {
    let config = MpFormatConfig::array_default();
    assert_eq!(config.enum_repr.identity, MpEnumIdentity::Tagged);
    assert_eq!(
        MpFormatConfig::map_tag_default().enum_repr.identity,
        MpEnumIdentity::Tagged
    );

    for value in shapes_() {
        let expected = expected_kind_wire_(MpStructLayout::Array, MpVariantRepr::Tagged, &value);
        assert_eq!(
            &expected[..2],
            &[0x92u8, 0xcdu8],
            "默认 tag 必须是 u16 定宽"
        );

        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let full = encode_full_::<_, FourShapes>(&mut encoder);
        assert_eq!(full, expected, "Tagged 整块窗口 wire 不符：{value:?}");

        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let streamed = encode_1byte_::<_, FourShapes>(&mut encoder);
        assert_eq!(streamed, expected, "Tagged 1 字节窗口 wire 不符：{value:?}");

        let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
        let decoded = decode_1byte_::<_, FourShapes>(decoder, &expected).expect("1 字节解码");
        assert_eq!(decoded, value);

        let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
        let decoded = decode_async_value_::<FourShapes, _>(decoder, &expected);
        assert_eq!(decoded, value);
    }

    // struct 容器 + 默认 MapTag 布局：enum payload 仍走 `0x92 0xcd`。
    // Struct container with the default MapTag layout: the enum payload still
    // uses `0x92 0xcd`.
    let config = MpFormatConfig::map_tag_default();
    let value = envelope_(FourShapes::Unit);
    let id_tag = fnv1a32_(b"id") & 0xffffu32;
    let kind_tag = fnv1a32_(b"kind") & 0xffffu32;
    let mut expected = vec![0x82u8];
    expected.extend_from_slice(&tagged_key_(id_tag));
    expected.extend_from_slice(&[0x05u8]);
    expected.extend_from_slice(&tagged_key_(kind_tag));
    expected.extend_from_slice(&tagged_wire_(0u32, &unit_payload_()));

    let generator = value.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    let streamed = encode_1byte_::<_, Envelope>(&mut encoder);
    assert_eq!(streamed, expected, "MapTag 默认布局 wire 不符");
    let decoder = MpDecoder::new(Envelope::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, Envelope>(decoder, &expected).expect("MapTag 1 字节解码");
    assert_eq!(decoded, value);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 未显式 tag：IndexMin 用 FNV 截断索引
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证未显式 `#[denco(tag = N)]` 时 `IndexMin` 使用 FNV-1a 截断索引。
/// Verify `IndexMin` falls back to truncated FNV-1a indices when no explicit
/// `#[denco(tag = N)]` is given.
///
/// - 目标 / Goal：未显式 tag 的 enum 在 `IndexMin` 下仍可 denco 往返，但索引是
///   `FNV-1a32(variant_name) & 0xffff`（受默认 u16 `TAG_WIDTH` 掩码），不是声明
///   序号；因此按声明序号 `0` 写的对端字节解不出来。
///   / An enum without explicit tags round-trips under `IndexMin`, but the index
///   is `FNV-1a32(variant_name) & 0xffff` (masked by the default u16
///   `TAG_WIDTH`), not the declaration ordinal; peer bytes using ordinal `0`
///   therefore fail to decode.
/// - 手段 / Method：手拼 FNV 索引 wire 并断言编码结果；再解码声明序号 wire。
///   / Hand-build the FNV-index wire and assert the encoded bytes; then decode
///   the declaration-ordinal wire.
/// - 判定 / Criteria：编码字节等于 FNV wire 且能往返；声明序号 wire 报
///   `UnknownVariant`。
///   / Encoded bytes equal the FNV wire and round-trip; the ordinal wire reports
///   `UnknownVariant`.
#[test]
fn index_min_without_explicit_tags_() {
    let config = no_tag_config_(MpStructLayout::Array, MpVariantRepr::IndexMin);
    let a_index = fnv1a32_(b"A") & 0xffffu32;
    let b_index = fnv1a32_(b"B") & 0xffffu32;
    assert_eq!(a_index, 63_180u32, "FNV-1a32(\"A\") & 0xffff");
    assert_eq!(b_index, 64_389u32, "FNV-1a32(\"B\") & 0xffff");

    let cases = [
        (NoExplicit::A, index_min_wire_(a_index, &unit_payload_())),
        (NoExplicit::B(3u64), index_min_wire_(b_index, &[0x03u8])),
    ];
    for (value, expected) in cases {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let streamed = encode_1byte_::<_, NoExplicit>(&mut encoder);
        assert_eq!(streamed, expected, "FNV 索引 wire 不符：{value:?}");

        let decoder = MpDecoder::new(NoExplicit::denco_decoder(&config.message), config);
        let decoded = decode_1byte_::<_, NoExplicit>(decoder, &expected).expect("FNV 索引解码");
        assert_eq!(decoded, value);
    }

    // 对端若假设「索引 = 声明序号」，第 0 个 variant 的 `0x00` 索引解不出来。
    // Peer bytes assuming "index = declaration ordinal" fail for index `0x00`.
    let ordinal_wire = index_min_wire_(0u32, &unit_payload_());
    let decoder = MpDecoder::new(NoExplicit::denco_decoder(&config.message), config);
    let error =
        decode_1byte_::<_, NoExplicit>(decoder, &ordinal_wire).expect_err("声明序号索引必须失败");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Message(TrMessageError::UnknownVariant)
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码错误路径
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证无 Tag 表示的解码错误路径。
/// Verify the decode error paths of the no-tag representations.
///
/// - 目标 / Goal：`NameArray` 下未知 variant 名报 `UnknownVariant`；`IndexMin`
///   下超过 u32 的整数报 token 层 `OutOfRange`，未知索引报 `UnknownVariant`；
///   表示不匹配（str vs 固定宽度整数）报 `InvalidTag`（显式配置、不自动探测）。
///   / Under `NameArray` an unknown variant name reports `UnknownVariant`; under
///   `IndexMin` an integer above u32 reports token-layer `OutOfRange`, an unknown
///   index reports `UnknownVariant`, and a representation mismatch (str vs
///   fixed-width integer) reports `InvalidTag` (explicit config, no probing).
/// - 手段 / Method：手拼非法 wire 并分别用对应配置做 1 字节窗口解码。
///   / Hand-build illegal wire bytes and decode them with the matching config in
///   a 1-byte window.
/// - 判定 / Criteria：错误种类（`kind()`）逐一命中期望。
///   / The error kinds (`kind()`) match each expectation.
#[test]
fn decode_error_paths_() {
    let name_config = no_tag_config_(MpStructLayout::Array, MpVariantRepr::NameArray);
    let index_config = no_tag_config_(MpStructLayout::Array, MpVariantRepr::IndexMin);
    let tagged_config = MpFormatConfig::array_default();

    // NameArray：未知 variant 名 → 语义错误 UnknownVariant。
    // NameArray: unknown variant name -> semantic `UnknownVariant`.
    let unknown_name = name_array_wire_("Missing", &unit_payload_());
    let decoder = MpDecoder::new(FourShapes::denco_decoder(&name_config.message), name_config);
    let error = decode_1byte_::<_, FourShapes>(decoder, &unknown_name)
        .expect_err("未知 variant 名必须失败");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Message(TrMessageError::UnknownVariant)
    );

    // IndexMin：超过 u32 的整数 → token 层 OutOfRange（格式错误）。
    // IndexMin: integer above u32 -> token-layer `OutOfRange` (format error).
    let mut out_of_range = vec![0x92u8, 0xcfu8];
    out_of_range.extend_from_slice(&(u64::from(u32::MAX) + 1u64).to_be_bytes());
    out_of_range.extend_from_slice(&unit_payload_());
    let decoder = MpDecoder::new(
        FourShapes::denco_decoder(&index_config.message),
        index_config,
    );
    let error =
        decode_1byte_::<_, FourShapes>(decoder, &out_of_range).expect_err("超 u32 索引必须失败");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(MpDecodeKind::OutOfRange)
    );

    // IndexMin：未知索引 127 → 语义错误 UnknownVariant。
    // IndexMin: unknown index 127 -> semantic `UnknownVariant`.
    let unknown_index = index_min_wire_(127u32, &unit_payload_());
    let decoder = MpDecoder::new(
        FourShapes::denco_decoder(&index_config.message),
        index_config,
    );
    let error =
        decode_1byte_::<_, FourShapes>(decoder, &unknown_index).expect_err("未知索引必须失败");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Message(TrMessageError::UnknownVariant)
    );

    // NameArray 收到默认 Tagged wire（整数）→ InvalidTag，不自动探测。
    // NameArray receiving default Tagged wire (integer) -> `InvalidTag`, no
    // auto-probing.
    let tagged_wire = tagged_wire_(0u32, &unit_payload_());
    let decoder = MpDecoder::new(FourShapes::denco_decoder(&name_config.message), name_config);
    let error =
        decode_1byte_::<_, FourShapes>(decoder, &tagged_wire).expect_err("表示不匹配必须失败");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag)
    );

    // 默认 Tagged 收到 NameArray wire（str）→ InvalidTag。
    // Default Tagged receiving NameArray wire (str) -> `InvalidTag`.
    let name_wire = name_array_wire_("Unit", &unit_payload_());
    let decoder = MpDecoder::new(
        FourShapes::denco_decoder(&tagged_config.message),
        tagged_config,
    );
    let error =
        decode_1byte_::<_, FourShapes>(decoder, &name_wire).expect_err("表示不匹配必须失败");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag)
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 同步 / 异步一致
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证无 Tag 表示在真实异步驱动下与同步 1 字节窗口完全一致。
/// Verify the no-tag representations agree between the real async driver and the
/// sync 1-byte window.
///
/// - 目标 / Goal：`MpEncoder`/`MpDecoder` 的 async 驱动（`tests/support`）产出
///   与同步 1 字节窗口相同的 wire，并解出相同值；覆盖 NameArray/IndexMin ×
///   Array/MapName × 四种 payload 形态。
///   / The async drivers (`tests/support`) over `MpEncoder`/`MpDecoder` produce
///   the same wire as the sync 1-byte window and decode to the same values,
///   covering NameArray/IndexMin x Array/MapName x all four payload shapes.
/// - 手段 / Method：对每个组合分别执行同步 1 字节编码、异步编码、同步解码、异步
///   解码，并两两比较。
///   / For every combination run sync 1-byte encode, async encode, sync decode
///   and async decode, then compare pairwise.
/// - 判定 / Criteria：async wire == sync wire == 手拼 wire；async 解码结果 ==
///   sync 解码结果 == 原值。
///   / async wire == sync wire == hand-built wire; async decode result == sync
///   decode result == original value.
#[test]
fn async_matches_sync_() {
    let layouts = [MpStructLayout::Array, MpStructLayout::MapName];
    let reprs = [MpVariantRepr::NameArray, MpVariantRepr::IndexMin];
    for layout in layouts {
        for repr in reprs {
            let config = no_tag_config_(layout, repr);
            for value in shapes_() {
                let expected = expected_kind_wire_(layout, repr, &value);

                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                let sync_wire = encode_1byte_::<_, FourShapes>(&mut encoder);

                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                let async_wire = encode_async_bytes_::<FourShapes, _>(&mut encoder);
                assert_eq!(sync_wire, expected, "同步 wire 不符：{layout:?}/{repr:?}");
                assert_eq!(async_wire, expected, "异步 wire 不符：{layout:?}/{repr:?}");

                let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
                let sync_value =
                    decode_1byte_::<_, FourShapes>(decoder, &expected).expect("同步解码");

                let decoder = MpDecoder::new(FourShapes::denco_decoder(&config.message), config);
                let async_value = decode_async_value_::<FourShapes, _>(decoder, &expected);

                assert_eq!(sync_value, value);
                assert_eq!(async_value, value);
            }
        }
    }
}
