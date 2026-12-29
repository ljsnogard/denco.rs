//! `BTreeMap<K, V, A>` 的 allocator 支持与 `AllocatorClone` 识别（issue #20）。
//!
//! 覆盖：
//! * `BTreeMap<K, V, A>` 的 `new_in(provider)` 解码路径；
//! * `AllocatorClone` 作为 allocator 约束的识别（`Vec<u8, A>`）；
//! * map 的 leaf value 与用户类型 value；
//! * JSON 与 MessagePack 往返。

#![feature(allocator_ext, btreemap_alloc)]

use core::alloc::AllocatorClone;
use std::{alloc::Global, collections::BTreeMap};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use bumpalo::Bump;
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// allocator-aware BTreeMap（leaf value）。
#[derive(Decode, Encode)]
struct MapAlloc<A: AllocatorClone> {
    map: BTreeMap<u16, u16, A>,
}

/// allocator-aware BTreeMap（用户类型 value）。
#[derive(Decode, Encode)]
struct MapAllocUser<A: AllocatorClone> {
    map: BTreeMap<u16, Payload, A>,
}

/// map 的 value 用户类型。
#[derive(Debug, PartialEq, Decode, Encode)]
struct Payload {
    id: u64,
}

/// 具体 allocator（`Global`）的 BTreeMap：走 `<Global as Default>::default()`。
#[derive(Decode, Encode)]
struct MapConcrete {
    map: BTreeMap<u16, u16, Global>,
}

/// `AllocatorClone` 写在 `where` 子句里的序列。
#[derive(Decode, Encode)]
struct WhereVecAllocClone<A>
where
    A: AllocatorClone,
{
    data: Vec<u8, A>,
}

/// 仅用 `AllocatorClone` 约束的序列：回归 issue #20 的 allocator 识别。
#[derive(Decode, Encode)]
struct VecAllocClone<A: AllocatorClone> {
    data: Vec<u8, A>,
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

/// 把 map 条目收集成排序向量（泛型 allocator）。
fn entries_<A: AllocatorClone>(map: &BTreeMap<u16, u16, A>) -> Vec<(u16, u16)> {
    map.iter().map(|(key, value)| (*key, *value)).collect()
}

/// 把用户类型 value 的 map 条目收集成排序向量（泛型 allocator）。
fn user_entries_<A: AllocatorClone>(map: &BTreeMap<u16, Payload, A>) -> Vec<(u16, u64)> {
    map.iter().map(|(key, value)| (*key, value.id)).collect()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `BTreeMap<K,V,A>` 在 arena provider 下的 JSON 往返。
/// Verify `BTreeMap<K,V,A>` round-trips through JSON with an arena provider.
///
/// - 目标 / Goal：map 子机用 `BTreeMap::new_in(provider.alloc())` 解码。
///   / The map machine decodes with `BTreeMap::new_in(provider.alloc())`.
/// - 手段 / Method：`A = &Bump`，经 `denco_decoder_in` 做 1 字节窗口往返。
///   / Use `A = &Bump` and round-trip through `denco_decoder_in` with 1-byte windows.
/// - 判定 / Criteria：解码出的条目与编码前一致。
///   / The decoded entries match the original.
#[test]
fn btree_map_allocator_json_roundtrip_() {
    let source = Bump::new();
    let source_ref = &source;
    let mut map = BTreeMap::new_in(&source_ref);
    map.insert(1u16, 10u16);
    map.insert(2u16, 20u16);
    let value = MapAlloc { map };

    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, MapAlloc<&&Bump>>(&mut encoder)
    };
    let bump = Bump::new();
    let bump_ref = &bump;
    let parser = MapAlloc::<&&Bump>::denco_decoder_in(&bump_ref, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, MapAlloc<&&Bump>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(entries_(&decoded.map), vec![(1u16, 10u16), (2u16, 20u16)]);
}

/// 验证 `BTreeMap<K,V,A>` + 用户类型 value 的 map 子机组合。
/// Verify the map machine with an allocator and a user-typed value.
///
/// - 目标 / Goal：map allocator provider 与 value 用户子机共享同一 parser。
///   / The map allocator provider and the user-typed value child share the parser.
/// - 手段 / Method：`A = &Bump`，经 `denco_decoder_in` 做 JSON 往返。
///   / Use `A = &Bump` and round-trip through `denco_decoder_in` via JSON.
/// - 判定 / Criteria：解码出的 key 与 `Payload.id` 一致。
///   / The decoded keys and `Payload.id` values match.
#[test]
fn btree_map_allocator_user_value_roundtrip_() {
    let source = Bump::new();
    let source_ref = &source;
    let mut map = BTreeMap::new_in(&source_ref);
    map.insert(3u16, Payload { id: 30u64 });
    map.insert(4u16, Payload { id: 40u64 });
    let value = MapAllocUser { map };

    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, MapAllocUser<&&Bump>>(&mut encoder)
    };
    let bump = Bump::new();
    let bump_ref = &bump;
    let parser = MapAllocUser::<&&Bump>::denco_decoder_in(&bump_ref, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, MapAllocUser<&&Bump>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(
        user_entries_(&decoded.map),
        vec![(3u16, 30u64), (4u16, 40u64)]
    );
}

/// 验证 `AllocatorClone` 被识别为 allocator（不再按具体 allocator 走 `Default`）。
/// Verify `AllocatorClone` is recognized as an allocator bound.
///
/// - 目标 / Goal：`Vec<u8, A>` + `A: AllocatorClone` 经 provider 分配，不要求
///   `A: Default`。
///   / `Vec<u8, A>` with `A: AllocatorClone` allocates through the provider and
///   does not require `A: Default`.
/// - 手段 / Method：`A = &Bump`，经 `denco_decoder_in` 做 JSON 往返。
///   / Use `A = &Bump` and round-trip through `denco_decoder_in` via JSON.
/// - 判定 / Criteria：解码出的字节内容与编码前一致。
///   / The decoded bytes match the original.
#[test]
fn allocator_clone_is_recognized_() {
    let source = Bump::new();
    let source_ref = &source;
    let mut data = Vec::new_in(&source_ref);
    data.extend_from_slice(&[7u8, 8u8, 9u8]);
    let value = VecAllocClone { data };

    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecAllocClone<&&Bump>>(&mut encoder)
    };
    let bump = Bump::new();
    let bump_ref = &bump;
    let parser = VecAllocClone::<&&Bump>::denco_decoder_in(&bump_ref, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, VecAllocClone<&&Bump>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded.data.as_slice(), &[7u8, 8u8, 9u8]);
}

/// 验证 `BTreeMap<K,V,A>` 的 MessagePack 往返。
/// Verify `BTreeMap<K,V,A>` round-trips through MessagePack.
///
/// - 目标 / Goal：map allocator 接线与格式无关。
///   / The map allocator wiring is format-agnostic.
/// - 手段 / Method：`A = &Bump`，经 `denco_decoder_in` 做 MP 1 字节窗口往返。
///   / Use `A = &Bump` and round-trip through MP with 1-byte windows.
/// - 判定 / Criteria：解码出的条目与编码前一致。
///   / The decoded entries match the original.
#[test]
fn btree_map_allocator_mp_roundtrip_() {
    let source = Bump::new();
    let source_ref = &source;
    let mut map = BTreeMap::new_in(&source_ref);
    map.insert(5u16, 50u16);
    let value = MapAlloc { map };

    let config = MpFormatConfig::map_tag_default();
    let bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_1byte_::<_, MapAlloc<&&Bump>>(&mut encoder)
    };
    let bump = Bump::new();
    let bump_ref = &bump;
    let parser = MapAlloc::<&&Bump>::denco_decoder_in(&bump_ref, &config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, MapAlloc<&&Bump>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(entries_(&decoded.map), vec![(5u16, 50u16)]);
}

/// 验证具体 allocator（`Global`）的 `BTreeMap` 与旧入口。
/// Verify a concrete-allocator (`Global`) `BTreeMap` through the old entry.
///
/// - 目标 / Goal：allocator 实参是具体类型时走 `<Global as Default>::default()`，
///   不生成 provider。
///   / A concrete allocator uses `<Global as Default>::default()` without a provider.
/// - 手段 / Method：`BTreeMap<u16,u16,Global>` 经旧入口做 JSON 往返。
///   / Round-trip `BTreeMap<u16,u16,Global>` through the old entry via JSON.
/// - 判定 / Criteria：解码出的条目与编码前一致。
///   / The decoded entries match the original.
#[test]
fn btree_map_concrete_allocator_roundtrip_() {
    let mut map = BTreeMap::new_in(Global);
    map.insert(6u16, 60u16);
    let value = MapConcrete { map };

    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, MapConcrete>(&mut encoder)
    };
    let parser = MapConcrete::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, MapConcrete>(decoder, &bytes).expect("解码不应失败");
    let entries: Vec<_> = decoded
        .map
        .iter()
        .map(|(key, value)| (*key, *value))
        .collect();
    assert_eq!(entries, vec![(6u16, 60u16)]);
}

/// 验证 `where` 子句里的 `AllocatorClone` 也能被识别。
/// Verify `AllocatorClone` in a `where` clause is also recognized.
///
/// - 目标 / Goal：allocator 约束只在 `where` 子句时仍进入 provider 投影。
///   / An allocator bound only in a `where` clause still projects to a provider.
/// - 手段 / Method：`A = &&Bump` 经 `denco_decoder_in` 做 JSON 往返。
///   / Use `A = &&Bump` and round-trip through `denco_decoder_in` via JSON.
/// - 判定 / Criteria：解码出的字节内容与编码前一致。
///   / The decoded bytes match the original.
#[test]
fn allocator_clone_in_where_clause_() {
    let source = Bump::new();
    let source_ref = &source;
    let mut data = Vec::new_in(&source_ref);
    data.extend_from_slice(&[1u8, 2u8]);
    let value = WhereVecAllocClone { data };

    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, WhereVecAllocClone<&&Bump>>(&mut encoder)
    };
    let bump = Bump::new();
    let bump_ref = &bump;
    let parser = WhereVecAllocClone::<&&Bump>::denco_decoder_in(&bump_ref, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, WhereVecAllocClone<&&Bump>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded.data.as_slice(), &[1u8, 2u8]);
}
