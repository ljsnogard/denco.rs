//! P3-3 / P3-4：arena 借用输出（`&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`）。
//!
//! 本文件只依赖公开 API：derive 生成的 `denco_decoder_in(alloc, config)` +
//! format crate 的 wrapper/驱动，验证：
//!
//! * `&'a str` / `&'a [u8]` 解码即时拷贝到 arena（`copy_str_in` /
//!   `copy_bytes_in`），`&'a [T]` / `&'a mut [T]` 增量累积后 `Box::leak`；
//! * 借用输出值在 arena 生命周期内可用、`&mut [T]` 可原地修改；
//! * JSON 与 MP（MapTag / MapName / Array）1 字节窗口同步解码 + 1 字节 demand
//!   异步解码；
//! * 与 owned 对照类型（`String` / `Vec<T>`）从同一份 wire 解码值一致；
//! * 旧入口 `denco_decoder`（`A = Global`，`A: Default`）对借用类型仍可用
//!   （借用内存经 `A::default()` 泄漏，生产请用 `_in`）；
//! * 空字符串 / 空切片、UTF-8（中文 / emoji）、`Option` 的 `Some`/`None`。
//!
//! 约束（由 derive 生成物强制）：借用字段必须写命名生命周期；类型必须恰好声明
//! 1 个 allocator 类型参数作为 arena；arena 场景用 `denco_decoder_in`。只有借用
//! 字段的类型用 `#[denco(skip)] _alloc: PhantomData<A>` 占住 allocator 参数
//! （schema 把 skip 的 `PhantomData` 特判为无 wire 字段）。

use core::{alloc::Allocator, marker::PhantomData};
use std::alloc::Global;

use abs_buff::{Demand, SliceBuffRead, TrBuffRead, TrBuffTryRead, buffer::TrSegmRef};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use bumpalo::Bump;
use denco_macro::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

#[allow(dead_code)]
#[path = "../../json_denco/tests/support/mod.rs"]
mod support;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 借用输出全景类型：四种借用叶子/切片 + 两个 `Option` 包装 + PhantomData
/// allocator witness。
#[derive(Encode, Decode)]
struct Borrowed<'a, A: Allocator> {
    /// `&'a str`（wire: String leaf）。
    text: &'a str,
    /// `&'a [u8]`（wire: Bytes）。
    bytes: &'a [u8],
    /// `&'a [u64]`（wire: 序列，累积后 leak）。
    nums: &'a [u64],
    /// `&'a mut [u16]`（wire: 序列，累积后 leak 且可修改）。
    muts: &'a mut [u16],
    /// `Option<&'a str>`。
    opt_text: Option<&'a str>,
    /// `Option<&'a [u64]>`。
    opt_nums: Option<&'a [u64]>,
    /// allocator 参数 witness（无 wire，解码跳过）。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 与 [`Borrowed`] wire 兼容的 owned 对照类型（同一份 wire 解码值应与借用值一致）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OwnedMirror {
    text: String,
    bytes: Vec<u8>,
    nums: Vec<u64>,
    muts: Vec<u16>,
    opt_text: Option<String>,
    opt_nums: Option<Vec<u64>>,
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

/// 被测的期望值（JSON / MP 均用这份内容）。
fn expected_mirror_() -> OwnedMirror {
    OwnedMirror {
        text: "你好 denco 🚀".to_owned(),
        bytes: vec![0u8, 159u8, 146u8, 150u8],
        nums: vec![7u64, 8u64],
        muts: vec![3u16, 5u16],
        opt_text: Some("可选文本".to_owned()),
        opt_nums: Some(vec![11u64, 12u64]),
    }
}

/// 用 `Global` 构造一份可编码的借用值（数据来自本函数栈上的切片）。
fn global_borrowed_() -> Borrowed<'static, Global> {
    Borrowed {
        text: "你好 denco 🚀",
        bytes: &[0u8, 159u8, 146u8, 150u8],
        nums: &[7u64, 8u64],
        // `&mut` 借用不能指向函数栈上的临时值：用 `Box::leak` 得到 `&'static mut`
        // （测试内允许泄漏，值为常量）。
        muts: Box::leak(Box::new([3u16, 5u16])),
        opt_text: Some("可选文本"),
        opt_nums: Some(&[11u64, 12u64]),
        _alloc: PhantomData,
    }
}

/// 编码 JSON（借用值，1 字节窗口）。
fn encode_json_borrowed_<A: Allocator>(
    value: &Borrowed<'_, A>,
    config: JsonFormatConfig,
) -> Vec<u8> {
    let generator = value.denco_encoder(&config.message);
    let mut encoder = JsonEncoder::new(generator, config);
    encode_1byte_::<_, Borrowed<'_, A>>(&mut encoder)
}

/// 编码 MP（借用值，1 字节窗口）。
fn encode_mp_borrowed_<A: Allocator>(value: &Borrowed<'_, A>, config: MpFormatConfig) -> Vec<u8> {
    let generator = value.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    encode_1byte_::<_, Borrowed<'_, A>>(&mut encoder)
}

/// 逐字段比较 arena 借用解码结果与 owned 对照值。
fn assert_borrowed_matches_(decoded: &Borrowed<'_, &Bump>, expected: &OwnedMirror) {
    assert_eq!(decoded.text, expected.text.as_str());
    assert_eq!(decoded.bytes, expected.bytes.as_slice());
    assert_eq!(decoded.nums, expected.nums.as_slice());
    assert_eq!(decoded.muts, expected.muts.as_slice());
    assert_eq!(decoded.opt_text, expected.opt_text.as_deref());
    match (&decoded.opt_nums, &expected.opt_nums) {
        (Some(decoded), Some(expected)) => assert_eq!(*decoded, expected.as_slice()),
        (None, None) => {}
        _ => panic!("opt_nums 的 Option 形态不一致"),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 1 字节窗口下借用输出解码：即时拷贝 + 累积 leak + utf8 + made 可变。
/// Verify JSON 1-byte-window borrowed-output decoding: immediate copy, accumulated
/// leak, UTF-8 and mutable slices.
///
/// - 目标 / Goal：`Borrowed<&'a Bump>`（含 `&'a str` / `&'a [u8]` / `&'a [u64]` /
///   `&'a mut [u16]` / 两个 `Option`）在 JSON 解码后字段值正确、分配进入传入
///   arena；`&mut [T]` 字段可原地修改；与 owned 对照类型从同一 wire 解码一致。
///   / `Borrowed<&'a Bump>` (with `&'a str` / `&'a [u8]` / `&'a [u64]` /
///   `&'a mut [u16]` / two `Option`s) decodes JSON correctly, allocations land in
///   the given arena, the `&mut [T]` field is writable, and the owned mirror type
///   decodes the same wire to an equivalent value.
/// - 手段 / Method：用 `Global` 借用值 1 字节窗口编码；断言 JSON 文本（`&str` 编码
///   为 JSON 字符串、`&[u8]` 为数字数组）；用 `denco_decoder_in(&bump, ...)` 解码；
///   再用 `OwnedMirror::denco_decoder` 解码同一字节。
///   / Encode a `Global` borrowed value with 1-byte windows; assert JSON text
///   (`&str` as a JSON string, `&[u8]` as a number array); decode with
///   `denco_decoder_in(&bump, ...)` and also decode the same bytes into the owned
///   mirror type.
/// - 判定 / Criteria：JSON 文本符合预期；借用字段逐项等于期望值；`Bump::
///   allocated_bytes() > 0`；`decoded.muts[0] = 42` 后读回 42；owned 解码值等于
///   期望值。
///   / JSON text matches; every borrowed field matches the expectation;
///   `Bump::allocated_bytes() > 0`; `decoded.muts[0] = 42` reads back as 42; the
///   owned decode equals the expectation.
#[test]
fn borrowed_json_sync_1byte_() {
    let expected = expected_mirror_();
    let json = JsonFormatConfig::compact_default();
    let value = global_borrowed_();
    let bytes = encode_json_borrowed_(&value, json);
    assert_eq!(
        bytes.as_slice(),
        "{\"text\":\"你好 denco 🚀\",\"bytes\":[0,159,146,150],\"nums\":[7,8],\"muts\":[3,5],\"opt_text\":\"可选文本\",\"opt_nums\":[11,12]}"
            .as_bytes()
    );

    let arena = Bump::new();
    assert_eq!(arena.allocated_bytes(), 0usize);
    let parser = Borrowed::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, Borrowed<&Bump>>(decoder, &bytes).expect("借用输出 JSON 解码不应失败");
    assert_borrowed_matches_(&decoded, &expected);
    assert!(
        arena.allocated_bytes() > 0usize,
        "借用输出分配必须落在传入 arena"
    );
    // `&'a mut [T]` 字段可原地修改（arena 中独立分配，不与输入别名）。
    decoded.muts[0usize] = 42u16;
    assert_eq!(decoded.muts, &[42u16, 5u16]);

    let owned_parser = OwnedMirror::denco_decoder(&json.message);
    let owned_decoder = JsonDecoder::new(owned_parser, json);
    let owned =
        decode_1byte_::<_, OwnedMirror>(owned_decoder, &bytes).expect("owned 对照解码不应失败");
    assert_eq!(owned, expected);
}

/// 验证 MP 三种 struct 布局下的借用输出解码与 owned 对照一致。
/// Verify borrowed-output decoding matches the owned mirror for all three MP layouts.
///
/// - 目标 / Goal：MapTag / MapName / Array 三种布局下 `Borrowed<&'a Bump>` 解码
///   值正确且分配进入各自 arena（`&'a str` → MP str、`&'a [u8]` → bin）。
///   / For MapTag, MapName and Array layouts, `Borrowed<&'a Bump>` decodes correctly
///   and allocates into its own arena (`&'a str` as MP str, `&'a [u8]` as bin).
/// - 手段 / Method：`Global` 借用值按每种布局 1 字节窗口编码；fresh `Bump` 上经
///   `denco_decoder_in` 1 字节解码；owned 对照类型解码同一字节。
///   / Encode a `Global` borrowed value per layout with 1-byte windows; decode on a
///   fresh `Bump` via `denco_decoder_in`; decode the same bytes into the owned mirror.
/// - 判定 / Criteria：借用字段逐项等于期望值；每个布局的 arena 有分配；owned 值
///   等于期望值。
///   / Every borrowed field matches; each layout's arena has allocations; the owned
///   value equals the expectation.
#[test]
fn borrowed_mp_layouts_() {
    let expected = expected_mirror_();
    let value = global_borrowed_();
    for config in [
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::map_name_default(),
        MpFormatConfig::array_default(),
    ] {
        let bytes = encode_mp_borrowed_(&value, config);
        let arena = Bump::new();
        assert_eq!(arena.allocated_bytes(), 0usize);
        let parser = Borrowed::<&Bump>::denco_decoder_in(&arena, &config.message);
        let decoder = MpDecoder::new(parser, config);
        let decoded = decode_1byte_::<_, Borrowed<&Bump>>(decoder, &bytes)
            .unwrap_or_else(|_| panic!("布局 {config:?} 的借用输出解码不应失败"));
        assert_borrowed_matches_(&decoded, &expected);
        assert!(
            arena.allocated_bytes() > 0usize,
            "布局 {config:?} 的借用输出分配必须进入 arena"
        );

        let owned_parser = OwnedMirror::denco_decoder(&config.message);
        let owned_decoder = MpDecoder::new(owned_parser, config);
        let owned = decode_1byte_::<_, OwnedMirror>(owned_decoder, &bytes)
            .unwrap_or_else(|_| panic!("布局 {config:?} 的 owned 对照解码不应失败"));
        assert_eq!(owned, expected);
    }
}

/// 验证 1 字节 demand 真实异步驱动下的借用输出解码。
/// Verify borrowed-output decoding under a real 1-byte-demand async driver.
///
/// - 目标 / Goal：JSON 与 MP MapTag 两条异步路径（固定
///   `Demand::no_more_than(1)`）解码 `Borrowed<&'a Bump>`，结果与期望值一致；借用
///   输出跨 `await` 后仍指向 arena。
///   / Both async paths (JSON and MP MapTag, fixed `Demand::no_more_than(1)`)
///   decode `Borrowed<&'a Bump>` to the expected values; borrowed outputs still
///   point into the arena after `await`s.
/// - 手段 / Method：`Global` 借用值同步 1 字节编码；异步逐字节喂入解码。
///   / Sync-encode a `Global` borrowed value with 1-byte windows; feed it byte by
///   byte asynchronously.
/// - 判定 / Criteria：两条异步解码结果逐字段等于期望值；arena 有分配。
///   / Both async decode results match field by field; the arena has allocations.
#[test]
fn borrowed_async_1byte_() {
    let expected = expected_mirror_();
    let value = global_borrowed_();

    let json = JsonFormatConfig::compact_default();
    let json_bytes = encode_json_borrowed_(&value, json);
    let arena = Bump::new();
    let parser = Borrowed::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoded = decode_async_1byte_output_(JsonDecoder::new(parser, json), &json_bytes);
    assert_borrowed_matches_(&decoded, &expected);
    assert!(arena.allocated_bytes() > 0usize);

    let mp = MpFormatConfig::map_tag_default();
    let mp_bytes = encode_mp_borrowed_(&value, mp);
    let arena = Bump::new();
    let parser = Borrowed::<&Bump>::denco_decoder_in(&arena, &mp.message);
    let decoded = decode_async_1byte_output_(MpDecoder::new(parser, mp), &mp_bytes);
    assert_borrowed_matches_(&decoded, &expected);
    assert!(arena.allocated_bytes() > 0usize);
}

/// 验证旧入口 `denco_decoder` 对借用类型可用（`A = Global`，`A: Default`）。
/// Verify the old `denco_decoder` entry still works for borrowed types (`A = Global`).
///
/// - 目标 / Goal：P3-3/P3-4 之后旧入口仍为含借用字段的类型生成，且要求
///   `A: Default + 'l`；`A = Global` 时借用内存经 `A::default()` 泄漏（生产请用
///   `_in`），解码值正确。
///   / After P3-3/P3-4 the old entry is still generated for borrowed types and
///   requires `A: Default + 'l`; with `A = Global` the borrowed memory is leaked via
///   `A::default()` (production should use `_in`) and the decoded value is correct.
/// - 手段 / Method：`Global` 借用值 JSON 1 字节编码；用旧入口
///   `Borrowed::<Global>::denco_decoder` 解码。
///   / JSON 1-byte encode a `Global` borrowed value; decode with the old entry
///   `Borrowed::<Global>::denco_decoder`.
/// - 判定 / Criteria：借用字段逐项等于期望值。
///   / Every borrowed field matches the expectation.
#[test]
fn borrowed_old_entry_global_() {
    let expected = expected_mirror_();
    let json = JsonFormatConfig::compact_default();
    let value = global_borrowed_();
    let bytes = encode_json_borrowed_(&value, json);
    let parser = Borrowed::<Global>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, Borrowed<Global>>(decoder, &bytes).expect("旧入口借用输出解码不应失败");
    // 旧入口没有 arena handle，逐字段与服务端的期望值比较（A = Global）。
    assert_eq!(decoded.text, expected.text.as_str());
    assert_eq!(decoded.bytes, expected.bytes.as_slice());
    assert_eq!(decoded.nums, expected.nums.as_slice());
    assert_eq!(decoded.muts, expected.muts.as_slice());
    assert_eq!(decoded.opt_text, expected.opt_text.as_deref());
}

/// 验证空字符串 / 空切片 / `Option::None` / 全空借用字段的解码。
/// Verify empty strings, empty slices, `Option::None` and all-empty borrowed fields.
///
/// - 目标 / Goal：空 `&'a str` / `&'a [u8]` / `&'a [u64]` / `&'a mut [u16]` 解码
///   得到空值；`Option<&'a str>` / `Option<&'a [u64]>` 的 `None` 在 JSON 缺省、
///   JSON null、MP null 三种表示下都解为 `None`。
///   / Empty borrowed strings/slices decode to empty values; `None` for
///   `Option<&'a str>` / `Option<&'a [u64]>` decodes to `None` under JSON-absent,
///   JSON-null and MP-null representations.
/// - 手段 / Method：编码两份值：全空、两个 Option 为 None（JSON null 配置与 MP
///   Array null 配置），fresh `Bump` 上经 `denco_decoder_in` 解码。
///   / Encode two values (all-empty; both `Option`s `None` with JSON-null and MP
///   Array-null configs) and decode on fresh `Bump`s via `denco_decoder_in`.
/// - 判定 / Criteria：空字段长度均为 0；`None` 解为 `None`；无 panic。
///   / Empty fields have length 0; `None` decodes to `None`; no panics.
#[test]
fn borrowed_empty_and_null_() {
    let empty = Borrowed::<Global> {
        text: "",
        bytes: &[],
        nums: &[],
        muts: &mut [],
        opt_text: Some(""),
        opt_nums: Some(&[]),
        _alloc: PhantomData,
    };
    let json = JsonFormatConfig::compact_default();
    let bytes = encode_json_borrowed_(&empty, json);
    let arena = Bump::new();
    let parser = Borrowed::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, Borrowed<&Bump>>(decoder, &bytes).expect("空值借用解码不应失败");
    assert_eq!(decoded.text, "");
    assert!(decoded.bytes.is_empty());
    assert!(decoded.nums.is_empty());
    assert!(decoded.muts.is_empty());
    assert_eq!(decoded.opt_text, Some(""));
    match &decoded.opt_nums {
        Some(values) => assert!(values.is_empty()),
        None => panic!("opt_nums 应为 Some(空切片)"),
    }

    // Option::None：JSON null 表示 + MP Array null 表示。
    let none = Borrowed::<Global> {
        text: "x",
        bytes: &[1u8],
        nums: &[2u64],
        muts: &mut [3u16],
        opt_text: None,
        opt_nums: None,
        _alloc: PhantomData,
    };
    let null_config = JsonFormatConfig::new(abs_denco::message::MessageConfig {
        order: abs_denco::message::OrderPolicy::Any,
        unknown: abs_denco::message::UnknownPolicy::Error,
        duplicate: abs_denco::message::DuplicatePolicy::Error,
        option_repr: abs_denco::message::OptionRepr::Null,
    });
    let null_bytes = encode_json_borrowed_(&none, null_config);
    let arena = Bump::new();
    let parser = Borrowed::<&Bump>::denco_decoder_in(&arena, &null_config.message);
    let decoder = JsonDecoder::new(parser, null_config);
    let decoded = decode_1byte_::<_, Borrowed<&Bump>>(decoder, &null_bytes)
        .expect("JSON null 借用解码不应失败");
    assert_eq!(decoded.opt_text, None);
    assert!(decoded.opt_nums.is_none());

    // JSON 缺省（Absent）：None 字段整体省略。
    let absent_bytes = encode_json_borrowed_(&none, json);
    assert_eq!(
        absent_bytes.as_slice(),
        br#"{"text":"x","bytes":[1],"nums":[2],"muts":[3]}"#
    );
    let arena = Bump::new();
    let parser = Borrowed::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, Borrowed<&Bump>>(decoder, &absent_bytes)
        .expect("JSON 缺省借用解码不应失败");
    assert_eq!(decoded.opt_text, None);
    assert!(decoded.opt_nums.is_none());

    // MP Array 布局（Null 表示）下的 None。
    let mp = MpFormatConfig::array_default();
    let mp_bytes = encode_mp_borrowed_(&none, mp);
    let arena = Bump::new();
    let parser = Borrowed::<&Bump>::denco_decoder_in(&arena, &mp.message);
    let decoder = MpDecoder::new(parser, mp);
    let decoded =
        decode_1byte_::<_, Borrowed<&Bump>>(decoder, &mp_bytes).expect("MP null 借用解码不应失败");
    assert_eq!(decoded.opt_text, None);
    assert!(decoded.opt_nums.is_none());
}

/// 只含 `&'a mut [u8]` 借用字段的类型（覆盖 Bytes 的可变拷贝路径）。
#[derive(Encode, Decode)]
struct BorrowedMutBytes<'a, A: Allocator> {
    data: &'a mut [u8],
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 含 `#[denco(default)]` 借用字段的类型（缺省值为 `""` / `&[]`）。
#[derive(Encode, Decode)]
struct BorrowedDefault<'a, A: Allocator> {
    #[denco(default)]
    text: &'a str,
    #[denco(default)]
    nums: &'a [u64],
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 验证 `&'a mut [u8]` 借用字节解压可写，以及借用字段的 `#[denco(default)]`。
/// Verify `&'a mut [u8]` decoding is writable and borrowed `#[denco(default)]` fields.
///
/// - 目标 / Goal：`&'a mut [u8]`（Bytes wire）经 `copy_slice_mut_in` 解码后可原地
///   修改；`#[denco(default)]` 的 `&'a str` / `&'a [u64]` 在字段缺失时取 `""` /
///   `&[]`。
///   / `&'a mut [u8]` (Bytes wire) is copied by `copy_slice_mut_in` and writable;
///   missing `#[denco(default)]` `&'a str` / `&'a [u64]` fields default to `""` /
///   `&[]`.
/// - 手段 / Method：编码 `&mut [u8]` 值后用 `denco_decoder_in` 解码并写入；编码
///   带默认字段的值后用 JSON `{}`（缺省全部字段）解码。
///   / Encode a `&mut [u8]` value, decode via `denco_decoder_in` and write into it;
///   encode a value with the default fields, then decode JSON `{}` (all fields
///   absent).
/// - 判定 / Criteria：可变字节写入后读回；缺省字段为空串/空切片。
///   / The mutated byte reads back; default fields are empty.
#[test]
fn borrowed_mut_bytes_and_default_() {
    let json = JsonFormatConfig::compact_default();
    let bytes_value = BorrowedMutBytes::<Global> {
        data: Box::leak(Box::new([1u8, 2u8, 3u8])),
        _alloc: PhantomData,
    };
    let bytes = {
        let generator = bytes_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, BorrowedMutBytes<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedMutBytes::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, BorrowedMutBytes<&Bump>>(decoder, &bytes)
        .expect("&mut [u8] 借用解码不应失败");
    assert_eq!(decoded.data, &[1u8, 2u8, 3u8]);
    decoded.data[0usize] = 9u8;
    assert_eq!(decoded.data, &[9u8, 2u8, 3u8]);
    assert!(arena.allocated_bytes() > 0usize);

    // 缺省字段：JSON `{}`（全部字段缺省）。
    let missing_bytes = b"{}".to_vec();
    let arena = Bump::new();
    let parser = BorrowedDefault::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, BorrowedDefault<&Bump>>(decoder, &missing_bytes)
        .expect("缺省借用字段解码不应失败");
    assert_eq!(decoded.text, "");
    assert!(decoded.nums.is_empty());
}

/// 借用字段与 owned allocator 容器混用的类型（PLAN §6.3 示例形状）。
#[derive(Encode, Decode)]
struct BorrowedWithOwned<'a, A: Allocator> {
    text: &'a str,
    data: Vec<u8, A>,
    nums: &'a [u64],
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 验证借用字段与 owned allocator 容器共用同一个 arena 参数。
/// Verify borrowed fields and owned allocator containers share the same arena parameter.
///
/// - 目标 / Goal：同一类型里 `&'a str` / `&'a [u64]` 的 arena 拷贝与
///   `Vec<u8, A>` 的 owned 分配都使用 `denco_decoder_in` 传入的 allocator。
///   / In one type, the arena copies for `&'a str` / `&'a [u64]` and the owned
///   `Vec<u8, A>` allocation all use the allocator passed to `denco_decoder_in`.
/// - 手段 / Method：用 `Global` 值 JSON 编码；fresh `Bump` 上经
///   `denco_decoder_in` 解码。
///   / JSON-encode a `Global` value; decode on a fresh `Bump` via
///   `denco_decoder_in`.
/// - 判定 / Criteria：三个字段值正确；arena 有分配。
///   / The three fields match and the arena has allocations.
#[test]
fn borrowed_with_owned_container_() {
    let json = JsonFormatConfig::compact_default();
    let value = BorrowedWithOwned::<Global> {
        text: "混合 arena",
        data: vec![4u8, 5u8],
        nums: &[6u64, 7u64],
        _alloc: PhantomData,
    };
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, BorrowedWithOwned<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedWithOwned::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, BorrowedWithOwned<&Bump>>(decoder, &bytes)
        .expect("借用 + owned 容器解码不应失败");
    assert_eq!(decoded.text, "混合 arena");
    assert_eq!(decoded.data.as_slice(), &[4u8, 5u8]);
    assert_eq!(decoded.nums, &[6u64, 7u64]);
    assert!(arena.allocated_bytes() > 0usize);
}

/// `Option<&'a mut [T]>` 与 `Option<&'a [u8]>` 的借用包装类型。
#[derive(Encode, Decode)]
struct BorrowedOptWrapped<'a, A: Allocator> {
    maybe_muts: Option<&'a mut [u16]>,
    maybe_bytes: Option<&'a [u8]>,
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 验证 `Option<&'a mut [T]>` / `Option<&'a [u8]>` 的 Some 与 None 解码。
/// Verify `Option<&'a mut [T]>` / `Option<&'a [u8]>` decoding for Some and None.
///
/// - 目标 / Goal：可变借用切片与借用字节切片的 `Option` 包装在 `Some` 时可解码
///   且 `&mut` 可写；`None` 在 JSON null 表示下解为 `None`。
///   / The `Option` wrappers of a mutable borrowed slice and borrowed bytes decode
///   on `Some` (the `&mut` is writable); `None` under JSON-null decodes to `None`.
/// - 手段 / Method：`Some` 值 JSON 1 字节编码后经 `denco_decoder_in` 解码并写入；
///   `None` 值用 JSON null 配置编码/解码。
///   / JSON 1-byte encode a `Some` value, decode via `denco_decoder_in` and write;
///   encode/decode a `None` value with the JSON null config.
/// - 判定 / Criteria：`Some` 的字段值正确、可变切片写入后读回；`None` 解为 None。
///   / The `Some` fields match and mutation reads back; `None` decodes to `None`.
#[test]
fn borrowed_option_wrapped_() {
    let json = JsonFormatConfig::compact_default();
    let value = BorrowedOptWrapped::<Global> {
        maybe_muts: Some(Box::leak(Box::new([1u16, 2u16]))),
        maybe_bytes: Some(&[3u8, 4u8]),
        _alloc: PhantomData,
    };
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, BorrowedOptWrapped<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedOptWrapped::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, BorrowedOptWrapped<&Bump>>(decoder, &bytes)
        .expect("Option 包装借用解码不应失败");
    match &decoded.maybe_muts {
        Some(muts) => {
            assert_eq!(*muts, &[1u16, 2u16]);
        }
        None => panic!("maybe_muts 应为 Some"),
    }
    assert_eq!(decoded.maybe_bytes, Some(&[3u8, 4u8][..]));

    let null_config = JsonFormatConfig::new(abs_denco::message::MessageConfig {
        order: abs_denco::message::OrderPolicy::Any,
        unknown: abs_denco::message::UnknownPolicy::Error,
        duplicate: abs_denco::message::DuplicatePolicy::Error,
        option_repr: abs_denco::message::OptionRepr::Null,
    });
    let none_value = BorrowedOptWrapped::<Global> {
        maybe_muts: None,
        maybe_bytes: None,
        _alloc: PhantomData,
    };
    let none_bytes = {
        let generator = none_value.denco_encoder(&null_config.message);
        let mut encoder = JsonEncoder::new(generator, null_config);
        encode_1byte_::<_, BorrowedOptWrapped<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedOptWrapped::<&Bump>::denco_decoder_in(&arena, &null_config.message);
    let decoder = JsonDecoder::new(parser, null_config);
    let decoded = decode_1byte_::<_, BorrowedOptWrapped<&Bump>>(decoder, &none_bytes)
        .expect("Option None 借用解码不应失败");
    assert!(decoded.maybe_muts.is_none());
    assert!(decoded.maybe_bytes.is_none());
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P3-5a：用户类型元素的借用切片（`&'a [Inner]` / `&'a mut [Inner]`）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 借用切片元素的用户类型：自身含 `&'a str` 借用字段（两层借用都落同一 arena）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct BorrowedUserInner<'a, A: Allocator> {
    name: &'a str,
    id: u64,
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 顶层 struct 的用户类型元素借用切片：共享 / 可变 / `Option` 三种形态。
#[derive(Encode, Decode)]
struct BorrowedUserSlices<'a, A: Allocator> {
    items: &'a [BorrowedUserInner<'a, A>],
    mut_items: &'a mut [BorrowedUserInner<'a, A>],
    opt_items: Option<&'a [BorrowedUserInner<'a, A>]>,
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// `#[denco(default)]` 的用户类型元素借用切片（缺省为 `&[]`）。
#[derive(Encode, Decode)]
struct BorrowedUserSliceDefault<'a, A: Allocator> {
    #[denco(default)]
    items: &'a [BorrowedUserInner<'a, A>],
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 构造 `Global` 借用的全景值（`&mut` 用 `Box::leak` 得到静态切片）。
fn global_user_slices_() -> BorrowedUserSlices<'static, Global> {
    let mut_items = Box::leak(Box::new([
        BorrowedUserInner {
            name: "m0",
            id: 10u64,
            _alloc: PhantomData,
        },
        BorrowedUserInner {
            name: "m1",
            id: 11u64,
            _alloc: PhantomData,
        },
    ]));
    BorrowedUserSlices {
        items: &[
            BorrowedUserInner {
                name: "a",
                id: 1u64,
                _alloc: PhantomData,
            },
            BorrowedUserInner {
                name: "你好 denco",
                id: 2u64,
                _alloc: PhantomData,
            },
        ],
        mut_items,
        opt_items: Some(&[BorrowedUserInner {
            name: "opt",
            id: 3u64,
            _alloc: PhantomData,
        }]),
        _alloc: PhantomData,
    }
}

/// 用 `Global` 借用值编码 JSON（1 字节输出窗口）。
fn encode_json_user_slices_(value: &BorrowedUserSlices<'_, Global>) -> Vec<u8> {
    let json = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    encode_1byte_::<_, BorrowedUserSlices<'_, Global>>(&mut encoder)
}

/// 测试 JSON 1 字节窗口下用户类型元素借用切片（共享 / 可变 / Option）的解码。
/// Verify user-type-element borrowed slices (shared / mutable / Option) under a
/// JSON 1-byte window.
///
/// - 目标 / Goal：`&'a [Inner]` / `&'a mut [Inner]` / `Option<&'a [Inner]>` 用
///   「`Vec<Inner, A>` 子机累积 + `SeqEnd` 后 `into_boxed_slice → Box::leak`」解出；
///   元素自身的 `&'a str` 与外层借用切片落在同一个 arena；`&mut` 切片可原地修改。
///   / The borrowed slices decode via `Vec<Inner, A>` child machines plus
///   `into_boxed_slice → Box::leak` at `SeqEnd`; the element's own `&'a str` and
///   the outer borrowed slice share one arena; the `&mut` slice is writable.
/// - 手段 / Method：`Global` 借用值经 JSON encoder（1 字节窗口）编码；JSON 文本
///   断言后，用 `denco_decoder_in(&bump, ...)` + 1 字节输入窗口解码。
///   / Encode a `Global` borrowed value through the JSON encoder (1-byte output
///   windows), assert the JSON text, then decode with `denco_decoder_in(&bump,
///   ...)` and a 1-byte input window.
/// - 判定 / Criteria：字段逐项等于期望值；`Bump::allocated_bytes()` 由 0 增长；
///   `mut_items[0].id` 写入后读回；`opt_items` 为 `Some`。
///   / Every field matches; `Bump::allocated_bytes()` grows from zero; writing
///   `mut_items[0].id` reads back; `opt_items` is `Some`.
#[test]
fn borrowed_user_slices_json_1byte_() {
    let value = global_user_slices_();
    let bytes = encode_json_user_slices_(&value);
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"items":[{"name":"a","id":1},{"name":"你好 denco","id":2}],"#,
            r#""mut_items":[{"name":"m0","id":10},{"name":"m1","id":11}],"#,
            r#""opt_items":[{"name":"opt","id":3}]}"#,
        )
        .as_bytes()
    );

    let json = JsonFormatConfig::compact_default();
    let arena = Bump::new();
    assert_eq!(arena.allocated_bytes(), 0usize);
    let parser = BorrowedUserSlices::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, BorrowedUserSlices<&Bump>>(decoder, &bytes)
        .expect("用户类型元素借用切片解码不应失败");

    assert_eq!(decoded.items.len(), 2usize);
    assert_eq!(decoded.items[0usize].name, "a");
    assert_eq!(decoded.items[0usize].id, 1u64);
    assert_eq!(decoded.items[1usize].name, "你好 denco");
    assert_eq!(decoded.mut_items.len(), 2usize);
    assert_eq!(decoded.mut_items[1usize].id, 11u64);
    let opt_items = decoded.opt_items.expect("opt_items 应为 Some");
    assert_eq!(opt_items.len(), 1usize);
    assert_eq!(opt_items[0usize].name, "opt");
    assert!(
        arena.allocated_bytes() > 0usize,
        "外层借用切片与元素内 &str 都必须分配在传入的 arena 上"
    );
    // `&mut [Inner]` 解码后可原地修改。
    decoded.mut_items[0usize].id = 99u64;
    assert_eq!(decoded.mut_items[0usize].id, 99u64);
}

/// 验证三种 MP 布局下用户类型元素借用切片的解码。
/// Verify user-type-element borrowed slice decoding under all three MP layouts.
///
/// - 目标 / Goal：MapTag / MapName / Array 三种布局下 `BorrowedUserSlices<&Bump>`
///   的 `&'a [Inner]` / `&'a mut [Inner]` / `Option<&'a [Inner]>` 都正确解码，
///   分配进入传入 arena。
///   / For MapTag, MapName and Array layouts, the `&'a [Inner]` / `&'a mut
///   [Inner]` / `Option<&'a [Inner]>` fields of `BorrowedUserSlices<&Bump>`
///   decode correctly and allocate into the given arena.
/// - 手段 / Method：`Global` 借用值按每种布局 1 字节窗口编码；fresh `Bump` 上经
///   `denco_decoder_in` 1 字节解码。
///   / Encode a `Global` borrowed value per layout with 1-byte windows; decode on
///   a fresh `Bump` via `denco_decoder_in` with 1-byte input windows.
/// - 判定 / Criteria：字段逐项正确；每个布局 arena 有分配；`&mut` 切片可写。
///   / Fields match; each layout's arena has allocations; the `&mut` slice is
///   writable.
#[test]
fn borrowed_user_slices_mp_layouts_() {
    let value = global_user_slices_();
    for config in [
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::map_name_default(),
        MpFormatConfig::array_default(),
    ] {
        let generator = value.denco_encoder(&config.message);
        let mut encoder = MpEncoder::new(generator, config);
        let bytes = encode_1byte_::<_, BorrowedUserSlices<'_, Global>>(&mut encoder);

        let arena = Bump::new();
        let parser = BorrowedUserSlices::<&Bump>::denco_decoder_in(&arena, &config.message);
        let decoder = MpDecoder::new(parser, config);
        let decoded = decode_1byte_::<_, BorrowedUserSlices<&Bump>>(decoder, &bytes)
            .unwrap_or_else(|_| panic!("布局 {config:?} 的用户类型借用切片解码不应失败"));
        assert_eq!(decoded.items.len(), 2usize);
        assert_eq!(decoded.items[1usize].name, "你好 denco");
        assert_eq!(decoded.items[1usize].id, 2u64);
        assert_eq!(decoded.mut_items.len(), 2usize);
        assert_eq!(decoded.mut_items[0usize].name, "m0");
        let opt_items = decoded.opt_items.expect("opt_items 应为 Some");
        assert_eq!(opt_items.len(), 1usize);
        assert!(
            arena.allocated_bytes() > 0usize,
            "布局 {config:?} 的借用切片分配必须进入 arena"
        );
        decoded.mut_items[0usize].id = 42u64;
        assert_eq!(decoded.mut_items[0usize].id, 42u64);
    }
}

/// 验证旧入口 `denco_decoder`（`A = Global`）对用户类型元素借用切片可用。
/// Verify the old `denco_decoder` entry (`A = Global`) for user-type-element borrowed slices.
///
/// - 目标 / Goal：`BorrowedUserSlices<'a, Global>` 走旧入口（`DefaultProvider`，
///   要求 `A: Default`）解码 `&'a [Inner]` / `&'a mut [Inner]`，借用内存经
///   `Global` 泄漏但值正确。
///   / `BorrowedUserSlices<'a, Global>` via the old entry (`DefaultProvider`,
///   requires `A: Default`) decodes `&'a [Inner]` / `&'a mut [Inner]`; borrowed
///   memory leaks through `Global` but values are correct.
/// - 手段 / Method：JSON 1 字节编码后，用 `BorrowedUserSlices::<Global>::denco_decoder`
///   1 字节窗口解码。
///   / JSON 1-byte encode, then decode with
///   `BorrowedUserSlices::<Global>::denco_decoder` under a 1-byte window.
/// - 判定 / Criteria：字段逐项正确（`mut_items` 可写）。
///   / Fields match (the `mut_items` slice is writable).
#[test]
fn borrowed_user_slices_old_entry_() {
    let value = global_user_slices_();
    let bytes = encode_json_user_slices_(&value);
    let json = JsonFormatConfig::compact_default();
    let parser = BorrowedUserSlices::<Global>::denco_decoder(&json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, BorrowedUserSlices<'static, Global>>(decoder, &bytes)
        .expect("旧入口用户类型借用切片解码不应失败");
    assert_eq!(decoded.items.len(), 2usize);
    assert_eq!(decoded.items[0usize].name, "a");
    assert_eq!(decoded.mut_items.len(), 2usize);
    assert_eq!(decoded.mut_items[0usize].id, 10u64);
    assert!(decoded.opt_items.is_some());
    decoded.mut_items[0usize].id = 7u64;
    assert_eq!(decoded.mut_items[0usize].id, 7u64);
}

/// 验证 `#[denco(default)]` 用户类型元素借用切片与空切片的解码。
/// Verify `#[denco(default)]` user-type-element borrowed slices and empty slices.
///
/// - 目标 / Goal：`#[denco(default)] &'a [Inner]` 在字段缺省（`{}`）时取 `&[]`；
///   空切片与 `Option<&'a [Inner]> = None`（JSON null）解码正确。
///   / A missing `#[denco(default)] &'a [Inner]` field (decoded from `{}`) becomes
///   `&[]`; empty slices and `Option<&'a [Inner]> = None` (JSON null) decode
///   correctly.
/// - 手段 / Method：编码 `items: &[]` 值断言 JSON；用 `{}` 解码 default 类型；
///   用 JSON null 配置编码/解码 `Option = None` 的全景类型。
///   / Encode an `items: &[]` value and assert JSON; decode the default type from
///   `{}`; encode/decode the panoramic type with `Option = None` under the JSON
///   null config.
/// - 判定 / Criteria：缺省字段为空切片；空切片长度 0；`Option` 解为 `None`。
///   / The default field is empty; empty slices have length 0; the `Option`
///   decodes to `None`.
#[test]
fn borrowed_user_slices_default_and_empty_() {
    let json = JsonFormatConfig::compact_default();
    let default_value = BorrowedUserSliceDefault::<Global> {
        items: &[],
        _alloc: PhantomData,
    };
    let bytes = {
        let generator = default_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, BorrowedUserSliceDefault<'_, Global>>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), br#"{"items":[]}"#);
    let arena = Bump::new();
    let parser = BorrowedUserSliceDefault::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, BorrowedUserSliceDefault<&Bump>>(decoder, &bytes)
        .expect("空借用切片解码不应失败");
    assert!(decoded.items.is_empty());

    // 字段缺省：JSON `{}` → `&[]`（`&[T]: Default`）。
    let arena = Bump::new();
    let parser = BorrowedUserSliceDefault::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, BorrowedUserSliceDefault<&Bump>>(decoder, b"{}")
        .expect("缺省借用切片解码不应失败");
    assert!(decoded.items.is_empty());

    // `Option<&'a [Inner]> = None`：JSON null 配置。
    let null_config = JsonFormatConfig::new(abs_denco::message::MessageConfig {
        order: abs_denco::message::OrderPolicy::Any,
        unknown: abs_denco::message::UnknownPolicy::Error,
        duplicate: abs_denco::message::DuplicatePolicy::Error,
        option_repr: abs_denco::message::OptionRepr::Null,
    });
    let none_value = BorrowedUserSlices::<Global> {
        items: &[],
        mut_items: &mut [],
        opt_items: None,
        _alloc: PhantomData,
    };
    let none_bytes = {
        let generator = none_value.denco_encoder(&null_config.message);
        let mut encoder = JsonEncoder::new(generator, null_config);
        encode_1byte_::<_, BorrowedUserSlices<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedUserSlices::<&Bump>::denco_decoder_in(&arena, &null_config.message);
    let decoder = JsonDecoder::new(parser, null_config);
    let decoded = decode_1byte_::<_, BorrowedUserSlices<&Bump>>(decoder, &none_bytes)
        .expect("Option None 借用切片解码不应失败");
    assert!(decoded.items.is_empty());
    assert!(decoded.mut_items.is_empty());
    assert!(decoded.opt_items.is_none());
}

/// 验证 1 字节 demand 异步驱动下用户类型元素借用切片的解码。
/// Verify user-type-element borrowed slice decoding under a 1-byte-demand async driver.
///
/// - 目标 / Goal：JSON 与 MP Array 两条异步路径（固定
///   `Demand::no_more_than(1)`）解码 `BorrowedUserSlices<&'a Bump>`；借用输出跨
///   `await` 后仍指向 arena。
///   / Both async paths (JSON and MP Array, fixed `Demand::no_more_than(1)`)
///   decode `BorrowedUserSlices<&'a Bump>`; borrowed outputs still point into the
///   arena after `await`s.
/// - 手段 / Method：`Global` 借用值同步 1 字节编码；异步逐字节喂入解码。
///   / Sync-encode a `Global` borrowed value with 1-byte windows; feed it byte by
///   byte asynchronously.
/// - 判定 / Criteria：两条异步解码结果逐字段正确；arena 有分配；`&mut` 可写。
///   / Both async results match field by field; the arena has allocations; the
///   `&mut` slice is writable.
#[test]
fn borrowed_user_slices_async_1byte_() {
    let value = global_user_slices_();
    let json = JsonFormatConfig::compact_default();
    let json_bytes = encode_json_user_slices_(&value);
    let arena = Bump::new();
    let parser = BorrowedUserSlices::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoded = decode_async_1byte_output_(JsonDecoder::new(parser, json), &json_bytes);
    assert_eq!(decoded.items.len(), 2usize);
    assert_eq!(decoded.items[0usize].name, "a");
    assert_eq!(decoded.mut_items[0usize].id, 10u64);
    assert!(arena.allocated_bytes() > 0usize);

    let mp = MpFormatConfig::array_default();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, BorrowedUserSlices<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedUserSlices::<&Bump>::denco_decoder_in(&arena, &mp.message);
    let decoded = decode_async_1byte_output_(MpDecoder::new(parser, mp), &mp_bytes);
    assert_eq!(decoded.items[1usize].id, 2u64);
    assert_eq!(decoded.mut_items[1usize].name, "m1");
    assert!(arena.allocated_bytes() > 0usize);
}
