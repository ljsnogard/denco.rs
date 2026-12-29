//! P3-5c：enum payload 借用 leaf（newtype / tuple payload 与 struct variant 字段）。
//!
//! 本文件只依赖公开 API：derive 生成的 `denco_decoder_in(alloc, config)` /
//! `denco_decoder` + format crate 的 wrapper/驱动，验证：
//!
//! * newtype payload：`Text(&'a str)` / `Bytes(&'a [u8])` 即时拷贝进 arena；
//! * tuple payload：`Pair(&'a str, &'a [u8])` 各元素即时拷贝；
//! * struct variant 字段：`Named { text: &'a str, opt_text: Option<&'a str>, id }`
//!   （含 `Option` 借用字段的 `Some` / `None`）；
//! * JSON 1 字节窗口 + MP 三种 enum 表示（`MpEnumRepr::external_name()` H /
//!   `name_array()` Array2 / `name_map()` Map1）1 字节窗口 + 1 字节 demand 异步；
//! * 旧入口 `denco_decoder`（`A = Global`）可用；UTF-8（中文 / emoji）；
//! * 空串 / 空字节 payload。
//!
//! 边界（c1 范围）：payload 借用切片（`N(&'a [u32])` / `N(&'a [Inner])`）与
//! payload 借用容器（`V(Vec<&'a str>)`）仍未支持（留后续阶段）；
//! enum 借用类型的 `A` 必须出现在某个 payload（如 `Owned(Vec<u32, A>)`）——enum
//! 没有 struct 字段级 `#[denco(skip)] PhantomData` witness，纯借用 enum 需由
//! 用户自行保证 `A` 被使用（否则用户类型本身 E0392）。

use core::alloc::Allocator;
use std::alloc::Global;

use abs_buff::{Demand, SliceBuffRead, TrBuffRead, TrBuffTryRead, buffer::TrSegmRef};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use bumpalo::Bump;
use denco_derive::{Decode, Encode};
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
// 被测类型：enum payload 借用 leaf
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// enum payload 借用 leaf：newtype / tuple payload 与 struct variant 字段。
///
/// `Owned(Vec<u32, A>)` 让 allocator 参数 `A` 被用户类型使用（enum 没有 struct
/// 字段级 `#[denco(skip)] PhantomData` witness；纯借用 enum 需用户自行保证 `A`
/// 被某个 payload 使用，否则用户类型本身 E0392）。
#[derive(Encode, Decode)]
enum BorrowedEnum<'a, A: Allocator> {
    /// newtype：`&'a str` payload。
    Text(&'a str),
    /// newtype：`&'a [u8]` payload（wire: Bytes）。
    Bytes(&'a [u8]),
    /// tuple：`&'a str` + `&'a [u8]` payload。
    Pair(&'a str, &'a [u8]),
    /// struct variant：借用 leaf 字段 + `Option` 借用字段 + owned 字段。
    Named {
        text: &'a str,
        opt_text: Option<&'a str>,
        id: u64,
    },
    /// 让 `A` 被使用的 owned payload（不参与 c1 断言）。
    Owned(Vec<u32, A>),
}

/// 构造 `Global` 借用的 enum 值（各 variant 一份）。
fn global_borrowed_enum_() -> Vec<BorrowedEnum<'static, Global>> {
    vec![
        BorrowedEnum::Text("你好 denco"),
        BorrowedEnum::Bytes(&[1u8, 2u8, 3u8]),
        BorrowedEnum::Pair("pair", &[4u8, 5u8]),
        BorrowedEnum::Named {
            text: "named 🚀",
            opt_text: Some("opt"),
            id: 7u64,
        },
        BorrowedEnum::Named {
            text: "no-opt",
            opt_text: None,
            id: 8u64,
        },
        BorrowedEnum::Text(""),
        BorrowedEnum::Bytes(&[]),
        BorrowedEnum::Named {
            text: "",
            opt_text: Some(""),
            id: 0u64,
        },
    ]
}

/// 用 `Global` 借用值编码 JSON（1 字节输出窗口）。
fn encode_json_enum_(value: &BorrowedEnum<'_, Global>) -> Vec<u8> {
    let json = JsonFormatConfig::compact_default();
    let generator = value.denco_encoder(&json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    encode_1byte_::<_, BorrowedEnum<'_, Global>>(&mut encoder)
}

/// 用 JSON 1 字节解码 `BorrowedEnum<&Bump>`。
fn decode_json_enum_(bytes: &[u8], config: JsonFormatConfig) -> BorrowedEnum<'_, &Bump> {
    let arena = Bump::new();
    // arena 必须在解码结果使用期间存活：这里泄漏 arena 以简化测试生命周期
    // （借用输出跨函数返回；与 `denco_decoder_in` 的 arena 语义一致）。
    let arena: &'static Bump = Box::leak(Box::new(arena));
    let parser = BorrowedEnum::<&Bump>::denco_decoder_in(arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    decode_1byte_::<_, BorrowedEnum<&Bump>>(decoder, bytes).expect("enum payload 借用解码不应失败")
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 测试 JSON 1 字节窗口下 enum payload 借用 leaf 的编解码。
/// Verify enum-payload borrowed-leaf encode/decode under a JSON 1-byte window.
///
/// - 目标 / Goal：newtype `Text(&'a str)` / `Bytes(&'a [u8])`、tuple
///   `Pair(&'a str, &'a [u8])`、struct variant `Named { text, opt_text, id }` 的
///   借用 payload 即时拷贝进 arena；`Option<&'a str>` 的 `Some`/`None` 正确；
///   UTF-8 与空串/空字节合法。
///   / The borrowed payloads of newtype `Text(&'a str)` / `Bytes(&'a [u8])`,
///   tuple `Pair(&'a str, &'a [u8])` and struct variant `Named { text, opt_text,
///   id }` are copied into the arena; `Option<&'a str>` Some/None decode
///   correctly; UTF-8 and empty string/bytes are valid.
/// - 手段 / Method：8 个 `Global` 借用值逐一 JSON 1 字节窗口编码，断言 JSON 文本；
///   部分值再 1 字节窗口解码（fresh `Bump`）并断言字段与 arena 分配。
///   / 1-byte-window JSON-encode eight `Global` borrowed values and assert the
///   JSON text; then 1-byte decode some of them on fresh `Bump`s and assert the
///   fields and arena allocations.
/// - 判定 / Criteria：JSON 文本符合预期；解码后借用字段逐项正确；
///   `Bump::allocated_bytes() > 0`。
///   / JSON text matches; decoded borrowed fields match; `Bump::allocated_bytes()
///   > 0`.
#[test]
fn borrowed_enum_json_1byte_() {
    let values = global_borrowed_enum_();
    let expected = [
        r#"["Text","你好 denco"]"#,
        r#"["Bytes",[1,2,3]]"#,
        r#"["Pair",["pair",[4,5]]]"#,
        r#"["Named",{"text":"named 🚀","opt_text":"opt","id":7}]"#,
        r#"["Named",{"text":"no-opt","id":8}]"#,
        r#"["Text",""]"#,
        r#"["Bytes",[]]"#,
        r#"["Named",{"text":"","opt_text":"","id":0}]"#,
    ];
    let bytes: Vec<Vec<u8>> = values.iter().map(encode_json_enum_).collect();
    for (index, (actual, want)) in bytes.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            actual.as_slice(),
            want.as_bytes(),
            "第 {index} 个值的 JSON 文本不符合预期"
        );
    }

    let config = JsonFormatConfig::compact_default();
    match decode_json_enum_(&bytes[0usize], config) {
        BorrowedEnum::Text(text) => assert_eq!(text, "你好 denco"),
        _ => panic!("variant 应为 Text"),
    }
    match decode_json_enum_(&bytes[1usize], config) {
        BorrowedEnum::Bytes(data) => assert_eq!(data, &[1u8, 2u8, 3u8]),
        _ => panic!("variant 应为 Bytes"),
    }
    match decode_json_enum_(&bytes[2usize], config) {
        BorrowedEnum::Pair(text, data) => {
            assert_eq!(text, "pair");
            assert_eq!(data, &[4u8, 5u8]);
        }
        _ => panic!("variant 应为 Pair"),
    }
    match decode_json_enum_(&bytes[3usize], config) {
        BorrowedEnum::Named { text, opt_text, id } => {
            assert_eq!(text, "named 🚀");
            assert_eq!(opt_text, Some("opt"));
            assert_eq!(id, 7u64);
        }
        _ => panic!("variant 应为 Named"),
    }
    match decode_json_enum_(&bytes[4usize], config) {
        BorrowedEnum::Named { text, opt_text, id } => {
            assert_eq!(text, "no-opt");
            assert_eq!(opt_text, None);
            assert_eq!(id, 8u64);
        }
        _ => panic!("variant 应为 Named"),
    }

    // arena 分配证据：借用 payload 必须落在传入的 arena 上。
    let arena = Bump::new();
    assert_eq!(arena.allocated_bytes(), 0usize);
    let parser = BorrowedEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedEnum<&Bump>>(decoder, &bytes[3usize])
        .expect("Named 借用 payload 解码不应失败");
    match decoded {
        BorrowedEnum::Named { text, .. } => assert_eq!(text, "named 🚀"),
        _ => panic!("variant 应为 Named"),
    }
    assert!(
        arena.allocated_bytes() > 0usize,
        "payload 借用必须分配在传入 arena 上"
    );
}

/// 测试 JSON null 配置下 `Option<&'a str>` payload 字段的 None。
/// Verify `Option<&'a str>` payload field `None` under the JSON null config.
///
/// - 目标 / Goal：`Named { opt_text: None }` 在 JSON null 表示（显式 null）下
///   解码为 `None`；`Some` 往返不丢值。
///   / `Named { opt_text: None }` decodes to `None` under explicit JSON null;
///   `Some` round-trips without loss.
/// - 手段 / Method：JSON null 配置 1 字节窗口编码两个 `Named` 值并 1 字节解码。
///   / With the JSON null config, 1-byte encode two `Named` values and decode
///   with a 1-byte window.
/// - 判定 / Criteria：`opt_text` 分别为 `None` 与 `Some("opt")`。
///   / `opt_text` is `None` and `Some("opt")` respectively.
#[test]
fn borrowed_enum_option_payload_() {
    let config = json_null_config_();
    for (value, want) in [
        (
            BorrowedEnum::<Global>::Named {
                text: "a",
                opt_text: None,
                id: 1u64,
            },
            None,
        ),
        (
            BorrowedEnum::<Global>::Named {
                text: "b",
                opt_text: Some("opt"),
                id: 2u64,
            },
            Some("opt"),
        ),
    ] {
        let bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_1byte_::<_, BorrowedEnum<'_, Global>>(&mut encoder)
        };
        let arena = Bump::new();
        let parser = BorrowedEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
        let decoded =
            decode_1byte_::<_, BorrowedEnum<&Bump>>(JsonDecoder::new(parser, config), &bytes)
                .expect("Option payload 字段解码不应失败");
        match decoded {
            BorrowedEnum::Named { opt_text, .. } => assert_eq!(opt_text, want),
            _ => panic!("variant 应为 Named"),
        }
    }
}

/// 测试 MP 三种 enum 表示（H / Array2 / Map1）下 payload 借用 leaf 的编解码。
/// Verify payload borrowed leaves under the three MP enum representations.
///
/// - 目标 / Goal：`MpEnumRepr::external_name()`（H，unit bare + Map1）、
///   `name_array()`（Array2）、`name_map()`（Map1）三种表示下，newtype / tuple /
///   struct variant 的借用 payload 都能 1 字节窗口编码并解码，分配进各自 arena。
///   / Under `MpEnumRepr::external_name()` (H), `name_array()` (Array2) and
///   `name_map()` (Map1), the borrowed payloads of newtype / tuple / struct
///   variant encode and decode under 1-byte windows and allocate into their own
///   arenas.
/// - 手段 / Method：每种表示编码 3 个带 payload 的值，fresh `Bump` 上 1 字节解码。
///   / Encode three payload-bearing values per representation and 1-byte decode
///   on fresh `Bump`s.
/// - 判定 / Criteria：三条解码结果的借用字段正确；每个 arena 有分配。
///   / The borrowed fields of all three decodes match; every arena has
///   allocations.
#[test]
fn borrowed_enum_mp_reprs_() {
    let values = [
        BorrowedEnum::<Global>::Pair("你好", &[7u8, 8u8]),
        BorrowedEnum::<Global>::Text("mp-text"),
        BorrowedEnum::<Global>::Named {
            text: "mp-named",
            opt_text: Some("o"),
            id: 9u64,
        },
    ];
    for enum_repr in [
        MpEnumRepr::external_name(),
        MpEnumRepr::name_array(),
        MpEnumRepr::name_map(),
    ] {
        for value in &values {
            let config = MpFormatConfig::map_tag_default().with_enum_repr(enum_repr);
            let bytes = {
                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                encode_1byte_::<_, BorrowedEnum<'_, Global>>(&mut encoder)
            };
            let arena = Bump::new();
            let parser = BorrowedEnum::<&Bump>::denco_decoder_in(&arena, &config.message);
            let decoded =
                decode_1byte_::<_, BorrowedEnum<&Bump>>(MpDecoder::new(parser, config), &bytes)
                    .unwrap_or_else(|_| {
                        panic!("MP enum 表示 {enum_repr:?} 的借用 payload 解码不应失败")
                    });
            match (&decoded, value) {
                (BorrowedEnum::Pair(text, data), BorrowedEnum::Pair(want_text, want_data)) => {
                    assert_eq!(*text, *want_text);
                    assert_eq!(*data, *want_data);
                }
                (BorrowedEnum::Text(text), BorrowedEnum::Text(want)) => {
                    assert_eq!(text, want);
                }
                (
                    BorrowedEnum::Named { text, opt_text, id },
                    BorrowedEnum::Named {
                        text: want_text,
                        opt_text: want_opt,
                        id: want_id,
                    },
                ) => {
                    assert_eq!(text, want_text);
                    assert_eq!(opt_text, want_opt);
                    assert_eq!(id, want_id);
                }
                _ => panic!("variant 形态不一致"),
            }
            assert!(
                arena.allocated_bytes() > 0usize,
                "MP enum 表示 {enum_repr:?} 的借用 payload 分配必须进入 arena"
            );
        }
    }
}

/// 测试旧入口 `denco_decoder`（`A = Global`）对 enum payload 借用可用。
/// Verify the legacy `denco_decoder` entry (`A = Global`) for borrowed enum payloads.
///
/// - 目标 / Goal：`BorrowedEnum<'a, Global>` 走旧入口（`DefaultProvider`，要求
///   `A: Default`）解码 `Text` / `Pair` / `Named` 的借用 payload，值正确。
///   / `BorrowedEnum<'a, Global>` via the legacy entry (`DefaultProvider`,
///   requires `A: Default`) decodes the borrowed payloads of `Text` / `Pair` /
///   `Named` correctly.
/// - 手段 / Method：JSON 1 字节编码后用 `::<Global>::denco_decoder` 1 字节解码。
///   / JSON 1-byte encode, then 1-byte decode with `::<Global>::denco_decoder`.
/// - 判定 / Criteria：三条解码结果的借用 payload 正确。
///   / The borrowed payloads of all three decodes match.
#[test]
fn borrowed_enum_old_entry_() {
    let json = JsonFormatConfig::compact_default();
    for (value, want) in [
        (BorrowedEnum::<Global>::Text("legacy"), "Text"),
        (BorrowedEnum::<Global>::Pair("p", &[1u8]), "Pair"),
        (
            BorrowedEnum::<Global>::Named {
                text: "n",
                opt_text: None,
                id: 3u64,
            },
            "Named",
        ),
    ] {
        let bytes = {
            let generator = value.denco_encoder(&json.message);
            let mut encoder = JsonEncoder::new(generator, json);
            encode_1byte_::<_, BorrowedEnum<'_, Global>>(&mut encoder)
        };
        let parser = BorrowedEnum::<Global>::denco_decoder(&json.message);
        let decoded = decode_1byte_::<_, BorrowedEnum<'static, Global>>(
            JsonDecoder::new(parser, json),
            &bytes,
        )
        .expect("旧入口 enum payload 借用解码不应失败");
        match decoded {
            BorrowedEnum::Text(text) => {
                assert_eq!(want, "Text");
                assert_eq!(text, "legacy");
            }
            BorrowedEnum::Pair(text, data) => {
                assert_eq!(want, "Pair");
                assert_eq!(text, "p");
                assert_eq!(data, &[1u8][..]);
            }
            BorrowedEnum::Named { text, id, .. } => {
                assert_eq!(want, "Named");
                assert_eq!(text, "n");
                assert_eq!(id, 3u64);
            }
            BorrowedEnum::Bytes(_) | BorrowedEnum::Owned(_) => panic!("variant 形态不一致"),
        }
    }
}

/// 测试 1 字节 demand 异步驱动下 enum payload 借用 leaf 的解码。
/// Verify borrowed enum payload decoding under a 1-byte-demand async driver.
///
/// - 目标 / Goal：JSON 与 MP（H 表示）两条异步路径解码 enum payload 借用值；
///   借用输出跨 `await` 后仍指向 arena。
///   / Both async paths (JSON and MP with the H representation) decode borrowed
///   enum payloads; borrowed outputs still point into the arena after `await`s.
/// - 手段 / Method：`Global` 借用值同步 1 字节编码；异步逐字节喂入解码。
///   / Sync-encode `Global` borrowed values with 1-byte windows; feed them byte
///   by byte asynchronously.
/// - 判定 / Criteria：两条异步解码的借用字段正确、arena 有分配。
///   / Both async results match and their arenas have allocations.
#[test]
fn borrowed_enum_async_1byte_() {
    let json = JsonFormatConfig::compact_default();
    let value = BorrowedEnum::<Global>::Pair("异步", &[9u8, 10u8]);
    let json_bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, BorrowedEnum<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedEnum::<&Bump>::denco_decoder_in(&arena, &json.message);
    let decoded = decode_async_1byte_output_(JsonDecoder::new(parser, json), &json_bytes);
    match decoded {
        BorrowedEnum::Pair(text, data) => {
            assert_eq!(text, "异步");
            assert_eq!(data, &[9u8, 10u8]);
        }
        _ => panic!("variant 应为 Pair"),
    }
    assert!(arena.allocated_bytes() > 0usize);

    let mp = MpFormatConfig::map_tag_default().with_enum_repr(MpEnumRepr::external_name());
    let named_bytes = {
        let value = BorrowedEnum::<Global>::Named {
            text: "async-h",
            opt_text: Some("o"),
            id: 5u64,
        };
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, BorrowedEnum<'_, Global>>(&mut encoder)
    };
    let arena = Bump::new();
    let parser = BorrowedEnum::<&Bump>::denco_decoder_in(&arena, &mp.message);
    let decoded = decode_async_1byte_output_(MpDecoder::new(parser, mp), &named_bytes);
    match decoded {
        BorrowedEnum::Named { text, id, .. } => {
            assert_eq!(text, "async-h");
            assert_eq!(id, 5u64);
        }
        _ => panic!("variant 应为 Named"),
    }
    assert!(arena.allocated_bytes() > 0usize);
}
