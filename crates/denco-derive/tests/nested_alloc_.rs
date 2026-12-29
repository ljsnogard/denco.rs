//! P3-5d：内层容器显式 allocator（`Vec<Vec<T, A>>` / `BTreeMap<K, Vec<T, A>>`）。
//!
//! 验证嵌套内联序列的内层容器按自己的 allocator 构造：内层 `A` 与 arena 同源时
//! 分配进入同一 arena；内层是具体 allocator（如 `Global`）时用 `Default` 构造；
//! 外层 arena 与内层 Global 的混合形状可用。覆盖 JSON / MP、1 字节窗口与旧/新
//! 入口。

use std::{alloc::Allocator, collections::BTreeMap};

use abs_denco::{
    allocator::Global,
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use abs_str::String as AbsString;
use bumpalo::Bump;
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（1 字节窗口同步）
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 被测类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 借用 arena 的嵌套内联序列（内层与外层都用 `A`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedLeafAlloc<A: Allocator> {
    /// 内外层都是 `A` 的二维序列。
    rows: Vec<Vec<u64, A>, A>,
    /// `Option` 包裹的二维序列。
    optional_rows: Option<Vec<Vec<u64, A>, A>>,
    /// map value 内联序列（内层用 `A`）。
    map_rows: BTreeMap<String, Vec<u64, A>>,
}

/// 外层 arena、内层具体 allocator（`Global`）的混合形状。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedMixed<A: Allocator> {
    /// 外层 `A`、内层 `Global`。
    global_rows: Vec<Vec<u64, Global>, A>,
}

/// 内层元素是用户类型（子机 + 内层 `A`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedUserElement<A: Allocator> {
    id: u64,
    name: abs_str::String<A>,
}

/// 内层序列的元素是用户类型，内层容器也用 `A`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedUserRows<A: Allocator> {
    inner_rows: Vec<Vec<NestedUserElement<A>, A>, A>,
}

/// 旧入口形状：无 allocator 泛型参数（具体 `Global`），只生成 `denco_decoder`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedLegacy {
    rows: Vec<Vec<u64, Global>>,
    map_rows: BTreeMap<String, Vec<u64, Global>>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 测试 JSON 1 字节窗口下 `A = &Bump` 的内层容器显式 allocator。
/// Verify inner-container explicit allocators under a JSON 1-byte window with `A = &Bump`.
///
/// - 目标 / Goal：`Vec<Vec<u64, A>, A>`、`Option<Vec<Vec<u64, A>, A>>` 与
///   `BTreeMap<String, Vec<u64, A>>` 的内层容器用同一 arena 构造，解码后内层
///   序列与 arena 生命周期一致；wire 是数组的数组。
///   / The inner containers of `Vec<Vec<u64, A>, A>`, `Option<Vec<Vec<u64, A>, A>>`
///   and `BTreeMap<String, Vec<u64, A>>` are built with the same arena, so inner
///   sequences live as long as it; wire is arrays of arrays.
/// - 手段 / Method：`Global` 借用值 JSON 1 字节窗口编码并断言文本；fresh
///   `Bump` 上 1 字节解码并断言值 + arena 增长。
///   / 1-byte-window JSON-encode a value and assert the text; 1-byte decode on a
///   fresh `Bump`, asserting values and arena growth.
/// - 判定 / Criteria：JSON 文本符合预期；往返值相等；`allocated_bytes() > 0`。
///   / JSON text matches; round-trip values are equal; `allocated_bytes() > 0`.
#[test]
fn nested_alloc_json_1byte_() {
    let config = JsonFormatConfig::compact_default();
    let mut map_rows = BTreeMap::new();
    map_rows.insert("k".to_owned(), vec![6u64]);
    let value = NestedLeafAlloc {
        rows: vec![vec![1u64, 2u64], vec![3u64]],
        optional_rows: Some(vec![vec![4u64, 5u64]]),
        map_rows,
    };
    let bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, NestedLeafAlloc<Global>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        r#"{"rows":[[1,2],[3]],"optional_rows":[[4,5]],"map_rows":{"k":[6]}}"#.as_bytes(),
        "内层 allocator 的 JSON wire 不符合预期：{}",
        String::from_utf8_lossy(&bytes)
    );
    let arena = Bump::new();
    let parser = NestedLeafAlloc::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, NestedLeafAlloc<&Bump>>(decoder, &bytes)
        .expect("内层 allocator 解码不应失败");
    assert_eq!(decoded.rows.len(), value.rows.len());
    assert_eq!(decoded.rows[0usize], vec![1u64, 2u64]);
    assert_eq!(decoded.rows[1usize], vec![3u64]);
    assert_eq!(
        decoded.optional_rows.as_ref().map(|rows| rows.len()),
        Some(1usize)
    );
    assert!(
        arena.allocated_bytes() > 0usize,
        "内层序列必须分配在传入 arena 上"
    );
}

/// 测试混合 allocator（外层 arena、内层 Global）与旧入口。
/// Verify mixed allocators (arena outer / Global inner) and the legacy entry.
///
/// - 目标 / Goal：`Vec<Vec<u64, Global>, A>` 的外层用 arena、内层用
///   `Global::default()`；无 allocator 泛型的 `NestedLegacy` 走旧入口
///   `denco_decoder`（内层 `Global`）。
///   / `Vec<Vec<u64, Global>, A>` uses the arena for the outer layer and
///   `Global::default()` for the inner one; the non-generic `NestedLegacy` uses
///   the legacy `denco_decoder` entry with `Global` inner containers.
/// - 手段 / Method：混合形状 1 字节窗口 JSON 编码/解码（`A = &Bump`）；旧入口
///   JSON/MP 往返。
///   / 1-byte-window JSON encode/decode for the mixed shape (`A = &Bump`);
///   legacy-entry JSON/MP round-trip.
/// - 判定 / Criteria：往返值相等；wire 正确；旧入口值相等。
///   / Round-trip values are equal; wire matches; legacy-entry values match.
#[test]
fn nested_alloc_mixed_and_legacy_() {
    let config = JsonFormatConfig::compact_default();
    let value = NestedMixed {
        global_rows: vec![vec![7u64, 8u64]],
    };
    let bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, NestedMixed<Global>>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"global_rows":[[7,8]]}"#);
    let arena = Bump::new();
    let parser = NestedMixed::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, NestedMixed<&Bump>>(decoder, &bytes)
        .expect("混合 allocator 解码不应失败");
    assert_eq!(decoded.global_rows.len(), 1usize);
    assert_eq!(*decoded.global_rows[0usize], [7u64, 8u64]);
    assert!(arena.allocated_bytes() > 0usize, "外层必须分配在 arena 上");

    // 旧入口（A = Global，无 allocator 泛型参数）。
    let mut map_rows = BTreeMap::new();
    map_rows.insert("m".to_owned(), vec![9u64, 10u64]);
    let legacy = NestedLegacy {
        rows: vec![vec![1u64], vec![2u64, 3u64]],
        map_rows,
    };
    let bytes = {
        let generator = legacy.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, NestedLegacy>(&mut encoder)
    };
    let parser = NestedLegacy::denco_decoder(&config.message);
    let decoded = decode_1byte_::<_, NestedLegacy>(JsonDecoder::new(parser, config), &bytes)
        .expect("旧入口内层 allocator 解码不应失败");
    assert_eq!(decoded, legacy);

    // MP 1 字节窗口往返（同一旧入口类型）。
    let mp_config = MpFormatConfig::map_tag_default();
    let bytes = {
        let generator = legacy.denco_encoder(&mp_config.message);
        let mut encoder = MpEncoder::new(generator, mp_config);
        encode_1byte_::<_, NestedLegacy>(&mut encoder)
    };
    let parser = NestedLegacy::denco_decoder(&mp_config.message);
    let decoded = decode_1byte_::<_, NestedLegacy>(MpDecoder::new(parser, mp_config), &bytes)
        .expect("MP 内层 allocator 解码不应失败");
    assert_eq!(decoded, legacy);
}

/// 测试内层元素为用户类型（子机 + 内层 `A`）的 1 字节窗口往返。
/// Verify 1-byte-window round-trip of user-type inner elements with inner `A`.
///
/// - 目标 / Goal：`Vec<Vec<NestedUserElement<A>, A>, A>` 的内层用户类型元素经
///   子机解码，内层容器与元素字段（`String<A>`）都分配在 arena。
///   / Inner user-type elements of `Vec<Vec<NestedUserElement<A>, A>, A>` decode
///   through child machines; the inner container and element fields
///   (`String<A>`) allocate in the arena.
/// - 手段 / Method：JSON 1 字节窗口编码并断言文本；fresh `Bump` 1 字节解码。
///   / 1-byte-window JSON encode and assert the text; fresh-`Bump` 1-byte decode.
/// - 判定 / Criteria：JSON 文本符合预期；往返值相等；arena 有分配。
///   / JSON text matches; round-trip values are equal; arena has allocations.
#[test]
fn nested_alloc_user_element_json_1byte_() {
    let config = JsonFormatConfig::compact_default();
    let value = NestedUserRows::<Global> {
        inner_rows: vec![vec![NestedUserElement {
            id: 1u64,
            name: AbsString::from_str_in("a", Global),
        }]],
    };
    let bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = JsonEncoder::new(generator, config);
        encode_1byte_::<_, NestedUserRows<Global>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        br#"{"inner_rows":[[{"id":1,"name":"a"}]]}"#
    );
    let arena = Bump::new();
    let parser = NestedUserRows::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, NestedUserRows<&Bump>>(decoder, &bytes)
        .expect("内层用户类型元素解码不应失败");
    let NestedUserRows { inner_rows } = &decoded;
    assert_eq!(inner_rows.len(), 1usize);
    assert_eq!(inner_rows[0usize].len(), 1usize);
    assert_eq!(inner_rows[0usize][0usize].id, 1u64);
    assert_eq!(&*inner_rows[0usize][0usize].name, "a");
    assert!(arena.allocated_bytes() > 0usize);
}
