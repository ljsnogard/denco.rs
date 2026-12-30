//! `BTreeSet<T, A>` / `HashSet<T, S, A>` / `HashMap<K, V, S, A>` 的 allocator
//! 支持（issue #20 的容器扩展）。
//!
//! 覆盖：
//! * `BTreeSet<T, A>` 的 `new_in` + `AllocatorClone`；
//! * `HashSet<T, S, A>` 的 `with_hasher_in` + provider；
//! * `HashMap<K, V, S, A>` 的 `with_hasher_in` + provider；
//! * JSON 往返。

#![feature(allocator_ext, btreemap_alloc)]

use core::alloc::AllocatorClone;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    hash::RandomState,
};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use bumpalo::Bump;
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// allocator-aware BTreeSet。
#[derive(Decode, Encode)]
struct SetAlloc<A: AllocatorClone> {
    set: BTreeSet<u64, A>,
}

/// allocator-aware HashSet（保留显式 hasher 参数）。
#[derive(Decode, Encode)]
struct HashSetAlloc<A: core::alloc::Allocator> {
    set: HashSet<u64, RandomState, A>,
}

/// allocator-aware HashMap（保留显式 hasher 参数）。
#[derive(Decode, Encode)]
struct HashMapAlloc<A: core::alloc::Allocator> {
    map: HashMap<u16, u16, RandomState, A>,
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `BTreeSet<T, A>` 的 allocator 路径。
/// Verify the allocator path of `BTreeSet<T, A>`.
///
/// - 目标 / Goal：decode 用 `BTreeSet::new_in(provider.alloc())`，且
///   `A: AllocatorClone` 被识别。
///   / Decode uses `BTreeSet::new_in(provider.alloc())` and recognizes
///   `A: AllocatorClone`.
/// - 手段 / Method：`A = &&Bump`，经 `denco_decoder_in` 做 JSON 往返。
///   / Use `A = &&Bump` and round-trip through `denco_decoder_in` via JSON.
/// - 判定 / Criteria：解码出的集合与编码前一致。
///   / The decoded set matches the original.
#[test]
fn btree_set_allocator_roundtrip_() {
    let source = Bump::new();
    let source_ref = &source;
    let mut set = BTreeSet::new_in(&source_ref);
    set.insert(2u64);
    set.insert(1u64);
    let value = SetAlloc { set };

    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, SetAlloc<&&Bump>>(&mut encoder)
    };
    let bump = Bump::new();
    let bump_ref = &bump;
    let parser = SetAlloc::<&&Bump>::denco_decoder_in(&bump_ref, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, SetAlloc<&&Bump>>(decoder, &bytes).expect("解码不应失败");
    let values: Vec<u64> = decoded.set.iter().copied().collect();
    assert_eq!(values, vec![1u64, 2u64]);
}

/// 验证 `HashSet<T, S, A>` 的 hasher + allocator 路径。
/// Verify the hasher + allocator path of `HashSet<T, S, A>`.
///
/// - 目标 / Goal：decode 用 `with_hasher_in(S::default(), alloc)`，类型/分配
///   都保留 `A`。
///   / Decode uses `with_hasher_in(S::default(), alloc)` and keeps `A`.
/// - 手段 / Method：`A = &Bump`，经 `denco_decoder_in` 做 JSON 往返。
///   / Use `A = &Bump` and round-trip through `denco_decoder_in` via JSON.
/// - 判定 / Criteria：解码出的集合与编码前一致（排序后比较）。
///   / The decoded set matches the original (compared after sorting).
#[test]
fn hash_set_allocator_roundtrip_() {
    let source = Bump::new();
    let mut set = HashSet::new_in(&source);
    set.insert(3u64);
    set.insert(4u64);
    let value = HashSetAlloc { set };

    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, HashSetAlloc<&Bump>>(&mut encoder)
    };
    let bump = Bump::new();
    let parser = HashSetAlloc::<&Bump>::denco_decoder_in(&bump, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, HashSetAlloc<&Bump>>(decoder, &bytes).expect("解码不应失败");
    let mut values: Vec<u64> = decoded.set.iter().copied().collect();
    values.sort_unstable();
    assert_eq!(values, vec![3u64, 4u64]);
}

/// 验证 `HashMap<K, V, S, A>` 的 hasher + allocator 路径。
/// Verify the hasher + allocator path of `HashMap<K, V, S, A>`.
///
/// - 目标 / Goal：decode 用 `with_hasher_in(S::default(), alloc)`，类型/分配
///   都保留 `A`。
///   / Decode uses `with_hasher_in(S::default(), alloc)` and keeps `A`.
/// - 手段 / Method：`A = &Bump`，经 `denco_decoder_in` 做 JSON 往返。
///   / Use `A = &Bump` and round-trip through `denco_decoder_in` via JSON.
/// - 判定 / Criteria：解码出的 map 条目与编码前一致（排序后比较）。
///   / The decoded map entries match the original (compared after sorting).
#[test]
fn hash_map_allocator_roundtrip_() {
    let source = Bump::new();
    let mut map = HashMap::new_in(&source);
    map.insert(1u16, 10u16);
    map.insert(2u16, 20u16);
    let value = HashMapAlloc { map };

    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, HashMapAlloc<&Bump>>(&mut encoder)
    };
    let bump = Bump::new();
    let parser = HashMapAlloc::<&Bump>::denco_decoder_in(&bump, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, HashMapAlloc<&Bump>>(decoder, &bytes).expect("解码不应失败");
    let mut entries: Vec<(u16, u16)> = decoded
        .map
        .iter()
        .map(|(key, value)| (*key, *value))
        .collect();
    entries.sort_unstable();
    assert_eq!(entries, vec![(1u16, 10u16), (2u16, 20u16)]);
}
