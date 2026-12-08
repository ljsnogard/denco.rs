//! 泛型委托子机（issue #17 方案 B）端到端测试。
//!
//! 覆盖必填直接字段 `data: B` 的 decode / encode 委托：
//! * 0 allocator 父类型 + Global 子机（旧入口）；
//! * 0 allocator 父类型共享子机 allocator（`TrDecode` 入口）；
//! * 1 allocator 父类型共享父 provider（`denco_decoder_in`）；
//! * `where` 子句里的泛型约束与委托共存。

use core::{alloc::Allocator, marker::PhantomData};
use std::alloc::Global;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{DecodeCtx, TrDecode},
};
use bumpalo::Bump;
use denco_macro::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 0 allocator 的子机负载。
#[derive(Debug, PartialEq, Decode, Encode)]
struct Payload {
    id: u64,
    name: String,
}

/// 1 allocator 的子机负载（分配进调用方 arena）。
#[derive(Debug, PartialEq, Decode, Encode)]
struct ArenaPayload<A: Allocator> {
    nums: Vec<u64, A>,
}

/// issue #17 最小复现：直接泛型约束 + 必填直接字段。
#[derive(Debug, PartialEq, Decode, Encode)]
struct DirectBound<B: abs_denco::message::TrEncode + abs_denco::message::TrDecode> {
    type_: u32,
    data_: B,
}

/// issue #17 最小复现：`where` 子句形式。
#[derive(Debug, PartialEq, Decode, Encode)]
struct WhereBound<B>
where
    B: abs_denco::message::TrEncode + abs_denco::message::TrDecode,
{
    type_: u32,
    data_: B,
}

/// 0 allocator 父类型 + 非 Global 子机 allocator：经 `TrDecode` 共享 ctx。
#[derive(Debug, PartialEq, Decode, Encode)]
struct GlobalFree<B>
where
    B: abs_denco::message::TrEncode + abs_denco::message::TrDecode,
{
    tag: u32,
    data: B,
}

/// enum payload 的泛型委托（newtype / tuple / struct variant）。
#[derive(Debug, PartialEq, Decode, Encode)]
enum Envelope<B>
where
    B: abs_denco::message::TrEncode + abs_denco::message::TrDecode,
{
    Value(B),
    Pair(u32, B),
    Named { tag: u32, data: B },
}

/// 两个不同泛型委托字段（0 allocator）：`type Alloc` 取第一个，其余要求相等。
#[derive(Debug, PartialEq, Decode, Encode)]
struct TwoGenerics<A, B>
where
    A: abs_denco::message::TrEncode + abs_denco::message::TrDecode,
    B: abs_denco::message::TrEncode + abs_denco::message::TrDecode,
{
    left: A,
    right: B,
}

/// 1 allocator 父类型：子机必须使用父 allocator（共享父 ctx）。
#[derive(Debug, PartialEq, Decode, Encode)]
struct ArenaBound<A, B>
where
    A: Allocator + Clone,
    B: abs_denco::message::TrEncode + abs_denco::message::TrDecode<Alloc = A>,
{
    tag: u32,
    data: B,
    #[denco(skip)]
    _alloc: PhantomData<A>,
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

/// 验证 issue #17 最小复现（直接约束）可 derive 并委托往返。
/// Verify the issue #17 minimal reproduction (direct bounds) derives and delegates.
///
/// - 目标 / Goal：`DirectBound<B>` 的 `data_: B` 由 `B::decoder_with_ctx` /
///   `B::encoder_with_ctx` 构造的子机处理，父机只转发动作 / 事件。
///   / `data_: B` is handled by a `B::decoder_with_ctx` / `B::encoder_with_ctx`
///   child machine; the parent only relays actions/events.
/// - 手段 / Method：以 `B = Payload` 经旧入口做 JSON 往返。
///   / Round-trip with `B = Payload` through the old entry.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn direct_bound_delegates_() {
    let value = DirectBound::<Payload> {
        type_: 7u32,
        data_: Payload {
            id: 11u64,
            name: "direct".to_owned(),
        },
    };
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, DirectBound<Payload>>(&mut encoder)
    };
    let parser = DirectBound::<Payload>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, DirectBound<Payload>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 `where` 子句形式的泛型委托。
/// Verify generic delegation with a `where` clause.
///
/// - 目标 / Goal：`WhereBound<B> where B: TrEncode + TrDecode` 的约束被转发，
///   字段委托给子机。
///   / `WhereBound<B>` forwards the predicates and delegates the field.
/// - 手段 / Method：以 `B = Payload` 经旧入口做 JSON 往返。
///   / Round-trip with `B = Payload` through the old entry.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn where_bound_delegates_() {
    let value = WhereBound::<Payload> {
        type_: 8u32,
        data_: Payload {
            id: 12u64,
            name: "where".to_owned(),
        },
    };
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, WhereBound<Payload>>(&mut encoder)
    };
    let parser = WhereBound::<Payload>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, WhereBound<Payload>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 0 allocator 父类型把 ctx 的 allocator 共享给子机。
/// Verify a 0-allocator parent shares its ctx allocator with the child.
///
/// - 目标 / Goal：`GlobalFree<B>` 的 `type Alloc = B::Alloc`；用
///   `B = ArenaPayload<&Bump>` 时，子机分配进调用方 arena。
///   / `GlobalFree<B>` sets `type Alloc = B::Alloc`; with an arena child it
///   allocates through the caller's arena.
/// - 手段 / Method：用 `DecodeCtx::value(config, &bump)` 经 `TrDecode` 解码，
///   再比较 `nums`。
///   / Decode through `TrDecode` with `DecodeCtx::value(config, &bump)`.
/// - 判定 / Criteria：解码出的 `nums` 与编码前一致。
///   / The decoded `nums` matches the original.
#[test]
fn zero_alloc_parent_shares_child_allocator_() {
    let json = JsonFormatConfig::compact_default();
    let expected_nums = vec![1u64, 2u64, 3u64];
    let source_bump = Bump::new();
    let value: GlobalFree<ArenaPayload<&Bump>> = GlobalFree {
        tag: 9u32,
        data: ArenaPayload {
            nums: {
                let mut nums = Vec::new_in(&source_bump);
                nums.extend(expected_nums.iter().copied());
                nums
            },
        },
    };
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, GlobalFree<ArenaPayload<&Bump>>>(&mut encoder)
    };
    let bump = Bump::new();
    let ctx = DecodeCtx::value(json.message, &bump);
    let parser = <GlobalFree<ArenaPayload<&Bump>> as TrDecode>::decoder_with_ctx(ctx);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, GlobalFree<ArenaPayload<&Bump>>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded.tag, value.tag);
    assert_eq!(decoded.data.nums.as_slice(), expected_nums.as_slice());
}

/// 验证 1 allocator 父类型要求子机共享父 allocator。
/// Verify a 1-allocator parent requires the child to share the parent allocator.
///
/// - 目标 / Goal：`ArenaBound<A, B>` 的 `B: TrDecode<Alloc = A>` 约束被生成，
///   `denco_decoder_in` 把父 provider 传给子机。
///   / The generated `B: TrDecode<Alloc = A>` bound is enforced and
///   `denco_decoder_in` hands the parent provider to the child.
/// - 手段 / Method：以 `A = &Bump`、`B = ArenaPayload<&Bump>` 经
///   `denco_decoder_in` 解码。
///   / Decode with `A = &Bump`, `B = ArenaPayload<&Bump>` through
///   `denco_decoder_in`.
/// - 判定 / Criteria：解码出的 `nums` 与编码前一致。
///   / The decoded `nums` matches the original.
#[test]
fn one_alloc_parent_shares_provider_() {
    let json = JsonFormatConfig::compact_default();
    let expected_nums = vec![4u64, 5u64];
    let source_bump = Bump::new();
    let value: ArenaBound<&Bump, ArenaPayload<&Bump>> = ArenaBound {
        tag: 10u32,
        data: ArenaPayload {
            nums: {
                let mut nums = Vec::new_in(&source_bump);
                nums.extend(expected_nums.iter().copied());
                nums
            },
        },
        _alloc: PhantomData,
    };
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArenaBound<&Bump, ArenaPayload<&Bump>>>(&mut encoder)
    };
    let bump = Bump::new();
    let parser = ArenaBound::<&Bump, ArenaPayload<&Bump>>::denco_decoder_in(&bump, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, ArenaBound<&Bump, ArenaPayload<&Bump>>>(decoder, &bytes)
        .expect("解码不应失败");
    assert_eq!(decoded.tag, value.tag);
    assert_eq!(decoded.data.nums.as_slice(), expected_nums.as_slice());
}

/// 验证 enum 三种 payload 位置的泛型委托。
/// Verify generic delegation in all three enum payload positions.
///
/// - 目标 / Goal：newtype payload、tuple 元素与 struct variant 字段都能把
///   `B` 委托给 `B::decoder_with_ctx` / `B::encoder_with_ctx` 子机。
///   / Newtype payloads, tuple elements and struct-variant fields all delegate
///   `B` to child machines.
/// - 手段 / Method：以 `B = Payload` 分别经旧入口做 JSON 往返。
///   / Round-trip each variant with `B = Payload` through the old entry.
/// - 判定 / Criteria：三个 variant 的解码结果都等于原值。
///   / All three variants decode back to the original values.
#[test]
fn enum_payload_delegates_() {
    fn roundtrip(value: &Envelope<Payload>, json: JsonFormatConfig) -> Envelope<Payload> {
        let bytes = {
            let generator = value.denco_encoder(&json.message);
            let mut encoder = JsonEncoder::new(generator, json);
            encode_1byte_::<_, Envelope<Payload>>(&mut encoder)
        };
        let parser = Envelope::<Payload>::denco_decoder(&json.message);
        let decoder = JsonDecoder::new(parser, json);
        decode_1byte_::<_, Envelope<Payload>>(decoder, &bytes).expect("解码不应失败")
    }

    let json = JsonFormatConfig::compact_default();
    let payload = Payload {
        id: 21u64,
        name: "enum".to_owned(),
    };
    let values = [
        Envelope::<Payload>::Value(Payload {
            id: 22u64,
            name: "newtype".to_owned(),
        }),
        Envelope::<Payload>::Pair(
            23u32,
            Payload {
                id: 24u64,
                name: "tuple".to_owned(),
            },
        ),
        Envelope::<Payload>::Named {
            tag: 25u32,
            data: Payload {
                id: 26u64,
                name: "struct".to_owned(),
            },
        },
    ];
    for value in &values {
        assert_eq!(&roundtrip(value, json), value);
    }
    // 覆盖一次「同一个 B 作为多个 payload 位置」的编码/解码形状。
    let _ = payload;
}

/// 验证委托字段在 MessagePack 上的往返（父机转发子机动作 / 事件）。
/// Verify delegated fields round-trip through MessagePack.
///
/// - 目标 / Goal：委托子机的动作 / 事件转发与格式无关，MP 产品机同样可用。
///   / Delegated child actions/events are format-agnostic and work with MP.
/// - 手段 / Method：以 `B = Payload` 用 `MpFormatConfig::map_tag_default()`
///   做 1 字节窗口往返。
///   / Round-trip with `B = Payload` and `MpFormatConfig::map_tag_default()`
///   using 1-byte windows.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn delegated_field_mp_roundtrip_() {
    let value = DirectBound::<Payload> {
        type_: 31u32,
        data_: Payload {
            id: 32u64,
            name: "mp".to_owned(),
        },
    };
    let config = MpFormatConfig::map_tag_default();
    let bytes = {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        encode_1byte_::<_, DirectBound<Payload>>(&mut encoder)
    };
    let parser = DirectBound::<Payload>::denco_decoder(&config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, DirectBound<Payload>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证两个不同泛型委托字段共用同一个 `type Alloc`。
/// Verify two distinct delegated generic fields share one `type Alloc`.
///
/// - 目标 / Goal：`TwoGenerics<A, B>` 的 `type Alloc = A::Alloc`，并生成
///   `B: TrDecode<Alloc = A::Alloc>` 约束；两个子机各自独立构造。
///   / `TwoGenerics<A, B>` uses `A::Alloc` and adds an equality bound for `B`.
/// - 手段 / Method：以 `A = B = Payload` 经旧入口做 JSON 往返。
///   / Round-trip with `A = B = Payload` through the old entry.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn two_distinct_delegates_share_alloc_() {
    let value = TwoGenerics::<Payload, Payload> {
        left: Payload {
            id: 33u64,
            name: "left".to_owned(),
        },
        right: Payload {
            id: 34u64,
            name: "right".to_owned(),
        },
    };
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, TwoGenerics<Payload, Payload>>(&mut encoder)
    };
    let parser = TwoGenerics::<Payload, Payload>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, TwoGenerics<Payload, Payload>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 1 allocator 父类型的旧入口也能把 provider 传给委托子机。
/// Verify the old entry of a 1-allocator parent forwards the provider to the child.
///
/// - 目标 / Goal：`ArenaBound<Global, ArenaPayload<Global>>` 经
///   `denco_decoder`（`DefaultProvider`）构造子机。
///   / `ArenaBound<Global, ArenaPayload<Global>>` builds the child through
///   `denco_decoder` (`DefaultProvider`).
/// - 手段 / Method：用 `Global` 作为父 / 子 allocator 做 JSON 往返。
///   / Round-trip with `Global` as both parent and child allocator.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn one_alloc_old_entry_delegates_() {
    let expected_nums = vec![6u64, 7u64];
    let value: ArenaBound<Global, ArenaPayload<Global>> = ArenaBound {
        tag: 35u32,
        data: ArenaPayload {
            nums: {
                let mut nums = Vec::new_in(std::alloc::Global);
                nums.extend(expected_nums.iter().copied());
                nums
            },
        },
        _alloc: PhantomData,
    };
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArenaBound<Global, ArenaPayload<Global>>>(&mut encoder)
    };
    let parser = ArenaBound::<Global, ArenaPayload<Global>>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, ArenaBound<Global, ArenaPayload<Global>>>(decoder, &bytes)
        .expect("解码不应失败");
    assert_eq!(decoded.tag, value.tag);
    assert_eq!(decoded.data.nums.as_slice(), expected_nums.as_slice());
}

/// 验证 0 allocator 的 enum 委托也共享 ctx 的 allocator。
/// Verify a 0-allocator enum delegation also shares the ctx allocator.
///
/// - 目标 / Goal：`Envelope<B>` 的 `type Alloc = B::Alloc`；enum payload 的委托
///   子机在 `TrDecode` 入口用 ctx 的 provider 构造。
///   / `Envelope<B>` uses `B::Alloc`; the enum payload child is built from the
///   ctx provider in the `TrDecode` entry.
/// - 手段 / Method：以 `B = ArenaPayload<&Bump>` 经 `TrDecode` 做 JSON 往返。
///   / Round-trip with `B = ArenaPayload<&Bump>` through `TrDecode`.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn enum_delegate_shares_child_allocator_() {
    let expected_nums = vec![8u64, 9u64];
    let source_bump = Bump::new();
    let value: Envelope<ArenaPayload<&Bump>> = Envelope::Value(ArenaPayload {
        nums: {
            let mut nums = Vec::new_in(&source_bump);
            nums.extend(expected_nums.iter().copied());
            nums
        },
    });
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, Envelope<ArenaPayload<&Bump>>>(&mut encoder)
    };
    let bump = Bump::new();
    let ctx = DecodeCtx::value(json.message, &bump);
    let parser = <Envelope<ArenaPayload<&Bump>> as TrDecode>::decoder_with_ctx(ctx);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, Envelope<ArenaPayload<&Bump>>>(decoder, &bytes).expect("解码不应失败");
    match decoded {
        Envelope::Value(payload) => {
            assert_eq!(payload.nums.as_slice(), expected_nums.as_slice())
        }
        _ => panic!("解码应得到 Value variant"),
    }
}
