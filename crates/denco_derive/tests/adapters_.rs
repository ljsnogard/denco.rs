//! v0.3 适配器属性集成测试（issue #28 / #30）。
//!
//! 覆盖 `#[denco(as = ...)]`、`#[denco(encode_as = ...)]`、`#[denco(decode_as = ...)]`
//! 与字段 / 类型级适配器：
//!
//! * `Same`、`_` 占位与自定义不对称适配器（`encode_as` / `decode_as` 单侧生效）；
//! * 叶子适配器：`DisplayFromStr`、`FromInto`、`TryFromInto`、`Hex`、`Base64`、
//!   `Base64Url`、`Check`（校验失败返回 `validation_failed`）；
//! * 容器适配器：`Option<DisplayFromStr>`（缺失为 `None`）、`Vec<Hex>`、
//!   `BTreeMap<_, Vec<DisplayFromStr>>`、数组 `[Hex; 2]`、元组
//!   `(DisplayFromStr, Hex)` / `(DisplayFromStr, Hex, Base64)`；
//! * 类型级 `#[denco(as = ...)]`（`DisplayFromStr` 与 `FromInto<u16>`）；
//! * 自定义 allocator（`&Bump`）下的 `Hex` / `Vec<Hex>` 解码；
//! * 1 字节窗口（所有同步测试）与真实异步驱动（`support::encode_async_`）。
//!
//! 错误路径 / 附件由动态层与 Layer 负责（见 `abs_denco` 的 dynamic 测试）；
//! 本文件只断言格式错误透传的语义 kind。
//!
//! Integration tests for the v0.3 adapter attributes: field-level and type-level
//! `as` / `encode_as` / `decode_as`, leaf adapters, container adapters, custom
//! allocator decoding, 1-byte windows and an async driver round-trip.

use core::{alloc::Allocator, fmt, str::FromStr};
use std::{alloc::Global, collections::BTreeMap, net::IpAddr};

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    adapters::{
        BTreeMap as AdaptBTreeMap, Base64, Base64Url, Check, DisplayFromStr, FromInto, Hex, Same,
        TryFromInto, Validate, Vec as AdaptVec,
    },
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{
        AdapterDecode, DecodeAction, DecodeCtx, DefaultProvider, DuplicatePolicy, EncodeAck,
        EncodeAction, EncodeValue, MessageConfig, OptionRepr, OrderPolicy, TagWidth, TokenEvent,
        TokenKind, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder,
        TrMessageEncoder, TrMessageError, UnknownPolicy, ValueRef,
    },
};
use bumpalo::Bump;
use denco_derive::{Decode, Encode};
use json_denco::message::{
    JsonDecoder, JsonEncoder, JsonFormatConfig, JsonMessageDecodeError, JsonMessageDecodeKind,
};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig, MpMessageDecodeError};

#[path = "../../json_denco/tests/support/mod.rs"]
mod support;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 自定义 u16 codec 与不对称适配器（encode_as / decode_as）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// wire 为 `U16` 的普通目标类型；自身 codec 是恒等映射。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawNum(u16);

/// 恒等编码器：`RawNum(n)` → `U16(n)`。
struct RawNumEncoder {
    raw_: u16,
    sent_: bool,
}

impl<'v> TrMessageEncoder<'v> for RawNumEncoder {
    type Value = RawNum;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.sent_ {
            return EncodeAction::Done;
        }
        self.sent_ = true;
        EncodeAction::WriteValue {
            kind: TokenKind::U16,
            value: EncodeValue::U16(self.raw_),
        }
    }

    fn ack(&mut self, _ack: EncodeAck) {}
}

impl TrEncode for RawNum {
    fn encoder_with_ctx<'v, C>(
        value: &'v RawNum,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = RawNum>
    where
        C: TrEncodeCtx,
        RawNum: 'v,
    {
        let _ = ctx.message_config();
        RawNumEncoder {
            raw_: value.0,
            sent_: false,
        }
    }
}

/// 恒等 parser：读取 `U16(n)` → `RawNum(n)`。
struct RawNumDecoder {
    raw_: Option<u16>,
}

impl TrMessageDecoder for RawNumDecoder {
    type Output = RawNum;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U16,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(raw),
            } => {
                self.raw_ = Some(raw);
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<RawNum, Self> {
        match self.raw_ {
            Some(raw) => Ok(RawNum(raw)),
            None => Err(self),
        }
    }
}

impl TrDecode for RawNum {
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = RawNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        RawNumDecoder { raw_: None }
    }
}

/// 仅编码适配器：`RawNum(n)` 写成 `U16(n + 1)`。
struct PlusOne;

/// `PlusOne` 的编码器。
struct PlusOneEncoder {
    raw_: u16,
    sent_: bool,
}

impl<'v> TrMessageEncoder<'v> for PlusOneEncoder {
    type Value = RawNum;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.sent_ {
            return EncodeAction::Done;
        }
        self.sent_ = true;
        EncodeAction::WriteValue {
            kind: TokenKind::U16,
            value: EncodeValue::U16(self.raw_),
        }
    }

    fn ack(&mut self, _ack: EncodeAck) {}
}

impl TrEncode<RawNum> for PlusOne {
    fn encoder_with_ctx<'v, C>(
        value: &'v RawNum,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = RawNum>
    where
        C: TrEncodeCtx,
        RawNum: 'v,
    {
        let _ = ctx.message_config();
        PlusOneEncoder {
            raw_: value.0.wrapping_add(1u16),
            sent_: false,
        }
    }
}

/// 仅解码适配器：读取 `U16(n)` → `RawNum(n - 1)`。
struct MinusOne;

/// `MinusOne` 的 parser。
struct MinusOneDecoder {
    raw_: Option<u16>,
}

impl TrMessageDecoder for MinusOneDecoder {
    type Output = RawNum;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U16,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(raw),
            } => {
                self.raw_ = Some(raw);
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<RawNum, Self> {
        match self.raw_ {
            Some(raw) => Ok(RawNum(raw.wrapping_sub(1u16))),
            None => Err(self),
        }
    }
}

impl TrDecode<RawNum> for MinusOne {
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = RawNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        MinusOneDecoder { raw_: None }
    }
}

impl<Outer: Allocator> AdapterDecode<Outer, RawNum> for MinusOne {
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        DecodeCtx::default_alloc(parent.message_config())
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 目标类型与校验器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `FromInto<u16>` 的目标类型：wire 写 `u16`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Port(u16);

impl From<u16> for Port {
    fn from(value: u16) -> Self {
        Port(value)
    }
}

impl From<Port> for u16 {
    fn from(value: Port) -> Self {
        value.0
    }
}

/// 类型级 `as = DisplayFromStr`：整个类型在 wire 上就是字符串 `"<port>"`。
#[derive(Debug, PartialEq, Encode, Decode)]
#[denco(as = DisplayFromStr)]
struct PortText {
    port_: u16,
}

impl fmt::Display for PortText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.port_)
    }
}

impl FromStr for PortText {
    type Err = core::num::ParseIntError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(PortText {
            port_: text.parse::<u16>()?,
        })
    }
}

/// 类型级 `as = FromInto<u16>`：`u16` 字段 schema 不参与 trait 入口。
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
#[denco(as = FromInto<u16>)]
struct WrappedPort {
    inner_: u16,
}

impl From<u16> for WrappedPort {
    fn from(value: u16) -> Self {
        WrappedPort { inner_: value }
    }
}

impl From<WrappedPort> for u16 {
    fn from(value: WrappedPort) -> Self {
        value.inner_
    }
}

/// 校验器：字符串不得为空。
struct NonEmpty;

impl Validate<String> for NonEmpty {
    fn validate(value: &String) -> Result<(), &'static str> {
        if value.is_empty() {
            Err("must not be empty")
        } else {
            Ok(())
        }
    }
}

/// 校验器：`u16` 不得为零。
struct NonZero;

impl Validate<u16> for NonZero {
    fn validate(value: &u16) -> Result<(), &'static str> {
        if *value == 0u16 {
            Err("must not be zero")
        } else {
            Ok(())
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 被测结构
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `encode_as` / `decode_as` 单侧与组合生效测试。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Asymmetric {
    /// 仅编码加一：编码写 `n + 1`，解码仍用 `RawNum` 自身恒等 codec。
    #[denco(encode_as = PlusOne)]
    enc_only_: RawNum,
    /// 仅解码减一：编码用自身恒等 codec，解码把 wire 值减一。
    #[denco(decode_as = MinusOne)]
    dec_only_: RawNum,
    /// 编码加一、解码减一：往返回到原值。
    #[denco(encode_as = PlusOne, decode_as = MinusOne)]
    both_: RawNum,
}

/// 叶子适配器组合（`DisplayFromStr` / `FromInto` / `TryFromInto` / 字节文本编码）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct LeafAdapters {
    #[denco(as = DisplayFromStr)]
    ip_: IpAddr,
    #[denco(as = FromInto<u16>)]
    port_: Port,
    #[denco(as = TryFromInto<u32>)]
    small_: u8,
    #[denco(as = Hex)]
    hex_: Vec<u8>,
    #[denco(as = Base64)]
    b64_: Vec<u8>,
    #[denco(as = Base64Url)]
    b64url_: Vec<u8>,
}

/// `Option<DisplayFromStr>` 和 `Same` / `_` 占位。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OptionalFields {
    #[denco(as = Option<DisplayFromStr>)]
    upstream_: Option<IpAddr>,
    #[denco(as = Same)]
    raw_: u64,
    #[denco(as = _)]
    raw2_: u32,
    #[denco(as = DisplayFromStr)]
    required_: IpAddr,
}

/// `Check<V>`（内层 `Same`）与 `Check<V, DisplayFromStr>`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct CheckedFields {
    #[denco(as = Check<NonEmpty>)]
    name_: String,
    #[denco(as = Check<NonZero, DisplayFromStr>)]
    count_: u16,
}

/// `Vec<Hex>`：`Vec<Vec<u8>>` 逐元素走十六进制文本。
#[derive(Debug, PartialEq, Encode, Decode)]
struct VecHex {
    #[denco(as = AdaptVec<Hex>)]
    items_: Vec<Vec<u8>>,
}

/// `BTreeMap<_, Vec<DisplayFromStr>>`：key 用 `Same`，value 逐元素走字符串。
#[derive(Debug, PartialEq, Encode, Decode)]
struct PortMap {
    #[denco(as = AdaptBTreeMap<_, AdaptVec<DisplayFromStr>>)]
    ports_: BTreeMap<u16, Vec<u16>>,
}

/// 数组与元组组合适配器。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ArrayTuple {
    #[denco(as = [Hex; 2])]
    arr_: [Vec<u8>; 2],
    #[denco(as = (DisplayFromStr, Hex))]
    pair_: (u16, Vec<u8>),
    #[denco(as = (DisplayFromStr, Hex, Base64))]
    triple_: (u16, Vec<u8>, Vec<u8>),
}

/// 类型级适配器作为字段（经 `_` 走类型自身 `TrEncode` / `TrDecode`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct TypeLevelFields {
    #[denco(as = _)]
    port_text_: PortText,
    #[denco(as = Same)]
    port_: WrappedPort,
}

/// 自定义 allocator 下的 `Hex` / `Vec<Hex>` 字段。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ArenaHex<A: Allocator> {
    #[denco(as = Hex)]
    raw_: Vec<u8, A>,
    #[denco(as = AdaptVec<Hex>)]
    list_: Vec<Vec<u8, A>, A>,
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

/// 构造 JSON `OptionRepr::Null` 配置（显式 null 由适配器处理）。
fn json_null_config_() -> JsonFormatConfig {
    JsonFormatConfig::new(MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Null,
    })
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

/// 构造 [`LeafAdapters`] 样例。
fn leaf_adapters_sample_() -> LeafAdapters {
    LeafAdapters {
        ip_: "127.0.0.1".parse::<IpAddr>().expect("地址字面量合法"),
        port_: Port(8080u16),
        small_: 7u8,
        hex_: vec![0xde, 0xad, 0xbe, 0xef],
        b64_: vec![1u8, 2u8, 3u8],
        b64url_: vec![0xfb, 0xff],
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `encode_as` / `decode_as` 只影响各自方向，组合时往返成立。
/// Verify `encode_as` / `decode_as` affect only their own direction.
///
/// - 目标 / Goal：`encode_as = PlusOne` 只改编码（写 `n + 1`），`decode_as =
///   MinusOne` 只改解码（读 `n - 1`）；组合时先加一后减一回到原值。
///   / `encode_as` only changes encoding (+1) and `decode_as` only changes
///   decoding (-1); combined they round-trip.
/// - 手段 / Method：编码 `(10, 20, 30)` 并核对精确 JSON；用该 wire 解码断言
///   不对称结果；再解码另一组 wire 验证各自独立生效。
///   / Encode `(10, 20, 30)` and check the exact JSON; decode that wire for the
///   asymmetric result; decode another wire to show each side independently.
/// - 判定 / Criteria：编码字节是 `11 / 20 / 31`；解码得到 `11 / 19 / 30`；
///   第二组 `7 / 7 / 7` 解码为 `7 / 6 / 6`。
///   / Encoded bytes are `11 / 20 / 31`; decoding gives `11 / 19 / 30`; the
///   second wire `7 / 7 / 7` decodes to `7 / 6 / 6`.
#[test]
fn encode_as_decode_as_single_sided_() {
    let json = json_config_();
    let value = Asymmetric {
        enc_only_: RawNum(10u16),
        dec_only_: RawNum(20u16),
        both_: RawNum(30u16),
    };
    let wire = encode_json_(&value, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"enc_only_":11,"dec_only_":20,"both_":31}"#.as_slice()
    );

    let decoded: Asymmetric = decode_json_(&wire, json).expect("不对称适配器解码不应失败");
    assert_eq!(
        decoded,
        Asymmetric {
            enc_only_: RawNum(11u16),
            dec_only_: RawNum(19u16),
            both_: RawNum(30u16),
        },
        "dec_only_ / both_ 应经 MinusOne 减一，enc_only_ 应保持恒等解码"
    );

    let plain: Asymmetric = decode_json_(br#"{"enc_only_":7,"dec_only_":7,"both_":7}"#, json)
        .expect("恒等方向解码不应失败");
    assert_eq!(
        plain,
        Asymmetric {
            enc_only_: RawNum(7u16),
            dec_only_: RawNum(6u16),
            both_: RawNum(6u16),
        }
    );
}

/// 验证叶子适配器的 JSON 精确 wire 与 1 字节窗口往返。
/// Verify leaf adapters' exact JSON wire and 1-byte round-trip.
///
/// - 目标 / Goal：`DisplayFromStr`、`FromInto<u16>`、`TryFromInto<u32>`、`Hex`、
///   `Base64`、`Base64Url` 的编码形态与解码结果都符合约定。
///   / `DisplayFromStr`, `FromInto<u16>`, `TryFromInto<u32>`, `Hex`, `Base64`
///   and `Base64Url` match their expected wire shape and decode results.
/// - 手段 / Method：编码样例并逐字节比较 JSON 字面量，再 1 字节窗口解码回读；
///   MP MapTag 下再做 1 字节窗口往返。
///   / Encode the sample, compare with the JSON literal byte-wise, decode with
///   1-byte windows, then round-trip under MP MapTag.
/// - 判定 / Criteria：JSON 字节等于期望字面量；JSON 与 MP 解码结果都等于原值。
///   / JSON bytes equal the expected literal; JSON and MP decode back to the
///   sample.
#[test]
fn leaf_adapters_json_and_mp_roundtrip_() {
    let json = json_config_();
    let value = leaf_adapters_sample_();
    let wire = encode_json_(&value, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"ip_":"127.0.0.1","port_":8080,"small_":7,"hex_":"deadbeef","b64_":"AQID","b64url_":"-_8="}"#
            .as_slice()
    );
    let decoded: LeafAdapters = decode_json_(&wire, json).expect("JSON 解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_wire = encode_mp_(&value, mp);
    let mp_decoded: LeafAdapters = decode_mp_(&mp_wire, mp).expect("MP MapTag 解码不应失败");
    assert_eq!(mp_decoded, value);
}

/// 验证 `Option<DisplayFromStr>` 缺失为 `None`、显式 null 为 `None`。
/// Verify `Option<DisplayFromStr>` defaults to `None` when missing or null.
///
/// - 目标 / Goal：`upstream_` 字段缺失时得到 `None`（不报缺失）；存在时得到
///   `Some(ip)`；`OptionRepr::Null` 下显式 null 同样得到 `None`；`Same` / `_`
///   字段与 `required_` 正常读写。
///   / A missing `upstream_` yields `None` without an error, a present one yields
///   `Some(ip)`, explicit null under `OptionRepr::Null` also yields `None`, while
///   `Same` / `_` and `required_` behave normally.
/// - 手段 / Method：分别解码三种 JSON 输入，并核对 None 情况下的编码 wire；
///   再 1 字节窗口编码后解码往返。
///   / Decode three JSON inputs, check the encoded wire for the `None` case, then
///   encode and decode with 1-byte windows.
/// - 判定 / Criteria：缺失与 null 都是 `None`；present 是 `Some`；wire 只省略
///   `upstream_`，其余字段按声明顺序写出。
///   / Missing and null both give `None`, present gives `Some`, and the wire omits
///   only `upstream_` while writing the rest in declaration order.
#[test]
fn option_display_from_str_missing_and_null_() {
    let json = json_config_();
    let missing: OptionalFields =
        decode_json_(br#"{"raw_":9,"raw2_":10,"required_":"127.0.0.1"}"#, json)
            .expect("Option 适配器字段缺失应得到 None");
    assert_eq!(
        missing,
        OptionalFields {
            upstream_: None,
            raw_: 9u64,
            raw2_: 10u32,
            required_: "127.0.0.1".parse::<IpAddr>().expect("地址合法"),
        }
    );

    let wire = encode_json_(&missing, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"raw_":9,"raw2_":10,"required_":"127.0.0.1"}"#.as_slice(),
        "OptionRepr::Absent 下 None 应省略 upstream_"
    );
    let roundtrip: OptionalFields = decode_json_(&wire, json).expect("None 往返解码不应失败");
    assert_eq!(roundtrip, missing);

    let present: OptionalFields = decode_json_(
        br#"{"upstream_":"10.0.0.1","raw_":9,"raw2_":10,"required_":"127.0.0.1"}"#,
        json,
    )
    .expect("Some 字段应可解码");
    assert_eq!(
        present.upstream_,
        Some("10.0.0.1".parse::<IpAddr>().expect("地址合法"))
    );

    let json_null = json_null_config_();
    let null: OptionalFields = decode_json_(
        br#"{"upstream_":null,"raw_":9,"raw2_":10,"required_":"127.0.0.1"}"#,
        json_null,
    )
    .expect("显式 null 应由 Option 适配器处理为 None");
    assert_eq!(null.upstream_, None);
}

/// 验证 `Check` 校验通过、校验失败返回 `validation_failed`、编码委托内层。
/// Verify `Check` passes valid values, fails with `validation_failed`, and
/// delegates encoding to the inner adapter.
///
/// - 目标 / Goal：空字符串被 `Check<NonEmpty>` 拒绝；`0` 被
///   `Check<NonZero, DisplayFromStr>` 拒绝；合法值正常往返；编码走内层
///   `DisplayFromStr`（`count_` 写成字符串）。
///   / Empty strings are rejected by `Check<NonEmpty>`; `0` is rejected by
///   `Check<NonZero, DisplayFromStr>`; valid values round-trip and encode via
///   the inner `DisplayFromStr` (as a string).
/// - 手段 / Method：1 字节窗口解码合法与两种非法 JSON；再编码合法值核对 wire。
///   / Decode valid and invalid JSON inputs with 1-byte windows, then encode the
///   valid value and check the wire.
/// - 判定 / Criteria：非法输入错误 kind 分别是
///   `Message(validation_failed("must not be empty"))` 与
///   `Message(validation_failed("must not be zero"))`；合法 wire 为
///   `{"name_":"alice","count_":"7"}`。
///   / Invalid inputs report the expected `validation_failed` kinds; the valid
///   wire is `{"name_":"alice","count_":"7"}`.
#[test]
fn check_validation_errors_() {
    let json = json_config_();
    let valid: CheckedFields =
        decode_json_(br#"{"name_":"alice","count_":"7"}"#, json).expect("合法值应通过校验");
    assert_eq!(
        valid,
        CheckedFields {
            name_: "alice".to_string(),
            count_: 7u16,
        }
    );
    let wire = encode_json_(&valid, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"name_":"alice","count_":"7"}"#.as_slice(),
        "Check 编码应委托内层 DisplayFromStr"
    );

    let error = decode_json_::<CheckedFields>(br#"{"name_":"","count_":"7"}"#, json)
        .expect_err("空字符串必须被 NonEmpty 拒绝");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::validation_failed("must not be empty"))
    );

    let error = decode_json_::<CheckedFields>(br#"{"name_":"alice","count_":"0"}"#, json)
        .expect_err("零值必须被 NonZero 拒绝");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::validation_failed("must not be zero"))
    );
}

/// 验证 `Vec<Hex>` 的 JSON/MP 1 字节窗口往返与空序列。
/// Verify `Vec<Hex>` round-trips on JSON/MP with 1-byte windows, including empty.
///
/// - 目标 / Goal：`Vec<Vec<u8>>` 逐元素编码为十六进制字符串数组；空序列写成
///   `[]`；JSON 与 MP 都能往返。
///   / `Vec<Vec<u8>>` encodes to an array of hex strings; an empty sequence writes
///   `[]`; both JSON and MP round-trip.
/// - 手段 / Method：1 字节窗口编码/解码样例与空序列；JSON 核对精确 wire，MP 做
///   往返比较。
///   / Encode/decode the sample and the empty sequence with 1-byte windows; check
///   the exact JSON wire and an MP round-trip.
/// - 判定 / Criteria：JSON 字节等于期望字面量；所有解码结果等于原值。
///   / JSON bytes equal the expected literals and every decode equals its input.
#[test]
fn vec_hex_json_and_mp_roundtrip_() {
    let json = json_config_();
    let value = VecHex {
        items_: vec![vec![1u8, 2u8], vec![0xde, 0xad, 0xbe, 0xef]],
    };
    let wire = encode_json_(&value, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"items_":["0102","deadbeef"]}"#.as_slice()
    );
    let decoded: VecHex = decode_json_(&wire, json).expect("Vec<Hex> JSON 解码不应失败");
    assert_eq!(decoded, value);

    let empty = VecHex { items_: Vec::new() };
    let empty_wire = encode_json_(&empty, json);
    assert_eq!(empty_wire.as_slice(), br#"{"items_":[]}"#.as_slice());
    let empty_back: VecHex = decode_json_(&empty_wire, json).expect("空序列应可解码");
    assert_eq!(empty_back, empty);

    let mp = mp_map_tag_config_();
    let mp_wire = encode_mp_(&value, mp);
    let mp_back: VecHex = decode_mp_(&mp_wire, mp).expect("Vec<Hex> MP 解码不应失败");
    assert_eq!(mp_back, value);
}

/// 验证 `BTreeMap<_, Vec<DisplayFromStr>>` 的 JSON/MP 往返。
/// Verify `BTreeMap<_, Vec<DisplayFromStr>>` round-trips on JSON and MP.
///
/// - 目标 / Goal：`BTreeMap<u16, Vec<u16>>` 的 key 经 `Same`、value 的每个元素经
///   `DisplayFromStr` 在 JSON 与 MP 下正确读写。
///   / `BTreeMap<u16, Vec<u16>>` uses `Same` for keys and `DisplayFromStr` for
///   each value element under both JSON and MP.
/// - 手段 / Method：1 字节窗口编码样例并核对 JSON 字面量；解码回读；MP 下做
///   1 字节窗口往返。
///   / Encode the sample with 1-byte windows and check the JSON literal, decode
///   it back, and round-trip under MP.
/// - 判定 / Criteria：JSON 字节为按 key 升序的 `{"80":["8080","443"],"443":["8443"]}`；
///   JSON 与 MP 解码结果都等于原 map。
///   / JSON bytes are the ascending-key literal; both JSON and MP decodes equal
///   the original map.
#[test]
fn btree_map_display_from_str_values_() {
    let json = json_config_();
    let mut ports = BTreeMap::new();
    ports.insert(80u16, vec![8080u16, 443u16]);
    ports.insert(443u16, vec![8443u16]);
    let value = PortMap { ports_: ports };
    let wire = encode_json_(&value, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"ports_":{"80":["8080","443"],"443":["8443"]}}"#.as_slice()
    );
    let decoded: PortMap = decode_json_(&wire, json).expect("map 适配器 JSON 解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_wire = encode_mp_(&value, mp);
    let mp_back: PortMap = decode_mp_(&mp_wire, mp).expect("map 适配器 MP 解码不应失败");
    assert_eq!(mp_back, value);
}

/// 验证数组 `[Hex; 2]` 与元组 `(DisplayFromStr, Hex, ...)` 组合适配器。
/// Verify array `[Hex; 2]` and tuple `(DisplayFromStr, Hex, ...)` combinations.
///
/// - 目标 / Goal：定长数组逐元素使用 `Hex`；2/3 元组按位置依次使用对应适配器。
///   / A fixed array uses `Hex` per element; 2/3-tuples apply the adapters per
///   position.
/// - 手段 / Method：1 字节窗口编码样例并核对 JSON 字面量；解码回读；MP 下做
///   1 字节窗口往返。
///   / Encode the sample with 1-byte windows and check the JSON literal, decode
///   it back, and round-trip under MP.
/// - 判定 / Criteria：JSON 字节等于期望字面量；JSON 与 MP 解码结果都等于原值。
///   / JSON bytes equal the expected literal; JSON and MP decodes equal the
///   sample.
#[test]
fn array_and_tuple_adapters_() {
    let json = json_config_();
    let value = ArrayTuple {
        arr_: [vec![1u8, 2u8], vec![3u8, 4u8]],
        pair_: (7u16, vec![0xde, 0xad]),
        triple_: (7u16, vec![0xde, 0xad], vec![1u8, 2u8, 3u8]),
    };
    let wire = encode_json_(&value, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"arr_":["0102","0304"],"pair_":["7","dead"],"triple_":["7","dead","AQID"]}"#
            .as_slice()
    );
    let decoded: ArrayTuple = decode_json_(&wire, json).expect("数组/元组适配器解码不应失败");
    assert_eq!(decoded, value);

    let mp = mp_map_tag_config_();
    let mp_wire = encode_mp_(&value, mp);
    let mp_back: ArrayTuple = decode_mp_(&mp_wire, mp).expect("数组/元组适配器 MP 解码不应失败");
    assert_eq!(mp_back, value);
}

/// 验证类型级 `#[denco(as = ...)]`：整个类型转发到适配器。
/// Verify type-level `#[denco(as = ...)]`: the whole type forwards to the adapter.
///
/// - 目标 / Goal：`PortText`（`as = DisplayFromStr`）在 trait 入口与字段位置都写成
///   字符串；`WrappedPort`（`as = FromInto<u16>`）写成 `u16`。
///   / `PortText` (`as = DisplayFromStr`) writes as a string at both the trait
///   entry and as a field; `WrappedPort` (`as = FromInto<u16>`) writes as `u16`.
/// - 手段 / Method：直接用 trait 入口编码/解码 `PortText` 与 `WrappedPort`；再把
///   它们作为 `TypeLevelFields` 的字段（`as = _` / `as = Same`）做 1 字节往返。
///   / Encode/decode both types directly through the trait entry, then round-trip
///   them as `as = _` / `as = Same` fields of `TypeLevelFields`.
/// - 判定 / Criteria：`PortText` 的 wire 是 JSON 字符串 `"8080"`；
///   `WrappedPort` 的 wire 是数字 `8080`；字段结构 wire 与解码值都正确。
///   / `PortText`'s wire is the JSON string `"8080"`, `WrappedPort`'s is the
///   number `8080`, and the struct wire and decoded values are correct.
#[test]
fn type_level_as_adapters_() {
    let json = json_config_();
    let text = PortText { port_: 8080u16 };
    let wire = encode_json_(&text, json);
    assert_eq!(wire.as_slice(), br#""8080""#.as_slice());
    let decoded: PortText = decode_json_(&wire, json).expect("类型级 DisplayFromStr 解码不应失败");
    assert_eq!(decoded, text);

    let port = WrappedPort { inner_: 8080u16 };
    let wire = encode_json_(&port, json);
    assert_eq!(wire.as_slice(), br#"8080"#.as_slice());
    // JSON 数字 token 需要后继分隔字节才能判定结束；补一个空格作为分隔。
    let mut input = wire.clone();
    input.push(b' ');
    let decoded: WrappedPort = decode_json_(&input, json).expect("类型级 FromInto 解码不应失败");
    assert_eq!(decoded, port);

    let fields = TypeLevelFields {
        port_text_: PortText { port_: 8443u16 },
        port_: WrappedPort { inner_: 8443u16 },
    };
    let wire = encode_json_(&fields, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"port_text_":"8443","port_":8443}"#.as_slice()
    );
    let back: TypeLevelFields = decode_json_(&wire, json).expect("类型级字段解码不应失败");
    assert_eq!(back, fields);
}

/// 验证自定义 allocator 下 `Hex` 与 `Vec<Hex>` 的解码与编码往返。
/// Verify `Hex` and `Vec<Hex>` decode and re-encode under a custom allocator.
///
/// - 目标 / Goal：`ArenaHex<&Bump>` 的 `Vec<u8, &Bump>` 与
///   `Vec<Vec<u8, &Bump>, &Bump>` 都从 `&Bump` 分配；`Hex` 文本编码仍为 owned。
///   / `ArenaHex<&Bump>` allocates both `Vec<u8, &Bump>` and
///   `Vec<Vec<u8, &Bump>, &Bump>` from the `&Bump`; `Hex` still emits owned text.
/// - 手段 / Method：用 `DecodeCtx::value(json.message, &arena)` 1 字节窗口解码
///   JSON 字面量，断言字节与 `allocated_bytes()`，再 1 字节窗口编码比较 wire。
///   / Decode the JSON literal with 1-byte windows using the `Bump` allocator,
///   check bytes and `allocated_bytes()`, then re-encode and compare the wire.
/// - 判定 / Criteria：字节内容正确、arena 有分配、重新编码字节等于原字面量。
///   / Bytes are correct, the arena allocated, and re-encoding matches the
///   original literal.
#[test]
fn custom_allocator_hex_vec_hex_() {
    let json = json_config_();
    let bytes = br#"{"raw_":"010203","list_":["0405","060708"]}"#;
    let arena = Bump::new();
    let parser =
        <ArenaHex<&Bump> as TrDecode>::decoder_with_ctx(DecodeCtx::value(json.message, &arena));
    let decoder = JsonDecoder::new(parser, json);
    let decoded =
        decode_1byte_::<_, ArenaHex<&Bump>>(decoder, bytes).expect("自定义 allocator 解码不应失败");
    assert_eq!(&decoded.raw_[..], &[1u8, 2u8, 3u8]);
    assert_eq!(decoded.list_.len(), 2usize);
    assert_eq!(&decoded.list_[0][..], &[4u8, 5u8]);
    assert_eq!(&decoded.list_[1][..], &[6u8, 7u8, 8u8]);
    assert!(
        arena.allocated_bytes() > 0usize,
        "Hex / Vec<Hex> 解码分配应进入传入 arena"
    );

    let wire = encode_json_(&decoded, json);
    assert_eq!(wire.as_slice(), bytes.as_slice());
}

/// 验证真实异步驱动下适配器结构的 JSON 往返。
/// Verify adapter structs round-trip through a real async driver on JSON.
///
/// - 目标 / Goal：`LeafAdapters`（含 `DisplayFromStr` / `FromInto` / `TryFromInto`
///   / `Hex` / `Base64` / `Base64Url`）在 `SliceBuffWrite` / `SliceBuffRead`
///   异步驱动下产出与同步一致的字节与解码结果。
///   / `LeafAdapters` (with the six adapters) produces the same bytes and decoded
///   value under the async driver as under sync encoding/decoding.
/// - 手段 / Method：用 `support::encode_async_` 编码到 256 字节缓冲并与期望 JSON
///   比较；再用 `support::decode_async_` 解码回读。
///   / Encode via `support::encode_async_` into a 256-byte buffer and compare with
///   the expected JSON; decode via `support::decode_async_`.
/// - 判定 / Criteria：异步字节等于期望字面量；异步解码结果等于原值。
///   / The async bytes equal the expected literal and the async decode equals the
///   sample.
#[test]
fn adapters_async_driver_roundtrip_() {
    let json = json_config_();
    let value = leaf_adapters_sample_();

    let generator =
        <LeafAdapters as TrEncode<LeafAdapters>>::encoder_with_ctx(&value, json.message);
    let mut encoder = JsonEncoder::new(generator, json);
    let mut buf = [0u8; 256usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let written = block_on_(support::encode_async_::<_, LeafAdapters, _, _>(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步编码失败：{error:?}"));
    let bytes = &buf[..written];
    assert_eq!(
        bytes,
        br#"{"ip_":"127.0.0.1","port_":8080,"small_":7,"hex_":"deadbeef","b64_":"AQID","b64url_":"-_8="}"#
            .as_slice()
    );

    let parser =
        <LeafAdapters as TrDecode>::decoder_with_ctx(DecodeCtx::value(json.message, Global));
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
