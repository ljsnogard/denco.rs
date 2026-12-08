//! 用户类型 codec 入口（`TrEncode` / `TrDecode`）的端到端测试。
//!
//! 覆盖：
//! * 0 allocator（`Plain`）与 1 allocator（`ArenaOwned`）的 trait 入口；
//! * `ValueProvider`（`&Bump`）与 `DefaultProvider`（`DefaultOnlyAlloc`）；
//! * 借用输出（`Borrowed<'a, A>` 的 `&'a str`）；
//! * `#[denco(decoder = "...")]` / `#[denco(encoder = "...")]` 改名入口；
//! * enum 与泛型函数 `T: TrEncode + TrDecode`；
//! * trait 入口与 inherent 入口的 wire 字节一致。

use core::{
    alloc::{AllocError, Allocator, Layout},
    marker::PhantomData,
    ptr::NonNull,
};
use std::alloc::Global;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{DecodeCtx, TrDecode, TrDecodeCtx, TrEncode},
};
use bumpalo::Bump;
use denco_macro::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 0 allocator 的 owned 类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Plain {
    id: u64,
}

/// 1 allocator 的 owned 容器类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ArenaOwned<A: Allocator> {
    nums: Vec<u64, A>,
}

/// 只实现 `Default`、不实现 `Clone` 的 allocator。
struct DefaultOnlyAlloc;

// 安全性：`DefaultOnlyAlloc` 只是 `Global` 的透明转发器；`allocate` 返回的
// 指针与布局原样来自 `Global`，`deallocate` 再原样交还 `Global`。它不持有状态，
// 满足 `Allocator` 的安全契约。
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

impl Default for DefaultOnlyAlloc {
    fn default() -> Self {
        DefaultOnlyAlloc
    }
}

/// allocator 只要求 `Default`（不要求 `Clone`）的 1 allocator 类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct DefaultOnly<A: Allocator + Default> {
    nums: Vec<u64, A>,
}

/// 借用 `&'a str` 的类型；`A` 用 `PhantomData` 占住。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Borrowed<'a, A: Allocator> {
    text: &'a str,
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 改名入口的类型（0 allocator）。
#[derive(Debug, PartialEq, Encode, Decode)]
#[denco(decoder = "parse_renamed", encoder = "write_renamed")]
struct Renamed {
    id: u64,
}

/// 改名入口的类型（1 allocator）。
#[derive(Debug, PartialEq, Encode, Decode)]
#[denco(decoder = "parse_renamed_alloc", encoder = "write_renamed_alloc")]
struct RenamedAlloc<A: Allocator> {
    nums: Vec<u64, A>,
}

/// 2 个 allocator 参数的类型：`TrEncode` 仍生成；`TrDecode` 本次不生成。
#[derive(Debug, PartialEq, Encode)]
struct TwoAlloc<A: Allocator, B: Allocator> {
    nums: Vec<u64, A>,
    #[denco(skip)]
    _second: PhantomData<B>,
}

/// enum 的四种 variant 形态。
#[derive(Debug, PartialEq, Encode, Decode)]
enum PlainKind {
    Unit,
    Num(u64),
    Pair(u64, bool),
    Named { id: u64, tags: Vec<u64> },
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

/// 走 trait 入口编码 JSON。
fn encode_json_trait_<T: TrEncode>(value: &T, json: JsonFormatConfig) -> Vec<u8> {
    let generator = value.encoder_with_ctx(json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    encode_1byte_::<_, T>(&mut encoder)
}

/// 走 trait 入口解码 JSON。
fn decode_json_trait_<T: TrDecode, C>(bytes: &[u8], json: JsonFormatConfig, ctx: C) -> T
where
    C: TrDecodeCtx<Alloc = T::Alloc>,
{
    let parser = T::decoder_with_ctx(ctx);
    let decoder = JsonDecoder::new(parser, json);
    decode_1byte_::<_, T>(decoder, bytes).expect("trait 入口解码不应失败")
}

/// 走 trait 入口做一次 JSON 往返（泛型函数，验证 `T: TrEncode + TrDecode`）。
fn roundtrip_generic_<T, C>(value: &T, json: JsonFormatConfig, ctx: C) -> T
where
    T: TrEncode + TrDecode,
    C: TrDecodeCtx<Alloc = T::Alloc>,
{
    let bytes = encode_json_trait_(value, json);
    decode_json_trait_::<T, C>(&bytes, json, ctx)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 derive 类型同时实现 `TrEncode` 与 `TrDecode`，可写泛型约束。
/// Verify derived types implement both `TrEncode` and `TrDecode` for generic bounds.
///
/// - 目标 / Goal：0/1 allocator、借用、enum、改名入口的类型都能满足
///   `T: TrEncode + TrDecode`。
///   / Types with 0/1 allocator, borrowed output, enum and renamed entries satisfy
///   `T: TrEncode + TrDecode`.
/// - 手段 / Method：在编译期调用 `assert_codec::<T>()`。
///   / Call `assert_codec::<T>()` at compile time.
/// - 判定 / Criteria：全部实例化通过编译；无运行期断言。
///   / Every instantiation compiles; there are no runtime assertions.
#[test]
fn derive_types_satisfy_codec_bounds_() {
    fn assert_codec<T: TrEncode + TrDecode>() {}

    assert_codec::<Plain>();
    assert_codec::<ArenaOwned<Global>>();
    assert_codec::<Borrowed<'static, Global>>();
    assert_codec::<Renamed>();
    assert_codec::<RenamedAlloc<Global>>();
    assert_codec::<PlainKind>();
}

/// 验证 0 allocator 类型的 trait 入口与 inherent 入口 wire 字节一致。
/// Verify the 0-allocator trait entry and inherent entry produce identical wire bytes.
///
/// - 目标 / Goal：`Plain` 的 `encoder_with_ctx` / `decoder_with_ctx` 与
///   `denco_encoder` / `denco_decoder` 行为一致。
///   / `Plain`'s trait entries match the inherent entries.
/// - 手段 / Method：同一份值分别走两条入口编码 JSON；再用 trait 入口解码。
///   / Encode the same value through both entries and decode through the trait entry.
/// - 判定 / Criteria：两份字节相等，解码结果等于原值。
///   / The two byte sequences are equal and the decoded value equals the original.
#[test]
fn plain_trait_and_inherent_wire_match_() {
    let json = JsonFormatConfig::compact_default();
    let value = Plain { id: 7u64 };

    let via_trait = encode_json_trait_(&value, json);
    let via_inherent = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, Plain>(&mut encoder)
    };
    assert_eq!(via_trait, via_inherent);

    let decoded: Plain =
        decode_json_trait_(&via_trait, json, DecodeCtx::value(json.message, Global));
    assert_eq!(decoded, value);
}

/// 验证 1 allocator 类型可用 `ValueProvider`（`&Bump`）走 trait 入口。
/// Verify a 1-allocator type can use `ValueProvider` (`&Bump`) through the trait entry.
///
/// - 目标 / Goal：`ArenaOwned<&Bump>` 的 trait 解码分配进入传入 arena，且与
///   `Global` 结果一致。
///   / `ArenaOwned<&Bump>` allocates through the passed arena and matches `Global`.
/// - 手段 / Method：用 `Global` 值编码，`DecodeCtx::value(json.message, &arena)`
///   解码；比较字段与 arena 分配。
///   / Encode with `Global`, decode with `DecodeCtx::value(json.message, &arena)`,
///   then compare fields and arena allocation.
/// - 判定 / Criteria：字段相等，且 `Bump::allocated_bytes() > 0`。
///   / Fields match and `Bump::allocated_bytes() > 0`.
#[test]
fn arena_owned_value_provider_roundtrip_() {
    let json = JsonFormatConfig::compact_default();
    let mut nums = Vec::new_in(Global);
    nums.extend_from_slice(&[1u64, 2u64, 3u64]);
    let value = ArenaOwned { nums };

    let bytes = encode_json_trait_(&value, json);
    let arena = Bump::new();
    let ctx = DecodeCtx::value(json.message, &arena);
    let decoded: ArenaOwned<&Bump> = decode_json_trait_(&bytes, json, ctx);

    assert_eq!(&decoded.nums[..], &[1u64, 2u64, 3u64]);
    assert!(
        arena.allocated_bytes() > 0usize,
        "解码分配必须进入传入 arena"
    );
}

/// 验证 1 allocator 类型可用 `DefaultProvider`（`A: Default + !Clone`）走 trait 入口。
/// Verify a 1-allocator type can use `DefaultProvider` (`A: Default + !Clone`) through the trait entry.
///
/// - 目标 / Goal：`DefaultOnly<DefaultOnlyAlloc>` 的 `TrDecode` 不要求 `Clone`。
///   / `DefaultOnly<DefaultOnlyAlloc>`'s `TrDecode` does not require `Clone`.
/// - 手段 / Method：用 `DecodeCtx::default_alloc` 解码 JSON。
///   / Decode JSON with `DecodeCtx::default_alloc`.
/// - 判定 / Criteria：解码结果字段正确。
///   / The decoded fields match.
#[test]
fn default_only_allocator_roundtrip_() {
    let json = JsonFormatConfig::compact_default();
    let mut nums = Vec::new_in(DefaultOnlyAlloc);
    nums.extend_from_slice(&[4u64, 5u64]);
    let value = DefaultOnly { nums };

    let bytes = encode_json_trait_(&value, json);
    let ctx = DecodeCtx::<DefaultOnlyAlloc, _>::default_alloc(json.message);
    let decoded: DefaultOnly<DefaultOnlyAlloc> = decode_json_trait_(&bytes, json, ctx);

    assert_eq!(&decoded.nums[..], &[4u64, 5u64]);
}

/// 验证借用 `&'a str` 通过 trait 入口从 arena 解码。
/// Verify a borrowed `&'a str` decodes from the arena through the trait entry.
///
/// - 目标 / Goal：`Borrowed<'a, &Bump>` 的 `text` 借用 arena，编码可原样写回。
///   / `Borrowed<'a, &Bump>`'s `text` borrows the arena and re-encodes unchanged.
/// - 手段 / Method：编码一个 owned 对照值，解码为借用类型，再编码比较。
///   / Encode an owned mirror, decode into the borrowed type, then re-encode.
/// - 判定 / Criteria：借用文本正确，且重新编码字节与输入一致。
///   / The borrowed text is correct and re-encoding matches the input bytes.
#[test]
fn borrowed_str_trait_roundtrip_() {
    let json = JsonFormatConfig::compact_default();
    let bytes = br#"{"text":"hello arena"}"#;

    let arena = Bump::new();
    let ctx = DecodeCtx::value(json.message, &arena);
    let decoded: Borrowed<'_, &Bump> = decode_json_trait_(bytes, json, ctx);
    assert_eq!(decoded.text, "hello arena");
    assert!(arena.allocated_bytes() > 0usize);

    let reencoded = encode_json_trait_(&decoded, json);
    assert_eq!(reencoded.as_slice(), bytes);
}

/// 验证改名入口也通过 `TrEncode` / `TrDecode` 调用。
/// Verify renamed entries are used by `TrEncode` / `TrDecode`.
///
/// - 目标 / Goal：`#[denco(decoder = "...", encoder = "...")]` 不影响 trait 入口。
///   / Renamed decoder/encoder entries do not affect the trait entries.
/// - 手段 / Method：对 `Renamed` 与 `RenamedAlloc<Global>` 做 trait 往返。
///   / Round-trip `Renamed` and `RenamedAlloc<Global>` through the traits.
/// - 判定 / Criteria：两个类型都解码回原值。
///   / Both types decode back to their original values.
#[test]
fn renamed_entries_trait_roundtrip_() {
    let json = JsonFormatConfig::compact_default();

    let plain = Renamed { id: 11u64 };
    let ctx = DecodeCtx::value(json.message, Global);
    let decoded: Renamed = roundtrip_generic_(&plain, json, ctx);
    assert_eq!(decoded, plain);

    let mut nums = Vec::new_in(Global);
    nums.extend_from_slice(&[6u64, 7u64]);
    let value = RenamedAlloc { nums };
    let ctx = DecodeCtx::value(json.message, Global);
    let decoded: RenamedAlloc<Global> = roundtrip_generic_(&value, json, ctx);
    assert_eq!(&decoded.nums[..], &value.nums[..]);
}

/// 验证 2 个 allocator 参数的类型仍能通过 `TrEncode` 编码。
/// Verify a 2-allocator type still encodes through `TrEncode`.
///
/// - 目标 / Goal：`TrEncode` 不依赖 allocator 数量；2 allocator 类型也可编码。
///   / `TrEncode` does not depend on the allocator count; 2-allocator types encode too.
/// - 手段 / Method：用 `TwoAlloc<Global, Global>` 走 trait 入口编码 JSON。
///   / Encode `TwoAlloc<Global, Global>` through the trait entry.
/// - 判定 / Criteria：编码成功且 JSON 包含 `nums` 字段。
///   / Encoding succeeds and the JSON contains the `nums` field.
#[test]
fn two_allocator_encode_trait_() {
    let json = JsonFormatConfig::compact_default();
    let mut nums = Vec::new_in(Global);
    nums.extend_from_slice(&[1u64, 2u64]);
    let value: TwoAlloc<Global, Global> = TwoAlloc {
        nums,
        _second: PhantomData,
    };

    let bytes = encode_json_trait_(&value, json);
    assert!(!bytes.is_empty());
    assert!(String::from_utf8_lossy(&bytes).contains("nums"));
}

/// 验证 enum 的 trait 入口往返。
/// Verify enum round-trips through the trait entry.
///
/// - 目标 / Goal：enum 的 unit / newtype / tuple / struct variant 都能经 trait 编解码。
///   / All enum variant shapes round-trip through the trait.
/// - 手段 / Method：对四种 variant 各做一次 `roundtrip_generic_`。
///   / Run `roundtrip_generic_` on each variant shape.
/// - 判定 / Criteria：结果等于原值。
///   / The result equals the original value.
#[test]
fn enum_trait_roundtrip_() {
    let json = JsonFormatConfig::compact_default();

    for value in [
        PlainKind::Unit,
        PlainKind::Num(9u64),
        PlainKind::Pair(3u64, true),
        PlainKind::Named {
            id: 2u64,
            tags: {
                let mut tags = Vec::new();
                tags.extend_from_slice(&[8u64, 9u64]);
                tags
            },
        },
    ] {
        let ctx = DecodeCtx::value(json.message, Global);
        let decoded: PlainKind = roundtrip_generic_(&value, json, ctx);
        assert_eq!(decoded, value);
    }
}
