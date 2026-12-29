//! `initial_value` / `#[denco(default)]` 缺失字段语义（issue #28 / #30）。
//!
//! 验证 deser 风格缺省契约在 derive 生成物中的落地：
//!
//! * 适配器字段缺失：`as = Same` / `as = _` / 自定义适配器按 codec 的
//!   `initial_value` 填值；
//! * 优先级：`#[denco(default)]` 高于 codec `initial_value`，二者都高于
//!   `MissingField`；
//! * 显式 null 由 codec 处理，**不**触发 `initial_value`；
//! * `Option` 适配器字段缺省为 `None`，普通 `Option<T>` 字段保持旧语义（缺失
//!   即 `None`）；
//! * 泛型委托字段 `B` 缺失时调用 `B::initial_value`；
//! * 惰性求值：present 字段不调用 `initial_value`；
//! * 普通具体类型字段（无 `as`、非泛型委托）保持 v0.2 语义（不走 initial）。
//!
//! 覆盖 JSON 与 MP MapTag 两种可缺省布局，全部使用 1 字节窗口驱动。
//!
//! Tests for deser-style `initial_value` / `#[denco(default)]` missing-field
//! semantics in the derived state machines: adapter fields and generic delegate
//! fields consult `initial_value`; `#[denco(default)]` wins over it; explicit
//! null bypasses it; `Option` adapter fields default to `None`; plain concrete
//! fields keep the v0.2 behaviour.

use core::{
    alloc::Allocator,
    marker::PhantomData,
    sync::atomic::{AtomicUsize, Ordering},
};
use std::alloc::Global;

use abs_denco::{
    adapters::Same,
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{
        AdapterDecode, DecodeAction, DecodeCtx, DefaultProvider, DuplicatePolicy, EncodeAck,
        EncodeAction, EncodeValue, MessageConfig, OptionRepr, OrderPolicy, TagWidth, TokenEvent,
        TokenKind, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder,
        TrMessageEncoder, TrMessageError, UnknownPolicy, ValueRef,
    },
};
use denco_derive::{Decode, Encode};
use json_denco::message::{
    JsonDecoder, JsonEncoder, JsonFormatConfig, JsonMessageDecodeError, JsonMessageDecodeKind,
};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig, MpMessageDecodeError};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 通用 u16 叶子 codec（测试内自包含，避免依赖内部实现）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 把 `u16` wire 映射到目标类型的通用编码器。
struct U16LeafEncoder_<T> {
    raw_: u16,
    sent_: bool,
    _marker: PhantomData<fn() -> T>,
}

impl<'v, T: 'v> TrMessageEncoder<'v> for U16LeafEncoder_<T> {
    type Value = T;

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

/// 把 `u16`（或显式 null）解码为目标类型的通用 parser。
///
/// 显式 null 走 `map_null_`，与「字段缺失走 `initial_value`」区分开。
struct U16LeafDecoder_<T> {
    got_: Option<T>,
    map_u16_: fn(u16) -> T,
    map_null_: fn() -> T,
}

impl<T> TrMessageDecoder for U16LeafDecoder_<T> {
    type Output = T;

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
                self.got_ = Some((self.map_u16_)(raw));
                Ok(DecodeAction::Done)
            }
            TokenEvent::Value {
                value: ValueRef::Null,
                ..
            }
            | TokenEvent::Null => {
                self.got_ = Some((self.map_null_)());
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<T, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 构造 `u16` 叶子编码器。
fn u16_leaf_encoder_<T>(raw_: u16) -> U16LeafEncoder_<T> {
    U16LeafEncoder_ {
        raw_,
        sent_: false,
        _marker: PhantomData,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 目标类型与 codec
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 自带 `TrDecode` 的目标类型：初始值为 [`InitNum(5)`](InitNum)，缺失时填充；
/// 显式 null 解码为 `InitNum(99)`（与初始值区分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct InitNum(u16);

/// 普通映射：`u16` → `InitNum`。
fn init_num_from_u16_(raw: u16) -> InitNum {
    InitNum(raw)
}

/// 显式 null 的哨兵值（证明 null 不经 `initial_value`）。
fn init_num_from_null_() -> InitNum {
    InitNum(99)
}

impl TrEncode for InitNum {
    fn encoder_with_ctx<'v, C>(
        value: &'v InitNum,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = InitNum>
    where
        C: TrEncodeCtx,
        InitNum: 'v,
    {
        let _ = ctx.message_config();
        u16_leaf_encoder_(value.0)
    }
}

impl TrDecode for InitNum {
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = InitNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        U16LeafDecoder_ {
            got_: None,
            map_u16_: init_num_from_u16_,
            map_null_: init_num_from_null_,
        }
    }

    fn initial_value<C>(ctx: &C) -> Option<InitNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        Some(InitNum(5))
    }
}

/// 无初始值的目标类型：`initial_value` 保持默认 `None`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NoInitNum(u16);

/// 普通映射：`u16` → `NoInitNum`。
fn no_init_from_u16_(raw: u16) -> NoInitNum {
    NoInitNum(raw)
}

/// 显式 null 的哨兵值。
fn no_init_from_null_() -> NoInitNum {
    NoInitNum(99)
}

impl TrEncode for NoInitNum {
    fn encoder_with_ctx<'v, C>(
        value: &'v NoInitNum,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = NoInitNum>
    where
        C: TrEncodeCtx,
        NoInitNum: 'v,
    {
        let _ = ctx.message_config();
        u16_leaf_encoder_(value.0)
    }
}

impl TrDecode for NoInitNum {
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = NoInitNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        U16LeafDecoder_ {
            got_: None,
            map_u16_: no_init_from_u16_,
            map_null_: no_init_from_null_,
        }
    }
}

/// 惰性计数目标类型：每次 `initial_value` 调用递增 [`LAZY_INIT_CALLS`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LazyNum(u16);

/// `LazyNum::initial_value` 被调用的次数（仅本文件唯一测试使用）。
static LAZY_INIT_CALLS: AtomicUsize = AtomicUsize::new(0);

/// 普通映射：`u16` → `LazyNum`。
fn lazy_from_u16_(raw: u16) -> LazyNum {
    LazyNum(raw)
}

/// 显式 null 的哨兵值。
fn lazy_from_null_() -> LazyNum {
    LazyNum(99)
}

impl TrEncode for LazyNum {
    fn encoder_with_ctx<'v, C>(
        value: &'v LazyNum,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = LazyNum>
    where
        C: TrEncodeCtx,
        LazyNum: 'v,
    {
        let _ = ctx.message_config();
        u16_leaf_encoder_(value.0)
    }
}

impl TrDecode for LazyNum {
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = LazyNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        U16LeafDecoder_ {
            got_: None,
            map_u16_: lazy_from_u16_,
            map_null_: lazy_from_null_,
        }
    }

    fn initial_value<C>(ctx: &C) -> Option<LazyNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        LAZY_INIT_CALLS.fetch_add(1usize, Ordering::SeqCst);
        Some(LazyNum(3))
    }
}

/// 独立适配器：为 [`InitNum`] 提供与自身 codec 不同的初始值（7）。
///
/// 用于证明适配器字段调用的是**适配器**的 `initial_value`，而不是目标类型自身
/// 的 `5`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InitSeven;

impl TrEncode<InitNum> for InitSeven {
    fn encoder_with_ctx<'v, C>(
        value: &'v InitNum,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = InitNum>
    where
        C: TrEncodeCtx,
        InitNum: 'v,
    {
        let _ = ctx.message_config();
        u16_leaf_encoder_(value.0)
    }
}

impl TrDecode<InitNum> for InitSeven {
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = InitNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        U16LeafDecoder_ {
            got_: None,
            map_u16_: init_num_from_u16_,
            map_null_: init_num_from_null_,
        }
    }

    fn initial_value<C>(ctx: &C) -> Option<InitNum>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let _ = ctx;
        Some(InitNum(7))
    }
}

impl<Outer: Allocator> AdapterDecode<Outer, InitNum> for InitSeven {
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        DecodeCtx::default_alloc(parent.message_config())
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 被测结构
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 适配器缺省与优先级测试结构。
#[derive(Debug, PartialEq, Encode, Decode)]
struct AdapterDefaults {
    /// `as = Same`：缺失时转发目标类型自身 `initial_value` → 5。
    #[denco(as = Same)]
    same_: InitNum,
    /// `as = _`：`_` 解析为 `Same`，缺失时同样 → 5。
    #[denco(as = _)]
    infer_: InitNum,
    /// 自定义适配器：缺失时用适配器自己的 `initial_value` → 7（而非 5）。
    #[denco(as = InitSeven)]
    seven_: InitNum,
    /// `#[denco(default)]` 优先于 `initial_value`：缺失时取 `InitNum::default()` → 0。
    #[denco(default, as = Same)]
    defaulted_: InitNum,
    /// 普通 `#[denco(default)]` 字段维持旧语义：缺失 → `u32::default()` → 0。
    #[denco(default)]
    plain_default_: u32,
    /// 普通 `Option<T>` 字段维持旧语义：缺失 → `None`。
    plain_opt_: Option<u32>,
}

/// 无 `initial_value` 的适配器字段：缺失必须报 `MissingField`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MissingViaAdapter {
    #[denco(as = Same)]
    value_: NoInitNum,
}

/// 普通必填字段：缺失报 `MissingField`（v0.2 语义回归）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct RequiredPlain {
    value_: u16,
}

/// 泛型委托字段：缺失时调用 `B::initial_value`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct GenericInit<B>
where
    B: TrEncode + TrDecode,
{
    tag_: u16,
    value_: B,
}

/// 显式 null 测试结构：字段用适配器，null 由 decoder 产出哨兵值。
#[derive(Debug, PartialEq, Encode, Decode)]
struct WithNull {
    #[denco(as = Same)]
    value_: InitNum,
}

/// 惰性求值测试结构。
#[derive(Debug, PartialEq, Encode, Decode)]
struct LazyInit {
    #[denco(as = Same)]
    lazy_: LazyNum,
    other_: u16,
}

/// `Option` 适配器缺省测试：`Option<A>` 的 `initial_value` 是 `Some(None)`，不调用
/// 内层 `LazyNum::initial_value`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct LazyOpt {
    #[denco(as = Option<Same>)]
    lazy_: Option<LazyNum>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// FNV-1a32 tag 解析（与 MP MapTag 布局一致，测试内自包含）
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

/// 构造 JSON 紧凑配置（`OptionRepr::Absent`）。
fn json_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// 构造 JSON `OptionRepr::Null` 配置（显式 null 由 codec 处理）。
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

/// 构造一个 MP MapTag struct：`entries` 为 `(字段名, 值的 MP 字节)`。
fn mp_map_tag_struct_(fields: &[&str], entries: &[(&str, &[u8])]) -> Vec<u8> {
    let tags = resolve_tags16_(fields);
    let mut out = Vec::new();
    assert!(
        entries.len() <= 15usize,
        "测试只构造 fixmap（<=15 entries）"
    );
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
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证适配器字段缺失时按 `initial_value` 填充，`#[denco(default)]` 优先。
/// Verify adapter fields fall back to `initial_value` while `#[denco(default)]` wins.
///
/// - 目标 / Goal：`as = Same`、`as = _`、自定义适配器三种字段缺失时分别得到
///   `InitNum(5)` / `InitNum(5)` / `InitNum(7)`；`#[denco(default, as = Same)]`
///   得到 `InitNum::default() = InitNum(0)`；普通 `#[denco(default)]` 与普通
///   `Option<T>` 字段保持旧语义（0 与 `None`）。
///   / Missing adapter fields yield the codec initial values (`5` for `Same`/`_`,
///   `7` for the custom adapter), `#[denco(default)]` wins with `InitNum(0)`, and
///   plain default / `Option` fields keep the v0.2 semantics.
/// - 手段 / Method：解码只含 `plain_default_` 的 JSON 对象（其余字段缺失），再用
///   trait 入口编码并核对精确 wire 与二次解码往返。
///   / Decode a JSON object containing only `plain_default_`, then re-encode via
///   the trait entry and check the exact wire plus a second round-trip.
/// - 判定 / Criteria：字段值等于预期默认值；重新编码字节等于按声明顺序写出的
///   完整对象；二次解码结果等于首次结果。
///   / Field values match the expected defaults; the re-encoded bytes equal the
///   declaration-ordered object; the second decode equals the first value.
#[test]
fn adapter_fields_fill_initial_value_in_json_() {
    let json = json_config_();
    let decoded: AdapterDefaults =
        decode_json_(br#"{"plain_default_":9}"#, json).expect("缺省字段应可解码");
    let expected = AdapterDefaults {
        same_: InitNum(5),
        infer_: InitNum(5),
        seven_: InitNum(7),
        defaulted_: InitNum(0),
        plain_default_: 9u32,
        plain_opt_: None,
    };
    assert_eq!(decoded, expected);

    let wire = encode_json_(&decoded, json);
    assert_eq!(
        wire.as_slice(),
        br#"{"same_":5,"infer_":5,"seven_":7,"defaulted_":0,"plain_default_":9}"#.as_slice(),
        "普通 Option 字段在 OptionRepr::Absent 下应省略",
    );
    let roundtrip: AdapterDefaults = decode_json_(&wire, json).expect("往返解码不应失败");
    assert_eq!(roundtrip, expected);
}

/// 验证 MP MapTag 布局下缺失适配器字段同样走 `initial_value`（1 字节窗口）。
/// Verify missing adapter fields also consult `initial_value` under MP MapTag.
///
/// - 目标 / Goal：MP MapTag 的 struct 只含 `plain_default_` 时，其余适配器字段
///   按 `initial_value` / `default` 填充，结果与 JSON 等价。
///   / Under MP MapTag a struct carrying only `plain_default_` fills the rest via
///   `initial_value` / `default`, matching the JSON result.
/// - 手段 / Method：用 `resolve_tags16_` 计算字段 tag 后手工构造 fixmap
///   （`u16` key + fixint value），1 字节窗口解码；再编码/解码往返。
///   / Build a fixmap by hand with `resolve_tags16_` tags, decode with 1-byte
///   windows, then encode and decode again.
/// - 判定 / Criteria：字段值与预期一致；往返结果相等。
///   / Field values match the expected sample; the round-trip is equal.
#[test]
fn adapter_fields_fill_initial_value_in_mp_map_tag_() {
    let mp = mp_map_tag_config_();
    let fields = [
        "same_",
        "infer_",
        "seven_",
        "defaulted_",
        "plain_default_",
        "plain_opt_",
    ];
    let plain_default: &[u8] = &[0x09u8];
    let entries = [("plain_default_", plain_default)];
    let bytes = mp_map_tag_struct_(&fields, &entries);
    let decoded: AdapterDefaults = decode_mp_(&bytes, mp).expect("MP MapTag 缺省字段应可解码");
    let expected = AdapterDefaults {
        same_: InitNum(5),
        infer_: InitNum(5),
        seven_: InitNum(7),
        defaulted_: InitNum(0),
        plain_default_: 9u32,
        plain_opt_: None,
    };
    assert_eq!(decoded, expected);

    let wire = encode_mp_(&decoded, mp);
    let roundtrip: AdapterDefaults = decode_mp_(&wire, mp).expect("MP 往返解码不应失败");
    assert_eq!(roundtrip, expected);
}

/// 验证无初始值的适配器 / 泛型委托 / 普通必填字段缺失都报 `MissingField`。
/// Verify fields without any initial value still report `MissingField`.
///
/// - 目标 / Goal：`as = Same` 包裹的无 initial 类型、泛型委托 `B = NoInitNum`
///   与普通必填 `u16` 字段缺失时不得静默取默认值。
///   / An adapter field whose codec has no initial value, a generic delegate with
///   no initial value and a plain required `u16` must not silently default.
/// - 手段 / Method：分别解码空 JSON 对象 `{}`。
///   / Decode an empty JSON object for each shape.
/// - 判定 / Criteria：三种情况的错误 kind 都是
///   `JsonMessageDecodeKind::Message(TrMessageError::MissingField)`。
///   / All three errors have kind
///   `JsonMessageDecodeKind::Message(TrMessageError::MissingField)`.
#[test]
fn missing_without_initial_reports_missing_field_() {
    let json = json_config_();

    let error = decode_json_::<MissingViaAdapter>(b"{}", json)
        .expect_err("无 initial 的适配器字段缺失必须失败");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::MissingField)
    );

    let error = decode_json_::<GenericInit<NoInitNum>>(b"{}", json)
        .expect_err("无 initial 的泛型委托字段缺失必须失败");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::MissingField)
    );

    let error = decode_json_::<RequiredPlain>(b"{}", json).expect_err("普通必填字段缺失必须失败");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::MissingField)
    );
}

/// 验证泛型委托字段缺失时调用 `B::initial_value`，present 时用实际值。
/// Verify a generic delegate field uses `B::initial_value` when missing and the
/// present value otherwise.
///
/// - 目标 / Goal：`GenericInit<InitNum>` 缺失 `value_` 时为 `InitNum(5)`；
///   显式给出 `"value_":8` 时为 `InitNum(8)`；`GenericInit<NoInitNum>` 缺失报
///   `MissingField`；编码往返一致。
///   / `GenericInit<InitNum>` defaults `value_` to `InitNum(5)`, keeps an
///   explicit `8`, `GenericInit<NoInitNum>` reports `MissingField`, and the wire
///   round-trips.
/// - 手段 / Method：解码 `{"tag_":1}` 与 `{"tag_":1,"value_":8}`；编码
///   `GenericInit<InitNum>` 后解码回读。
///   / Decode both JSON inputs, then encode and decode back.
/// - 判定 / Criteria：字段值与 wire 字节符合预期；错误 kind 为 `MissingField`。
///   / Values and wire bytes match; the error kind is `MissingField`.
#[test]
fn generic_delegate_initial_value_() {
    let json = json_config_();
    let missing: GenericInit<InitNum> =
        decode_json_(br#"{"tag_":1}"#, json).expect("泛型委托缺省应可解码");
    assert_eq!(
        missing,
        GenericInit {
            tag_: 1u16,
            value_: InitNum(5),
        }
    );

    let present: GenericInit<InitNum> =
        decode_json_(br#"{"tag_":1,"value_":8}"#, json).expect("present 字段应可解码");
    assert_eq!(
        present,
        GenericInit {
            tag_: 1u16,
            value_: InitNum(8),
        }
    );

    let wire = encode_json_(&present, json);
    assert_eq!(wire.as_slice(), br#"{"tag_":1,"value_":8}"#);
    let roundtrip: GenericInit<InitNum> = decode_json_(&wire, json).expect("往返解码不应失败");
    assert_eq!(roundtrip, present);

    let error = decode_json_::<GenericInit<NoInitNum>>(br#"{"tag_":1}"#, json)
        .expect_err("无 initial 的泛型委托字段缺失必须失败");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::MissingField)
    );
}

/// 验证显式 null 由 codec 处理，不触发 `initial_value`（JSON 与 MP）。
/// Verify explicit null is handled by the codec and never triggers `initial_value`.
///
/// - 目标 / Goal：`WithNull`（`as = Same`）在 `OptionRepr::Null` 下：字段缺失 →
///   `initial_value` = `InitNum(5)`；显式 null → decoder 产出哨兵 `InitNum(99)`。
///   / Under `OptionRepr::Null`, a missing `WithNull.value_` yields the initial
///   `InitNum(5)`, while an explicit null yields the decoder sentinel `InitNum(99)`.
/// - 手段 / Method：JSON 解码 `{}` 与 `{"value_":null}`；MP MapTag 解码空 map
///   `0x80` 与含 `0xc0`（nil）的 entry。
///   / Decode `{}` and `{"value_":null}` in JSON, plus an empty MP map and an MP
///   map whose entry value is nil (`0xc0`).
/// - 判定 / Criteria：缺失结果为 `5`，显式 null 结果为 `99`（两侧一致）。
///   / Missing gives `5` and explicit null gives `99` on both formats.
#[test]
fn explicit_null_does_not_trigger_initial_value_() {
    let json = json_null_config_();
    let missing: WithNull = decode_json_(b"{}", json).expect("缺失字段应走 initial");
    assert_eq!(missing, WithNull { value_: InitNum(5) });
    let null: WithNull =
        decode_json_(br#"{"value_":null}"#, json).expect("显式 null 应由 decoder 处理");
    assert_eq!(
        null,
        WithNull {
            value_: InitNum(99),
        }
    );

    let mp = mp_map_tag_config_().with_option_repr(OptionRepr::Null);
    let fields = ["value_"];
    let empty = mp_map_tag_struct_(&fields, &[]);
    let missing: WithNull = decode_mp_(&empty, mp).expect("MP 缺失字段应走 initial");
    assert_eq!(missing, WithNull { value_: InitNum(5) });
    let nil: &[u8] = &[0xc0u8];
    let entries = [("value_", nil)];
    let null_bytes = mp_map_tag_struct_(&fields, &entries);
    let null: WithNull = decode_mp_(&null_bytes, mp).expect("MP 显式 null 应由 decoder 处理");
    assert_eq!(
        null,
        WithNull {
            value_: InitNum(99),
        }
    );
}

/// 验证 `initial_value` 惰性求值：present 字段不调用，缺失才调用一次。
/// Verify `initial_value` is evaluated lazily: only for missing fields.
///
/// - 目标 / Goal：`LazyInit` 的 `lazy_` 字段 present 时 `LAZY_INIT_CALLS` 保持 0；
///   缺失时递增 1 并取到 `LazyNum(3)`；`Option<Same>` 字段缺失走 `Option` 适配器
///   自身初始值 `Some(None)`，不调用内层 `LazyNum::initial_value`。
///   / Present `LazyInit.lazy_` leaves `LAZY_INIT_CALLS` at 0; missing increments
///   it once and yields `LazyNum(3)`; a missing `Option<Same>` field uses the
///   `Option` adapter's own `Some(None)` without calling the inner initial value.
/// - 手段 / Method：重置计数后依次解码 present / missing / present 三种 JSON 与
///   一个缺失 `Option` 字段的结构。
///   / Reset the counter, then decode a present case, a missing case, another
///   present case, and a struct with a missing `Option` adapter field.
/// - 判定 / Criteria：计数依次为 0 / 1 / 1 / 1；`lazy_` 值分别为 `4 / 3 / 4`；
///   `Option` 字段为 `None`。
///   / Counters are 0 / 1 / 1 / 1, `lazy_` values are `4 / 3 / 4`, and the
///   `Option` field is `None`.
#[test]
fn initial_value_is_lazy_() {
    let json = json_config_();
    LAZY_INIT_CALLS.store(0usize, Ordering::SeqCst);

    let present: LazyInit =
        decode_json_(br#"{"lazy_":4,"other_":1}"#, json).expect("present 字段应可解码");
    assert_eq!(
        present,
        LazyInit {
            lazy_: LazyNum(4),
            other_: 1u16,
        }
    );
    assert_eq!(
        LAZY_INIT_CALLS.load(Ordering::SeqCst),
        0usize,
        "present 字段不得调用 initial_value"
    );

    let missing: LazyInit = decode_json_(br#"{"other_":1}"#, json).expect("缺失字段应走 initial");
    assert_eq!(
        missing,
        LazyInit {
            lazy_: LazyNum(3),
            other_: 1u16,
        }
    );
    assert_eq!(
        LAZY_INIT_CALLS.load(Ordering::SeqCst),
        1usize,
        "缺失字段应恰好调用一次 initial_value"
    );

    let again: LazyInit =
        decode_json_(br#"{"lazy_":4,"other_":1}"#, json).expect("present 字段应可解码");
    assert_eq!(
        LAZY_INIT_CALLS.load(Ordering::SeqCst),
        1usize,
        "再次解码 present 字段不得递增计数"
    );
    assert_eq!(again.lazy_, LazyNum(4));

    let opt: LazyOpt = decode_json_(b"{}", json).expect("Option 适配器缺失应为 None");
    assert_eq!(opt, LazyOpt { lazy_: None });
    assert_eq!(
        LAZY_INIT_CALLS.load(Ordering::SeqCst),
        1usize,
        "Option 适配器缺省不得调用内层 initial_value"
    );
}
