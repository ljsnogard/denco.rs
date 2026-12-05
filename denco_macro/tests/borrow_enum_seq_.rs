//! P3-5c/c2a：enum payload 位置的借用切片（leaf 元素）。
//!
//! 覆盖 newtype payload `N(&'a [T])` / `N(&'a mut [T])` 与 struct variant 字段
//! 借用切片（含 `Option<&'a [T]>`）：解码累积到 `Vec<T, A>`，`SeqEnd` 后
//! `into_boxed_slice() → Box::leak` 得到 `&'a [T]` / `&'a mut [T]`（arena 语义）。
//!
//! 本文件只依赖公开 API：derive 生成的 `denco_decoder_in(alloc, config)` /
//! `denco_decoder` + format crate 的 wrapper/驱动。验证 JSON 1 字节窗口 + MP
//! 三种 enum 表示（H / Array2 / Map1）+ 1 字节 demand 异步 + 旧入口 + UTF-8 等。
//!
//! 边界：payload 元素 `Option<...>`（`N(Option<&'a [T]>)`）沿用既有 schema
//! 拒绝（`Option<...> 作为 enum payload 元素`）；tuple 元素借用切片与
//! `&'a [Inner]` payload 属 c2b/c2c。

use core::alloc::Allocator;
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
use mp_denco::message::{MpDecoder, MpEncoder, MpEnumRepr, MpFormatConfig};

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
// 被测类型：enum payload 借用切片（leaf 元素）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// enum payload 借用切片：newtype `&'a [T]` / `&'a mut [T]` 与 struct variant
/// 字段借用切片（含 `Option<&'a [T]>`）。
///
/// `Owned(Vec<u32, A>)` 让 allocator 参数 `A` 被用户类型使用。
#[derive(Encode, Decode)]
enum BorrowedSeqEnum<'a, A: Allocator> {
    /// newtype：`&'a [u32]` payload。
    Nums(&'a [u32]),
    /// newtype：`&'a mut [u16]` payload（解码后可原地修改）。
    MutNums(&'a mut [u16]),
    /// struct variant：借用切片字段 + `Option<&'a [u32]>` + owned 字段。
    Named {
        nums: &'a [u64],
        opt_nums: Option<&'a [u32]>,
        id: u64,
    },
    /// 让 `A` 被使用的 owned payload。
    Owned(Vec<u32, A>),
}

/// 构造 `Global` 借用的 enum 值（`&mut` 用 `Box::leak`）。
fn global_borrowed_seq_() -> Vec<BorrowedSeqEnum<'static, Global>> {
    vec![
        BorrowedSeqEnum::Nums(&[1u32, 2u32, 3u32]),
        BorrowedSeqEnum::MutNums(Box::leak(Box::new([4u16, 5u16])) as &mut [u16]),
        BorrowedSeqEnum::Named {
            nums: &[6u64, 7u64],
            opt_nums: Some(&[8u32]),
            id: 9u64,
        },
        BorrowedSeqEnum::Named {
            nums: &[],
            opt_nums: None,
            id: 10u64,
        },
    ]
}

/// 用 `Global` 借用值编码 JSON（1 字节输出窗口）。
fn encode_json_seq_enum_(value: &BorrowedSeqEnum<'_, Global>, config: JsonFormatConfig) -> Vec<u8> {
    let generator = value.denco_encoder(&config.message);
    let mut encoder = JsonEncoder::new(generator, config);
    encode_1byte_::<_, BorrowedSeqEnum<'_, Global>>(&mut encoder)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 测试 JSON 1 字节窗口下 enum payload 借用切片的编解码。
/// Verify enum-payload borrowed-slice encode/decode under a JSON 1-byte window.
///
/// - 目标 / Goal：`N(&'a [u32])` / `N(&'a mut [u16])` / struct variant 的
///   `&'a [u64]` 与 `Option<&'a [u32]>` 字段经累积 + `Box::leak` 解出；
///   `&mut` payload 可原地修改；空切片合法。
///   / `N(&'a [u32])` / `N(&'a mut [u16])` and the `&'a [u64]` /
///   `Option<&'a [u32]>` fields of the struct variant decode via accumulation +
///   `Box::leak`; the `&mut` payload is writable; empty slices are valid.
/// - 手段 / Method：4 个 `Global` 借用值 JSON 1 字节窗口编码并断言文本；
///   部分值 1 字节解码（fresh `Bump`）并断言元素值与 arena 分配。
///   / 1-byte-window JSON-encode four `Global` borrowed values and assert the
///   text; 1-byte decode some of them on fresh `Bump`s and assert elements and
///   arena allocations.
/// - 判定 / Criteria：JSON 文本符合预期；借用切片元素正确；`&mut` 写入回读；
///   `Bump::allocated_bytes() > 0`。
///   / JSON text matches; borrowed-slice elements match; `&mut` writes read back;
///   `Bump::allocated_bytes() > 0`.
#[test]
fn borrowed_seq_enum_json_1byte_() {
    let values = global_borrowed_seq_();
    let config = JsonFormatConfig::compact_default();
    let expected = [
        r#"["Nums",[1,2,3]]"#,
        r#"["MutNums",[4,5]]"#,
        r#"["Named",{"nums":[6,7],"opt_nums":[8],"id":9}]"#,
        r#"["Named",{"nums":[],"id":10}]"#,
    ];
    let bytes: Vec<Vec<u8>> = values
        .iter()
        .map(|value| encode_json_seq_enum_(value, config))
        .collect();
    for (index, (actual, want)) in bytes.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            actual.as_slice(),
            want.as_bytes(),
            "第 {index} 个值的 JSON 文本不符合预期"
        );
    }

    let arena = Bump::new();
    let parser = BorrowedSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedSeqEnum<&Bump>>(decoder, &bytes[0usize])
        .expect("借用切片 payload 解码不应失败");
    match decoded {
        BorrowedSeqEnum::Nums(nums) => assert_eq!(nums, &[1u32, 2u32, 3u32]),
        _ => panic!("variant 应为 Nums"),
    }
    assert!(
        arena.allocated_bytes() > 0usize,
        "借用切片 payload 必须分配在传入 arena 上"
    );

    let arena = Bump::new();
    let parser = BorrowedSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedSeqEnum<&Bump>>(decoder, &bytes[1usize])
        .expect("&mut 借用切片 payload 解码不应失败");
    match decoded {
        BorrowedSeqEnum::MutNums(nums) => {
            assert_eq!(nums, &[4u16, 5u16]);
            nums[0usize] = 44u16;
            assert_eq!(nums, &[44u16, 5u16]);
        }
        _ => panic!("variant 应为 MutNums"),
    }

    let arena = Bump::new();
    let parser = BorrowedSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedSeqEnum<&Bump>>(decoder, &bytes[2usize])
        .expect("struct variant 借用切片字段解码不应失败");
    match decoded {
        BorrowedSeqEnum::Named { nums, opt_nums, id } => {
            assert_eq!(nums, &[6u64, 7u64]);
            assert_eq!(opt_nums, Some(&[8u32][..]));
            assert_eq!(id, 9u64);
        }
        _ => panic!("variant 应为 Named"),
    }

    let arena = Bump::new();
    let parser = BorrowedSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedSeqEnum<&Bump>>(decoder, &bytes[3usize])
        .expect("空借用切片字段解码不应失败");
    match decoded {
        BorrowedSeqEnum::Named { nums, opt_nums, id } => {
            assert!(nums.is_empty());
            assert_eq!(opt_nums, None);
            assert_eq!(id, 10u64);
        }
        _ => panic!("variant 应为 Named"),
    }
}

/// 测试 JSON null 配置下 struct variant 的 `Option<&'a [T]>` 字段。
/// Verify the `Option<&'a [T]>` field of the struct variant under the JSON null config.
///
/// - 目标 / Goal：`opt_nums: None` 在显式 JSON null 下解码为 `None`；
///   `Some` 往返不丢元素。
///   / `opt_nums: None` decodes to `None` under explicit JSON null; `Some`
///   round-trips without losing elements.
/// - 手段 / Method：JSON null 配置 1 字节编码两个 `Named` 值并 1 字节解码。
///   / With the JSON null config, 1-byte encode two `Named` values and decode
///   with 1-byte windows.
/// - 判定 / Criteria：`opt_nums` 分别为 `None` 与 `Some([8])`。
///   / `opt_nums` is `None` and `Some([8])` respectively.
#[test]
fn borrowed_seq_enum_option_() {
    let config = json_null_config_();
    for (value, want) in [
        (
            BorrowedSeqEnum::<Global>::Named {
                nums: &[1u64],
                opt_nums: None,
                id: 1u64,
            },
            None,
        ),
        (
            BorrowedSeqEnum::<Global>::Named {
                nums: &[2u64],
                opt_nums: Some(&[8u32]),
                id: 2u64,
            },
            Some(&[8u32][..]),
        ),
    ] {
        let bytes = encode_json_seq_enum_(&value, config);
        let arena = Bump::new();
        let parser = BorrowedSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
        let decoded =
            decode_1byte_::<_, BorrowedSeqEnum<&Bump>>(JsonDecoder::new(parser, config), &bytes)
                .expect("Option 借用切片字段解码不应失败");
        match decoded {
            BorrowedSeqEnum::Named { opt_nums, .. } => assert_eq!(opt_nums, want),
            _ => panic!("variant 应为 Named"),
        }
    }
}

/// 测试 MP 三种 enum 表示（H / Array2 / Map1）下 enum payload 借用切片的编解码。
/// Verify enum-payload borrowed slices under the three MP enum representations.
///
/// - 目标 / Goal：`MpEnumRepr::external_name()`（H）、`name_array()`（Array2）、
///   `name_map()`（Map1）三种表示下 newtype 借用切片（共享/可变）与 struct
///   variant 字段借用切片都能 1 字节窗口编码并解码，分配进各自 arena。
///   / Under the H, Array2 and Map1 MP enum representations, newtype borrowed
///   slices (shared/mutable) and struct variant borrowed-slice fields encode and
///   decode under 1-byte windows and allocate into their own arenas.
/// - 手段 / Method：每种表示编码 4 个值，fresh `Bump` 上 1 字节解码。
///   / Encode four values per representation and 1-byte decode on fresh `Bump`s.
/// - 判定 / Criteria：解码元素正确；每个 arena 有分配。
///   / Decoded elements match; every arena has allocations.
#[test]
fn borrowed_seq_enum_mp_reprs_() {
    let values = global_borrowed_seq_();
    for enum_repr in [
        MpEnumRepr::external_name(),
        MpEnumRepr::name_array(),
        MpEnumRepr::name_map(),
    ] {
        let config = MpFormatConfig::map_tag_default().with_enum_repr(enum_repr);
        for value in &values {
            let bytes = {
                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                encode_1byte_::<_, BorrowedSeqEnum<'_, Global>>(&mut encoder)
            };
            let arena = Bump::new();
            let parser = BorrowedSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
            let decoded =
                decode_1byte_::<_, BorrowedSeqEnum<&Bump>>(MpDecoder::new(parser, config), &bytes)
                    .unwrap_or_else(|_| {
                        panic!("MP enum 表示 {enum_repr:?} 的借用切片 payload 解码不应失败")
                    });
            match (&decoded, value) {
                (BorrowedSeqEnum::Nums(actual), BorrowedSeqEnum::Nums(want)) => {
                    assert_eq!(*actual, *want);
                }
                (BorrowedSeqEnum::MutNums(actual), BorrowedSeqEnum::MutNums(want)) => {
                    assert_eq!(*actual, *want);
                }
                (
                    BorrowedSeqEnum::Named { nums, opt_nums, id },
                    BorrowedSeqEnum::Named {
                        nums: want_nums,
                        opt_nums: want_opt,
                        id: want_id,
                    },
                ) => {
                    assert_eq!(nums, want_nums);
                    assert_eq!(opt_nums, want_opt);
                    assert_eq!(id, want_id);
                }
                _ => panic!("variant 形态不一致"),
            }
            // 空借用切片（`&[]`）的 `Box::leak` 是零长分配，bumpalo 不实际占字节；
            // 只为非空借用切片断言 arena 增长。
            let has_data = match value {
                BorrowedSeqEnum::Nums(nums) => !nums.is_empty(),
                BorrowedSeqEnum::MutNums(nums) => !nums.is_empty(),
                BorrowedSeqEnum::Named { nums, opt_nums, .. } => {
                    !nums.is_empty() || opt_nums.is_some()
                }
                BorrowedSeqEnum::Owned(_) => false,
            };
            if has_data {
                assert!(
                    arena.allocated_bytes() > 0usize,
                    "MP enum 表示 {enum_repr:?} 的借用切片分配必须进入 arena"
                );
            }
        }
    }
}

/// 测试旧入口 `denco_decoder`（`A = Global`）对 enum payload 借用切片可用。
/// Verify the legacy `denco_decoder` entry (`A = Global`) for borrowed enum payload slices.
///
/// - 目标 / Goal：`BorrowedSeqEnum<'a, Global>` 走旧入口解码 newtype / struct
///   variant 的借用切片 payload，值正确。
///   / `BorrowedSeqEnum<'a, Global>` via the legacy entry decodes the borrowed
///   slice payloads of newtype / struct variant correctly.
/// - 手段 / Method：JSON 1 字节编码后用 `::<Global>::denco_decoder` 1 字节解码。
///   / JSON 1-byte encode, then 1-byte decode with `::<Global>::denco_decoder`.
/// - 判定 / Criteria：两条解码结果的借用切片元素正确。
///   / The borrowed-slice elements of both decodes match.
#[test]
fn borrowed_seq_enum_old_entry_() {
    let config = JsonFormatConfig::compact_default();
    // newtype：`Nums(&'a [u32])`。
    let nums = BorrowedSeqEnum::<Global>::Nums(&[1u32, 2u32]);
    let bytes = encode_json_seq_enum_(&nums, config);
    let parser = BorrowedSeqEnum::<Global>::denco_decoder(&config.message);
    let decoded = decode_1byte_::<_, BorrowedSeqEnum<'static, Global>>(
        JsonDecoder::new(parser, config),
        &bytes,
    )
    .expect("旧入口 enum 借用切片解码不应失败");
    match decoded {
        BorrowedSeqEnum::Nums(actual) => assert_eq!(actual, &[1u32, 2u32]),
        _ => panic!("variant 应为 Nums"),
    }

    // struct variant：`nums: &'a [u64]`。
    let named = BorrowedSeqEnum::<Global>::Named {
        nums: &[3u64, 4u64],
        opt_nums: None,
        id: 5u64,
    };
    let bytes = encode_json_seq_enum_(&named, config);
    let parser = BorrowedSeqEnum::<Global>::denco_decoder(&config.message);
    let decoded = decode_1byte_::<_, BorrowedSeqEnum<'static, Global>>(
        JsonDecoder::new(parser, config),
        &bytes,
    )
    .expect("旧入口 struct variant 借用切片解码不应失败");
    match decoded {
        BorrowedSeqEnum::Named { nums, id, .. } => {
            assert_eq!(nums, &[3u64, 4u64]);
            assert_eq!(id, 5u64);
        }
        _ => panic!("variant 应为 Named"),
    }
}

/// 测试 1 字节 demand 异步驱动下 enum payload 借用切片的解码。
/// Verify borrowed enum payload slices under a 1-byte-demand async driver.
///
/// - 目标 / Goal：JSON 与 MP（H 表示）两条异步路径解码 enum payload 借用切片；
///   借用输出跨 `await` 后仍指向 arena。
///   / Both async paths (JSON and MP H) decode borrowed enum payload slices;
///   borrowed outputs still point into the arena after `await`s.
/// - 手段 / Method：`Global` 借用值同步 1 字节编码；异步逐字节喂入解码。
///   / Sync-encode `Global` borrowed values with 1-byte windows; feed them byte
///   by byte asynchronously.
/// - 判定 / Criteria：两条异步解码的借用切片元素正确、arena 有分配。
///   / Both async results match and their arenas have allocations.
#[test]
fn borrowed_seq_enum_async_1byte_() {
    let json = JsonFormatConfig::compact_default();
    let value = BorrowedSeqEnum::<Global>::Nums(&[11u32, 12u32]);
    let json_bytes = encode_json_seq_enum_(&value, json);
    let arena = Bump::new();
    let parser = BorrowedSeqEnum::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoded = decode_async_1byte_output_(JsonDecoder::new(parser, json), &json_bytes);
    match decoded {
        BorrowedSeqEnum::Nums(nums) => assert_eq!(nums, &[11u32, 12u32]),
        _ => panic!("variant 应为 Nums"),
    }
    assert!(arena.allocated_bytes() > 0usize);

    let mp = MpFormatConfig::map_tag_default().with_enum_repr(MpEnumRepr::external_name());
    let named_value = BorrowedSeqEnum::<Global>::Named {
        nums: &[13u64],
        opt_nums: Some(&[14u32]),
        id: 15u64,
    };
    let mp_bytes = {
        let generator = named_value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, BorrowedSeqEnum<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedSeqEnum::<&Bump>::denco_decoder_in(&arena, &mp.message);
    let decoded = decode_async_1byte_output_(MpDecoder::new(parser, mp), &mp_bytes);
    match decoded {
        BorrowedSeqEnum::Named { nums, id, .. } => {
            assert_eq!(nums, &[13u64]);
            assert_eq!(id, 15u64);
        }
        _ => panic!("variant 应为 Named"),
    }
    assert!(arena.allocated_bytes() > 0usize);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P3-5c/c2b：tuple 元素借用切片
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// tuple payload 含借用切片（`V(&'a [u32], u64)` / `V(u64, &'a mut [u16])`）。
#[derive(Encode, Decode)]
enum BorrowedTupleSeqEnum<'a, A: Allocator> {
    /// tuple：借用切片 + 标量。
    Pair(&'a [u32], u64),
    /// tuple：标量 + 可变借用切片（解码后可原地修改）。
    PairMut(u64, &'a mut [u16]),
    /// 让 `A` 被使用的 owned payload。
    Owned(Vec<u32, A>),
}

/// 构造 `Global` 借用的 tuple 借用切片值。
fn global_tuple_seq_() -> Vec<BorrowedTupleSeqEnum<'static, Global>> {
    vec![
        BorrowedTupleSeqEnum::Pair(&[1u32, 2u32, 3u32], 7u64),
        BorrowedTupleSeqEnum::PairMut(8u64, Box::leak(Box::new([4u16, 5u16])) as &mut [u16]),
    ]
}

/// 用 `Global` 借用值编码 JSON（1 字节输出窗口）。
fn encode_json_tuple_seq_(value: &BorrowedTupleSeqEnum<'_, Global>) -> Vec<u8> {
    let config = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&config.message);
    let mut encoder = JsonEncoder::new(generator, config);
    encode_1byte_::<_, BorrowedTupleSeqEnum<'_, Global>>(&mut encoder)
}

/// 测试 JSON 1 字节窗口下 tuple 元素借用切片的编解码。
/// Verify tuple-element borrowed slices under a JSON 1-byte window.
///
/// - 目标 / Goal：`V(&'a [u32], u64)` / `V(u64, &'a mut [u16])` 的借用切片
///   tuple 元素经累积 + `Box::leak` 解出；bool/标量元素不受影响；`&mut`
///   元素可原地修改；空切片合法。
///   / The borrowed-slice tuple elements of `V(&'a [u32], u64)` /
///   `V(u64, &'a mut [u16])` decode via accumulation + `Box::leak`; scalar
///   elements are unaffected; `&mut` elements are writable; empty slices are
///   valid.
/// - 手段 / Method：`Global` 借用值 JSON 1 字节窗口编码并断言文本；1 字节解码
///   （fresh `Bump`）并断言元素值与 arena 分配。
///   / 1-byte-window JSON-encode `Global` borrowed values and assert the text;
///   1-byte decode on fresh `Bump`s and assert elements and arena allocations.
/// - 判定 / Criteria：JSON 文本符合预期；借用切片元素正确；`&mut` 写入回读；
///   `Bump::allocated_bytes() > 0`。
///   / JSON text matches; borrowed-slice elements match; `&mut` writes read
///   back; `Bump::allocated_bytes() > 0`.
#[test]
fn borrowed_tuple_seq_enum_json_1byte_() {
    let values = global_tuple_seq_();
    let config = JsonFormatConfig::compact_default();
    let expected = [r#"["Pair",[[1,2,3],7]]"#, r#"["PairMut",[8,[4,5]]]"#];
    let bytes: Vec<Vec<u8>> = values
        .iter()
        .map(|value| encode_json_tuple_seq_(value))
        .collect();
    for (index, (actual, want)) in bytes.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            actual.as_slice(),
            want.as_bytes(),
            "第 {index} 个值的 JSON 文本不符合预期"
        );
    }

    let arena = Bump::new();
    let parser = BorrowedTupleSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedTupleSeqEnum<&Bump>>(decoder, &bytes[0usize])
        .expect("tuple 借用切片解码不应失败");
    match decoded {
        BorrowedTupleSeqEnum::Pair(nums, id) => {
            assert_eq!(nums, &[1u32, 2u32, 3u32]);
            assert_eq!(id, 7u64);
        }
        _ => panic!("variant 应为 Pair"),
    }
    assert!(
        arena.allocated_bytes() > 0usize,
        "tuple 借用切片必须分配在传入 arena 上"
    );

    let arena = Bump::new();
    let parser = BorrowedTupleSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedTupleSeqEnum<&Bump>>(decoder, &bytes[1usize])
        .expect("tuple &mut 借用切片解码不应失败");
    match decoded {
        BorrowedTupleSeqEnum::PairMut(id, nums) => {
            assert_eq!(id, 8u64);
            assert_eq!(nums, &[4u16, 5u16]);
            nums[0usize] = 44u16;
            assert_eq!(nums, &[44u16, 5u16]);
        }
        _ => panic!("variant 应为 PairMut"),
    }
}

/// 测试 tuple 借用切片在 MP 三种 enum 表示下的编解码与旧入口。
/// Verify tuple borrowed slices under the three MP enum representations and the legacy entry.
///
/// - 目标 / Goal：H / Array2 / Map1 三种表示下 tuple 借用切片都能 1 字节编解码；
///   旧入口 `denco_decoder`（`A = Global`）同样可用。
///   / Tuple borrowed slices encode/decode under H, Array2 and Map1 with 1-byte
///   windows; the legacy `denco_decoder` entry (`A = Global`) works too.
/// - 手段 / Method：每种表示编码两个值并解码；旧入口 JSON 1 字节解码。
///   / Encode two values per representation and decode; legacy-entry JSON 1-byte
///   decode.
/// - 判定 / Criteria：解码元素正确、arena 有分配；旧入口值正确。
///   / Decoded elements match, arenas have allocations, and legacy-entry values
///   match.
#[test]
fn borrowed_tuple_seq_enum_mp_reprs_() {
    let values = global_tuple_seq_();
    for enum_repr in [
        MpEnumRepr::external_name(),
        MpEnumRepr::name_array(),
        MpEnumRepr::name_map(),
    ] {
        let config = MpFormatConfig::map_tag_default().with_enum_repr(enum_repr);
        for value in &values {
            let bytes = {
                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                encode_1byte_::<_, BorrowedTupleSeqEnum<'_, Global>>(&mut encoder)
            };
            let arena = Bump::new();
            let parser = BorrowedTupleSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
            let decoded = decode_1byte_::<_, BorrowedTupleSeqEnum<&Bump>>(
                MpDecoder::new(parser, config),
                &bytes,
            )
            .unwrap_or_else(|_| panic!("MP enum 表示 {enum_repr:?} 的 tuple 借用切片解码不应失败"));
            match (&decoded, value) {
                (
                    BorrowedTupleSeqEnum::Pair(actual, actual_id),
                    BorrowedTupleSeqEnum::Pair(want, want_id),
                ) => {
                    assert_eq!(*actual, *want);
                    assert_eq!(actual_id, want_id);
                }
                (
                    BorrowedTupleSeqEnum::PairMut(actual_id, actual),
                    BorrowedTupleSeqEnum::PairMut(want_id, want),
                ) => {
                    assert_eq!(actual_id, want_id);
                    assert_eq!(*actual, *want);
                }
                _ => panic!("variant 形态不一致"),
            }
            assert!(
                arena.allocated_bytes() > 0usize,
                "MP enum 表示 {enum_repr:?} 的 tuple 借用切片分配必须进入 arena"
            );
        }
    }

    // 旧入口（A = Global）。
    let config = JsonFormatConfig::compact_default();
    for value in &values {
        let bytes = encode_json_tuple_seq_(value);
        let parser = BorrowedTupleSeqEnum::<Global>::denco_decoder(&config.message);
        let decoded = decode_1byte_::<_, BorrowedTupleSeqEnum<'static, Global>>(
            JsonDecoder::new(parser, config),
            &bytes,
        )
        .expect("旧入口 tuple 借用切片解码不应失败");
        match decoded {
            BorrowedTupleSeqEnum::Pair(nums, _) => assert_eq!(nums, &[1u32, 2u32, 3u32]),
            BorrowedTupleSeqEnum::PairMut(_, nums) => assert_eq!(nums, &[4u16, 5u16]),
            BorrowedTupleSeqEnum::Owned(_) => panic!("variant 形态不一致"),
        }
    }
}

/// 测试 1 字节 demand 异步驱动下 tuple 借用切片的解码。
/// Verify tuple borrowed slices under a 1-byte-demand async driver.
///
/// - 目标 / Goal：JSON 异步路径解码 `V(&'a [u32], u64)`；借用输出跨 `await`
///   后仍指向 arena。
///   / The JSON async path decodes `V(&'a [u32], u64)`; the borrowed output
///   still points into the arena after `await`s.
/// - 手段 / Method：`Global` 借用值同步 1 字节编码；异步逐字节喂入解码。
///   / Sync-encode a `Global` borrowed value with 1-byte windows; feed it byte by
///   byte asynchronously.
/// - 判定 / Criteria：借用切片元素与标量正确、arena 有分配。
///   / The borrowed-slice elements and scalar match and the arena has
///   allocations.
#[test]
fn borrowed_tuple_seq_enum_async_1byte_() {
    let config = JsonFormatConfig::compact_default();
    let value = BorrowedTupleSeqEnum::<Global>::Pair(&[9u32, 10u32], 11u64);
    let bytes = encode_json_tuple_seq_(&value);
    let arena = Bump::new();
    let parser = BorrowedTupleSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoded = decode_async_1byte_output_(JsonDecoder::new(parser, config), &bytes);
    match decoded {
        BorrowedTupleSeqEnum::Pair(nums, id) => {
            assert_eq!(nums, &[9u32, 10u32]);
            assert_eq!(id, 11u64);
        }
        _ => panic!("variant 应为 Pair"),
    }
    assert!(arena.allocated_bytes() > 0usize);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// P3-5c/c2c：enum payload 借用切片（用户类型元素 `&'a [Inner]`）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 借用切片元素的用户类型（自身含 `&'a str` 借用字段，验证嵌套借用）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct BorrowedInner<'a, A: Allocator> {
    name: &'a str,
    id: u64,
    #[denco(skip)]
    _alloc: core::marker::PhantomData<A>,
}

/// enum payload 借用切片（用户类型元素）：newtype / tuple / struct variant 字段。
#[derive(Encode, Decode)]
enum BorrowedUserSeqEnum<'a, A: Allocator> {
    /// newtype：`&'a [BorrowedInner<'a, A>]`。
    Items(&'a [BorrowedInner<'a, A>]),
    /// newtype：`&'a mut [BorrowedInner<'a, A>]`（解码后可原地修改）。
    MutItems(&'a mut [BorrowedInner<'a, A>]),
    /// tuple：借用切片 + 标量。
    Pair(&'a [BorrowedInner<'a, A>], u64),
    /// struct variant 字段：借用切片。
    Named {
        items: &'a [BorrowedInner<'a, A>],
        id: u64,
    },
    /// 让 `A` 被使用的 owned payload。
    Owned(Vec<u32, A>),
}

/// 构造 `Global` 借用的用户类型元素借用切片值。
fn global_user_seq_() -> Vec<BorrowedUserSeqEnum<'static, Global>> {
    let mut_items = Box::leak(Box::new([
        BorrowedInner {
            name: "m0",
            id: 10u64,
            _alloc: core::marker::PhantomData,
        },
        BorrowedInner {
            name: "m1",
            id: 11u64,
            _alloc: core::marker::PhantomData,
        },
    ])) as &mut [BorrowedInner<'static, Global>];
    vec![
        BorrowedUserSeqEnum::Items(&[
            BorrowedInner {
                name: "a",
                id: 1u64,
                _alloc: core::marker::PhantomData,
            },
            BorrowedInner {
                name: "你好 denco",
                id: 2u64,
                _alloc: core::marker::PhantomData,
            },
        ]),
        BorrowedUserSeqEnum::MutItems(mut_items),
        BorrowedUserSeqEnum::Pair(
            &[BorrowedInner {
                name: "p",
                id: 3u64,
                _alloc: core::marker::PhantomData,
            }],
            9u64,
        ),
        BorrowedUserSeqEnum::Named {
            items: &[BorrowedInner {
                name: "n",
                id: 4u64,
                _alloc: core::marker::PhantomData,
            }],
            id: 5u64,
        },
    ]
}

/// 用 `Global` 借用值编码 JSON（1 字节输出窗口）。
fn encode_json_user_seq_(value: &BorrowedUserSeqEnum<'_, Global>) -> Vec<u8> {
    let config = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&config.message);
    let mut encoder = JsonEncoder::new(generator, config);
    encode_1byte_::<_, BorrowedUserSeqEnum<'_, Global>>(&mut encoder)
}

/// 测试 JSON 1 字节窗口下 enum payload 用户类型元素借用切片的编解码。
/// Verify user-type-element borrowed slices in enum payloads under a JSON 1-byte window.
///
/// - 目标 / Goal：`N(&'a [Inner])` / `N(&'a mut [Inner])` / tuple 元素与
///   struct variant 字段的用户类型元素借用切片经「每元素子机 + 累积 +
///   `Box::leak`」解出；元素自身的 `&'a str` 与外层借用切片落在同一 arena；
///   `&mut` 切片可原地修改。
///   / User-type-element borrowed slices in newtype payload, tuple element and
///   struct variant field decode via per-element child machines + accumulation +
///   `Box::leak`; the element's own `&'a str` and the outer borrowed slice share
///   one arena; the `&mut` slice is writable.
/// - 手段 / Method：4 个 `Global` 借用值 JSON 1 字节窗口编码并断言文本；1 字节
///   解码（fresh `Bump`）并断言元素值与 arena 分配。
///   / 1-byte-window JSON-encode four `Global` borrowed values and assert the
///   text; 1-byte decode on fresh `Bump`s and assert elements and arena
///   allocations.
/// - 判定 / Criteria：JSON 文本符合预期；元素字段正确；`&mut` 写入回读；
///   `Bump::allocated_bytes() > 0`。
///   / JSON text matches; element fields match; `&mut` writes read back;
///   `Bump::allocated_bytes() > 0`.
#[test]
fn borrowed_user_seq_enum_json_1byte_() {
    let values = global_user_seq_();
    let config = JsonFormatConfig::compact_default();
    let expected = [
        r#"["Items",[{"name":"a","id":1},{"name":"你好 denco","id":2}]]"#,
        r#"["MutItems",[{"name":"m0","id":10},{"name":"m1","id":11}]]"#,
        r#"["Pair",[[{"name":"p","id":3}],9]]"#,
        r#"["Named",{"items":[{"name":"n","id":4}],"id":5}]"#,
    ];
    let bytes: Vec<Vec<u8>> = values
        .iter()
        .map(|value| encode_json_user_seq_(value))
        .collect();
    for (index, (actual, want)) in bytes.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            actual.as_slice(),
            want.as_bytes(),
            "第 {index} 个值的 JSON 文本不符合预期"
        );
    }

    let arena = Bump::new();
    let parser = BorrowedUserSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedUserSeqEnum<&Bump>>(decoder, &bytes[0usize])
        .expect("用户类型元素借用切片解码不应失败");
    match decoded {
        BorrowedUserSeqEnum::Items(items) => {
            assert_eq!(items.len(), 2usize);
            assert_eq!(items[0usize].name, "a");
            assert_eq!(items[1usize].name, "你好 denco");
            assert_eq!(items[1usize].id, 2u64);
        }
        _ => panic!("variant 应为 Items"),
    }
    assert!(
        arena.allocated_bytes() > 0usize,
        "外层借用切片与元素内 &str 都必须分配在传入 arena 上"
    );

    let arena = Bump::new();
    let parser = BorrowedUserSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedUserSeqEnum<&Bump>>(decoder, &bytes[2usize])
        .expect("tuple 用户类型元素借用切片解码不应失败");
    match decoded {
        BorrowedUserSeqEnum::Pair(items, id) => {
            assert_eq!(items.len(), 1usize);
            assert_eq!(items[0usize].name, "p");
            assert_eq!(id, 9u64);
        }
        _ => panic!("variant 应为 Pair"),
    }

    let arena = Bump::new();
    let parser = BorrowedUserSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedUserSeqEnum<&Bump>>(decoder, &bytes[3usize])
        .expect("struct variant 用户类型元素借用切片解码不应失败");
    match decoded {
        BorrowedUserSeqEnum::Named { items, id } => {
            assert_eq!(items.len(), 1usize);
            assert_eq!(items[0usize].name, "n");
            assert_eq!(id, 5u64);
        }
        _ => panic!("variant 应为 Named"),
    }

    let arena = Bump::new();
    let parser = BorrowedUserSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedUserSeqEnum<&Bump>>(decoder, &bytes[1usize])
        .expect("&mut 用户类型元素借用切片解码不应失败");
    match decoded {
        BorrowedUserSeqEnum::MutItems(items) => {
            assert_eq!(items[0usize].name, "m0");
            items[0usize].id = 42u64;
            assert_eq!(items[0usize].id, 42u64);
        }
        _ => panic!("variant 应为 MutItems"),
    }
}

/// 测试用户类型元素借用切片在 MP 三种表示与旧入口下的编解码。
/// Verify user-type-element borrowed slices under the MP representations and the legacy entry.
///
/// - 目标 / Goal：H / Array2 / Map1 三种表示下 `N(&'a [Inner])` / tuple /
///   struct variant 字段的用户类型元素借用切片都能 1 字节编解码；旧入口
///   `denco_decoder`（`A = Global`）同样可用。
///   / Under H, Array2 and Map1, user-type-element borrowed slices in newtype /
///   tuple / struct variant decode under 1-byte windows; the legacy
///   `denco_decoder` entry (`A = Global`) works too.
/// - 手段 / Method：每种表示编码 4 个值并解码；旧入口 JSON 1 字节解码。
///   / Encode four values per representation and decode; legacy-entry JSON
///   1-byte decode.
/// - 判定 / Criteria：元素字段正确、arena 有分配；旧入口值正确。
///   / Element fields match, arenas have allocations, and legacy-entry values
///   match.
#[test]
fn borrowed_user_seq_enum_mp_reprs_() {
    let values = global_user_seq_();
    for enum_repr in [
        MpEnumRepr::external_name(),
        MpEnumRepr::name_array(),
        MpEnumRepr::name_map(),
    ] {
        let config = MpFormatConfig::map_tag_default().with_enum_repr(enum_repr);
        for value in &values {
            let bytes = {
                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                encode_1byte_::<_, BorrowedUserSeqEnum<'_, Global>>(&mut encoder)
            };
            let arena = Bump::new();
            let parser = BorrowedUserSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
            let decoded = decode_1byte_::<_, BorrowedUserSeqEnum<&Bump>>(
                MpDecoder::new(parser, config),
                &bytes,
            )
            .unwrap_or_else(|_| {
                panic!("MP enum 表示 {enum_repr:?} 的用户类型借用切片解码不应失败")
            });
            // 解码值的 allocator 是 `&Bump`、编码值是 `Global`，逐字段比较
            // （元素本身只含 `&'a str` 与标量，不涉及 allocator 相等性）。
            fn assert_inners_eq(
                actual: &[BorrowedInner<'_, &Bump>],
                want: &[BorrowedInner<'_, Global>],
            ) {
                assert_eq!(actual.len(), want.len());
                for (actual, want) in actual.iter().zip(want.iter()) {
                    assert_eq!(actual.name, want.name);
                    assert_eq!(actual.id, want.id);
                }
            }
            match (&decoded, value) {
                (BorrowedUserSeqEnum::Items(actual), BorrowedUserSeqEnum::Items(want)) => {
                    assert_inners_eq(actual, want)
                }
                (BorrowedUserSeqEnum::MutItems(actual), BorrowedUserSeqEnum::MutItems(want)) => {
                    assert_inners_eq(actual, want)
                }
                (
                    BorrowedUserSeqEnum::Pair(actual, actual_id),
                    BorrowedUserSeqEnum::Pair(want, want_id),
                ) => {
                    assert_inners_eq(actual, want);
                    assert_eq!(actual_id, want_id);
                }
                (
                    BorrowedUserSeqEnum::Named {
                        items: actual,
                        id: actual_id,
                    },
                    BorrowedUserSeqEnum::Named {
                        items: want,
                        id: want_id,
                    },
                ) => {
                    assert_inners_eq(actual, want);
                    assert_eq!(actual_id, want_id);
                }
                _ => panic!("variant 形态不一致"),
            }
            assert!(
                arena.allocated_bytes() > 0usize,
                "MP enum 表示 {enum_repr:?} 的用户类型借用切片分配必须进入 arena"
            );
        }
    }

    // 旧入口（A = Global）。
    let config = JsonFormatConfig::compact_default();
    for value in &values {
        let bytes = encode_json_user_seq_(value);
        let parser = BorrowedUserSeqEnum::<Global>::denco_decoder(&config.message);
        let decoded = decode_1byte_::<_, BorrowedUserSeqEnum<'static, Global>>(
            JsonDecoder::new(parser, config),
            &bytes,
        )
        .expect("旧入口用户类型借用切片解码不应失败");
        match decoded {
            BorrowedUserSeqEnum::Items(items) => assert_eq!(items[1usize].name, "你好 denco"),
            BorrowedUserSeqEnum::MutItems(items) => assert_eq!(items[0usize].name, "m0"),
            BorrowedUserSeqEnum::Pair(items, _) => assert_eq!(items[0usize].id, 3u64),
            BorrowedUserSeqEnum::Named { items, .. } => assert_eq!(items[0usize].id, 4u64),
            BorrowedUserSeqEnum::Owned(_) => panic!("variant 形态不一致"),
        }
    }
}

/// 测试 1 字节 demand 异步驱动下用户类型元素借用切片的解码。
/// Verify user-type-element borrowed slices under a 1-byte-demand async driver.
///
/// - 目标 / Goal：JSON 异步路径解码 `N(&'a [Inner])`；借用输出跨 `await` 后
///   仍指向 arena。
///   / The JSON async path decodes `N(&'a [Inner])`; borrowed outputs still
///   point into the arena after `await`s.
/// - 手段 / Method：`Global` 借用值同步 1 字节编码；异步逐字节喂入解码。
///   / Sync-encode a `Global` borrowed value with 1-byte windows; feed it byte by
///   byte asynchronously.
/// - 判定 / Criteria：元素字段正确、arena 有分配。
///   / Element fields match and the arena has allocations.
#[test]
fn borrowed_user_seq_enum_async_1byte_() {
    let config = JsonFormatConfig::compact_default();
    let value = BorrowedUserSeqEnum::<Global>::Items(&[BorrowedInner {
        name: "async",
        id: 6u64,
        _alloc: core::marker::PhantomData,
    }]);
    let bytes = encode_json_user_seq_(&value);
    let arena = Bump::new();
    let parser = BorrowedUserSeqEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoded = decode_async_1byte_output_(JsonDecoder::new(parser, config), &bytes);
    match decoded {
        BorrowedUserSeqEnum::Items(items) => {
            assert_eq!(items.len(), 1usize);
            assert_eq!(items[0usize].name, "async");
            assert_eq!(items[0usize].id, 6u64);
        }
        _ => panic!("variant 应为 Items"),
    }
    assert!(arena.allocated_bytes() > 0usize);
}
