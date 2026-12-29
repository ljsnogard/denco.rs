//! P3-2：公开 `denco_decoder_in`（arena-owned 容器）端到端测试。
//!
//! 本文件只依赖**公开 API**：derive 生成的 `denco_decoder_in(alloc, config)` +
//! format crate 的 wrapper 与 1 字节窗口/异步驱动，验证：
//!
//! * `A = &'a bumpalo::Bump`（**不实现** `Default`）的 `Vec<T, A>` /
//!   `Box<[T], A>` / `abs_str::String<A>` / `Option<Vec<T, A>>` 解码分配确实落在
//!   传入 arena（`Bump::allocated_bytes()` 增长）；
//! * 与旧入口 `denco_decoder`（`A = Global`）的解码结果一致；
//! * 1 字节窗口同步解码 + 1 字节 demand 真实异步解码；
//! * JSON 与 MP 三种 struct 布局（MapTag / MapName / Array）；
//! * 嵌套 allocator 泛型子机（父机把 provider 传给子机）；
//! * `#[denco(decoder = "...")]` 改名后新入口名为 `<name>_in`。
//!
//! 边界：0 个 / ≥2 个 allocator 类型参数的类型**不生成** `denco_decoder_in`
//! （0 个没有可接管的 allocator；≥2 个无法用一个 arena handle 表达），本文件
//! 不写 compile-fail（见 PLAN §2.7 与 §7.2 #10）。`&'a Bump` 这类无 `Default`
//! 的 arena handle 只能走新入口；旧入口对它的调用在编译期即不可用（预期行为，
//! 不写 trybuild）。

use core::alloc::Allocator;
use std::alloc::Global;

use abs_buff::{Demand, SliceBuffRead, TrBuffRead, TrBuffTryRead, buffer::TrSegmRef};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use abs_str::String as AbsString;
use bumpalo::Bump;
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

#[allow(dead_code)]
#[path = "../../json_denco/tests/support/mod.rs"]
mod support;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// arena-owned 容器集合：allocator 只要求 `Allocator`（无 `Default`），因此
/// 只能经新入口 `denco_decoder_in` 用 `&'a Bump` 解码。
#[derive(Encode, Decode)]
struct ArenaOwned<A: Allocator> {
    /// `Vec<u8, A>`：wire 上是 Bytes。
    bytes: Vec<u8, A>,
    /// `Vec<u64, A>`：wire 上是序列。
    nums: Vec<u64, A>,
    /// `Box<[u32], A>`：owned 切片容器。
    boxed: Box<[u32], A>,
    /// `abs_str::String<A>`：allocator-aware 字符串。
    title: abs_str::String<A>,
    /// `Option<Vec<u64, A>>`：可选序列容器。
    maybe: Option<Vec<u64, A>>,
}

/// 只含 allocator 泛型容器的子机类型。
#[derive(Encode, Decode)]
struct ArenaChild<A: Allocator> {
    nums: Vec<u64, A>,
}

/// 含 allocator 泛型子机的父类型（单值子机 + 工厂闭包子机）。
#[derive(Encode, Decode)]
struct ArenaOuter<A: Allocator> {
    child: ArenaChild<A>,
    items: Vec<ArenaChild<A>, A>,
}

/// `#[denco(decoder = "parse")]`：新入口名应为 `parse_in`。
#[derive(Encode, Decode)]
#[denco(decoder = "parse")]
struct RenamedAlloc<A: Allocator> {
    nums: Vec<u64, A>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（1 字节窗口同步 / 1 字节 demand 异步）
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

/// 真实异步解码核心：固定 1 字节 demand 驱动任意 `TrDecoder`。
async fn decode_async_1byte_<D, T, R, C>(
    mut decoder: D,
    reader: &mut R,
    cancel: C,
) -> Result<D::Output, support::DriveError<D::Error, <R as TrBuffTryRead<u8>>::Err>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
{
    let mut machine = decoder.machine();
    let outcome = 'drive: loop {
        if matches!(
            machine.status().map_err(support::DriveError::Machine)?,
            DecodeMachineStatus::Success { .. }
        ) {
            break Ok(());
        }
        let demand = Demand::no_more_than(1usize);
        let mut x = reader
            .read_async(&demand)
            .may_cancel_with(cancel.child_token())
            .await;
        if let Some(segm) = x.as_mut().pick_left() {
            while let Some(piece) = segm.first_segm_ref() {
                let manual = piece.into_manual_commit();
                match machine.feed(&manual[..]) {
                    Ok(next) => {
                        let read = next.read_count();
                        let _ = manual.commit(read);
                        if !matches!(next, DecodeMachineStatus::Progress { .. }) {
                            break;
                        }
                    }
                    Err(err) => {
                        let read = err.read();
                        let _ = manual.commit(read);
                        break 'drive Err(support::DriveError::Machine(err));
                    }
                }
            }
        }
        if matches!(
            machine.status().map_err(support::DriveError::Machine)?,
            DecodeMachineStatus::Success { .. }
        ) {
            break Ok(());
        }
        if let Some(err) = x.pick_right() {
            break 'drive Err(support::DriveError::Io(err));
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder
            .try_into_output()
            .map_err(|_| support::DriveError::Contract),
        Err(error) => Err(error),
    }
}

/// 用 1 字节 demand 的异步驱动解码一段完整输入。
fn decode_async_1byte_output_<D, T>(decoder: D, bytes: &[u8]) -> D::Output
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    let mut reader = SliceBuffRead::new(bytes);
    match block_on_(decode_async_1byte_(
        decoder,
        &mut reader,
        NonCancellableToken::new(),
    )) {
        Ok(output) => output,
        Err(_) => panic!("异步解码不应失败"),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 样例与断言
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 用 `Global` 构造期望值（同一个类型参数化的 `ArenaOwned`）。
fn global_owned_() -> ArenaOwned<Global> {
    ArenaOwned {
        bytes: vec![1u8, 2u8, 3u8],
        nums: vec![7u64, 8u64],
        boxed: vec![9u32, 10u32].into(),
        title: AbsString::from_str_in("arena-owned", Global),
        maybe: Some(vec![11u64, 12u64]),
    }
}

/// 用 arena handle（`&'a Bump`）构造同一份值，用于编码字节一致性对比。
fn arena_owned_<'a>(arena: &'a Bump) -> ArenaOwned<&'a Bump> {
    let mut bytes = Vec::new_in(arena);
    bytes.extend_from_slice(&[1u8, 2u8, 3u8]);
    let mut nums = Vec::new_in(arena);
    nums.extend_from_slice(&[7u64, 8u64]);
    let mut boxed: Vec<u32, &'a Bump> = Vec::new_in(arena);
    boxed.extend_from_slice(&[9u32, 10u32]);
    let mut maybe = Vec::new_in(arena);
    maybe.extend_from_slice(&[11u64, 12u64]);
    ArenaOwned {
        bytes,
        nums,
        boxed: boxed.into(),
        title: AbsString::from_str_in("arena-owned", arena),
        maybe: Some(maybe),
    }
}

/// 逐字段比较两个不同 allocator 的同构值（`Global` vs arena）。
fn assert_owned_same_<A: Allocator, B: Allocator>(left: &ArenaOwned<A>, right: &ArenaOwned<B>) {
    assert_eq!(left.bytes.as_slice(), right.bytes.as_slice());
    assert_eq!(left.nums.as_slice(), right.nums.as_slice());
    assert_eq!(&left.boxed[..], &right.boxed[..]);
    let left_title: &str = left.title.as_ref();
    let right_title: &str = right.title.as_ref();
    assert_eq!(left_title, right_title);
    match (&left.maybe, &right.maybe) {
        (Some(left_maybe), Some(right_maybe)) => {
            assert_eq!(left_maybe.as_slice(), right_maybe.as_slice());
        }
        (None, None) => {}
        _ => panic!("maybe 字段的 Option 形态不一致"),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `denco_decoder_in` 的 JSON 1 字节窗口解码与旧入口结果一致。
/// Verify `denco_decoder_in` decodes JSON with 1-byte windows exactly like the old entry.
///
/// - 目标 / Goal：`ArenaOwned<&'a Bump>`（`&Bump` 无 `Default`）只能经新入口解码；
///   `Vec<u8, A>`（Bytes）、`Vec<u64, A>`、`Box<[u32], A>`、`abs_str::String<A>`、
///   `Option<Vec<u64, A>>` 的分配全部落进传入 arena，结果与旧入口
///   `ArenaOwned<Global>::denco_decoder` 解码一致。
///   / `ArenaOwned<&'a Bump>` (the `&Bump` handle has no `Default`) can only be
///   decoded via the new entry; allocations for the Bytes `Vec<u8, A>`, the sequence
///   `Vec<u64, A>`, the owned slice `Box<[u32], A>`, `abs_str::String<A>` and
///   `Option<Vec<u64, A>>` all land in the given arena, and the result equals what
///   the old entry (`ArenaOwned<Global>::denco_decoder`) produces.
/// - 手段 / Method：用 `Global` 值 JSON 编码（1 字节窗口）；用同一份值构造
///   `ArenaOwned<&Bump>` 再编码，比较字节；随后分别用旧入口（Global）与新入口
///   （`&Bump`）1 字节窗口解码，逐字段比较；断言 arena 的 `allocated_bytes()`
///   从 0 增长。
///   / JSON-encode a `Global` value (1-byte windows); encode an equivalent
///   `ArenaOwned<&Bump>` and compare bytes; then decode with the old entry (`Global`)
///   and the new entry (`&Bump`) through 1-byte windows, comparing field by field;
///   assert the arena's `allocated_bytes()` grew from zero.
/// - 判定 / Criteria：两种 allocator 的编码字节完全相同；两次解码结果逐字段一致；
///   `Bump::allocated_bytes() > 0`（证明解码分配进入 arena）。
///   / Both allocators encode to identical bytes; both decode paths agree field by
///   field; `Bump::allocated_bytes() > 0` proves arena-backed allocation.
#[test]
fn decoder_in_json_sync_1byte_() {
    let expected = global_owned_();
    let json = JsonFormatConfig::compact_default();
    let global_bytes = {
        let generator = expected.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArenaOwned<Global>>(&mut encoder)
    };
    assert_eq!(
        global_bytes.as_slice(),
        br#"{"bytes":[1,2,3],"nums":[7,8],"boxed":[9,10],"title":"arena-owned","maybe":[11,12]}"#
    );

    // arena-owned 值编码出的字节必须与 Global 版本一致（wire 与 allocator 无关）。
    let encode_arena = Bump::new();
    let arena_value = arena_owned_(&encode_arena);
    let arena_bytes = {
        let generator = arena_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArenaOwned<&Bump>>(&mut encoder)
    };
    assert_eq!(arena_bytes, global_bytes);

    // 旧入口（A = Global）：行为与 P2 一致。
    let old_parser = ArenaOwned::<Global>::denco_decoder(&json.message);
    let old_decoder = JsonDecoder::new(old_parser, json);
    let old_decoded = decode_1byte_::<_, ArenaOwned<Global>>(old_decoder, &global_bytes)
        .expect("旧入口解码不应失败");
    assert_owned_same_(&old_decoded, &expected);

    // 新入口（A = &'a Bump，无 Default）：解码分配进入 arena。
    let decode_arena = Bump::new();
    assert_eq!(decode_arena.allocated_bytes(), 0usize);
    let parser = ArenaOwned::<&Bump>::denco_decoder_in(&decode_arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, ArenaOwned<&Bump>>(decoder, &global_bytes).expect("新入口解码不应失败");
    assert_owned_same_(&decoded, &expected);
    assert!(
        decode_arena.allocated_bytes() > 0usize,
        "解码分配必须落在传入的 arena"
    );
}

/// 验证 `denco_decoder_in` 在 MP 三种 struct 布局下的解码与旧入口一致。
/// Verify `denco_decoder_in` matches the old entry for all three MP struct layouts.
///
/// - 目标 / Goal：MapTag（固定宽度 tag key）、MapName（字符串 key）、Array
///   （位置 key）三种布局下，arena 解码的 `ArenaOwned<&Bump>` 与旧入口
///   `ArenaOwned<Global>` 结果逐字段一致，且每次解码都有新分配进入同一 arena。
///   / For MapTag (fixed-width tag keys), MapName (string keys) and Array
///   (positional keys) layouts, arena decoding into `ArenaOwned<&Bump>` agrees field
///   by field with the old entry `ArenaOwned<Global>`, and every decode adds
///   allocations into the same arena.
/// - 手段 / Method：同一 `Global` 值按每种布局 1 字节窗口编码；分别用旧入口与新
///   入口（同一个 `&Bump`）解码并逐字段比较；记录解码前后 `allocated_bytes()`。
///   / Encode the same `Global` value for each layout with 1-byte windows; decode
///   via both entries (new entry sharing one `&Bump`), compare fields, and record
///   `allocated_bytes()` before/after.
/// - 判定 / Criteria：三种布局的两次解码都等于期望值；新入口每次解码后 arena 的
///   `allocated_bytes()` 都有增长。
///   / All layouts decode to the expected value through both entries; the arena's
///   `allocated_bytes()` grows after each new-entry decode.
#[test]
fn decoder_in_mp_three_layouts_() {
    let expected = global_owned_();
    for config in [
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::map_name_default(),
        MpFormatConfig::array_default(),
    ] {
        // 每种布局用独立 arena：bumpalo 的 `allocated_bytes()` 是 chunk 容量，
        // 共享 chunk 的剩余空间可能让后续解码不触发新分配，无法证明「分配确实
        // 进入该 arena」。
        let decode_arena = Bump::new();
        let bytes = {
            let generator = expected.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_1byte_::<_, ArenaOwned<Global>>(&mut encoder)
        };

        let old_parser = ArenaOwned::<Global>::denco_decoder(&config.message);
        let old_decoder = MpDecoder::new(old_parser, config);
        let old_decoded = decode_1byte_::<_, ArenaOwned<Global>>(old_decoder, &bytes)
            .expect("旧入口 MP 解码不应失败");
        assert_owned_same_(&old_decoded, &expected);

        assert_eq!(decode_arena.allocated_bytes(), 0usize);
        let parser = ArenaOwned::<&Bump>::denco_decoder_in(&decode_arena, &config.message);
        let decoder = MpDecoder::new(parser, config);
        let decoded =
            decode_1byte_::<_, ArenaOwned<&Bump>>(decoder, &bytes).expect("新入口 MP 解码不应失败");
        assert_owned_same_(&decoded, &expected);
        assert!(
            decode_arena.allocated_bytes() > 0usize,
            "布局 {config:?} 的解码分配必须进入 arena"
        );
    }
}

/// 验证 `denco_decoder_in` 在 1 字节 demand 真实异步驱动下与同步结果一致。
/// Verify `denco_decoder_in` under a real 1-byte-demand async driver matches sync decoding.
///
/// - 目标 / Goal：异步驱动（JSON 与 MP MapTag 各一条）用新入口解码
///   `ArenaOwned<&'a Bump>`，结果与同步 1 字节窗口解码的期望值逐字段一致；借用型
///   provider（`ValueProvider(&Bump)`）在跨 `await` 的 parser 里照常工作。
///   / The async driver (one JSON, one MP MapTag case) decodes
///   `ArenaOwned<&'a Bump>` through the new entry and agrees field by field with the
///   sync 1-byte-window expectation; the borrowing provider (`ValueProvider(&Bump)`)
///   keeps working across `await` points inside the parser.
/// - 手段 / Method：用 `Global` 值同步 1 字节编码；异步驱动固定
///   `Demand::no_more_than(1)` 逐字节喂入，分别解码 JSON 与 MP MapTag。
///   / Sync-encode a `Global` value with 1-byte windows; feed the bytes one at a time
///   with `Demand::no_more_than(1)` asynchronously for both JSON and MP MapTag.
/// - 判定 / Criteria：两条异步解码结果都等于期望值；arena 的
///   `allocated_bytes() > 0`。
///   / Both async decode results equal the expectation and the arena's
///   `allocated_bytes() > 0`.
#[test]
fn decoder_in_async_1byte_() {
    let expected = global_owned_();
    let decode_arena = Bump::new();

    let json = JsonFormatConfig::compact_default();
    let json_bytes = {
        let generator = expected.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArenaOwned<Global>>(&mut encoder)
    };
    let parser = ArenaOwned::<&Bump>::denco_decoder_in(&decode_arena, &json.message);
    let json_decoded = decode_async_1byte_output_(JsonDecoder::new(parser, json), &json_bytes);
    assert_owned_same_(&json_decoded, &expected);

    let mp = MpFormatConfig::map_tag_default();
    let mp_bytes = {
        let generator = expected.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, ArenaOwned<Global>>(&mut encoder)
    };
    let parser = ArenaOwned::<&Bump>::denco_decoder_in(&decode_arena, &mp.message);
    let mp_decoded = decode_async_1byte_output_(MpDecoder::new(parser, mp), &mp_bytes);
    assert_owned_same_(&mp_decoded, &expected);
    assert!(decode_arena.allocated_bytes() > 0usize);
}

/// 验证父类型经 `denco_decoder_in` 把 provider 传给 allocator 泛型子机。
/// Verify a parent's `denco_decoder_in` forwards the provider to allocator-generic children.
///
/// - 目标 / Goal：`ArenaOuter<&'a Bump>` 的单值子机 `ArenaChild<&Bump>` 与
///   `Vec<ArenaChild<&Bump>, &Bump>` 工厂子机都从同一个 arena handle 分配；
///   结果与旧入口 `ArenaOuter<Global>` 一致。
///   / The single-value child `ArenaChild<&Bump>` and the factory-built
///   `Vec<ArenaChild<&Bump>, &Bump>` elements all allocate from the same arena
///   handle; the result agrees with the old entry `ArenaOuter<Global>`.
/// - 手段 / Method：`Global` 外层值 JSON 1 字节编码；旧入口（Global）与新入口
///   （`&Bump`）分别 1 字节解码，逐字段比较；断言 arena 分配增长。
///   / JSON 1-byte encode a `Global` outer value; decode via the old entry (`Global`)
///   and the new entry (`&Bump`) with 1-byte windows; compare fields and assert the
///   arena grew.
/// - 判定 / Criteria：两条路径的 child/items 字段一致；arena
///   `allocated_bytes() > 0`。
///   / Child/items fields agree between both paths and the arena has allocations.
#[test]
fn decoder_in_nested_child_() {
    let expected = ArenaOuter::<Global> {
        child: ArenaChild { nums: vec![1u64] },
        items: vec![ArenaChild {
            nums: vec![2u64, 3u64],
        }],
    };
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = expected.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArenaOuter<Global>>(&mut encoder)
    };

    let old_parser = ArenaOuter::<Global>::denco_decoder(&json.message);
    let old_decoder = JsonDecoder::new(old_parser, json);
    let old_decoded = decode_1byte_::<_, ArenaOuter<Global>>(old_decoder, &bytes)
        .expect("旧入口嵌套解码不应失败");
    assert_eq!(
        old_decoded.child.nums.as_slice(),
        expected.child.nums.as_slice()
    );
    assert_eq!(old_decoded.items.len(), expected.items.len());
    assert_eq!(
        old_decoded.items[0usize].nums.as_slice(),
        expected.items[0usize].nums.as_slice()
    );

    let arena = Bump::new();
    let parser = ArenaOuter::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, ArenaOuter<&Bump>>(decoder, &bytes).expect("新入口嵌套解码不应失败");
    assert_eq!(
        decoded.child.nums.as_slice(),
        expected.child.nums.as_slice()
    );
    assert_eq!(decoded.items.len(), expected.items.len());
    assert_eq!(
        decoded.items[0usize].nums.as_slice(),
        expected.items[0usize].nums.as_slice()
    );
    assert!(arena.allocated_bytes() > 0usize);
}

/// 验证 `#[denco(decoder = "parse")]` 时新入口名为 `parse_in`。
/// Verify the new entry is named `parse_in` when `#[denco(decoder = "parse")]` is set.
///
/// - 目标 / Goal：入口改名同时作用于旧/新入口（`parse` / `parse_in`），新入口仍
///   走 provider 分配。
///   / Renaming applies to both entries (`parse` / `parse_in`) and the new one still
///   allocates through the provider.
/// - 手段 / Method：`Global` 值 JSON 编码；分别用 `RenamedAlloc::<&Bump>::parse_in`
///   与旧入口 `RenamedAlloc::<Global>::parse` 解码并比较 `nums`。
///   / JSON-encode a `Global` value; decode via `RenamedAlloc::<&Bump>::parse_in`
///   and the old entry `RenamedAlloc::<Global>::parse`, comparing `nums`.
/// - 判定 / Criteria：两条路径的 `nums` 与期望值一致；arena 有分配。
///   / `nums` matches the expectation on both paths and the arena has allocations.
#[test]
fn decoder_in_renamed_entry_() {
    let expected = RenamedAlloc::<Global> {
        nums: vec![5u64, 6u64],
    };
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = expected.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, RenamedAlloc<Global>>(&mut encoder)
    };

    let old_parser = RenamedAlloc::<Global>::parse(&json.message);
    let old_decoder = JsonDecoder::new(old_parser, json);
    let old_decoded = decode_1byte_::<_, RenamedAlloc<Global>>(old_decoder, &bytes)
        .expect("旧入口改名方法解码不应失败");
    assert_eq!(old_decoded.nums.as_slice(), expected.nums.as_slice());

    let arena = Bump::new();
    let parser = RenamedAlloc::<&Bump>::parse_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, RenamedAlloc<&Bump>>(decoder, &bytes)
        .expect("新入口改名方法解码不应失败");
    assert_eq!(decoded.nums.as_slice(), expected.nums.as_slice());
    assert!(arena.allocated_bytes() > 0usize);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 单容器隔离：逐个证明确切类型的分配进入传入 arena
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 单独覆盖 Bytes leaf 的 `Vec<u8, A>`。
#[derive(Encode, Decode)]
struct ArenaBytes<A: Allocator> {
    bytes: Vec<u8, A>,
}

/// 单独覆盖序列 `Vec<u64, A>`。
#[derive(Encode, Decode)]
struct ArenaSeq<A: Allocator> {
    nums: Vec<u64, A>,
}

/// 单独覆盖 owned 切片 `Box<[u32], A>`。
#[derive(Encode, Decode)]
struct ArenaBoxed<A: Allocator> {
    boxed: Box<[u32], A>,
}

/// 单独覆盖 `abs_str::String<A>`。
#[derive(Encode, Decode)]
struct ArenaStr<A: Allocator> {
    title: abs_str::String<A>,
}

/// 单独覆盖 `Option<Vec<u64, A>>`。
#[derive(Encode, Decode)]
struct ArenaOptSeq<A: Allocator> {
    maybe: Option<Vec<u64, A>>,
}

/// 宏：用 `Global` 值编码后经 `&'a Bump` 新入口解码，断言 arena 有分配。
///
/// 每个容器类型用独立 `Bump`，避免共享 chunk 的剩余空间掩盖「该容器的分配是否
/// 进入 arena」。
macro_rules! check_arena_alloc_ {
    ($global_ty:ty, $arena_ty:ty, $value:expr) => {{
        let json = JsonFormatConfig::compact_default();
        let value: $global_ty = $value;
        let bytes = {
            let generator = value.denco_encoder(&json.message);
            let mut encoder = JsonEncoder::new(generator, json);
            encode_1byte_::<_, $global_ty>(&mut encoder)
        };
        let arena = Bump::new();
        assert_eq!(arena.allocated_bytes(), 0usize);
        let parser = <$arena_ty>::denco_decoder_in(&arena, &json.message);
        let decoder = JsonDecoder::new(parser, json);
        let _decoded = decode_1byte_::<_, $arena_ty>(decoder, &bytes).expect("arena 解码不应失败");
        assert!(
            arena.allocated_bytes() > 0usize,
            "容器解码分配必须进入传入的 arena"
        );
    }};
}

/// 验证每种容器形态的分配都确实落进传入 arena（逐类型隔离）。
/// Verify each container shape's allocations really land in the given arena.
///
/// - 目标 / Goal：把 `Vec<u8, A>`（Bytes）、`Vec<u64, A>`（序列）、
///   `Box<[u32], A>`（owned 切片）、`abs_str::String<A>`、`Option<Vec<u64, A>>`
///   分别放进只有 1 个字段的类型里，逐个证明其解码分配进入 `&'a Bump`；若某个
///   容器仍走 `Global`，对应 fresh arena 的 `allocated_bytes()` 会保持 0 而失败。
///   / Put the Bytes `Vec<u8, A>`, sequence `Vec<u64, A>`, owned slice
///   `Box<[u32], A>`, `abs_str::String<A>` and `Option<Vec<u64, A>>` each in a
///   single-field type and prove per type that its decode allocations enter the
///   `&'a Bump`; if a container still used `Global`, that fresh arena's
///   `allocated_bytes()` would stay 0 and the check would fail.
/// - 手段 / Method：每个类型用 `Global` 值 JSON 1 字节编码，再在**新建**的 `Bump`
///   上经 `denco_decoder_in` 1 字节解码。
///   / Encode a `Global` value for each type with JSON 1-byte windows, then decode
///   through `denco_decoder_in` with 1-byte windows on a **fresh** `Bump`.
/// - 判定 / Criteria：每个 fresh arena 的 `allocated_bytes()` 都由 0 变为正数。
///   / Every fresh arena's `allocated_bytes()` goes from 0 to a positive value.
#[test]
fn decoder_in_per_container_arena_() {
    check_arena_alloc_!(
        ArenaBytes<Global>,
        ArenaBytes<&Bump>,
        ArenaBytes {
            bytes: vec![1u8, 2u8],
        }
    );
    check_arena_alloc_!(
        ArenaSeq<Global>,
        ArenaSeq<&Bump>,
        ArenaSeq {
            nums: vec![3u64, 4u64],
        }
    );
    check_arena_alloc_!(
        ArenaBoxed<Global>,
        ArenaBoxed<&Bump>,
        ArenaBoxed {
            boxed: vec![5u32, 6u32].into(),
        }
    );
    check_arena_alloc_!(
        ArenaStr<Global>,
        ArenaStr<&Bump>,
        ArenaStr {
            title: AbsString::from_str_in("str-in-arena", Global),
        }
    );
    check_arena_alloc_!(
        ArenaOptSeq<Global>,
        ArenaOptSeq<&Bump>,
        ArenaOptSeq {
            maybe: Some(vec![7u64, 8u64]),
        }
    );
}
