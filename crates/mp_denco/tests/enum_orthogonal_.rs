//! enum 表示正交化（`EnumHead`/`EnumEnd` + 运行时识别）的集成测试。
//!
//! 覆盖三组正交维度：
//! * 包裹维度 `wrap`：`array2` / `map1` / 裸标识；
//! * 标识维度 `identity`：`str` variant 名 / 最小宽度整数索引（含固定宽度 tag）；
//! * unit 维度 `unit`：`nil` / `[]` / `{}` / 裸标识（rmp-serde 的 `"V"`）。
//!
//! 以及 `Auto` 解码（首字节探测）、被排除格式的清晰报错、嵌套容器
//! （struct 字段 / `Vec<enum>` / `Option<enum>` / enum-in-enum）、1 字节窗口与
//! 同步/异步一致。
//!
//! Integration tests for the orthogonal enum representation spike
//! (`EnumHead`/`EnumEnd` + runtime detection): the wrap axis (`array2` /
//! `map1` / bare), the identity axis (str name / minimal integer index /
//! fixed-width tag), the unit-payload axis (`nil` / `[]` / `{}` / bare), plus
//! `Auto` decode, excluded-format errors, nested containers, 1-byte windows and
//! sync/async consistency.

mod support;

use std::vec::Vec;

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
    message::{
        DuplicatePolicy, EncodeAck, EncodeAction, EnumWrap, MessageConfig, OptionRepr, OrderPolicy,
        TrMessageEncoder, UnknownPolicy,
    },
};
use denco_derive::{Decode, Encode};
use mp_denco::{
    MpDecodeKind, MpEncodeKind,
    message::{
        MpDecoder, MpEncoder, MpEnumIdentity, MpEnumRepr, MpEnumWrap, MpFormatConfig,
        MpMessageDecodeError, MpMessageDecodeKind, MpStructLayout, MpUnitPayload,
    },
};

use support::{decode_async_, encode_async_};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 四种 variant 形态 + 显式整数索引（= 声明顺序）。
/// All four variant shapes with explicit integer indices.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cfg_attr(
    feature = "serde-interop",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "PascalCase")
)]
enum FourShapes {
    /// unit variant。
    #[denco(tag = 0)]
    Unit,
    /// newtype variant（标量 payload）。
    #[denco(tag = 1)]
    Num(u64),
    /// tuple variant（定长数组 payload）。
    #[denco(tag = 2)]
    Pair(u64, bool),
    /// struct variant（payload 是 struct 容器）。
    #[denco(tag = 3)]
    Named { id: u64, tags: Vec<u64> },
}

/// struct 字段内的 enum（父机只转发动作/事件）。
/// An enum inside a struct field (the parent only forwards actions/events).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct Holder {
    id: u64,
    kind: FourShapes,
}

/// `Vec<enum>`：序列元素位需要 `ElemKind::Enum` 才能让 token 层按 enum 探测。
/// `Vec<enum>`: the sequence element position needs `ElemKind::Enum` so the token
/// layer can probe an enum head instead of an array head.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct List {
    shapes: Vec<FourShapes>,
}

/// `Option<enum>`：字段位置需要 `NeedEnumHeadOrNull` 才能识别 nil。
/// `Option<enum>`: the field position needs `NeedEnumHeadOrNull` to detect nil.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct Maybe {
    kind: Option<FourShapes>,
}

/// `Vec<Option<enum>>`：元素位置的 nil 与裸标识 unit 需要区分。
/// `Vec<Option<enum>>`: element-position nil must be distinguished from a bare
/// unit identifier.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct OptList {
    shapes: Vec<Option<FourShapes>>,
}

/// enum-in-enum：外层 enum 的 payload 是另一个 enum。
/// enum-in-enum: the outer enum payload is another enum.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
enum Outer {
    /// unit variant。
    #[denco(tag = 0)]
    Nothing,
    /// newtype variant，payload 是内层 enum。
    #[denco(tag = 1)]
    Inner(FourShapes),
}

/// 两层嵌套：`Vec<Outer>`（Vec → enum → enum → struct 字段）。
/// Two-level nesting: `Vec<Outer>` (Vec -> enum -> enum -> struct field).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct Deep {
    outers: Vec<Outer>,
}

/// newtype payload 为 `()` 的 enum：验证 `unit = Bare` 的边界。
/// An enum whose newtype payload is `()`: verifies the `unit = Bare` boundary.
///
/// `Empty(())` 在 wire 上仍是「带 payload」的 variant，不会因为 payload 是 unit
/// 而退化为裸标识。
/// `Empty(())` is still a payload-carrying variant on the wire; a unit payload
/// does not make it degrade into a bare identifier.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
enum EmptyNewtype {
    /// unit variant。
    #[denco(tag = 0)]
    Unit,
    /// newtype variant，payload 为 `()`。
    #[denco(tag = 1)]
    Empty(()),
}

/// 单字段 struct：验证 `UnknownPolicy::Skip` 与 `wrap = Bare` 的互斥。
/// Single-field struct: verifies the mutual exclusion of `UnknownPolicy::Skip`
/// and `wrap = Bare`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct Known {
    /// 唯一字段。
    a: u64,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（整块 / 1 字节窗口 / 真实异步）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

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

/// 轮询一个立即就绪的 future。
/// Poll an immediately-ready future.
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

/// 真实异步编码。
/// Real async encode.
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

/// 真实异步解码。
/// Real async decode.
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

/// fixstr 字节（测试名字都 ≤ 31 字节）。
/// fixstr bytes (all test names are 31 bytes or shorter).
fn fixedstr_(value: &str) -> Vec<u8> {
    assert!(value.len() <= 31usize, "测试只使用 fixstr");
    let mut bytes = Vec::with_capacity(value.len() + 1usize);
    bytes.push(0xa0u8 | value.len() as u8);
    bytes.extend_from_slice(value.as_bytes());
    bytes
}

/// 最小宽度无符号整数（fixint / uint8 / uint16 / uint32）。
/// Minimal-width unsigned integer.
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

/// 固定宽度 u16 tag（denco 默认 `Tagged`）。
/// Fixed-width u16 tag (denco default `Tagged`).
fn u16_tag_(tag: u32) -> Vec<u8> {
    let bytes = (tag as u16).to_be_bytes();
    vec![0xcdu8, bytes[0], bytes[1]]
}

/// `[identifier, payload]`（array2）。
/// `[identifier, payload]` (array2).
fn array2_wire_(identifier: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x92u8];
    out.extend_from_slice(identifier);
    out.extend_from_slice(payload);
    out
}

/// `{identifier: payload}`（map1）。
/// `{identifier: payload}` (map1).
fn map1_wire_(identifier: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x81u8];
    out.extend_from_slice(identifier);
    out.extend_from_slice(payload);
    out
}

/// `Num(42)` 的 payload。
/// Payload of `Num(42)`.
fn num_payload_() -> Vec<u8> {
    vec![0x2au8]
}

/// `Named { id: 7, tags: vec![1, 2] }` 的 Array 布局 payload。
/// Array-layout payload of `Named { id: 7, tags: vec![1, 2] }`.
fn named_payload_() -> Vec<u8> {
    vec![0x92u8, 0x07u8, 0x92u8, 0x01u8, 0x02u8]
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 配置辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 位置布局（struct payload 走 array，便于手拼字节）。
/// Positional layout (struct payloads are arrays, easy to hand-build bytes).
fn base_config_() -> MpFormatConfig {
    MpFormatConfig::array_default()
}

/// 在位置布局上替换正交 enum 表示。
/// Replace the orthogonal enum representation on the positional layout.
fn config_with_(repr: MpEnumRepr) -> MpFormatConfig {
    base_config_().with_enum_repr(repr)
}

/// 编码一个 `FourShapes`（整块窗口）。
/// Encode a `FourShapes` (full window).
fn encode_four_(value: &FourShapes, config: MpFormatConfig) -> Vec<u8> {
    let generator = value.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    encode_full_::<_, FourShapes>(&mut encoder)
}

/// 编码一个 `FourShapes`（1 字节窗口）。
/// Encode a `FourShapes` (1-byte window).
fn encode_four_1byte_(value: &FourShapes, config: MpFormatConfig) -> Vec<u8> {
    let generator = value.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    encode_1byte_::<_, FourShapes>(&mut encoder)
}

/// 解码一个 `FourShapes`（整块窗口）。
/// Decode a `FourShapes` (full window).
fn decode_four_(bytes: &[u8], config: MpFormatConfig) -> Result<FourShapes, MpMessageDecodeError> {
    decode_full_::<_, FourShapes>(
        MpDecoder::new(FourShapes::denco_decoder(&config.message), config),
        bytes,
    )
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 2×2 矩阵与 unit 第三维
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 2×2 组合（包裹 × 标识）的精确 wire 与往返。
/// Verify exact wire bytes and roundtrip of the 2x2 combinations (wrap x
/// identity).
///
/// - 目标 / Goal：`array2`/`map1` × 名字/索引 四种组合都能编码、解码回原值，
///   且 unit variant 的默认 payload 是 `nil`。
///   / All four combos encode/decode correctly; the default unit payload is nil.
/// - 手段 / Method：固定 payload 的四种 variant 各编码一次并逐字节比较手拼 wire，
///   再整块/1 字节窗口解码回原值。
///   / Encode one value per shape under each combo, byte-compare against
///   hand-built wire, then decode with full/1-byte windows.
/// - 判定 / Criteria：字节逐字节相等且往返值相等。
///   / Bytes match exactly and roundtrip values are equal.
#[test]
fn orthogonal_matrix_wire_() {
    let cases: Vec<(MpEnumRepr, Vec<u8>, Vec<u8>)> = vec![
        // (配置, Unit 的 wire, Num(42) 的 wire)
        (
            MpEnumRepr {
                wrap: MpEnumWrap::Array2,
                identity: MpEnumIdentity::Name,
                unit: MpUnitPayload::Null,
            },
            array2_wire_(&fixedstr_("Unit"), &[0xc0u8]),
            array2_wire_(&fixedstr_("Num"), &num_payload_()),
        ),
        (
            MpEnumRepr {
                wrap: MpEnumWrap::Array2,
                identity: MpEnumIdentity::IndexMin,
                unit: MpUnitPayload::Null,
            },
            array2_wire_(&min_uint_(0u32), &[0xc0u8]),
            array2_wire_(&min_uint_(1u32), &num_payload_()),
        ),
        (
            MpEnumRepr {
                wrap: MpEnumWrap::Map1,
                identity: MpEnumIdentity::Name,
                unit: MpUnitPayload::Null,
            },
            map1_wire_(&fixedstr_("Unit"), &[0xc0u8]),
            map1_wire_(&fixedstr_("Num"), &num_payload_()),
        ),
        (
            MpEnumRepr {
                wrap: MpEnumWrap::Map1,
                identity: MpEnumIdentity::IndexMin,
                unit: MpUnitPayload::Null,
            },
            map1_wire_(&min_uint_(0u32), &[0xc0u8]),
            map1_wire_(&min_uint_(1u32), &num_payload_()),
        ),
    ];
    for (repr, unit_wire, num_wire) in cases {
        let config = config_with_(repr);
        assert_eq!(
            encode_four_(&FourShapes::Unit, config),
            unit_wire,
            "unit variant 的 wire（{repr:?}）"
        );
        assert_eq!(
            encode_four_(&FourShapes::Num(42u64), config),
            num_wire,
            "newtype variant 的 wire（{repr:?}）"
        );
        for value in [
            FourShapes::Unit,
            FourShapes::Num(42u64),
            FourShapes::Pair(1u64, true),
            FourShapes::Named {
                id: 7u64,
                tags: vec![1u64, 2u64],
            },
        ] {
            let bytes = encode_four_(&value, config);
            assert_eq!(
                encode_four_1byte_(&value, config),
                bytes,
                "1 字节窗口编码字节一致（{repr:?}）"
            );
            assert_eq!(
                decode_four_(&bytes, config).expect("整块窗口解码"),
                value,
                "整块窗口往返（{repr:?}）"
            );
            assert_eq!(
                decode_1byte_::<_, FourShapes>(
                    MpDecoder::new(FourShapes::denco_decoder(&config.message), config),
                    &bytes,
                )
                .expect("1 字节窗口解码"),
                value,
                "1 字节窗口往返（{repr:?}）"
            );
        }
    }
}

/// 验证 unit 第三维（nil / [] / {} / 裸标识）与包裹维度的交互。
/// Verify the third (unit) axis interacts correctly with the wrap axis.
///
/// - 目标 / Goal：同一包裹下四种 unit 形状都产生预期 wire 并可回解；裸标识
///   （`Bare`）会脱出包裹（rmp-serde 的 unit 形状）。
///   / Each unit shape produces the expected wire and roundtrips; `Bare` escapes
///   the wrapper (rmp-serde's unit shape).
/// - 手段 / Method：固定 `Array2`/`Map1` + 名字标识，逐个 unit 形状编码比较
///   wire 并解码。
///   / Fix wrap/identity, encode/decode unit variants for each unit shape.
/// - 判定 / Criteria：wire 与手拼字节一致，往返值一致。
///   / Wire matches hand-built bytes; roundtrip values are equal.
#[test]
fn unit_payload_axis_wire_() {
    let cases: Vec<(MpEnumWrap, MpEnumIdentity, MpUnitPayload, Vec<u8>)> = vec![
        (
            MpEnumWrap::Array2,
            MpEnumIdentity::Name,
            MpUnitPayload::Null,
            array2_wire_(&fixedstr_("Unit"), &[0xc0u8]),
        ),
        (
            MpEnumWrap::Array2,
            MpEnumIdentity::Name,
            MpUnitPayload::EmptyArray,
            array2_wire_(&fixedstr_("Unit"), &[0x90u8]),
        ),
        (
            MpEnumWrap::Array2,
            MpEnumIdentity::Name,
            MpUnitPayload::EmptyMap,
            array2_wire_(&fixedstr_("Unit"), &[0x80u8]),
        ),
        (
            // 裸标识：unit 脱出 array2 包裹。
            MpEnumWrap::Array2,
            MpEnumIdentity::Name,
            MpUnitPayload::Bare,
            fixedstr_("Unit"),
        ),
        (
            MpEnumWrap::Map1,
            MpEnumIdentity::Name,
            MpUnitPayload::Null,
            map1_wire_(&fixedstr_("Unit"), &[0xc0u8]),
        ),
        (
            MpEnumWrap::Map1,
            MpEnumIdentity::Name,
            MpUnitPayload::EmptyArray,
            map1_wire_(&fixedstr_("Unit"), &[0x90u8]),
        ),
        (
            MpEnumWrap::Map1,
            MpEnumIdentity::Name,
            MpUnitPayload::Bare,
            fixedstr_("Unit"),
        ),
    ];
    for (wrap, identity, unit, unit_wire) in cases {
        let repr = MpEnumRepr {
            wrap,
            identity,
            unit,
        };
        let config = config_with_(repr);
        assert_eq!(
            encode_four_(&FourShapes::Unit, config),
            unit_wire,
            "unit wire（{repr:?}）"
        );
        assert_eq!(
            decode_four_(&unit_wire, config).expect("unit 解码"),
            FourShapes::Unit,
            "unit 往返（{repr:?}）"
        );
        // 带 payload 的 variant 不受 unit 维度影响（只随 wrap/identity 变化）。
        let num_wire = match wrap {
            MpEnumWrap::Array2 | MpEnumWrap::Auto => {
                array2_wire_(&fixedstr_("Num"), &num_payload_())
            }
            MpEnumWrap::Map1 => map1_wire_(&fixedstr_("Num"), &num_payload_()),
            MpEnumWrap::Bare => {
                let mut out = fixedstr_("Num");
                out.extend_from_slice(&num_payload_());
                out
            }
        };
        assert_eq!(
            encode_four_(&FourShapes::Num(42u64), config),
            num_wire,
            "payload variant 的 wire 不受 unit 维度影响（{repr:?}）"
        );
    }
}

/// 验证 wrapped unit 的解码宽容性（与 `unit` 轴配置无关）。
/// Verify lenient decoding of wrapped unit payloads (independent of the `unit`
/// axis configuration).
///
/// - 目标 / Goal：`unit` 轴只影响编码；解码时 Wrapped 形状（`Array2`/`Map1`）
///   接受 `nil`、空数组 `[]`、空 map `{}` 三种 unit payload，且与 pin 的
///   `unit` 取值无关；非空数组/非空 map 报 `Token(InvalidTag)`。
///   / The `unit` axis only affects encoding; on decode, Wrapped shapes accept
///   `nil`, `[]` and `{}` regardless of the pinned `unit`, while non-empty
///   array/map payloads report `Token(InvalidTag)`.
/// - 手段 / Method：用三种 unit pin（Null/EmptyArray/EmptyMap）分别解码
///   `Array2` 的三种 payload wire（整块与 1 字节窗口），再用 `Map1` 重复一遍，
///   最后解码非空 payload 与父机（struct 字段）路径。
///   / Decode `Array2` wires with the three payload shapes under three unit pins
///   (full and 1-byte windows), repeat for `Map1`, then decode non-empty
///   payloads and the parent (struct field) path.
/// - 判定 / Criteria：三种 payload 都解出 `Unit` 且与 pin 无关；非空 payload
///   返回 `Token(InvalidTag)`；struct 字段内的 enum 同样宽容。
///   / All three payloads decode to `Unit` regardless of the pin; non-empty
///   payloads return `Token(InvalidTag)`; the leniency also holds for an enum in
///   a struct field.
#[test]
fn wrapped_unit_lenient_decode_() {
    // 三种 unit pin 与三种合法 unit payload（nil / 空数组 / 空 map）。
    let payloads = [vec![0xc0u8], vec![0x90u8], vec![0x80u8]];
    for unit in [
        MpUnitPayload::Null,
        MpUnitPayload::EmptyArray,
        MpUnitPayload::EmptyMap,
    ] {
        let array2 = config_with_(MpEnumRepr {
            wrap: MpEnumWrap::Array2,
            identity: MpEnumIdentity::Name,
            unit,
        });
        for payload in &payloads {
            let wire = array2_wire_(&fixedstr_("Unit"), payload);
            assert_eq!(
                decode_four_(&wire, array2).expect("array2 wrapped unit 整块解码"),
                FourShapes::Unit,
                "unit pin = {unit:?}，payload = {payload:?}"
            );
            assert_eq!(
                decode_1byte_::<_, FourShapes>(
                    MpDecoder::new(FourShapes::denco_decoder(&array2.message), array2),
                    &wire,
                )
                .expect("array2 wrapped unit 1 字节窗口解码"),
                FourShapes::Unit,
                "1 字节窗口同样宽容（unit pin = {unit:?}）"
            );
        }
        // 非空数组 / 非空 map 不是合法 unit payload：宽容只覆盖「空形状」。
        let non_empty_array = array2_wire_(&fixedstr_("Unit"), &[0x91u8, 0x01u8]);
        assert_eq!(
            decode_four_(&non_empty_array, array2)
                .expect_err("非空数组必须被拒绝")
                .kind(),
            MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
        );
        let non_empty_map = array2_wire_(&fixedstr_("Unit"), &[0x81u8, 0x01u8, 0x02u8]);
        assert_eq!(
            decode_four_(&non_empty_map, array2)
                .expect_err("非空 map 必须被拒绝")
                .kind(),
            MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
        );
    }
    // Map1 包裹同样宽容（unit 轴与包裹形状正交）。
    let map1 = config_with_(MpEnumRepr {
        wrap: MpEnumWrap::Map1,
        identity: MpEnumIdentity::Name,
        unit: MpUnitPayload::Null,
    });
    for payload in &payloads {
        let wire = map1_wire_(&fixedstr_("Unit"), payload);
        assert_eq!(
            decode_four_(&wire, map1).expect("map1 wrapped unit 解码"),
            FourShapes::Unit
        );
    }
    // 父机（struct 字段）路径同样宽容：Holder 的 Array 布局 = [id, enum]。
    let holder_config = config_with_(MpEnumRepr::name_array());
    let mut holder_wire = vec![0x92u8, 0x07u8];
    holder_wire.extend_from_slice(&array2_wire_(&fixedstr_("Unit"), &[0x90u8]));
    assert_eq!(
        decode_full_::<_, Holder>(
            MpDecoder::new(Holder::denco_decoder(&holder_config.message), holder_config),
            &holder_wire,
        )
        .expect("父机路径的 wrapped unit 应宽容解码"),
        Holder {
            id: 7u64,
            kind: FourShapes::Unit,
        },
    );
}

/// 验证 `unit = Bare` 只对 unit variant 生效：newtype `()` 仍是带 payload 的 variant。
/// Verify `unit = Bare` only applies to unit variants: a newtype `()` variant
/// still carries a payload.
///
/// - 目标 / Goal：`unit = Bare` 让 unit variant 脱出包裹只写标识；但 newtype
///   payload 为 `()` 的 variant（`Variant(())`）仍写「包裹 + 空 payload」，不会
///   退化为裸标识；正常配置下裸标识 wire 也不能解成该 variant。
///   / `unit = Bare` escapes the wrapper for unit variants only; a newtype
///   variant whose payload is `()` still writes "wrapper + empty payload" and
///   does not degrade into a bare identifier, and a bare identifier wire cannot
///   decode to it under a non-Bare config.
/// - 手段 / Method：在 `{Array2, Name, Bare}` 与 H（`{Map1, Name, Bare}`）下编码
///   `Empty(())` 并比对精确 wire；再做整块/1 字节窗口往返；最后用
///   `{Array2, Name, Null}`（不允许裸标识）解码裸标识 `"Empty"`。
///   / Encode `Empty(())` under `{Array2, Name, Bare}` and H, compare the exact
///   wire, roundtrip with full/1-byte windows, then decode a bare `"Empty"`
///   identifier under `{Array2, Name, Null}` (bare identifiers not allowed).
/// - 判定 / Criteria：wire 分别是 `["Empty", nil]` 与 `{"Empty": nil}`；往返值
///   相等；非 Bare 配置下裸标识报 `Token(InvalidTag)`。附加记录：H 配置会把
///   裸标识 `"Empty"` 宽容解成 `Empty(())`（payload 类型是 unit，token 层合成
///   unit payload），这是 `unit = Bare` 的宽容读，不是 newtype 退化为 unit
///   variant。
///   / Wires are `["Empty", nil]` and `{"Empty": nil}`; roundtrips match; a bare
///   identifier under a non-Bare config reports `Token(InvalidTag)`. Also
///   recorded: H leniently decodes the bare `"Empty"` into `Empty(())` because
///   its payload type is unit and the token layer synthesizes a unit payload;
///   that is `unit = Bare` lenient reading, not a newtype degrading to a unit
///   variant.
#[test]
fn unit_bare_newtype_unit_payload_() {
    let bare_unit = config_with_(MpEnumRepr {
        wrap: MpEnumWrap::Array2,
        identity: MpEnumIdentity::Name,
        unit: MpUnitPayload::Bare,
    });
    let h = config_with_(MpEnumRepr::external_name());
    let encode_empty = |value: &EmptyNewtype, config: MpFormatConfig| -> Vec<u8> {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, EmptyNewtype>(&mut encoder)
    };
    let decode_empty =
        |bytes: &[u8], config: MpFormatConfig| -> Result<EmptyNewtype, MpMessageDecodeError> {
            decode_full_::<_, EmptyNewtype>(
                MpDecoder::new(EmptyNewtype::denco_decoder(&config.message), config),
                bytes,
            )
        };
    // unit variant 在 unit=Bare 下脱出包裹：只写裸标识。
    assert_eq!(
        encode_four_(&FourShapes::Unit, bare_unit),
        fixedstr_("Unit"),
        "unit variant 应脱出 array2 包裹"
    );
    // newtype () 仍写包裹 + nil payload（不因 payload 是 unit 而脱出）。
    let mut expected_array2 = vec![0x92u8];
    expected_array2.extend_from_slice(&fixedstr_("Empty"));
    expected_array2.push(0xc0u8);
    assert_eq!(
        encode_empty(&EmptyNewtype::Empty(()), bare_unit),
        expected_array2,
        "newtype () 不应脱出 array2 包裹"
    );
    assert_eq!(
        decode_empty(&expected_array2, bare_unit).expect("newtype () 往返"),
        EmptyNewtype::Empty(())
    );
    // H 下同形状变 map1：{"Empty": nil}。
    let mut expected_h = vec![0x81u8];
    expected_h.extend_from_slice(&fixedstr_("Empty"));
    expected_h.push(0xc0u8);
    assert_eq!(
        encode_empty(&EmptyNewtype::Empty(()), h),
        expected_h,
        "H 下 newtype () 仍是带 payload 的 map1"
    );
    assert_eq!(
        decode_empty(&expected_h, h).expect("H 下 newtype () 往返"),
        EmptyNewtype::Empty(())
    );
    // 1 字节输入窗口往返。
    assert_eq!(
        decode_1byte_::<_, EmptyNewtype>(
            MpDecoder::new(EmptyNewtype::denco_decoder(&h.message), h),
            &expected_h,
        )
        .expect("H 下 newtype () 1 字节窗口解码"),
        EmptyNewtype::Empty(())
    );
    // 非 Bare 配置（unit=Null、wrap=Array2）不允许裸标识 wire。
    let pinned = config_with_(MpEnumRepr::name_array());
    assert_eq!(
        decode_four_(&fixedstr_("Empty"), pinned)
            .expect_err("非 Bare 配置下裸标识必须被拒绝")
            .kind(),
        MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
    );
    // 记录宽容读：H 的 unit=Bare 允许裸标识头，payload 类型是 unit → token 层
    // 合成 unit payload，故裸 "Empty" 解成 Empty(())（不是 Empty 退化为 unit
    // variant：unit 变体是 Unit，wire 名字不同）。
    assert_eq!(
        decode_empty(&fixedstr_("Empty"), h).expect("H 宽容合成 unit payload"),
        EmptyNewtype::Empty(())
    );
}

/// 验证 rmp-serde 默认 enum 形状（H）零配置双向互操作。
/// Verify zero-config bidirectional interop with rmp-serde's default enum shape
/// (H).
///
/// - 目标 / Goal：`{Map1, Name, Bare}` + 位置布局与 `rmp_serde::to_vec`
///   逐字节一致；双方都能解对方字节。
///   / `{Map1, Name, Bare}` + positional layout is byte-identical to
///   `rmp_serde::to_vec`; each side decodes the other's bytes.
/// - 手段 / Method：四种 variant 分别用 denco H 与 rmp `to_vec` 编码比较，
///   再做双向解码（rmp 解 denco、denco `Auto` 解 rmp）。
///   / Encode all four variants with denco H and rmp `to_vec`, compare bytes,
///   then cross-decode both directions (rmp decodes denco, denco Auto decodes
///   rmp).
/// - 判定 / Criteria：denco 字节 == rmp 字节；双向解码都成功且值相等。
///   / denco bytes equal rmp bytes; both cross decodes succeed with equal
///   values.
#[cfg(feature = "serde-interop")]
#[test]
fn rmp_h_zero_config_interop_() {
    let denco_config = config_with_(MpEnumRepr::external_name());
    let auto_config = config_with_(MpEnumRepr::auto());
    let values = [
        FourShapes::Unit,
        FourShapes::Num(42u64),
        FourShapes::Pair(1u64, true),
        FourShapes::Named {
            id: 7u64,
            tags: vec![1u64, 2u64],
        },
    ];
    for value in &values {
        let denco = encode_four_(value, denco_config);
        let rmp = rmp_serde::to_vec(value).expect("rmp 编码");
        assert_eq!(
            denco, rmp,
            "H（map1 + unit 裸标识）应与 rmp_serde::to_vec 逐字节一致：{value:?}"
        );
        let from_denco: FourShapes = rmp_serde::from_slice(&denco).expect("rmp 解 denco 的 H wire");
        assert_eq!(&from_denco, value, "rmp 解 denco");
        let from_rmp = decode_four_(&rmp, auto_config).expect("denco Auto 解 rmp 的 H wire");
        assert_eq!(&from_rmp, value, "denco Auto 解 rmp");

        // `to_vec_named`：enum 外壳相同，struct payload 走 map 布局；denco 用
        // MapName 布局 + H 应逐字节一致，Auto 解码也要带上 MapName 布局。
        let denco_named = {
            let named_config = MpFormatConfig::map_name_default()
                .with_option_repr(abs_denco::message::OptionRepr::Null)
                .with_enum_repr(MpEnumRepr::external_name());
            let generator = value.denco_encoder(&named_config.message);
            let mut encoder = MpEncoder::new(generator, named_config);
            encode_full_::<_, FourShapes>(&mut encoder)
        };
        let rmp_named = rmp_serde::to_vec_named(value).expect("rmp 编码（named）");
        assert_eq!(
            denco_named, rmp_named,
            "H + MapName 布局应与 rmp_serde::to_vec_named 逐字节一致：{value:?}"
        );
        let auto_named = MpFormatConfig::map_name_default()
            .with_option_repr(abs_denco::message::OptionRepr::Null)
            .with_enum_repr(MpEnumRepr::auto());
        let from_named =
            decode_four_(&rmp_named, auto_named).expect("denco Auto + MapName 解 rmp to_vec_named");
        assert_eq!(&from_named, value, "denco Auto 解 rmp named");
    }
}

/// 验证 `Bare` 包裹（C3 流式形状）的自洽编码/解码。
/// Verify self-consistent encode/decode of the `Bare` wrap (C3 stream shape).
///
/// - 目标 / Goal：`wrap = Bare` 时标识后直接跟 payload（无容器头），denco 自身
///   能往返；该形状**不是单个自定界对象**，只适合 denco 内部或对端按 schema
///   两段读。
///   / With `wrap = Bare` the payload directly follows the identifier (no
///   container head); denco roundtrips it. It is not a single self-delimited
///   object, so it only suits denco or schema-driven two-part readers.
/// - 手段 / Method：`{Bare, IndexMin, Bare}` 编码 unit / newtype / tuple / struct
///   variant 并比较手拼流式字节，再整块/1 字节窗口解码。
///   / Encode all variants under `{Bare, IndexMin, Bare}`, compare against
///   hand-built streaming bytes, then decode with full/1-byte windows.
/// - 判定 / Criteria：字节等于「索引 + payload 拼接」；往返值相等。
///   / Bytes equal "index ++ payload"; roundtrip values are equal.
#[test]
fn bare_wrap_stream_shape_() {
    let config = config_with_(MpEnumRepr {
        wrap: MpEnumWrap::Bare,
        identity: MpEnumIdentity::IndexMin,
        unit: MpUnitPayload::Bare,
    });
    // unit：只有索引 0。
    assert_eq!(encode_four_(&FourShapes::Unit, config), vec![0x00u8]);
    // newtype：索引 1 + 42。
    let mut expected = min_uint_(1u32);
    expected.extend_from_slice(&num_payload_());
    assert_eq!(encode_four_(&FourShapes::Num(42u64), config), expected);
    for value in [
        FourShapes::Unit,
        FourShapes::Num(42u64),
        FourShapes::Pair(1u64, true),
        FourShapes::Named {
            id: 7u64,
            tags: vec![1u64, 2u64],
        },
    ] {
        let bytes = encode_four_(&value, config);
        assert_eq!(decode_four_(&bytes, config).expect("裸包裹整块解码"), value);
        assert_eq!(
            decode_1byte_::<_, FourShapes>(
                MpDecoder::new(FourShapes::denco_decoder(&config.message), config),
                &bytes,
            )
            .expect("裸包裹 1 字节窗口解码"),
            value
        );
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Auto 探测
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 Auto 模式分别识别全部候选 wire。
/// Verify Auto mode recognizes every candidate wire.
///
/// - 目标 / Goal：同一个 `Auto` 配置能解 `NameArray` / `IndexMin` / `NameMap`
///   / H（裸 unit 字符串）/ 默认固定宽度 tag 五种 wire。
///   / One `Auto` config decodes NameArray, IndexMin, NameMap, H (bare unit
///   string) and the default fixed-width tag wire.
/// - 手段 / Method：手拼五种 `Num(42)`/`Unit` wire，用 `Auto` 配置整块解码。
///   / Hand-build the five wires and decode them with the Auto config.
/// - 判定 / Criteria：全部解出预期 variant；固定宽度 tag 也走整数路径解出。
///   / All decode to the expected variant; the fixed-width tag also decodes via
///   the integer path.
#[test]
fn auto_decode_all_representations_() {
    let auto_config = config_with_(MpEnumRepr::auto());
    // 名字 array2。
    let wire = array2_wire_(&fixedstr_("Num"), &num_payload_());
    assert_eq!(
        decode_four_(&wire, auto_config).expect("NameArray"),
        FourShapes::Num(42u64)
    );
    // 最小宽度索引 array2。
    let wire = array2_wire_(&min_uint_(1u32), &num_payload_());
    assert_eq!(
        decode_four_(&wire, auto_config).expect("IndexMin"),
        FourShapes::Num(42u64)
    );
    // 名字 map1。
    let wire = map1_wire_(&fixedstr_("Num"), &num_payload_());
    assert_eq!(
        decode_four_(&wire, auto_config).expect("NameMap"),
        FourShapes::Num(42u64)
    );
    // 索引 map1。
    let wire = map1_wire_(&min_uint_(1u32), &num_payload_());
    assert_eq!(
        decode_four_(&wire, auto_config).expect("IndexMap"),
        FourShapes::Num(42u64)
    );
    // H：unit 是裸 variant 名。
    let wire = fixedstr_("Unit");
    assert_eq!(
        decode_four_(&wire, auto_config).expect("H unit"),
        FourShapes::Unit
    );
    // 默认固定宽度 u16 tag：整数路径（Auto）也能解（值相同即等价）。
    let wire = array2_wire_(&u16_tag_(1u32), &num_payload_());
    assert_eq!(
        decode_four_(&wire, auto_config).expect("Tagged"),
        FourShapes::Num(42u64)
    );
    // H 的 struct variant：`{"Named": [7, [1, 2]]}`。
    let wire = map1_wire_(&fixedstr_("Named"), &named_payload_());
    assert_eq!(
        decode_four_(&wire, auto_config).expect("H named"),
        FourShapes::Named {
            id: 7u64,
            tags: vec![1u64, 2u64]
        }
    );
}

/// 验证被排除的 enum wire 会报清晰的 token 层错误。
/// Verify excluded enum wires report clear token-layer errors.
///
/// - 目标 / Goal：显式固定 `array2 + name` 时，map1 / 裸标识 / 索引标识都被拒绝，
///   错误类型是 `InvalidTag`（首字节/标识 token 不合法）。
///   / With an explicit `array2 + name` config, map1 / bare / index wires are
///   rejected with `InvalidTag`.
/// - 手段 / Method：用固定配置解码三种不属于该配置的 wire。
///   / Decode three wires outside the pinned config.
/// - 判定 / Criteria：错误 kind 为 `Token(InvalidTag)`。
///   / Error kind is `Token(InvalidTag)`.
#[test]
fn auto_decode_excluded_wire_error_() {
    let pinned = config_with_(MpEnumRepr {
        wrap: MpEnumWrap::Array2,
        identity: MpEnumIdentity::Name,
        unit: MpUnitPayload::Null,
    });
    // 不允许 map1。
    let error = decode_four_(&map1_wire_(&fixedstr_("Num"), &num_payload_()), pinned)
        .expect_err("固定 array2 时不得接受 map1");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
        "map1 被排除"
    );
    // 不允许裸标识（unit=Null 且 wrap=Array2）。
    let error = decode_four_(&fixedstr_("Unit"), pinned).expect_err("不得接受裸 unit 标识");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
        "裸标识被排除"
    );
    // 不允许整数标识。
    let error = decode_four_(&array2_wire_(&min_uint_(1u32), &num_payload_()), pinned)
        .expect_err("固定名字标识时不得接受整数标识");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
        "整数标识被排除"
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 嵌套 / 父机 / 1 字节窗口 / 同步异步一致
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `UnknownPolicy::Skip` 与 `wrap = Bare` 的 payload variant 互斥。
/// Verify that `UnknownPolicy::Skip` and payload variants under `wrap = Bare`
/// are mutually exclusive.
///
/// - 目标 / Goal：`wrap = Bare` 的 payload variant 在 wire 上是「标识值 +
///   payload 值」两个 MP 值，而 `SkipValue` 只跳「恰好一个完整 MP 值」，因此父
///   struct 用 `UnknownPolicy::Skip`（或 `DuplicatePolicy::{First,Last}`）跳过
///   这类未知字段值时必然错位；错误是显式报错而非静默产错值。H（单个 map 值）
///   与裸 unit 标识（单个值）作为未知字段值时 Skip 正常。
///   / A payload variant under `wrap = Bare` is two MP values (identifier +
///   payload) while `SkipValue` skips exactly one complete MP value, so a parent
///   struct using `UnknownPolicy::Skip` (or `DuplicatePolicy::{First,Last}`) to
///   skip such an unknown field always desynchronizes; it fails explicitly
///   instead of silently producing a wrong value. H (a single map value) and a
///   bare unit identifier (a single value) skip correctly.
/// - 手段 / Method：构造 MapName 布局的 `Known { a }` 与三条手拼 wire：未知字段
///   `x` 的值分别是 Bare 的 `Num(42)`（`str"Num" + 42`）、H 的 `{"Num": 42}`、
///   裸 unit 标识 `"Unit"`；前两条用 `unknown = Skip` 解码。
///   / Build a MapName-layout `Known { a }` and three hand-built wires whose
///   unknown field `x` is Bare `Num(42)` (`str"Num" + 42`), H
///   `{"Num": 42}`, and bare `"Unit"`; decode them with `unknown = Skip`.
/// - 判定 / Criteria：Bare payload variant 的未知字段报
///   `Token(InvalidTag)`（Skip 只跳了标识，payload 字节被当后续字段）；H 与裸
///   unit 标识两条对照都成功解出 `Known { a: 1 }`。
///   / The Bare payload variant reports `Token(InvalidTag)` (Skip consumed only
///   the identifier; payload bytes are parsed as following fields); the H and
///   bare-unit controls both decode `Known { a: 1 }`.
#[test]
fn bare_wrap_skip_desync_() {
    let skip_base = MpFormatConfig::new(
        MpStructLayout::MapName,
        MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Skip,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Null,
        },
    );
    let decode_known =
        |bytes: &[u8], config: MpFormatConfig| -> Result<Known, MpMessageDecodeError> {
            decode_full_::<_, Known>(
                MpDecoder::new(Known::denco_decoder(&config.message), config),
                bytes,
            )
        };
    let bare_repr = MpEnumRepr {
        wrap: MpEnumWrap::Bare,
        identity: MpEnumIdentity::Name,
        unit: MpUnitPayload::Bare,
    };
    // 未知字段值 = Bare 的 payload variant（标识 + payload 两个 MP 值）。
    let mut bare_num = fixedstr_("Num");
    bare_num.extend_from_slice(&num_payload_());
    let mut desync_wire = vec![0x82u8, 0xa1u8, b'x'];
    desync_wire.extend_from_slice(&bare_num);
    desync_wire.extend_from_slice(&[0xa1u8, b'a', 0x01u8]);
    let error = decode_known(&desync_wire, skip_base.with_enum_repr(bare_repr))
        .expect_err("Bare payload variant + Skip 必然错位");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
        "Skip 只跳过裸标识一个 MP 值，payload 字节随后被当字段 key"
    );
    // 对照 1：H（单个 map 值）作为未知字段值，Skip 正常。
    let mut ok_h_wire = vec![0x82u8, 0xa1u8, b'x'];
    ok_h_wire.extend_from_slice(&map1_wire_(&fixedstr_("Num"), &num_payload_()));
    ok_h_wire.extend_from_slice(&[0xa1u8, b'a', 0x01u8]);
    assert_eq!(
        decode_known(
            &ok_h_wire,
            skip_base.with_enum_repr(MpEnumRepr::external_name())
        )
        .expect("H 的未知字段可被 Skip 整体跳过")
        .a,
        1u64
    );
    // 对照 2：裸 unit 标识是单个 MP 值，Skip 正常（unit 维度不受此限制）。
    let mut ok_unit_wire = vec![0x82u8, 0xa1u8, b'x'];
    ok_unit_wire.extend_from_slice(&fixedstr_("Unit"));
    ok_unit_wire.extend_from_slice(&[0xa1u8, b'a', 0x01u8]);
    assert_eq!(
        decode_known(&ok_unit_wire, skip_base.with_enum_repr(bare_repr))
            .expect("裸 unit 标识可被 Skip 整体跳过")
            .a,
        1u64
    );
}

/// 验证 enum 在 struct 字段、`Vec<enum>`、`Option<enum>`、`Vec<Option<enum>>`
/// 与 enum-in-enum 中的往返（父机不关心具体 token）。
/// Verify enums roundtrip inside struct fields, `Vec<enum>`, `Option<enum>`,
/// `Vec<Option<enum>>` and enum-in-enum (parents do not care about tokens).
///
/// - 目标 / Goal：`Map1 + Name + Bare`（H）下这些容器形状都能编解码；
///   `Option` 的 nil 与 unit 裸标识可区分。
///   / Under H all these container shapes roundtrip; `Option` nils are
///   distinguishable from bare unit identifiers.
/// - 手段 / Method：构造嵌套值，整块/1 字节窗口编码后解码回原值；`Auto` 配置解
///   H wire。
///   / Build nested values, encode/decode with full/1-byte windows; decode the H
///   wire with the Auto config.
/// - 判定 / Criteria：所有往返值相等；1 字节窗口与整块窗口字节相同。
///   / All roundtrips equal; 1-byte and full windows produce identical bytes.
#[test]
fn nested_containers_roundtrip_() {
    let config = config_with_(MpEnumRepr::external_name());
    let auto_config = config_with_(MpEnumRepr::auto());

    // struct 字段内的 enum。
    let holder = Holder {
        id: 9u64,
        kind: FourShapes::Pair(3u64, false),
    };
    let bytes = {
        let generator = holder.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Holder>(&mut encoder)
    };
    let decoded = decode_full_::<_, Holder>(
        MpDecoder::new(Holder::denco_decoder(&config.message), config),
        &bytes,
    )
    .expect("Holder 解码");
    assert_eq!(decoded, holder);

    // Vec<enum>：元素位需要 enum 探测。
    let list = List {
        shapes: vec![FourShapes::Unit, FourShapes::Num(7u64)],
    };
    let bytes = {
        let generator = list.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, List>(&mut encoder)
    };
    let decoded = decode_1byte_::<_, List>(
        MpDecoder::new(List::denco_decoder(&config.message), config),
        &bytes,
    )
    .expect("List 1 字节窗口解码");
    assert_eq!(decoded, list);
    let auto_decoded = decode_full_::<_, List>(
        MpDecoder::new(List::denco_decoder(&config.message), auto_config),
        &bytes,
    )
    .expect("List Auto 解码");
    assert_eq!(auto_decoded, list);

    // Option<enum>：Some 与 None（None 是字段位置 nil）。
    for kind in [Some(FourShapes::Unit), None, Some(FourShapes::Num(5u64))] {
        let maybe = Maybe { kind };
        let bytes = {
            let generator = maybe.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_full_::<_, Maybe>(&mut encoder)
        };
        let decoded = decode_1byte_::<_, Maybe>(
            MpDecoder::new(Maybe::denco_decoder(&config.message), config),
            &bytes,
        )
        .expect("Maybe 1 字节窗口解码");
        assert_eq!(decoded, maybe);
    }

    // Vec<Option<enum>>：元素位置 nil 与 unit 裸标识共存。
    let opt_list = OptList {
        shapes: vec![None, Some(FourShapes::Unit), Some(FourShapes::Num(1u64))],
    };
    let bytes = {
        let generator = opt_list.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, OptList>(&mut encoder)
    };
    let decoded = decode_1byte_::<_, OptList>(
        MpDecoder::new(OptList::denco_decoder(&config.message), config),
        &bytes,
    )
    .expect("OptList 1 字节窗口解码");
    assert_eq!(decoded, opt_list);

    // enum-in-enum + Vec<enum(enum)> 两层嵌套。
    let deep = Deep {
        outers: vec![
            Outer::Nothing,
            Outer::Inner(FourShapes::Named {
                id: 1u64,
                tags: vec![],
            }),
        ],
    };
    let bytes = {
        let generator = deep.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_full_::<_, Deep>(&mut encoder)
    };
    let decoded = decode_1byte_::<_, Deep>(
        MpDecoder::new(Deep::denco_decoder(&config.message), config),
        &bytes,
    )
    .expect("Deep 1 字节窗口解码");
    assert_eq!(decoded, deep);
    let auto_decoded = decode_full_::<_, Deep>(
        MpDecoder::new(Deep::denco_decoder(&config.message), auto_config),
        &bytes,
    )
    .expect("Deep Auto 解码");
    assert_eq!(auto_decoded, deep);
}

/// 验证默认 `Tagged` 表示的既有 wire 不变（EnumHead 只是新的原语表达）。
/// Verify the default `Tagged` wire is unchanged (`EnumHead` only changes how
/// the same wire is expressed).
///
/// - 目标 / Goal：默认配置下 enum wire 仍是 `92 cd <u16> payload`，与
///   `EnumHead` 改造前逐字节一致。
///   / Under the default config the enum wire is still `92 cd <u16> payload`,
///   byte-identical to the pre-`EnumHead` wire.
/// - 手段 / Method：默认 `map_tag_default` 编码 `Num(42)` 与 `Unit`，比较手拼
///   `Tagged` wire。
///   / Encode `Num(42)` and `Unit` with `map_tag_default` and compare against
///   hand-built Tagged wire.
/// - 判定 / Criteria：字节完全相等。
///   / Bytes are exactly equal.
#[test]
fn default_tagged_wire_unchanged_() {
    let config = MpFormatConfig::map_tag_default();
    assert_eq!(
        encode_four_(&FourShapes::Num(42u64), config),
        array2_wire_(&u16_tag_(1u32), &num_payload_())
    );
    assert_eq!(
        encode_four_(&FourShapes::Unit, config),
        array2_wire_(&u16_tag_(0u32), &[0xc0u8])
    );
    // 兼容 preset 的映射与既有 `MpVariantRepr` 一致。
    assert_eq!(
        MpFormatConfig::array_compat().enum_repr,
        MpEnumRepr::name_array()
    );
    assert_eq!(
        MpFormatConfig::array_default()
            .with_variant_repr(mp_denco::message::MpVariantRepr::IndexMin)
            .enum_repr,
        MpEnumRepr::index_min()
    );
    assert_eq!(
        MpFormatConfig::map_tag_default().enum_repr,
        MpEnumRepr::tagged()
    );
    assert_eq!(
        MpFormatConfig::array_default()
            .with_variant_repr(mp_denco::message::MpVariantRepr::Tagged)
            .enum_repr,
        MpEnumRepr::tagged()
    );
}

/// 验证同步与真实异步驱动的编码/解码一致。
/// Verify sync and real async drivers agree.
///
/// - 目标 / Goal：H 配置下同步/异步编码字节相同，异步解码结果与同步相同。
///   / Under H the sync/async encodings are identical and async decoding matches
///   sync.
/// - 手段 / Method：同一个值分别走同步整块编码与真实异步编码，再对异步字节做
///   异步解码。
///   / Encode the same value synchronously and asynchronously, then async-decode
///   the async bytes.
/// - 判定 / Criteria：字节相等、解码值相等。
///   / Bytes and decoded values are equal.
#[test]
fn sync_async_consistent_() {
    let config = config_with_(MpEnumRepr::external_name());
    let value = FourShapes::Named {
        id: 3u64,
        tags: vec![4u64],
    };
    let sync_bytes = encode_four_(&value, config);
    let async_bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_async_bytes_::<FourShapes, _>(&mut encoder)
    };
    assert_eq!(sync_bytes, async_bytes, "同步/异步编码字节一致");
    let async_value = decode_async_value_::<FourShapes, _>(
        MpDecoder::new(FourShapes::denco_decoder(&config.message), config),
        &async_bytes,
    );
    assert_eq!(async_value, value, "异步解码结果一致");
}

/// 验证 `EnumBegin` 事件携带 token 层实际选择的包裹形状（诊断用）。
/// Verify `EnumBegin` carries the wrap shape actually chosen by the token layer
/// (diagnostic only).
///
/// - 目标 / Goal：`EnumWrap` 的三种形状都能被 token 层报告（array2 / map1 /
///   bare），且 parser 仍只把它当「enum 开始」。
///   / All three `EnumWrap` shapes are reported by the token layer while the
///   parser only treats it as "enum begins".
/// - 手段 / Method：分别解码三种 H/Array2 手拼 wire；解析器内部忽略 wrap 字段。
///   / Decode the three hand-built wires; the parser ignores the wrap field.
/// - 判定 / Criteria：解码成功且值正确（wrap 字段本身由产品机内部断言，见
///   §Auto 测试）。
///   / Decodes succeed with the right values (the wrap field itself is asserted
///   inside the product machine; see the Auto tests).
#[test]
fn enum_begin_wrap_enum_is_public_() {
    // 该测试只验证公开的 `EnumWrap` 三种形状可用（编译期/语义契约）。
    // This test only checks the three public `EnumWrap` shapes are usable.
    let wraps = [EnumWrap::Array2, EnumWrap::Map1, EnumWrap::Bare];
    assert_eq!(wraps.len(), 3usize);
    let auto = config_with_(MpEnumRepr::auto());
    assert_eq!(
        decode_four_(&array2_wire_(&fixedstr_("Num"), &num_payload_()), auto).expect("array2"),
        FourShapes::Num(42u64)
    );
    assert_eq!(
        decode_four_(&map1_wire_(&fixedstr_("Num"), &num_payload_()), auto).expect("map1"),
        FourShapes::Num(42u64)
    );
    assert_eq!(
        decode_four_(&fixedstr_("Unit"), auto).expect("bare"),
        FourShapes::Unit
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码侧：Auto 报错、derive 动作级断言
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Encoding: Auto errors, derive action-level assertions

/// 整块输出窗口的同步编码（保留错误）。
/// Sync encode with a full output window, returning the error.
fn encode_full_result_<E, T>(encoder: &mut E) -> Result<Vec<u8>, E::Error>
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

/// 按动作类型给出驱动用的 ack（本文件只驱动 enum 顶层动作）。
/// Synthesize the driving ack for each action (this file only drives top-level
/// enum actions).
fn ack_for_(action: &EncodeAction<'_>) -> EncodeAck {
    match action {
        EncodeAction::WriteEnumHead { .. } => EncodeAck::EnumHead,
        EncodeAction::WriteVariantTag { .. } => EncodeAck::VariantTag,
        EncodeAction::WriteValue { .. } => EncodeAck::Value,
        EncodeAction::WriteEnumEnd => EncodeAck::EnumEnd,
        other => panic!("本用例不应出现 enum 顶层之外的编码动作：{other:?}"),
    }
}

/// 驱动 derive 编码子机，收集完整动作序列（含末尾 `Done`）。
/// Drive the derive encoder and collect the full action sequence (including the
/// trailing `Done`).
fn drive_enum_actions_<'v>(
    value: &'v FourShapes,
    config: &'v MpFormatConfig,
) -> Vec<EncodeAction<'v>> {
    let mut generator = value.denco_encoder(&config.message);
    let mut actions = Vec::new();
    loop {
        let action = generator.next();
        let done = matches!(action, EncodeAction::Done);
        let ack = if done { None } else { Some(ack_for_(&action)) };
        actions.push(action);
        if done {
            return actions;
        }
        if let Some(ack) = ack {
            generator.ack(ack);
        }
    }
}

/// 验证 `Auto` 编码被显式拒绝（不静默退化）。
/// Verify `Auto` encoding is rejected explicitly (no silent fallback).
///
/// - 目标 / Goal：`MpEnumRepr::auto()` 与任一轴为 `Auto` 的配置在编码 enum 时报
///   `MpEncodeKind::UnsupportedEnumAuto`；`Auto` 只允许解码。
///   / `MpEnumRepr::auto()` and any config with an `Auto` axis report
///   `MpEncodeKind::UnsupportedEnumAuto` when encoding an enum; `Auto` is
///   decode-only.
/// - 手段 / Method：用三种含 Auto 的配置分别编码 `FourShapes::Num(42)`，读取错误
///   种类。
///   / Encode `FourShapes::Num(42)` under three Auto-containing configs and read
///   the error kind.
/// - 判定 / Criteria：错误 kind 等于 `UnsupportedEnumAuto`（未写出字节）。
///   / The error kind equals `UnsupportedEnumAuto` (no bytes written).
#[test]
fn auto_encode_reports_error_() {
    let cases = [
        // 全 Auto。
        MpEnumRepr::auto(),
        // 只把包裹轴设为 Auto。
        MpEnumRepr {
            wrap: MpEnumWrap::Auto,
            identity: MpEnumIdentity::Tagged,
            unit: MpUnitPayload::Null,
        },
        // 只把标识轴设为 Auto。
        MpEnumRepr {
            wrap: MpEnumWrap::Array2,
            identity: MpEnumIdentity::Auto,
            unit: MpUnitPayload::Null,
        },
    ];
    for repr in cases {
        let config = config_with_(repr);
        let generator = FourShapes::Num(42u64).denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let error = encode_full_result_::<_, FourShapes>(&mut encoder)
            .expect_err("Auto 编码必须报错而不是静默退化");
        assert_eq!(
            error.kind(),
            MpEncodeKind::UnsupportedEnumAuto,
            "Auto 编码错误种类（{repr:?}）"
        );
        assert_eq!(error.written(), 0usize, "Auto 错误须在写出任何字节前报出");
    }
}

/// 验证 derive 的 enum 编码生成物改用 enum 级动作。
/// Verify the derive enum encoding output uses enum-level actions.
///
/// - 目标 / Goal：enum 编码不再发外层 `WriteSeqBegin{2}` / `WriteSeqEnd`，而是
///   `WriteEnumHead{has_payload}` → `WriteVariantTag` → payload →
///   `WriteEnumEnd`；`has_payload` 正确区分 unit（`false`）与带 payload
///   （`true`）的 variant。
///   / The enum encoder no longer emits the outer `WriteSeqBegin{2}` /
///   `WriteSeqEnd`; it emits `WriteEnumHead{has_payload}` →
///   `WriteVariantTag` → payload → `WriteEnumEnd`, with `has_payload` reporting
///   the variant shape.
/// - 手段 / Method：用默认配置驱动 `FourShapes::Unit` 与 `FourShapes::Num(42)` 的
///   derive 编码子机，收集动作序列。
///   / Drive the derive encoder for `FourShapes::Unit` and
///   `FourShapes::Num(42)` with the default config and collect the actions.
/// - 判定 / Criteria：两个序列都含 `WriteEnumEnd` 且不含
///   `WriteSeqBegin`/`WriteSeqEnd`；unit 的 `WriteEnumHead.has_payload` 为
///   `false`、newtype 的为 `true`。
///   / Both sequences contain `WriteEnumEnd` and no `WriteSeqBegin` /
///   `WriteSeqEnd`; the unit `WriteEnumHead.has_payload` is `false` and the
///   newtype one is `true`.
#[test]
fn derive_emits_enum_level_actions_() {
    let config = MpFormatConfig::array_default();
    let has_enum_head = |actions: &[EncodeAction<'_>], has_payload: bool| {
        actions.iter().any(|action| {
            matches!(
                action,
                EncodeAction::WriteEnumHead { has_payload: got } if *got == has_payload
            )
        })
    };
    let has_legacy_seq = |actions: &[EncodeAction<'_>]| {
        actions.iter().any(|action| {
            matches!(
                action,
                EncodeAction::WriteSeqBegin { .. } | EncodeAction::WriteSeqEnd
            )
        })
    };

    let unit_actions = drive_enum_actions_(&FourShapes::Unit, &config);
    assert!(
        has_enum_head(&unit_actions, false),
        "unit 应发 WriteEnumHead{{has_payload:false}}"
    );
    assert!(
        unit_actions.contains(&EncodeAction::WriteEnumEnd),
        "unit 应发 WriteEnumEnd"
    );
    assert!(
        !has_legacy_seq(&unit_actions),
        "enum 外层不应再发 WriteSeqBegin/End"
    );

    let num_actions = drive_enum_actions_(&FourShapes::Num(42u64), &config);
    assert!(
        has_enum_head(&num_actions, true),
        "newtype 应发 WriteEnumHead{{has_payload:true}}"
    );
    assert!(
        num_actions
            .iter()
            .any(|action| matches!(action, EncodeAction::WriteVariantTag { .. })),
        "newtype 应发 WriteVariantTag"
    );
    assert!(
        num_actions
            .iter()
            .any(|action| matches!(action, EncodeAction::WriteValue { .. })),
        "newtype 应发 payload WriteValue"
    );
    assert!(
        num_actions.contains(&EncodeAction::WriteEnumEnd),
        "newtype 应发 WriteEnumEnd"
    );
    assert!(
        !has_legacy_seq(&num_actions),
        "enum 外层不应再发 WriteSeqBegin/End"
    );
}

/// 验证包裹 × 标识 × unit 的完整矩阵（精确 wire + 往返 + 1 字节窗口）。
/// Verify the full wrap x identity x unit matrix (exact wire + roundtrip +
/// 1-byte window).
///
/// - 目标 / Goal：`Array2`/`Map1` × `Name`/`IndexMin`/`Tagged` ×
///   `Null`/`EmptyArray`/`EmptyMap`/`Bare` 的每个组合都产生预期 wire；unit
///   variant 的 `Bare` 会脱出包裹，payload variant 的 wire 不受 unit 维度影响。
///   / Every combination of `Array2`/`Map1` x `Name`/`IndexMin`/`Tagged` x
///   `Null`/`EmptyArray`/`EmptyMap`/`Bare` produces the expected wire; a unit
///   `Bare` escapes the wrapper and payload variants ignore the unit axis.
/// - 手段 / Method：对矩阵中的每个组合手拼期望字节，整块/1 字节窗口编码断言并
///   解码往返 `Unit` 与 `Num(42)`。
///   / Hand-build the expected bytes per combination, assert full/1-byte-window
///   encodings, and roundtrip `Unit`/`Num(42)`.
/// - 判定 / Criteria：编码字节逐字节相等，解码结果等于原值。
///   / Encoded bytes match exactly and decoded values are equal.
#[test]
fn full_matrix_wire_and_roundtrip_() {
    let wraps = [MpEnumWrap::Array2, MpEnumWrap::Map1];
    let identities = [
        MpEnumIdentity::Name,
        MpEnumIdentity::IndexMin,
        MpEnumIdentity::Tagged,
    ];
    let units = [
        MpUnitPayload::Null,
        MpUnitPayload::EmptyArray,
        MpUnitPayload::EmptyMap,
        MpUnitPayload::Bare,
    ];
    let identity_wire = |identity: MpEnumIdentity, name: &str, index: u32| -> Vec<u8> {
        match identity {
            MpEnumIdentity::Name => fixedstr_(name),
            MpEnumIdentity::IndexMin => min_uint_(index),
            MpEnumIdentity::Tagged => u16_tag_(index),
            MpEnumIdentity::Auto => unreachable!("矩阵只使用具体标识"),
        }
    };
    let wrap_wire = |wrap: MpEnumWrap, identifier: &[u8], payload: &[u8]| -> Vec<u8> {
        match wrap {
            MpEnumWrap::Array2 => array2_wire_(identifier, payload),
            MpEnumWrap::Map1 => map1_wire_(identifier, payload),
            MpEnumWrap::Bare => {
                let mut out = identifier.to_vec();
                out.extend_from_slice(payload);
                out
            }
            MpEnumWrap::Auto => unreachable!("矩阵只使用具体包裹"),
        }
    };

    for wrap in wraps {
        for identity in identities {
            for unit in units {
                let repr = MpEnumRepr {
                    wrap,
                    identity,
                    unit,
                };
                let config = config_with_(repr);
                let unit_payload = match unit {
                    MpUnitPayload::Null => vec![0xc0u8],
                    MpUnitPayload::EmptyArray => vec![0x90u8],
                    MpUnitPayload::EmptyMap => vec![0x80u8],
                    MpUnitPayload::Bare => Vec::new(),
                };
                let unit_identifier = identity_wire(identity, "Unit", 0u32);
                let expected_unit = if unit == MpUnitPayload::Bare {
                    unit_identifier
                } else {
                    wrap_wire(wrap, &unit_identifier, &unit_payload)
                };
                assert_eq!(
                    encode_four_(&FourShapes::Unit, config),
                    expected_unit,
                    "unit wire（{repr:?}）"
                );
                assert_eq!(
                    decode_four_(&expected_unit, config).expect("unit 整块解码"),
                    FourShapes::Unit,
                    "unit 整块往返（{repr:?}）"
                );
                assert_eq!(
                    decode_1byte_::<_, FourShapes>(
                        MpDecoder::new(FourShapes::denco_decoder(&config.message), config),
                        &expected_unit,
                    )
                    .expect("unit 1 字节窗口解码"),
                    FourShapes::Unit,
                    "unit 1 字节窗口往返（{repr:?}）"
                );

                // payload variant 的 wire 不受 unit 维度影响。
                let expected_num =
                    wrap_wire(wrap, &identity_wire(identity, "Num", 1u32), &num_payload_());
                assert_eq!(
                    encode_four_(&FourShapes::Num(42u64), config),
                    expected_num,
                    "payload wire（{repr:?}）"
                );
                assert_eq!(
                    decode_four_(&expected_num, config).expect("payload 整块解码"),
                    FourShapes::Num(42u64),
                    "payload 整块往返（{repr:?}）"
                );
                assert_eq!(
                    decode_1byte_::<_, FourShapes>(
                        MpDecoder::new(FourShapes::denco_decoder(&config.message), config),
                        &expected_num,
                    )
                    .expect("payload 1 字节窗口解码"),
                    FourShapes::Num(42u64),
                    "payload 1 字节窗口往返（{repr:?}）"
                );
            }
        }
    }
}
