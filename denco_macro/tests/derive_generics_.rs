//! `derive` 的 `where` 子句与任意泛型参数（issue #17 方案 A）端到端测试。
//!
//! 覆盖：
//! * `where A: Allocator` / `where A: Allocator + Clone` 的 allocator 约束；
//! * `where` + 生命周期参数（借用输出）；
//! * 非 allocator 类型参数（只出现在 `where` 与 `#[denco(skip)] PhantomData`
//!   witness 中）与 const 泛型参数；
//! * `where Self: ...` 自指谓词（内部生成物的 `Self` 重写）；
//! * `where` 子句在 tagged / untagged enum 生成物上的转发；
//! * 泛型参数参与 wire 时给出明确编译错误（见 `tests/ui/generic_*.rs`）。

use core::{alloc::Allocator, marker::PhantomData};
use std::alloc::Global;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_macro::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// allocator 约束只写在 `where` 子句里的类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct WhereAlloc<A>
where
    A: Allocator,
{
    bytes: Vec<u8, A>,
    nums: Vec<u64, A>,
}

/// `where` 子句 + 生命周期参数 + 借用输出。
#[derive(Debug, PartialEq, Encode, Decode)]
struct WhereBorrow<'a, A>
where
    A: Allocator + Clone,
{
    data: &'a [u8],
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 非 allocator 类型参数：只出现在 `where` 与 skip 的 `PhantomData` witness 中。
#[derive(Debug, PartialEq, Encode, Decode)]
struct GenericWitness<B>
where
    B: abs_denco::message::TrEncode + abs_denco::message::TrDecode,
{
    id: u64,
    #[denco(skip)]
    _marker: PhantomData<B>,
}

/// 普通泛型参数作为 `GenericWitness` 的类型实参。
#[derive(Debug, PartialEq, Encode, Decode)]
struct WitnessPayload {
    id: u64,
}

/// const 泛型参数：只出现在 skip 的 `PhantomData` witness 中。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ConstWitness<const N: usize> {
    id: u64,
    #[denco(skip)]
    _marker: PhantomData<[(); N]>,
}

/// `where Self: ...` 自指谓词的类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct SelfBound
where
    Self: SelfMarker,
{
    id: u64,
}

/// `SelfBound` 的 `where Self:` 谓词。
trait SelfMarker {}

impl SelfMarker for SelfBound {}

/// `where` 子句在 untagged enum 生成物上的转发。
#[derive(Debug, PartialEq, Encode, Decode)]
enum WhereEnum<A>
where
    A: Allocator,
{
    Num(u16),
    Bytes(Vec<u8, A>),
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

/// 验证 allocator 约束写在 `where` 子句里也能 derive 并往返。
/// Verify allocator bounds written in a `where` clause derive and round-trip.
///
/// - 目标 / Goal：`struct WhereAlloc<A> where A: Allocator` 的隐藏 provider
///   入口与旧入口都生成，allocator 参数被正确识别。
///   / `WhereAlloc<A> where A: Allocator` gets both entries and its allocator
///   parameter is recognized.
/// - 手段 / Method：用 `WhereAlloc::<Global>` 经旧入口做一次 JSON 往返。
///   / Round-trip `WhereAlloc::<Global>` through the old entry.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn derive_where_allocator_clause_() {
    let value = WhereAlloc::<Global> {
        bytes: {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&[1u8, 2u8, 3u8]);
            bytes
        },
        nums: vec![7u64, 8u64],
    };
    let json = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    let bytes = encode_1byte_::<_, WhereAlloc<Global>>(&mut encoder);
    let parser = WhereAlloc::<Global>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, WhereAlloc<Global>>(decoder, &bytes).expect("解码不应失败");
    // `Global` 没有 `PartialEq`，逐字段比较（`Vec<_, Global>` 本身可比较）。
    assert_eq!(decoded.bytes, value.bytes);
    assert_eq!(decoded.nums, value.nums);
}

/// 验证 `where` + 生命周期参数的借用输出经 `denco_decoder_in` 往返。
/// Verify a borrowed-output type with a lifetime and `where` clause round-trips
/// through `denco_decoder_in`.
///
/// - 目标 / Goal：`WhereBorrow<'a, A> where A: Allocator + Clone` 的 `A: 'a`
///   约束与用户 `where` 谓词合并后，借用输出仍可解码。
///   / The merged `A: 'a` and user predicates keep borrowed output decodable.
/// - 手段 / Method：以 `A = Global` 调用 `denco_decoder_in(Global, ...)` 解码
///   一个 `'static` 借用切片。
///   / Decode a `'static` borrowed slice with `denco_decoder_in(Global, ...)`.
/// - 判定 / Criteria：解码出的切片内容与编码前一致。
///   / The decoded slice contents match the encoded value.
#[test]
fn derive_where_lifetime_borrow_() {
    let json = JsonFormatConfig::compact_default();
    let value: WhereBorrow<'static, Global> = WhereBorrow {
        data: &[4u8, 5u8, 6u8],
        _alloc: PhantomData,
    };
    let generator = value.denco_encoder(&json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    let bytes = encode_1byte_::<_, WhereBorrow<'static, Global>>(&mut encoder);
    let parser = WhereBorrow::<'static, Global>::denco_decoder_in(Global, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, WhereBorrow<'static, Global>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded.data, value.data);
}

/// 验证非 allocator 类型参数（仅 witness + `where`）可 derive 并往返。
/// Verify a non-allocator type parameter used only as a witness plus `where`
/// clause derives and round-trips.
///
/// - 目标 / Goal：`GenericWitness<B> where B: TrEncode + TrDecode` 的生成物
///   原样转发 `where` 谓词，不把 `B` 当 allocator，也不要求 `B: Allocator`。
///   / `GenericWitness<B> where B: TrEncode + TrDecode` forwards the predicates,
///   does not treat `B` as an allocator, and does not require `B: Allocator`.
/// - 手段 / Method：以 `B = WitnessPayload` 经旧入口做 JSON 往返。
///   / Round-trip with `B = WitnessPayload` through the old entry.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn derive_non_allocator_type_param_() {
    let value = GenericWitness::<WitnessPayload> {
        id: 11u64,
        _marker: PhantomData,
    };
    let json = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    let bytes = encode_1byte_::<_, GenericWitness<WitnessPayload>>(&mut encoder);
    let parser = GenericWitness::<WitnessPayload>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, GenericWitness<WitnessPayload>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 const 泛型参数（仅 witness）可 derive 并往返。
/// Verify a const generic parameter used only as a witness derives and round-trips.
///
/// - 目标 / Goal：`ConstWitness<const N: usize>` 的 const 参数被转发到生成物，
///   `PhantomData<[(); N]>` 作为 skip witness 不参与 wire。
///   / `ConstWitness<const N: usize>` forwards its const parameter, and the
///   skipped `PhantomData<[(); N]>` witness stays off the wire.
/// - 手段 / Method：以 `N = 3` 经旧入口做 JSON 往返。
///   / Round-trip with `N = 3` through the old entry.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn derive_const_param_witness_() {
    let value = ConstWitness::<3usize> {
        id: 12u64,
        _marker: PhantomData,
    };
    let json = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    let bytes = encode_1byte_::<_, ConstWitness<3usize>>(&mut encoder);
    let parser = ConstWitness::<3usize>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, ConstWitness<3usize>>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 `where Self: ...` 自指谓词被重写到内部生成物后仍可 derive。
/// Verify a `where Self: ...` predicate is rewritten for internal generated items.
///
/// - 目标 / Goal：`SelfBound where Self: SelfMarker` 的 parser / generator 内部
///   生成物把 `Self` 重写为 `SelfBound`，不会要求生成物自身实现 `SelfMarker`。
///   / Internal parser/generator items rewrite `Self` to `SelfBound`, so they do
///   not require themselves to implement `SelfMarker`.
/// - 手段 / Method：经旧入口做一次 JSON 往返。
///   / Round-trip through the old entry.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn derive_where_self_predicate_() {
    let value = SelfBound { id: 13u64 };
    let json = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    let bytes = encode_1byte_::<_, SelfBound>(&mut encoder);
    let parser = SelfBound::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, SelfBound>(decoder, &bytes).expect("解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 `where` 子句在 untagged enum 生成物上也被转发。
/// Verify the `where` clause is forwarded on untagged enum generated items.
///
/// - 目标 / Goal：`WhereEnum<A> where A: Allocator` 是 untagged enum，其 parser /
///   generator 与入口都携带用户 `where` 谓词。
///   / `WhereEnum<A> where A: Allocator` is untagged; its parser/generator and
///   entries carry the user `where` predicate.
/// - 手段 / Method：以 `A = Global` 经旧入口做 JSON 往返。
///   / Round-trip with `A = Global` through the old entry.
/// - 判定 / Criteria：解码结果等于原值。
///   / The decoded value equals the original.
#[test]
fn derive_where_untagged_enum_() {
    let expected_bytes = {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[9u8, 10u8]);
        bytes
    };
    let value = WhereEnum::<Global>::Bytes(expected_bytes.clone());
    let json = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    let bytes = encode_1byte_::<_, WhereEnum<Global>>(&mut encoder);
    let parser = WhereEnum::<Global>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, WhereEnum<Global>>(decoder, &bytes).expect("解码不应失败");
    match decoded {
        WhereEnum::Bytes(bytes) => assert_eq!(bytes, expected_bytes),
        WhereEnum::Num(_) => panic!("解码应得到 Bytes variant"),
    }
}
