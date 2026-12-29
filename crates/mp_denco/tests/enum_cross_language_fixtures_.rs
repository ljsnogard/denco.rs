//! MP enum 跨语言 typed 消费的永久回归测试。
//!
//! 用五语言（C++ / Go / C# / Java / TS）**产出的 wire 字节**作为 fixture，
//! 验证 denco 以对应的 `MpEnumRepr` 解码：
//!
//! * H（`{"Variant": payload}` / unit 为 `"Variant"`）→ `external_name()`；
//! * NameArray（`["Variant", payload]`）→ `name_array()`；
//! * 对端整数/字符串标识的 array2 → `auto()`。
//!
//! 同时断言 denco 自身编码 H / NameArray 与 fixture 逐字节一致。
//! fixture 的来源、生成命令与复现方式见 `fixtures/enum/README.md` 与
//! `dev-notes/2026-12-05-mp-enum-cross-language-typed.md`。
//!
//! Permanent regression test for cross-language typed consumption of MP enums.
//! Fixtures are wire bytes produced by C++/Go/C#/Java/TS; denco must decode them
//! with the corresponding `MpEnumRepr` (H -> `external_name()`, NameArray ->
//! `name_array()`, peers' integer/string-identity array2 -> `auto()`), and its
//! own H / NameArray encoding must be byte-identical to the fixtures.

use std::vec::Vec;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_derive::{Decode, Encode};
use mp_denco::message::{MpDecoder, MpEncoder, MpEnumRepr, MpFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户模型（与 interop-lab 的 enum fixture 契约一致）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 四种 variant 形态：unit / newtype / tuple / struct。
/// All four variant shapes: unit / newtype / tuple / struct.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
enum Kind {
    /// unit variant。
    /// Unit variant.
    #[denco(tag = 0)]
    Unit,
    /// newtype variant（标量 payload）。
    /// Newtype variant (scalar payload).
    #[denco(tag = 1)]
    Num(u64),
    /// tuple variant（定长数组 payload）。
    /// Tuple variant (fixed-length array payload).
    #[denco(tag = 2)]
    Pair(u64, bool),
    /// struct variant（struct 容器 payload）。
    /// Struct variant (struct-container payload).
    #[denco(tag = 3)]
    Named { id: u64, tags: Vec<u64> },
}

/// 外层批容器：`MapName` 布局的 struct 字段内嵌 `Vec<enum>`。
/// Outer batch: a `Vec<enum>` inside a `MapName`-layout struct field.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct Batch {
    id: u64,
    kinds: Vec<Kind>,
}

/// 所有 fixture 对应的固定语义值。
/// The fixed semantic value every fixture corresponds to.
fn sample_batch_() -> Batch {
    Batch {
        id: 42u64,
        kinds: vec![
            Kind::Unit,
            Kind::Num(7u64),
            Kind::Pair(1u64, true),
            Kind::Named {
                id: 7u64,
                tags: vec![1u64, 2u64],
            },
        ],
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// fixture 字节（来自五语言，见 fixtures/enum/README.md）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// C++ 重新编码的 H batch（四形态）。
/// H batch re-encoded by C++ (all four shapes).
const H_FIXTURE: &[u8] = include_bytes!("fixtures/enum/h/batch.msgpack");

/// Go 重新编码的 NameArray batch（四形态）。
/// NameArray batch re-encoded by Go (all four shapes).
const NAME_ARRAY_FIXTURE: &[u8] = include_bytes!("fixtures/enum/name_array/batch.msgpack");

/// 五语言各自产出的 array2 标识输入（Auto 解码）。
/// The array2 identity inputs produced by each of the five peers (Auto decode).
const AUTO_FIXTURES: [(&str, &[u8]); 5] = [
    ("cpp", include_bytes!("fixtures/enum/auto/cpp.msgpack")),
    ("go", include_bytes!("fixtures/enum/auto/go.msgpack")),
    (
        "csharp",
        include_bytes!("fixtures/enum/auto/csharp.msgpack"),
    ),
    ("java", include_bytes!("fixtures/enum/auto/java.msgpack")),
    ("ts", include_bytes!("fixtures/enum/auto/ts.msgpack")),
];

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 配置与驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// H：`{Map1, Name, Bare}`（rmp-serde 默认形状），外层 MapName。
/// H (`{Map1, Name, Bare}`), with a MapName outer struct.
fn h_config_() -> MpFormatConfig {
    MpFormatConfig::map_name_default().with_enum_repr(MpEnumRepr::external_name())
}

/// NameArray：`{Array2, Name, Null}`，外层 MapName。
/// NameArray (`{Array2, Name, Null}`), with a MapName outer struct.
fn name_array_config_() -> MpFormatConfig {
    MpFormatConfig::map_name_default().with_enum_repr(MpEnumRepr::name_array())
}

/// Auto：仅解码，接受整数/字符串标识 + array2 包裹。
/// Auto (decode-only): accepts integer/string identity in an array2 wrapper.
fn auto_config_() -> MpFormatConfig {
    MpFormatConfig::map_name_default().with_enum_repr(MpEnumRepr::auto())
}

/// 整块输出窗口编码。
/// Encode with a full output window.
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

/// 整块输入窗口解码。
/// Decode with a full input window.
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

/// 1 字节输入窗口解码。
/// Decode with a 1-byte input window.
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

/// 编码一个 `Batch`（整块窗口）。
/// Encode a `Batch` (full window).
fn encode_batch_(value: &Batch, config: MpFormatConfig) -> Vec<u8> {
    let generator = value.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    encode_full_::<_, Batch>(&mut encoder)
}

/// 解码一个 `Batch`（整块窗口）。
/// Decode a `Batch` (full window).
fn decode_batch_(bytes: &[u8], config: MpFormatConfig) -> Batch {
    decode_full_::<_, Batch>(
        MpDecoder::new(Batch::denco_decoder(&config.message), config),
        bytes,
    )
    .expect("Batch 解码不应失败")
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 C++ 产出的 H wire 能被 denco `external_name()` 逐字段解码，
/// 且 denco 自身 H 编码与其逐字节一致。
/// Verify C++'s H wire decodes field-by-field with denco `external_name()`, and
/// that denco's own H encoding is byte-identical to it.
///
/// - 目标 / Goal：H（unit 裸 variant 名、payload 单 entry map）是各语言手写
///   分派可消费的形状；denco 必须能读，且自己写出的字节与对端一致。
///   / H (bare variant name for unit, single-entry map for payload) is
///   consumable by peer hand-written dispatch; denco must read it and emit the
///   same bytes.
/// - 手段 / Method：用 `include_bytes!` 读取 C++ 重新编码的 fixture，
///   `{Map1, Name, Bare}` 配置解码并与固定值逐字段比较；再用同一配置编码
///   固定值，与 fixture 用 `assert_eq!` 逐字节比较；另用 1 字节输入窗口
///   解码一次验证流式一致。
///   / Load the C++ fixture with `include_bytes!`, decode with
///   `{Map1, Name, Bare}` and compare field-by-field; encode the fixed value
///   and `assert_eq!` byte-for-byte; also decode with a 1-byte input window.
/// - 判定 / Criteria：解码值等于固定值、编码字节等于 fixture、1 字节窗口
///   结果与整块一致。
///   / Decoded value equals the fixed value, encoded bytes equal the fixture,
///   and the 1-byte-window result matches the full window.
#[test]
fn h_external_name_fixture_() {
    let expected = sample_batch_();
    let decoded = decode_batch_(H_FIXTURE, h_config_());
    assert_eq!(decoded, expected, "C++ H fixture 逐字段解码");
    assert_eq!(
        encode_batch_(&expected, h_config_()),
        H_FIXTURE.to_vec(),
        "denco H 编码应与 C++ 产出的 fixture 逐字节一致"
    );
    assert_eq!(
        decode_1byte_::<_, Batch>(
            MpDecoder::new(Batch::denco_decoder(&h_config_().message), h_config_()),
            H_FIXTURE,
        )
        .expect("1 字节窗口解码"),
        expected,
        "H fixture 的 1 字节窗口解码"
    );
}

/// 验证 Go 产出的 NameArray wire 能被 denco `name_array()` 逐字段解码，
/// 且 denco 自身 NameArray 编码与其逐字节一致。
/// Verify Go's NameArray wire decodes field-by-field with denco `name_array()`,
/// and that denco's own NameArray encoding is byte-identical to it.
///
/// - 目标 / Goal：`["Variant", payload]` 是与 JSON enum 同构的跨语言形状，
///   denco 必须能读且写出的字节与对端一致。
///   / `["Variant", payload]` is the cross-language shape isomorphic to denco's
///   JSON enum; denco must read it and emit the same bytes.
/// - 手段 / Method：读取 Go fixture，用 `{Array2, Name, Null}` 配置解码并逐
///   字段比较；再编码固定值并 `assert_eq!` 逐字节比较。
///   / Load the Go fixture, decode with `{Array2, Name, Null}` and compare
///   field-by-field; encode the fixed value and `assert_eq!` the bytes.
/// - 判定 / Criteria：解码值等于固定值，编码字节等于 fixture。
///   / Decoded value equals the fixed value; encoded bytes equal the fixture.
#[test]
fn name_array_fixture_() {
    let expected = sample_batch_();
    assert_eq!(
        decode_batch_(NAME_ARRAY_FIXTURE, name_array_config_()),
        expected,
        "Go NameArray fixture 逐字段解码"
    );
    assert_eq!(
        encode_batch_(&expected, name_array_config_()),
        NAME_ARRAY_FIXTURE.to_vec(),
        "denco NameArray 编码应与 Go 产出的 fixture 逐字节一致"
    );
}

/// 验证五语言产出的整数/字符串标识 array2 都能被 denco `auto()` 解码。
/// Verify that all five peers' integer/string-identity array2 inputs decode with
/// denco `auto()`.
///
/// - 目标 / Goal：对端按自己的习惯产出 array2（C++/Go/Java/TS 用整数索引，
///   C# 用 variant 名字符串），`MpEnumRepr::auto()` 应自动识别包裹与标识，
///   解出同一固定值——即「不要求对端知道 denco 的配置」。
///   / Peers emit array2 in their own convention (C++/Go/Java/TS use integer
///   indices, C# uses variant-name strings); `MpEnumRepr::auto()` must detect
///   both the wrapper and the identity and yield the same fixed value, i.e.
///   peers need not know denco's configuration.
/// - 手段 / Method：`include_bytes!` 读取五个 fixture，各自用 `auto()` 配置
///   解码并与固定值逐字段比较。
///   / Load the five fixtures and decode each with the `auto()` config,
///   comparing field-by-field with the fixed value.
/// - 判定 / Criteria：五个 fixture 全部解出固定值。
///   / All five fixtures decode to the fixed value.
#[test]
fn auto_peer_array2_fixtures_() {
    let expected = sample_batch_();
    for (language, bytes) in AUTO_FIXTURES {
        assert_eq!(
            decode_batch_(bytes, auto_config_()),
            expected,
            "{language} 的 array2 标识输入应被 Auto 解出"
        );
    }
    // C# 用字符串标识、其余用整数标识：至少存在两种不同 wire 形态。
    let csharp = AUTO_FIXTURES
        .iter()
        .find(|(language, _)| *language == "csharp")
        .map(|(_, bytes)| *bytes)
        .expect("csharp auto fixture");
    assert_ne!(
        csharp, AUTO_FIXTURES[0].1,
        "C#（字符串标识）与 C++（整数标识）的 auto wire 应不同"
    );
}
