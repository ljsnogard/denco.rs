//! owned 编码输出（`EncodeValue::OwnedString` / `OwnedBytes`）跨 feed 往返测试。
//!
//! `DisplayFromStr`、`FromInto`、`TryFromInto`、`Hex` 等适配器会合成临时字符串 /
//! 字节串，经 [`EncodeAction::into_owned`] 放入 owned 动作；format 产品机必须把
//! owned 数据持有到写入完成，因此要在 **1 字节输出窗口** 下验证跨 feed 往返：
//!
//! * JSON 紧凑与 MP MapTag 两种布局的精确 wire 与 1 字节窗口往返；
//! * 自定义 allocator（`&Bump`）下的 `Hex` 解码与往返；
//! * 真实异步驱动（`support::encode_async_` / `decode_async_`）下的 owned 往返；
//! * `TryFromInto` 解码失败（`validation_failed`）与编码失败（`EncodeAction::Fail`
//!   经格式产品机转成 `JsonEncodeKind::Message`）。
//!
//! Tests for owned encode payloads (`EncodeValue::OwnedString` / `OwnedBytes`)
//! produced by adapters: exact wire and 1-byte-window round-trips on JSON and MP,
//! custom allocator decoding, an async driver round-trip, and `TryFromInto`
//! conversion failures on both directions.

use core::alloc::Allocator;
use std::{alloc::Global, net::IpAddr};

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    adapters::{DisplayFromStr, FromInto, Hex, TryFromInto},
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{DecodeCtx, TrDecode, TrEncode, TrMessageError},
};
use bumpalo::Bump;
use denco_derive::{Decode, Encode};
use json_denco::{
    JsonEncodeError, JsonEncodeKind,
    message::{
        JsonDecoder, JsonEncoder, JsonFormatConfig, JsonMessageDecodeError, JsonMessageDecodeKind,
    },
};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig, MpMessageDecodeError};

#[path = "../../json_denco/tests/support/mod.rs"]
mod support;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 目标类型与转换实现
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `FromInto<String>` 的目标：编码时先转成 owned `String` 临时表示再写出。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Label(String);

impl From<String> for Label {
    fn from(value: String) -> Self {
        Label(value)
    }
}

impl From<Label> for String {
    fn from(value: Label) -> Self {
        value.0
    }
}

/// `TryFromInto<String>` 的目标：字符串长度不超过 4 才合法。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ShortLabel(String);

impl From<ShortLabel> for String {
    fn from(value: ShortLabel) -> Self {
        value.0
    }
}

impl TryFrom<String> for ShortLabel {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() <= 4usize {
            Ok(ShortLabel(value))
        } else {
            Err("短标签最多 4 字节")
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 被测结构
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 覆盖 owned 编码适配器的结构：`DisplayFromStr` / `FromInto` / `TryFromInto` /
/// `Hex` 都会合成 owned 字符串。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OwnedText {
    #[denco(as = DisplayFromStr)]
    addr_: IpAddr,
    #[denco(as = FromInto<String>)]
    label_: Label,
    #[denco(as = TryFromInto<String>)]
    short_: ShortLabel,
    #[denco(as = Hex)]
    raw_: Vec<u8>,
}

/// 只含 `TryFromInto<String>` 字段：用于非法文本解码失败断言。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ShortOnly {
    #[denco(as = TryFromInto<String>)]
    short_: ShortLabel,
}

/// `u16` 目标经 `TryFromInto<u8>` 编码：值 >255 时编码转换失败。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NarrowOnly {
    #[denco(as = TryFromInto<u8>)]
    value_: u16,
}

/// 自定义 allocator 下的 owned 编码：`Hex` 把 `Vec<u8, A>` 写成 owned 文本。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OwnedArena<A: Allocator> {
    #[denco(as = Hex)]
    raw_: Vec<u8, A>,
    #[denco(as = DisplayFromStr)]
    addr_: IpAddr,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// FNV-1a32 tag 解析（MP MapTag 布局，测试内自包含）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 在已有 hash 上继续吸收字节。
fn fnv1a32_update_(hash: u32, bytes: &[u8]) -> u32 {
    let mut hash = hash;
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193u32);
    }
    hash
}

/// 计算 FNV-1a32。
fn fnv1a32_(bytes: &[u8]) -> u32 {
    fnv1a32_update_(0x811c_9dc5u32, bytes)
}

/// 按 schema 算法解析一组字段名的 u16 tag。
fn resolve_tags16_(names: &[&str]) -> Vec<u32> {
    let mask = 0xffffu32;
    let mut assigned: Vec<Option<u32>> = vec![None; names.len()];
    for (index, name) in names.iter().enumerate() {
        let base = fnv1a32_(name.as_bytes());
        let mut salt = 0u32;
        loop {
            let candidate = if salt == 0u32 {
                base & mask
            } else {
                let hash = fnv1a32_update_(base, &[0x1fu8]);
                fnv1a32_update_(hash, &salt.to_be_bytes()) & mask
            };
            if !assigned.contains(&Some(candidate)) {
                assigned[index] = Some(candidate);
                break;
            }
            salt += 1u32;
        }
    }
    assigned.into_iter().map(|tag| tag.unwrap()).collect()
}

/// 编码 MP 字符串（fixstr；本文件测试字符串均 ≤31 字节）。
fn mp_str_(text: &str) -> Vec<u8> {
    assert!(text.len() <= 31usize, "测试只构造 fixstr");
    let mut out = Vec::with_capacity(1usize + text.len());
    out.push(0xa0u8 | text.len() as u8);
    out.extend_from_slice(text.as_bytes());
    out
}

/// 构造一个 MP MapTag struct：`entries` 为 `(字段名, 已编码的 MP 值字节)`。
fn mp_map_tag_struct_(fields: &[&str], entries: &[(&str, &[u8])]) -> Vec<u8> {
    let tags = resolve_tags16_(fields);
    let mut out = Vec::new();
    assert!(entries.len() <= 15usize, "测试只构造 fixmap");
    out.push(0x80u8 | entries.len() as u8);
    for (name, value) in entries {
        let index = fields
            .iter()
            .position(|field| field == name)
            .unwrap_or_else(|| panic!("字段 {name} 不在声明列表"));
        let tag = tags[index] as u16;
        out.push(0xcdu8);
        out.extend_from_slice(&tag.to_be_bytes());
        out.extend_from_slice(value);
    }
    out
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

/// 1 字节输出窗口的同步编码（错误经 `Result` 返回，供 `EncodeAction::Fail` 断言）。
fn try_encode_1byte_<E, T>(encoder: &mut E) -> Result<Vec<u8>, E::Error>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1usize];
        match machine.feed(&mut tx)? {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return Ok(out);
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
                    if read == 0usize {
                        panic!(
                            "解码未前进（pos={pos}, len={}, 输入可能被截断或 wire 形状不符）",
                            bytes.len()
                        );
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

/// 构造 JSON 紧凑配置（`OptionRepr::Absent`）。
fn json_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// 构造 MP MapTag 配置（`OptionRepr::Absent`）。
fn mp_map_tag_config_() -> MpFormatConfig {
    MpFormatConfig::map_tag_default()
}

/// 走 trait 入口的 JSON 1 字节窗口编码。
fn encode_json_<T: TrEncode>(value: &T, json: JsonFormatConfig) -> Vec<u8> {
    let generator = <T as TrEncode<T>>::encoder_with_ctx(value, json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    encode_1byte_::<_, T>(&mut encoder)
}

/// 走 trait 入口的 JSON 1 字节窗口编码，返回错误。
fn try_encode_json_<T: TrEncode>(
    value: &T,
    json: JsonFormatConfig,
) -> Result<Vec<u8>, JsonEncodeError> {
    let generator = <T as TrEncode<T>>::encoder_with_ctx(value, json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    try_encode_1byte_::<_, T>(&mut encoder)
}

/// 走 trait 入口的 JSON 1 字节窗口解码（`Alloc = Global`）。
fn decode_json_<T>(bytes: &[u8], json: JsonFormatConfig) -> Result<T, JsonMessageDecodeError>
where
    T: TrDecode<Alloc = Global>,
{
    let parser = T::decoder_with_ctx(DecodeCtx::value(json.message, Global));
    let decoder = JsonDecoder::new(parser, json);
    decode_1byte_(decoder, bytes)
}

/// 走 trait 入口的 MP 1 字节窗口编码。
fn encode_mp_<T: TrEncode>(value: &T, mp: MpFormatConfig) -> Vec<u8> {
    let generator = <T as TrEncode<T>>::encoder_with_ctx(value, mp.message);
    let mut encoder = MpEncoder::new(generator, mp);
    encode_1byte_::<_, T>(&mut encoder)
}

/// 走 trait 入口的 MP 1 字节窗口解码（`Alloc = Global`）。
fn decode_mp_<T>(bytes: &[u8], mp: MpFormatConfig) -> Result<T, MpMessageDecodeError>
where
    T: TrDecode<Alloc = Global>,
{
    let parser = T::decoder_with_ctx(DecodeCtx::value(mp.message, Global));
    let decoder = MpDecoder::new(parser, mp);
    decode_1byte_(decoder, bytes)
}

/// 构造 [`OwnedText`] 样例。
fn owned_text_sample_() -> OwnedText {
    OwnedText {
        addr_: "127.0.0.1".parse::<IpAddr>().expect("地址字面量合法"),
        label_: Label("hello-owned".to_string()),
        short_: ShortLabel("abcd".to_string()),
        raw_: vec![0xde, 0xad, 0xbe, 0xef],
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 owned 编码在 JSON 1 字节窗口下跨 feed 往返且 wire 精确。
/// Verify owned encode payloads round-trip across 1-byte JSON feeds with exact wire.
///
/// - 目标 / Goal：`DisplayFromStr` / `FromInto<String>` / `TryFromInto<String>` /
///   `Hex` 合成的 owned 字符串能在 1 字节输出窗口下完整写出，解码回原值。
///   / Owned strings synthesized by the four adapters are fully written under a
///   1-byte output window and decode back to the original value.
/// - 手段 / Method：构造样例，1 字节窗口编码并与期望 JSON 字面量逐字节比较；
///   再 1 字节窗口解码回读。
///   / Encode the sample with 1-byte windows, compare byte-wise with the expected
///   JSON literal, then decode with 1-byte windows.
/// - 判定 / Criteria：字节等于期望字面量，解码结果等于原值。
///   / Bytes equal the expected literal and the decoded value equals the sample.
#[test]
fn owned_encode_json_1byte_roundtrip_() {
    let json = json_config_();
    let value = owned_text_sample_();
    let wire = encode_json_(&value, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"addr_":"127.0.0.1","label_":"hello-owned","short_":"abcd","raw_":"deadbeef"}"#
            .as_slice()
    );
    let decoded: OwnedText = decode_json_(&wire, json).expect("owned 编码往返解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证 owned 编码在 MP MapTag 1 字节窗口下跨 feed 往返且 wire 精确。
/// Verify owned encode payloads round-trip across 1-byte MP MapTag feeds with exact wire.
///
/// - 目标 / Goal：MP 下 `DisplayFromStr` / `FromInto` / `TryFromInto` / `Hex` 的
///   owned 字符串同样跨 feed 正确写出并解回原值。
///   / Under MP the four adapters' owned strings also survive 1-byte feeds and
///   decode back.
/// - 手段 / Method：手工构造期望的 MP MapTag fixmap（字段 tag + fixstr 值），
///   与 1 字节窗口编码结果比较；再 1 字节窗口解码。
///   / Build the expected MP MapTag fixmap by hand and compare it with the
///   1-byte-window encode output, then decode with 1-byte windows.
/// - 判定 / Criteria：字节等于手工构造的期望 wire，解码结果等于原值。
///   / Bytes equal the hand-built wire and the decoded value equals the sample.
#[test]
fn owned_encode_mp_1byte_roundtrip_() {
    let mp = mp_map_tag_config_();
    let value = owned_text_sample_();
    let wire = encode_mp_(&value, mp);

    let fields = ["addr_", "label_", "short_", "raw_"];
    let addr = mp_str_("127.0.0.1");
    let label = mp_str_("hello-owned");
    let short = mp_str_("abcd");
    let raw = mp_str_("deadbeef");
    let expected = mp_map_tag_struct_(
        &fields,
        &[
            ("addr_", addr.as_slice()),
            ("label_", label.as_slice()),
            ("short_", short.as_slice()),
            ("raw_", raw.as_slice()),
        ],
    );
    assert_eq!(wire, expected);

    let decoded: OwnedText = decode_mp_(&wire, mp).expect("owned 编码 MP 往返解码不应失败");
    assert_eq!(decoded, value);
}

/// 验证自定义 allocator 下 `Hex` 的 owned 编码往返与 arena 分配。
/// Verify owned `Hex` round-trip and arena allocation under a custom allocator.
///
/// - 目标 / Goal：`OwnedArena<&Bump>` 的 `Hex` 字段把 `Vec<u8, &Bump>` 写成 owned
///   文本；解码时字节分配进入 `Bump`，`DisplayFromStr` 走 Global 子上下文。
///   / In `OwnedArena<&Bump>`, `Hex` writes `Vec<u8, &Bump>` as owned text and
///   decodes bytes into the `Bump`, while `DisplayFromStr` projects a Global child
///   context.
/// - 手段 / Method：1 字节窗口解码 JSON 字面量到 `OwnedArena<&Bump>`（`Bump`
///   作为 `DecodeCtx::value` 的 allocator），断言字节与 `allocated_bytes()`,
///   再 1 字节窗口编码回读。
///   / Decode the JSON literal into `OwnedArena<&Bump>` via 1-byte windows with the
///   `Bump` as the allocator, check bytes and `allocated_bytes()`, then re-encode.
/// - 判定 / Criteria：字段值正确、arena 有分配、重新编码字节等于原字面量。
///   / Fields match, the arena allocated memory, and re-encoding matches the
///   original literal.
#[test]
fn owned_encode_custom_allocator_() {
    let json = json_config_();
    let bytes = br#"{"raw_":"010203","addr_":"10.0.0.1"}"#;
    let arena = Bump::new();
    let parser =
        <OwnedArena<&Bump> as TrDecode>::decoder_with_ctx(DecodeCtx::value(json.message, &arena));
    let decoder = JsonDecoder::new(parser, json);
    let decoded = decode_1byte_::<_, OwnedArena<&Bump>>(decoder, bytes)
        .expect("自定义 allocator 解码不应失败");
    assert_eq!(&decoded.raw_[..], &[1u8, 2u8, 3u8]);
    assert_eq!(
        decoded.addr_,
        "10.0.0.1".parse::<IpAddr>().expect("地址合法")
    );
    assert!(
        arena.allocated_bytes() > 0usize,
        "Hex 解码的字节应分配进入传入的 arena"
    );

    let wire = encode_json_(&decoded, json);
    assert_eq!(wire.as_slice(), bytes.as_slice());
}

/// 验证 `TryFromInto` 解码转换失败返回 `validation_failed`。
/// Verify a failed `TryFromInto` decode conversion reports `validation_failed`.
///
/// - 目标 / Goal：长于 4 字节的输入不能转成 `ShortLabel`，解码必须失败而不是
///   产出截断值。
///   / An input longer than 4 bytes cannot convert into `ShortLabel`; decoding
///   must fail rather than truncate.
/// - 手段 / Method：1 字节窗口解码 `{"short_":"toolong"}`。
///   / Decode `{"short_":"toolong"}` with 1-byte windows.
/// - 判定 / Criteria：错误 kind 是
///   `Message(TrMessageError::validation_failed("TryFromInto"))`。
///   / The error kind equals
///   `Message(TrMessageError::validation_failed("TryFromInto"))`.
#[test]
fn try_from_into_decode_failure_() {
    let json = json_config_();
    let error = decode_json_::<ShortOnly>(br#"{"short_":"toolong"}"#, json)
        .expect_err("超长输入必须转换失败");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::validation_failed("TryFromInto"))
    );

    let ok: ShortOnly = decode_json_(br#"{"short_":"ok"}"#, json).expect("合法短标签应可解码");
    assert_eq!(
        ok,
        ShortOnly {
            short_: ShortLabel("ok".to_string()),
        }
    );
}

/// 验证 `TryFromInto` 编码转换失败经 `EncodeAction::Fail` 上报。
/// Verify a failed `TryFromInto` encode conversion is reported via `EncodeAction::Fail`.
///
/// - 目标 / Goal：`NarrowOnly { value_: 300 }` 无法转成 `u8`，JSON 编码必须返回
///   校验错误而不是写出错误数值。
///   / `NarrowOnly { value_: 300 }` cannot convert to `u8`; JSON encoding must
///   report a validation error instead of writing a wrapped value.
/// - 手段 / Method：1 字节窗口编码 `300` 并检查错误；再解码 `{"value_":7}` 验证
///   合法路径。
///   / Encode `300` with 1-byte windows and inspect the error; then decode
///   `{"value_":7}` for the valid path.
/// - 判定 / Criteria：编码错误 kind 是
///   `JsonEncodeKind::Message(TrMessageError::validation_failed("TryFromInto"))`；
///   合法值解码为 `7`。
///   / The encode error kind equals
///   `JsonEncodeKind::Message(TrMessageError::validation_failed("TryFromInto"))`; the
///   valid input decodes to `7`.
#[test]
fn try_from_into_encode_failure_() {
    let json = json_config_();
    let error = try_encode_json_(&NarrowOnly { value_: 300u16 }, json)
        .expect_err("u16 300 无法转成 u8，编码必须失败");
    assert_eq!(
        error.kind(),
        JsonEncodeKind::Message(TrMessageError::validation_failed("TryFromInto"))
    );

    let ok: NarrowOnly = decode_json_(br#"{"value_":7}"#, json).expect("合法 u8 范围应可解码");
    assert_eq!(ok, NarrowOnly { value_: 7u16 });
    let wire = encode_json_(&ok, json);
    assert_eq!(wire.as_slice(), br#"{"value_":7}"#.as_slice());
}

/// 验证真实异步驱动下 owned 编码的 JSON 往返。
/// Verify owned encoding round-trips through a real async driver on JSON.
///
/// - 目标 / Goal：同一份派生状态机与 owned 适配器在 `SliceBuffWrite` /
///   `SliceBuffRead` 异步驱动下产出与同步一致的字节与解码结果。
///   / The same derived state machines and owned adapters produce the same bytes
///   and decoded value under the async driver as under sync decoding.
/// - 手段 / Method：用 `support::encode_async_` 编码样例到 256 字节缓冲，与期望
///   JSON 字面量比较；再用 `support::decode_async_` 解码回读。
///   / Encode the sample via `support::encode_async_` into a 256-byte buffer,
///   compare with the expected JSON literal, then decode via `decode_async_`.
/// - 判定 / Criteria：异步编码字节等于期望字面量，异步解码结果等于原值。
///   / The async bytes equal the expected literal and the async decode equals the
///   sample.
#[test]
fn owned_encode_async_driver_roundtrip_() {
    let json = json_config_();
    let value = owned_text_sample_();

    let generator = <OwnedText as TrEncode<OwnedText>>::encoder_with_ctx(&value, json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    let mut buf = [0u8; 256usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let written = block_on_(support::encode_async_::<_, OwnedText, _, _>(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步编码失败：{error:?}"));
    let bytes = &buf[..written];
    assert_eq!(
        bytes,
        br#"{"addr_":"127.0.0.1","label_":"hello-owned","short_":"abcd","raw_":"deadbeef"}"#
            .as_slice()
    );

    let parser = <OwnedText as TrDecode>::decoder_with_ctx(DecodeCtx::value(json.message, Global));
    let decoder = JsonDecoder::new(parser, json);
    let mut reader = SliceBuffRead::new(bytes);
    let decoded = block_on_(support::decode_async_(
        decoder,
        &mut reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步解码失败：{error:?}"));
    assert_eq!(decoded, value);
}
