//! 字节串文本编码适配器：[`Hex`]、[`Base64`] 与 [`Base64Url`]。
//!
//! 三个适配器都把字节串编码为 wire 字符串（`TokenKind::String`）并从字符串解码：
//!
//! - [`Hex`]：小写十六进制；解码大小写不敏感，奇数长度报错。
//! - [`Base64`]：RFC 4648 §4 标准字母表（`A-Z a-z 0-9 + /`），编码带 `=` padding。
//! - [`Base64Url`]：RFC 4648 §5 URL-safe 字母表（`A-Z a-z 0-9 - _`），编码带 `=`
//!   padding。
//! - 两个 base64 适配器的**解码**都宽松接受两种字母表（含混用）与可选 padding
//!   （完整 padding 或不带 padding；多余/不完整 padding、非零未使用位、非法字符
//!   均报错），与 deser 的字节编码约定一致。
//!
//! # 支持的目标类型
//!
//! - 编码：`Vec<u8, A>`、`[u8; N]`、`&'a [u8]`；
//! - 解码：`Vec<u8, A>`（`Alloc = A`，从 `ctx.provider().alloc()` 分配，字段位置
//!   与父 allocator 相同）与 `[u8; N]`（`Alloc = Global`，任意父 allocator 都投影
//!   Global 子上下文并继承动态预算）。
//!
//! 解码只接受 `TokenEvent::Value { kind: TokenKind::String, value:
//! ValueRef::String(..) }`：其它事件返回 [`TrMessageError::WrongType`]；文本非法
//! 返回 [`TrMessageError::validation_failed`]（消息为 `"Hex"` / `"Base64"` /
//! `"Base64Url"`）；`[u8; N]` 解码出的字节数与 `N` 不符返回
//! [`TrMessageError::WrongType`]。`initial_value` 均为 `None`。
//!
//! `&'a [u8]` 只支持编码：解码借用切片需要 arena 生命周期约束，不在静态适配器
//! 范围内。

use alloc::{alloc::Global, string::String, vec::Vec};
use core::{alloc::Allocator, marker::PhantomData};

use crate::message::{
    AdapterDecode, AllocProvider, DecodeAction, DecodeCtx, DefaultProvider, EncodeAction,
    EncodeValue, TagWidth, TokenEvent, TokenKind, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx,
    TrMessageDecoder, TrMessageEncoder, TrMessageError, ValueRef,
};

use super::owned_actions_::OwnedActionsEncoder_;

/// 标准 base64 字母表（RFC 4648 §4）。
const STANDARD_ALPHABET_: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
/// URL-safe base64 字母表（RFC 4648 §5）。
const URL_SAFE_ALPHABET_: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
/// 小写十六进制字符表。
const HEX_DIGITS_: &[u8; 16] = b"0123456789abcdef";

/// 字节文本编码的内部实现族：把三个公开适配器的编码 / 解码规则集中在一处。
trait BytesCodec_ {
    /// 非法文本错误消息中使用的编码名。
    const NAME: &'static str;

    /// 把字节编码为文本并追加到 `out`。
    fn encode_(bytes: &[u8], out: &mut String);

    /// 从文本解码字节；`alloc` 决定输出 `Vec<u8, A>` 的 allocator。
    fn decode_<A: Allocator>(text: &str, alloc: A) -> Result<Vec<u8, A>, TrMessageError>;
}

/// 十进制十六进制半字节；非法字符返回 `None`。
fn hex_nibble_(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10u8),
        b'A'..=b'F' => Some(byte - b'A' + 10u8),
        _ => None,
    }
}

/// base64 字符值；同时接受标准与 URL-safe 两种字母表；非法字符返回 `None`。
fn base64_value_(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26u8),
        b'0'..=b'9' => Some(byte - b'0' + 52u8),
        b'+' | b'-' => Some(62u8),
        b'/' | b'_' => Some(63u8),
        _ => None,
    }
}

/// 按 RFC 4648 把字节编码为带 padding 的 base64 文本。
fn encode_base64_(bytes: &[u8], alphabet: &[u8; 64], out: &mut String) {
    let (chunks, remainder) = bytes.as_chunks::<3>();
    for chunk in chunks {
        let value = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | chunk[2] as u32;
        out.push(alphabet[((value >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((value >> 12) & 0x3f) as usize] as char);
        out.push(alphabet[((value >> 6) & 0x3f) as usize] as char);
        out.push(alphabet[(value & 0x3f) as usize] as char);
    }
    match remainder {
        [first, second] => {
            let value = ((*first as u32) << 16) | ((*second as u32) << 8);
            out.push(alphabet[((value >> 18) & 0x3f) as usize] as char);
            out.push(alphabet[((value >> 12) & 0x3f) as usize] as char);
            out.push(alphabet[((value >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        [first] => {
            let value = (*first as u32) << 16;
            out.push(alphabet[((value >> 18) & 0x3f) as usize] as char);
            out.push(alphabet[((value >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        _ => {}
    }
}

/// 宽松解码 base64：接受两种字母表、可选 padding；非法输入返回 `ValidationFailed`。
fn decode_base64_<A: Allocator>(
    text: &str,
    alloc: A,
    name_: &'static str,
) -> Result<Vec<u8, A>, TrMessageError> {
    let invalid = || TrMessageError::validation_failed(name_);
    let input = text.as_bytes();
    let padding = input
        .iter()
        .rev()
        .take(2usize)
        .take_while(|&&byte| byte == b'=')
        .count();
    let body = &input[..input.len() - padding];
    let (chunks, remainder) = body.as_chunks::<4>();
    if remainder.len() == 1usize || (padding > 0usize && remainder.len() + padding != 4usize) {
        return Err(invalid());
    }
    let capacity = chunks.len() * 3usize + remainder.len().saturating_sub(1usize);
    let mut out = Vec::with_capacity_in(capacity, alloc);
    for chunk in chunks {
        let a = base64_value_(chunk[0]).ok_or_else(invalid)?;
        let b = base64_value_(chunk[1]).ok_or_else(invalid)?;
        let c = base64_value_(chunk[2]).ok_or_else(invalid)?;
        let d = base64_value_(chunk[3]).ok_or_else(invalid)?;
        let value = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push((value >> 16) as u8);
        out.push((value >> 8) as u8);
        out.push(value as u8);
    }
    match remainder {
        [first, second] => {
            let a = base64_value_(*first).ok_or_else(invalid)?;
            let b = base64_value_(*second).ok_or_else(invalid)?;
            // 2 个字符只携带 12 位；低 4 位必须为 0（RFC 4648 的规范编码要求）。
            if b & 0x0f != 0u8 {
                return Err(invalid());
            }
            out.push((a << 2) | (b >> 4));
        }
        [first, second, third] => {
            let a = base64_value_(*first).ok_or_else(invalid)?;
            let b = base64_value_(*second).ok_or_else(invalid)?;
            let c = base64_value_(*third).ok_or_else(invalid)?;
            // 3 个字符只携带 18 位；低 2 位必须为 0。
            if c & 0x03 != 0u8 {
                return Err(invalid());
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => {}
    }
    Ok(out)
}

/// 把临时文本编码为单个 owned `WriteValue` 动作的重放 generator。
fn encode_text_<'v, T: ?Sized + 'v>(text: String) -> OwnedActionsEncoder_<'v, T> {
    let actions = alloc::vec![EncodeAction::WriteValue {
        kind: TokenKind::String,
        value: EncodeValue::OwnedString(text),
    }];
    OwnedActionsEncoder_::new_(actions)
}

/// `Vec<u8, A>` / `[u8; N]` 文本解码状态机（按父 allocator 分配）。
struct BytesVecDecoder_<K, A, P>
where
    K: BytesCodec_,
    A: Allocator,
    P: AllocProvider<A>,
{
    provider_: P,
    got_: Option<Vec<u8, A>>,
    marker_: PhantomData<fn() -> K>,
}

impl<K, A, P> BytesVecDecoder_<K, A, P>
where
    K: BytesCodec_,
    A: Allocator,
    P: AllocProvider<A>,
{
    fn new_(provider_: P) -> Self {
        BytesVecDecoder_ {
            provider_,
            got_: None,
            marker_: PhantomData,
        }
    }
}

impl<K, A, P> TrMessageDecoder for BytesVecDecoder_<K, A, P>
where
    K: BytesCodec_,
    A: Allocator,
    P: AllocProvider<A>,
{
    type Output = Vec<u8, A>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::String,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.got_.is_some() {
            return Err(TrMessageError::UnexpectedToken);
        }
        match event {
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => {
                let bytes = <K as BytesCodec_>::decode_(text, self.provider_.alloc())?;
                self.got_ = Some(bytes);
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// `[u8; N]` 文本解码状态机（Global 临时缓冲后拷入定长数组）。
struct BytesArrayDecoder_<K, const N: usize>
where
    K: BytesCodec_,
{
    got_: Option<[u8; N]>,
    marker_: PhantomData<fn() -> K>,
}

impl<K, const N: usize> BytesArrayDecoder_<K, N>
where
    K: BytesCodec_,
{
    fn new_() -> Self {
        BytesArrayDecoder_ {
            got_: None,
            marker_: PhantomData,
        }
    }
}

impl<K, const N: usize> TrMessageDecoder for BytesArrayDecoder_<K, N>
where
    K: BytesCodec_,
{
    type Output = [u8; N];

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::String,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.got_.is_some() {
            return Err(TrMessageError::UnexpectedToken);
        }
        match event {
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => {
                let bytes = <K as BytesCodec_>::decode_(text, Global)?;
                let array: [u8; N] = bytes.try_into().map_err(|_| TrMessageError::WrongType)?;
                self.got_ = Some(array);
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 为三个字节文本适配器生成相同的目标类型实现。
macro_rules! impl_bytes_adapter_ {
    ($ty:ident) => {
        impl<A: Allocator> TrEncode<Vec<u8, A>> for $ty {
            fn encoder_with_ctx<'v, C>(
                value: &'v Vec<u8, A>,
                _ctx: C,
            ) -> impl TrMessageEncoder<'v, Value = Vec<u8, A>>
            where
                C: TrEncodeCtx,
                Vec<u8, A>: 'v,
            {
                let mut text = String::new();
                <$ty as BytesCodec_>::encode_(value.as_slice(), &mut text);
                encode_text_::<'v, Vec<u8, A>>(text)
            }
        }

        impl<const N: usize> TrEncode<[u8; N]> for $ty {
            fn encoder_with_ctx<'v, C>(
                value: &'v [u8; N],
                _ctx: C,
            ) -> impl TrMessageEncoder<'v, Value = [u8; N]>
            where
                C: TrEncodeCtx,
                [u8; N]: 'v,
            {
                let mut text = String::new();
                <$ty as BytesCodec_>::encode_(&value[..], &mut text);
                encode_text_::<'v, [u8; N]>(text)
            }
        }

        impl<'a> TrEncode<&'a [u8]> for $ty {
            fn encoder_with_ctx<'v, C>(
                value: &'v &'a [u8],
                _ctx: C,
            ) -> impl TrMessageEncoder<'v, Value = &'a [u8]>
            where
                C: TrEncodeCtx,
                &'a [u8]: 'v,
            {
                let mut text = String::new();
                <$ty as BytesCodec_>::encode_(*value, &mut text);
                encode_text_::<'v, &'a [u8]>(text)
            }
        }

        impl<A: Allocator> TrDecode<Vec<u8, A>> for $ty {
            type Alloc = A;

            fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Vec<u8, A>>
            where
                C: TrDecodeCtx<Alloc = Self::Alloc>,
            {
                BytesVecDecoder_::<$ty, A, C::Provider>::new_(ctx.provider())
            }
        }

        impl<const N: usize> TrDecode<[u8; N]> for $ty {
            type Alloc = Global;

            fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = [u8; N]>
            where
                C: TrDecodeCtx<Alloc = Self::Alloc>,
            {
                BytesArrayDecoder_::<$ty, N>::new_()
            }
        }

        impl<Outer: Allocator> AdapterDecode<Outer, Vec<u8, Outer>> for $ty {
            type Ctx<C: TrDecodeCtx<Alloc = Outer>> = C;

            fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
                // 同 allocator 策略：解码目标 `Vec<u8, Outer>` 直接复用父上下文。
                parent.clone()
            }
        }

        impl<Outer: Allocator, const N: usize> AdapterDecode<Outer, [u8; N]> for $ty {
            type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

            fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
                // 继承父上下文的动态/回溯预算。
                DecodeCtx::default_alloc(parent.message_config())
                    .with_dynamic_budget(parent.dynamic_budget())
            }
        }
    };
}

impl BytesCodec_ for Hex {
    const NAME: &'static str = "Hex";

    fn encode_(bytes: &[u8], out: &mut String) {
        for byte in bytes {
            out.push(HEX_DIGITS_[(byte >> 4) as usize] as char);
            out.push(HEX_DIGITS_[(byte & 0x0f) as usize] as char);
        }
    }

    fn decode_<A: Allocator>(text: &str, alloc: A) -> Result<Vec<u8, A>, TrMessageError> {
        let invalid = || TrMessageError::validation_failed(Self::NAME);
        let input = text.as_bytes();
        let (pairs, remainder) = input.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(invalid());
        }
        let mut out = Vec::with_capacity_in(input.len() / 2usize, alloc);
        for pair in pairs {
            let high = hex_nibble_(pair[0]).ok_or_else(invalid)?;
            let low = hex_nibble_(pair[1]).ok_or_else(invalid)?;
            out.push((high << 4) | low);
        }
        Ok(out)
    }
}

impl BytesCodec_ for Base64 {
    const NAME: &'static str = "Base64";

    fn encode_(bytes: &[u8], out: &mut String) {
        encode_base64_(bytes, STANDARD_ALPHABET_, out);
    }

    fn decode_<A: Allocator>(text: &str, alloc: A) -> Result<Vec<u8, A>, TrMessageError> {
        decode_base64_(text, alloc, Self::NAME)
    }
}

impl BytesCodec_ for Base64Url {
    const NAME: &'static str = "Base64Url";

    fn encode_(bytes: &[u8], out: &mut String) {
        encode_base64_(bytes, URL_SAFE_ALPHABET_, out);
    }

    fn decode_<A: Allocator>(text: &str, alloc: A) -> Result<Vec<u8, A>, TrMessageError> {
        decode_base64_(text, alloc, Self::NAME)
    }
}

/// 把字节串读写为**小写十六进制**字符串的适配器。
///
/// 编码目标：`Vec<u8, A>`、`[u8; N]`、`&'a [u8]`；解码目标：`Vec<u8, A>`
/// （`Alloc = A`）与 `[u8; N]`（`Alloc = Global`）。解码大小写不敏感；奇数长度
/// 或非法字符返回 `TrMessageError::validation_failed("Hex")`。
///
/// # Examples
///
/// ```
/// use abs_denco::adapters::Hex;
/// use abs_denco::message::{
///     DuplicatePolicy, EncodeAck, EncodeAction, EncodeValue, MessageConfig, OptionRepr,
///     OrderPolicy, TokenKind, TrEncode, TrEncodeCtx, TrMessageEncoder, UnknownPolicy,
/// };
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let bytes = vec![0x0au8, 0xffu8];
/// let mut generator = <Hex as TrEncode<Vec<u8>>>::encoder_with_ctx(&bytes, config);
/// assert_eq!(
///     generator.next(),
///     EncodeAction::WriteValue {
///         kind: TokenKind::String,
///         value: EncodeValue::OwnedString("0aff".into()),
///     }
/// );
/// generator.ack(EncodeAck::Value);
/// assert_eq!(generator.next(), EncodeAction::Done);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hex;

impl_bytes_adapter_!(Hex);

/// 把字节串读写为**标准 base64（带 padding）**字符串的适配器。
///
/// 编码使用 RFC 4648 §4 标准字母表并写 `=` padding；解码宽松接受标准与 URL-safe
/// 两种字母表及可选 padding（完整 padding 或不带 padding）。非法文本返回
/// `TrMessageError::validation_failed("Base64")`。
///
/// # Examples
///
/// ```
/// use abs_denco::adapters::Base64;
/// use abs_denco::message::{
///     DuplicatePolicy, EncodeAck, EncodeAction, EncodeValue, MessageConfig, OptionRepr,
///     OrderPolicy, TokenKind, TrEncode, TrEncodeCtx, TrMessageEncoder, UnknownPolicy,
/// };
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let bytes = vec![0xfbu8, 0xffu8];
/// let mut generator = <Base64 as TrEncode<Vec<u8>>>::encoder_with_ctx(&bytes, config);
/// assert_eq!(
///     generator.next(),
///     EncodeAction::WriteValue {
///         kind: TokenKind::String,
///         value: EncodeValue::OwnedString("+/8=".into()),
///     }
/// );
/// generator.ack(EncodeAck::Value);
/// assert_eq!(generator.next(), EncodeAction::Done);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Base64;

impl_bytes_adapter_!(Base64);

/// 把字节串读写为 **URL-safe base64（带 padding）** 字符串的适配器。
///
/// 编码使用 RFC 4648 §5 URL-safe 字母表（`-` / `_`）并写 `=` padding；解码宽松
/// 接受两种字母表及可选 padding。非法文本返回
/// `TrMessageError::validation_failed("Base64Url")`。
///
/// # Examples
///
/// ```
/// use abs_denco::adapters::Base64Url;
/// use abs_denco::message::{
///     DuplicatePolicy, EncodeAck, EncodeAction, EncodeValue, MessageConfig, OptionRepr,
///     OrderPolicy, TokenKind, TrEncode, TrEncodeCtx, TrMessageEncoder, UnknownPolicy,
/// };
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let bytes = vec![0xfbu8, 0xffu8];
/// let mut generator = <Base64Url as TrEncode<Vec<u8>>>::encoder_with_ctx(&bytes, config);
/// assert_eq!(
///     generator.next(),
///     EncodeAction::WriteValue {
///         kind: TokenKind::String,
///         value: EncodeValue::OwnedString("-_8=".into()),
///     }
/// );
/// generator.ack(EncodeAck::Value);
/// assert_eq!(generator.next(), EncodeAction::Done);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Base64Url;

impl_bytes_adapter_!(Base64Url);
