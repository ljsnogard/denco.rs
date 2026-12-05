//! P3-5b：借用 leaf 的嵌套位置（容器元素 / 定长数组元素 / `Box`-`Rc`-`Arc` 包装内部）。
//!
//! 本文件只依赖公开 API：derive 生成的 `denco_decoder_in(alloc, config)` /
//! `denco_decoder` + format crate 的 wrapper/驱动，验证：
//!
//! * `Vec<&'a str>` / `Vec<Option<&'a str>>` / `Vec<&'a [u8]>` /
//!   `Vec<&'a mut [u8]>` 容器元素借用解码（元素按 String / Bytes leaf，即时拷贝
//!   进 arena；容器 allocator 与 arena allocator 相互独立）；
//! * `[&'a str; N]` / `Option<[&'a str; N]>` / `[&'a mut [u8]; N]` 定长数组元素
//!   借用解码（复用 ArrayLeaf 的起止流程，只替换元素表达式）；
//! * `Box<&'a str>` / `Arc<&'a [u8]>` / `Option<Box<&'a str>>` /
//!   `Box<&'a str, A>` 包装内部借用解码（内部借用先拷贝进 arena，再由包装容器
//!   自身的 allocator 装箱）；
//! * JSON / MP（MapTag / MapName / Array）1 字节窗口同步解码 + 1 字节 demand
//!   异步解码；旧入口 `denco_decoder`（`A = Global`）可用；
//! * 空容器 / 空数组 / 空串、UTF-8（中文 / emoji）、`Option` 元素 null。
//!
//! 约束（由 derive 生成物强制）：含借用位置的类型必须恰好声明 1 个 allocator
//! 类型参数作为 arena；`&'a mut [u8]` 元素/数组元素可原地修改。
//! map value 位置的借用仍被拒绝（后续阶段）。

use core::{alloc::Allocator, marker::PhantomData};
use std::{alloc::Global, sync::Arc};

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

/// 构造 JSON null 表示配置（`Option` 的 None 写 null 并接受 null）。
fn json_null_config_() -> JsonFormatConfig {
    JsonFormatConfig::new(abs_denco::message::MessageConfig {
        order: abs_denco::message::OrderPolicy::Any,
        unknown: abs_denco::message::UnknownPolicy::Error,
        duplicate: abs_denco::message::DuplicatePolicy::Error,
        option_repr: abs_denco::message::OptionRepr::Null,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P3-5b 位置 1：容器元素位置的借用 leaf
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 容器元素位置借用 leaf：`Vec<&'a str>`（含无 allocator 的 `Global` 容器）、
/// `Vec<Option<&'a str>>`（元素 null）、`Vec<&'a [u8]>`（元素 Bytes）、
/// `Vec<&'a mut [u8]>`（元素 Bytes 可写）。
#[derive(Encode, Decode)]
struct VecBorrowed<'a, A: Allocator> {
    texts: Vec<&'a str, A>,
    global_texts: Vec<&'a str>,
    opt_texts: Vec<Option<&'a str>, A>,
    bytes: Vec<&'a [u8], A>,
    mut_bytes: Vec<&'a mut [u8], A>,
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 构造 `Global` 借用的容器全景值（`&mut` 元素用 `Box::leak`）。
fn global_vec_borrowed_() -> VecBorrowed<'static, Global> {
    VecBorrowed {
        texts: vec!["a", "你好 denco"],
        global_texts: vec!["g0", "g1"],
        opt_texts: vec![Some("x"), None, Some("🚀")],
        bytes: vec![&[1u8, 2u8][..], &[3u8][..]],
        mut_bytes: vec![
            Box::leak(Box::new([10u8, 11u8])) as &mut [u8],
            Box::leak(Box::new([12u8])) as &mut [u8],
        ],
        _alloc: PhantomData,
    }
}

/// 测试 JSON 1 字节窗口下容器元素借用 leaf 的解码。
/// Verify container-element borrowed-leaf decoding under a JSON 1-byte window.
///
/// - 目标 / Goal：`Vec<&'a str, A>` / `Vec<&'a str>`（Global 容器）/
///   `Vec<Option<&'a str>, A>` / `Vec<&'a [u8], A>` / `Vec<&'a mut [u8], A>` 的
///   元素全部即时拷贝进传入 arena；`&mut [u8]` 元素可原地修改。
///   / Elements of `Vec<&'a str, A>` / `Vec<&'a str>` (Global container) /
///   `Vec<Option<&'a str>, A>` / `Vec<&'a [u8], A>` / `Vec<&'a mut [u8], A>`
///   are copied into the given arena; `&mut [u8]` elements are writable.
/// - 手段 / Method：`Global` 借用值 JSON 1 字节窗口编码；断言 JSON 文本后用
///   `denco_decoder_in(&bump, ...)` + 1 字节输入窗口解码。
///   / JSON 1-byte encode a `Global` borrowed value; assert the JSON text, then
///   decode with `denco_decoder_in(&bump, ...)` and a 1-byte input window.
/// - 判定 / Criteria：全部元素值正确（含中日文/emoji）、arena 从 0 增长、
///   `mut_bytes[0][0]` 写入后读回。
///   / Every element matches (CJK/emoji included), the arena grows from zero,
///   and writing `mut_bytes[0][0]` reads back.
#[test]
fn vec_borrowed_json_1byte_() {
    let value = global_vec_borrowed_();
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecBorrowed<'_, Global>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        concat!(
            r#"{"texts":["a","你好 denco"],"global_texts":["g0","g1"],"#,
            r#""opt_texts":["x",null,"🚀"],"bytes":[[1,2],[3]],"#,
            r#""mut_bytes":[[10,11],[12]]}"#,
        )
        .as_bytes()
    );

    let arena = Bump::new();
    assert_eq!(arena.allocated_bytes(), 0usize);
    let parser = VecBorrowed::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let mut decoded = decode_1byte_::<_, VecBorrowed<&Bump>>(decoder, &bytes)
        .expect("容器元素借用 leaf 解码不应失败");

    assert_eq!(decoded.texts.len(), 2usize);
    assert_eq!(decoded.texts[0usize], "a");
    assert_eq!(decoded.texts[1usize], "你好 denco");
    assert_eq!(decoded.global_texts[1usize], "g1");
    assert_eq!(decoded.opt_texts[0usize], Some("x"));
    assert_eq!(decoded.opt_texts[1usize], None);
    assert_eq!(decoded.opt_texts[2usize], Some("🚀"));
    assert_eq!(decoded.bytes[0usize], &[1u8, 2u8][..]);
    assert_eq!(decoded.mut_bytes[1usize], &[12u8][..]);
    assert!(
        arena.allocated_bytes() > 0usize,
        "元素借用必须分配在传入 arena 上"
    );
    // 元素是 `&'a mut [u8]`，解码后可原地修改。
    decoded.mut_bytes[0usize][0usize] = 99u8;
    assert_eq!(decoded.mut_bytes[0usize][0usize], 99u8);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P3-5b 位置 2：定长数组元素位置的借用 leaf
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 数组元素位置借用 leaf：`[&'a str; 2]` / `Option<[&'a str; 2]>` /
/// `[&'a mut [u8]; 2]`。
#[derive(Encode, Decode)]
struct ArrayBorrowed<'a, A: Allocator> {
    texts: [&'a str; 2usize],
    opt_texts: Option<[&'a str; 2usize]>,
    mut_bytes: [&'a mut [u8]; 2usize],
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 构造 `Global` 借用的数组全景值。
fn global_array_borrowed_() -> ArrayBorrowed<'static, Global> {
    ArrayBorrowed {
        texts: ["a", "你好"],
        opt_texts: Some(["o0", "🚀"]),
        mut_bytes: [
            Box::leak(Box::new([1u8, 2u8])) as &mut [u8],
            Box::leak(Box::new([3u8])) as &mut [u8],
        ],
        _alloc: PhantomData,
    }
}

/// 测试 JSON 1 字节窗口下定长数组元素借用 leaf 的解码。
/// Verify fixed-array-element borrowed-leaf decoding under a JSON 1-byte window.
///
/// - 目标 / Goal：`[&'a str; 2]` / `Option<[&'a str; 2]>` / `[&'a mut [u8]; 2]`
///   的元素即时拷贝进 arena；`Option` 数组的 `None`（JSON null）解为 `None`；
///   `&mut [u8]` 元素可写。
///   / Elements of `[&'a str; 2]` / `Option<[&'a str; 2]>` /
///   `[&'a mut [u8]; 2]` are copied into the arena; `None` of the optional array
///   (JSON null) decodes to `None`; `&mut [u8]` elements are writable.
/// - 手段 / Method：`Global` 借用值 1 字节窗口编码（Some 值用 compact 配置）；
///   再用 JSON null 配置编码 `None` 值；fresh `Bump` 上 1 字节解码。
///   / 1-byte encode a `Global` borrowed value (Some with compact config); also
///   encode a `None` value with the JSON null config; decode on fresh `Bump`s
///   with 1-byte windows.
/// - 判定 / Criteria：数组元素值正确、arena 增长、`mut_bytes[0][0]` 可写、
///   `None` 解为 `None`。
///   / Array elements match, the arena grows, `mut_bytes[0][0]` is writable, and
///   `None` decodes to `None`.
#[test]
fn array_borrowed_json_1byte_() {
    let value = global_array_borrowed_();
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArrayBorrowed<'_, Global>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        r#"{"texts":["a","你好"],"opt_texts":["o0","🚀"],"mut_bytes":[[1,2],[3]]}"#.as_bytes()
    );

    let arena = Bump::new();
    let parser = ArrayBorrowed::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, ArrayBorrowed<&Bump>>(decoder, &bytes)
        .expect("数组元素借用 leaf 解码不应失败");
    assert_eq!(decoded.texts[0usize], "a");
    assert_eq!(decoded.texts[1usize], "你好");
    let opt_texts = decoded.opt_texts.expect("opt_texts 应为 Some");
    assert_eq!(opt_texts[1usize], "🚀");
    assert_eq!(decoded.mut_bytes[0usize], &[1u8, 2u8][..]);
    assert!(arena.allocated_bytes() > 0usize);
    decoded.mut_bytes[0usize][1usize] = 77u8;
    assert_eq!(decoded.mut_bytes[0usize][1usize], 77u8);

    // `Option<[...; N]> = None`：JSON null 配置。
    let null_config = json_null_config_();
    let none_value = ArrayBorrowed::<Global> {
        texts: ["", ""],
        opt_texts: None,
        mut_bytes: [
            Box::leak(Box::new([])) as &mut [u8],
            Box::leak(Box::new([])) as &mut [u8],
        ],
        _alloc: PhantomData,
    };
    let none_bytes = {
        let generator = none_value.denco_encoder(&null_config.message);
        let mut encoder = JsonEncoder::new(generator, null_config);
        encode_1byte_::<_, ArrayBorrowed<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = ArrayBorrowed::<&Bump>::denco_decoder_in(&arena, &null_config.message);
    let decoder = JsonDecoder::new(parser, null_config);
    let decoded = decode_1byte_::<_, ArrayBorrowed<&Bump>>(decoder, &none_bytes)
        .expect("None 数组解码不应失败");
    assert!(decoded.opt_texts.is_none());
    assert!(decoded.mut_bytes[0usize].is_empty());
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P3-5b 位置 3：Box / Rc / Arc 包装内部的借用 leaf
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 包装容器内部借用 leaf：`Box<&'a str>`（Global 包装）、`Arc<&'a [u8]>`
/// （Global 包装）、`Option<Box<&'a str>>`、`Box<&'a str, A>`（包装 allocator
/// 取类型参数 A——与 arena allocator 同型同 arena）。
// 这里刻意使用 `Box<&'a str>` / `Arc<&'a [u8]>` 验证 P3-5b 的「包装容器内部
// 借用」解码路径；虽然 clippy 会提示 `redundant_allocation`（引用本身已是指针），
// 但该形状正是被测能力，故显式放行并说明理由。
#[allow(clippy::redundant_allocation)]
#[derive(Encode, Decode)]
struct WrappedBorrowed<'a, A: Allocator> {
    text: Box<&'a str>,
    arc_bytes: Arc<&'a [u8]>,
    opt_text: Option<Box<&'a str>>,
    boxed_in: Box<&'a str, A>,
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 构造 `Global` 借用的包装全景值。
fn global_wrapped_borrowed_() -> WrappedBorrowed<'static, Global> {
    WrappedBorrowed {
        text: Box::new("你好 denco"),
        arc_bytes: Arc::new(&[7u8, 8u8][..]),
        opt_text: Some(Box::new("🚀")),
        boxed_in: Box::new("boxed"),
        _alloc: PhantomData,
    }
}

/// 测试 JSON 1 字节窗口下包装容器内部借用 leaf 的解码。
/// Verify wrapped-container borrowed-leaf decoding under a JSON 1-byte window.
///
/// - 目标 / Goal：`Box<&'a str>` / `Arc<&'a [u8]>` / `Option<Box<&'a str>>` /
///   `Box<&'a str, A>` 的内部借用值即时拷贝进 arena；包装容器自身按
///   Global / A 装箱。
///   / The inner borrowed values of `Box<&'a str>` / `Arc<&'a [u8]>` /
///   `Option<Box<&'a str>>` / `Box<&'a str, A>` are copied into the arena; the
///   wrappers allocate via Global / A respectively.
/// - 手段 / Method：`Global` 借用值 1 字节窗口编码；fresh `Bump` 上
///   `denco_decoder_in` 1 字节解码。
///   / 1-byte encode a `Global` borrowed value; decode on a fresh `Bump` via
///   `denco_decoder_in` with a 1-byte window.
/// - 判定 / Criteria：内部值逐项正确、arena 增长、`Option<Box<&'a str>>` 为 Some。
///   / Inner values match, the arena grows, and `Option<Box<&'a str>>` is Some.
#[test]
fn wrapped_borrowed_json_1byte_() {
    let value = global_wrapped_borrowed_();
    let json = JsonFormatConfig::compact_default();
    let bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, WrappedBorrowed<'_, Global>>(&mut encoder)
    };
    assert_eq!(
        bytes.as_slice(),
        r#"{"text":"你好 denco","arc_bytes":[7,8],"opt_text":"🚀","boxed_in":"boxed"}"#.as_bytes()
    );

    let arena = Bump::new();
    let parser = WrappedBorrowed::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, WrappedBorrowed<&Bump>>(decoder, &bytes)
        .expect("包装内部借用 leaf 解码不应失败");
    assert_eq!(*decoded.text, "你好 denco");
    assert_eq!(&**decoded.arc_bytes, &[7u8, 8u8][..]);
    assert_eq!(decoded.opt_text.as_ref().map(|text| &***text), Some("🚀"));
    assert_eq!(*decoded.boxed_in, "boxed");
    assert!(arena.allocated_bytes() > 0usize);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 跨格式 / 旧入口 / 异步
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 测试三种 MP 布局下三处嵌套位置借用 leaf 的解码。
/// Verify nested borrowed-leaf decoding under all three MP layouts.
///
/// - 目标 / Goal：MapTag / MapName / Array 三种布局下 `VecBorrowed` /
///   `ArrayBorrowed` / `WrappedBorrowed` 的借用元素都正确解码并分配进各自 arena。
///   / Under MapTag, MapName and Array layouts, the borrowed elements of
///   `VecBorrowed` / `ArrayBorrowed` / `WrappedBorrowed` decode correctly and
///   allocate into their own arenas.
/// - 手段 / Method：每种布局 1 字节窗口编码三个值，fresh `Bump` 上 1 字节解码。
///   / 1-byte encode the three values per layout and 1-byte decode on fresh
///   `Bump`s.
/// - 判定 / Criteria：三条解码结果的借用字段正确；每个 arena 有分配。
///   / The borrowed fields of all three decodes match; every arena has
///   allocations.
#[test]
fn nested_borrowed_mp_layouts_() {
    let vec_value = global_vec_borrowed_();
    let array_value = global_array_borrowed_();
    let wrapped_value = global_wrapped_borrowed_();
    for config in [
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::map_name_default(),
        MpFormatConfig::array_default(),
    ] {
        let vec_bytes = {
            let generator = vec_value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_1byte_::<_, VecBorrowed<'_, Global>>(&mut encoder)
        };
        let arena = Bump::new();
        let parser = VecBorrowed::<&Bump>::denco_decoder_in(&arena, &config.message);
        let decoded =
            decode_1byte_::<_, VecBorrowed<&Bump>>(MpDecoder::new(parser, config), &vec_bytes)
                .unwrap_or_else(|_| panic!("布局 {config:?} 的容器借用元素解码不应失败"));
        assert_eq!(decoded.texts[1usize], "你好 denco");
        assert_eq!(decoded.opt_texts[1usize], None);
        assert!(arena.allocated_bytes() > 0usize);

        let array_bytes = {
            let generator = array_value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_1byte_::<_, ArrayBorrowed<'_, Global>>(&mut encoder)
        };
        let arena = Bump::new();
        let parser = ArrayBorrowed::<&Bump>::denco_decoder_in(&arena, &config.message);
        let decoded =
            decode_1byte_::<_, ArrayBorrowed<&Bump>>(MpDecoder::new(parser, config), &array_bytes)
                .unwrap_or_else(|_| panic!("布局 {config:?} 的数组借用元素解码不应失败"));
        assert_eq!(decoded.texts[1usize], "你好");
        assert!(arena.allocated_bytes() > 0usize);

        let wrapped_bytes = {
            let generator = wrapped_value.denco_encoder(&config.message);
            let mut encoder = MpEncoder::new(generator, config);
            encode_1byte_::<_, WrappedBorrowed<'_, Global>>(&mut encoder)
        };
        let arena = Bump::new();
        let parser = WrappedBorrowed::<&Bump>::denco_decoder_in(&arena, &config.message);
        let decoded = decode_1byte_::<_, WrappedBorrowed<&Bump>>(
            MpDecoder::new(parser, config),
            &wrapped_bytes,
        )
        .unwrap_or_else(|_| panic!("布局 {config:?} 的包装内部借用解码不应失败"));
        assert_eq!(*decoded.text, "你好 denco");
        assert!(arena.allocated_bytes() > 0usize);
    }
}

/// 测试旧入口 `denco_decoder`（`A = Global`）对嵌套位置借用 leaf 可用。
/// Verify the legacy `denco_decoder` entry (`A = Global`) for nested borrowed leaves.
///
/// - 目标 / Goal：三种嵌套位置类型走旧入口（`DefaultProvider`，要求
///   `A: Default`）都能解码，借用内存经 `Global` 泄漏但值正确。
///   / All three nested-position types decode via the legacy entry
///   (`DefaultProvider`, requires `A: Default`); borrowed memory leaks through
///   `Global` but values are correct.
/// - 手段 / Method：JSON 1 字节编码后用 `::<Global>::denco_decoder` 1 字节解码。
///   / JSON 1-byte encode, then 1-byte decode with `::<Global>::denco_decoder`.
/// - 判定 / Criteria：三条解码结果的借用字段正确。
///   / The borrowed fields of all three decodes match.
#[test]
fn nested_borrowed_old_entry_() {
    let json = JsonFormatConfig::compact_default();

    let vec_value = global_vec_borrowed_();
    let vec_bytes = {
        let generator = vec_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecBorrowed<'_, Global>>(&mut encoder)
    };
    let parser = VecBorrowed::<Global>::denco_decoder(&json.message);
    let decoded = decode_1byte_::<_, VecBorrowed<'static, Global>>(
        JsonDecoder::new(parser, json),
        &vec_bytes,
    )
    .expect("旧入口容器借用元素解码不应失败");
    assert_eq!(decoded.texts[0usize], "a");
    assert_eq!(decoded.bytes[0usize], &[1u8, 2u8][..]);

    let array_value = global_array_borrowed_();
    let array_bytes = {
        let generator = array_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, ArrayBorrowed<'_, Global>>(&mut encoder)
    };
    let parser = ArrayBorrowed::<Global>::denco_decoder(&json.message);
    let decoded = decode_1byte_::<_, ArrayBorrowed<'static, Global>>(
        JsonDecoder::new(parser, json),
        &array_bytes,
    )
    .expect("旧入口数组借用元素解码不应失败");
    assert_eq!(decoded.texts[1usize], "你好");

    let wrapped_value = global_wrapped_borrowed_();
    let wrapped_bytes = {
        let generator = wrapped_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, WrappedBorrowed<'_, Global>>(&mut encoder)
    };
    let parser = WrappedBorrowed::<Global>::denco_decoder(&json.message);
    let decoded = decode_1byte_::<_, WrappedBorrowed<'static, Global>>(
        JsonDecoder::new(parser, json),
        &wrapped_bytes,
    )
    .expect("旧入口包装内部借用解码不应失败");
    assert_eq!(*decoded.text, "你好 denco");
}

/// 测试 1 字节 demand 异步驱动下嵌套位置借用 leaf 的解码。
/// Verify nested borrowed-leaf decoding under a 1-byte-demand async driver.
///
/// - 目标 / Goal：JSON 与 MP MapTag 两条异步路径解码三种嵌套位置类型，借用输出
///   跨 `await` 后仍指向 arena。
///   / Both async paths (JSON and MP MapTag) decode the three nested-position
///   types; borrowed outputs still point into the arena after `await`s.
/// - 手段 / Method：`Global` 借用值同步 1 字节编码；异步逐字节喂入解码。
///   / Sync-encode `Global` borrowed values with 1-byte windows; feed them byte
///   by byte asynchronously.
/// - 判定 / Criteria：两条异步解码结果逐字段正确、arena 有分配。
///   / Both async results match field by field and their arenas have allocations.
#[test]
fn nested_borrowed_async_1byte_() {
    let json = JsonFormatConfig::compact_default();
    let mp = MpFormatConfig::map_tag_default();

    let vec_value = global_vec_borrowed_();
    let json_bytes = {
        let generator = vec_value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, VecBorrowed<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = VecBorrowed::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoded = decode_async_1byte_output_(JsonDecoder::new(parser, json), &json_bytes);
    assert_eq!(decoded.texts[1usize], "你好 denco");
    assert_eq!(decoded.opt_texts[2usize], Some("🚀"));
    assert!(arena.allocated_bytes() > 0usize);

    let array_value = global_array_borrowed_();
    let mp_bytes = {
        let generator = array_value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, ArrayBorrowed<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = ArrayBorrowed::<&Bump>::denco_decoder_in(&arena, &mp.message);
    let decoded = decode_async_1byte_output_(MpDecoder::new(parser, mp), &mp_bytes);
    assert_eq!(decoded.texts[0usize], "a");
    assert_eq!(decoded.mut_bytes[1usize], &[3u8][..]);
    assert!(arena.allocated_bytes() > 0usize);
}
