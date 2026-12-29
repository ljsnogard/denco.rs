//! 父 struct / 容器内嵌 enum（含容器 payload）的解码收尾回归。
//!
//! Regression for decoding enums with container payloads nested inside a parent
//! struct / container.
//!
//! 背景：tuple variant 的 payload 是嵌套的 2 元数组。修复前，enum 解码子机在
//! 处理完最后一个元素后直接进入 `UnionEnd`，把 payload 自己的 `SeqEnd` 误当成
//! union 结束并返回 `Done`，残留 union 的 `SeqEnd`；顶层解码不校验残留而掩盖
//! 问题，嵌套在父机时父机在 `Fields` 状态收到残留 `SeqEnd` 报 `UnexpectedToken`。
//! 本文件覆盖嵌套场景下 JSON/MP（三种布局）、1 字节窗口、同步/异步与
//! `Option<enum>` / `Vec<enum>` 元素位置。
//!
//! Background: a tuple variant's payload is a nested 2-element array. Before the
//! fix the enum sub-machine moved to `UnionEnd` right after the last element,
//! mistaking the payload's own `SeqEnd` for the union end and returning `Done`,
//! leaving the union's `SeqEnd` unconsumed. Top-level decoding hides the defect
//! (it does not check trailing events) while a nested parent reports
//! `UnexpectedToken`. This file covers the nested case across JSON/MP (three
//! layouts), 1-byte windows, sync/async, and `Option<enum>` / `Vec<enum>`
//! element positions.

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

#[path = "../../json_denco/tests/support/mod.rs"]
mod support;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// enum 的容器 payload：unit / 标量 / tuple / struct / Vec。
/// Container payloads of the enum: unit / scalar / tuple / struct / Vec.
#[derive(Debug, PartialEq, Encode, Decode)]
enum Kind {
    Unit,
    Num(u64),
    Pair(u64, bool),
    Named { id: u64, tags: Vec<u64> },
    Bytes(Vec<u8>),
}

/// 父 struct：enum 作为字段（修复前嵌套解码失败的场景）。
/// Parent struct with the enum as a field (the scenario that failed before).
#[derive(Debug, PartialEq, Encode, Decode)]
struct Envelope {
    id: u64,
    kind: Kind,
}

/// 两层嵌套：父 struct 中再套一个含 enum 字段的 struct。
/// Two-level nesting: a parent struct holding another struct with an enum field.
#[derive(Debug, PartialEq, Encode, Decode)]
struct Outer {
    inner: Envelope,
    tail: u64,
}

/// enum 出现在 `Option` 与 `Vec` 元素位置。
/// Enum in `Option` and `Vec` element positions.
#[derive(Debug, PartialEq, Encode, Decode)]
struct KindHolder {
    maybe: Option<Envelope>,
    list: Vec<Kind>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 1 字节输出窗口的同步编码。
/// Sync encode through a 1-byte output window.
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
/// Sync decode through a 1-byte input window.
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
            if pos >= bytes.len() {
                // 驱动下一轮传入空切片，状态机应在本轮内完成。
                match machine.feed(&[]) {
                    Ok(DecodeMachineStatus::Success { .. }) => break,
                    Ok(DecodeMachineStatus::Progress { read, .. }) => {
                        if read == 0usize {
                            panic!("输入耗尽后解码仍未完成");
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    decoder
        .try_into_output()
        .map_err(|_| panic!("Success 后必须能取走输出"))
}

/// 把 async future 在栈上轮询到就绪。
/// Poll an immediately-ready async future to completion on the stack.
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

/// 真实异步编码（wrapper → `TrEncoder`，1 字节段）。
/// Real async encode (wrapper -> `TrEncoder`, 1-byte segments).
fn encode_async_bytes_<T, E>(mut encoder: E) -> Vec<u8>
where
    E: TrEncoder<T>,
{
    let mut buf = [0u8; 512usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(support::encode_async_::<_, T, _, _>(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步编码失败：{error:?}"));
    buf[..sum].to_vec()
}

/// 真实异步解码（任意 wrapper；`SliceBuffRead` 1 字节 demand）。
/// Real async decode (any wrapper; `SliceBuffRead` with 1-byte demand).
fn decode_async_value_<D, T>(decoder: D, bytes: &[u8]) -> D::Output
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    let mut reader = SliceBuffRead::new(bytes);
    block_on_(support::decode_async_(
        decoder,
        &mut reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步解码失败：{error:?}"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 样本与配置
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 覆盖五种 variant 形态的样本。
/// Samples covering all five variant shapes.
fn kinds_() -> Vec<Kind> {
    vec![
        Kind::Unit,
        Kind::Num(42u64),
        Kind::Pair(1u64, true),
        Kind::Named {
            id: 7u64,
            tags: vec![1u64, 2u64],
        },
        Kind::Bytes(vec![0x68u8, 0x69u8]),
    ]
}

fn json_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// MP 的三种 struct 布局（MapTag / Array / MapName）。
/// The three MP struct layouts (MapTag / Array / MapName).
fn mp_configs_() -> [MpFormatConfig; 3usize] {
    [
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::array_default(),
        MpFormatConfig::map_name_default(),
    ]
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 1 字节窗口下父 struct 内嵌 enum 容器 payload 的同步/异步往返。
/// Verify JSON sync/async round-trips of enums with container payloads nested in
/// a parent struct through 1-byte windows.
///
/// - 目标 / Goal：修复后所有 variant 形态（含 tuple/struct/Vec payload）嵌套在
///   父 struct 时都能解回原值；同步 1 字节窗口与异步驱动结果一致。
///   / After the fix every variant shape (including tuple/struct/Vec payloads)
///   nested in a parent struct decodes back; sync 1-byte and async drivers agree.
/// - 手段 / Method：对每种 variant 构造 `Envelope`，1 字节窗口编码后分别同步
///   解码与异步解码；再对两层嵌套 `Outer` 重复一次。
///   / Build an `Envelope` per variant, encode through 1-byte windows, then
///   decode both synchronously and asynchronously; repeat for two-level `Outer`.
/// - 判定 / Criteria：同步/异步解码结果都等于原值。
///   / Both sync and async decodes equal the original value.
#[test]
fn nested_enum_container_payload_json_() {
    let config = json_config_();
    for (index, kind) in kinds_().into_iter().enumerate() {
        let value = Envelope {
            id: index as u64,
            kind,
        };
        let bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_1byte_::<_, Envelope>(&mut encoder)
        };
        let async_bytes = {
            let generator = value.denco_encoder(&config.message);
            encode_async_bytes_::<Envelope, _>(JsonEncoder::new(generator, config))
        };
        assert_eq!(async_bytes, bytes, "JSON 异步编码必须与同步字节一致");

        let sync = decode_1byte_::<_, Envelope>(
            JsonDecoder::new(Envelope::denco_decoder(&config.message), config),
            &bytes,
        )
        .unwrap_or_else(|error| panic!("嵌套 enum JSON 同步解码失败：{error:?}"));
        assert_eq!(sync, value);

        let async_decoded = decode_async_value_::<_, Envelope>(
            JsonDecoder::new(Envelope::denco_decoder(&config.message), config),
            &bytes,
        );
        assert_eq!(async_decoded, value);

        let outer = Outer {
            inner: value,
            tail: 9u64,
        };
        let outer_bytes = {
            let generator = outer.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_1byte_::<_, Outer>(&mut encoder)
        };
        let outer_decoded = decode_1byte_::<_, Outer>(
            JsonDecoder::new(Outer::denco_decoder(&config.message), config),
            &outer_bytes,
        )
        .unwrap_or_else(|error| panic!("两层嵌套 enum JSON 解码失败：{error:?}"));
        assert_eq!(outer_decoded, outer);
    }
}

/// 验证 MP 三种 struct 布局下父 struct 内嵌 enum 容器 payload 的同步/异步往返。
/// Verify MP sync/async round-trips of nested enum container payloads under all
/// three struct layouts.
///
/// - 目标 / Goal：MapTag / Array / MapName 三种布局下，父 struct 内嵌 enum
///   （含 tuple/struct/Vec payload）都能 1 字节窗口解回，且同步/异步一致。
///   / Under MapTag / Array / MapName, nested enums (with tuple/struct/Vec
///   payloads) decode through 1-byte windows and sync/async agree.
/// - 手段 / Method：对每种配置与每个 variant 组合做 1 字节窗口编码 + 同步/异步
///   解码；再验证两层嵌套。
///   / For each config and variant, do 1-byte-window encode + sync/async decode;
///   then verify two-level nesting.
/// - 判定 / Criteria：所有组合都等于原值。
///   / Every combination equals the original value.
#[test]
fn nested_enum_container_payload_mp_() {
    for config in mp_configs_() {
        for (index, kind) in kinds_().into_iter().enumerate() {
            let value = Envelope {
                id: index as u64,
                kind,
            };
            let bytes = {
                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                encode_1byte_::<_, Envelope>(&mut encoder)
            };
            let sync = decode_1byte_::<_, Envelope>(
                MpDecoder::new(Envelope::denco_decoder(&config.message), config),
                &bytes,
            )
            .unwrap_or_else(|error| {
                panic!(
                    "嵌套 enum MP 同步解码失败（layout={:?}）：{error:?}",
                    config.layout
                )
            });
            assert_eq!(sync, value);

            let async_decoded = decode_async_value_::<_, Envelope>(
                MpDecoder::new(Envelope::denco_decoder(&config.message), config),
                &bytes,
            );
            assert_eq!(async_decoded, value);

            let outer = Outer {
                inner: value,
                tail: 9u64,
            };
            let outer_bytes = {
                let generator = outer.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                encode_1byte_::<_, Outer>(&mut encoder)
            };
            let outer_decoded = decode_1byte_::<_, Outer>(
                MpDecoder::new(Outer::denco_decoder(&config.message), config),
                &outer_bytes,
            )
            .unwrap_or_else(|error| {
                panic!(
                    "两层嵌套 enum MP 解码失败（layout={:?}）：{error:?}",
                    config.layout
                )
            });
            assert_eq!(outer_decoded, outer);
        }
    }
}

/// 验证 enum 出现在 `Option` / `Vec` 元素位置时也能正确收尾。
/// Verify enums in `Option` / `Vec` element positions also finish correctly.
///
/// - 目标 / Goal：父 struct 内 `Option<含 enum 的 struct>` 与 `Vec<enum>` 两种
///   元素位置的解码不受残留 `SeqEnd` 影响。
///   / `Option<struct with enum>` and `Vec<enum>` element positions in a parent
///   struct are not affected by a leftover `SeqEnd`.
/// - 手段 / Method：JSON 与 MP（MapTag）各构造 `KindHolder`，1 字节窗口编码后
///   同步解码；`maybe` 用 `Some`（`option_repr` 不影响本用例）。
///   / Build `KindHolder` for JSON and MP (MapTag), encode through 1-byte windows
///   and sync-decode; `maybe` uses `Some` (option_repr does not matter here).
/// - 判定 / Criteria：解码结果等于原值。
///   / Decoding equals the original value.
#[test]
fn nested_enum_option_vec_positions_() {
    let value = KindHolder {
        maybe: Some(Envelope {
            id: 1u64,
            kind: Kind::Pair(2u64, false),
        }),
        list: kinds_(),
    };

    let json = json_config_();
    let json_bytes = {
        let generator = value.denco_encoder(&json.message);
        let mut encoder = JsonEncoder::new(generator, json);
        encode_1byte_::<_, KindHolder>(&mut encoder)
    };
    let json_decoded = decode_1byte_::<_, KindHolder>(
        JsonDecoder::new(KindHolder::denco_decoder(&json.message), json),
        &json_bytes,
    )
    .unwrap_or_else(|error| panic!("Option/Vec 元素位置 JSON 解码失败：{error:?}"));
    assert_eq!(json_decoded, value);

    let mp = MpFormatConfig::map_tag_default();
    let mp_bytes = {
        let generator = value.denco_encoder(&mp.message);
        let mut encoder = MpEncoder::new(generator, mp);
        encode_1byte_::<_, KindHolder>(&mut encoder)
    };
    let mp_decoded = decode_1byte_::<_, KindHolder>(
        MpDecoder::new(KindHolder::denco_decoder(&mp.message), mp),
        &mp_bytes,
    )
    .unwrap_or_else(|error| panic!("Option/Vec 元素位置 MP 解码失败：{error:?}"));
    assert_eq!(mp_decoded, value);
}
