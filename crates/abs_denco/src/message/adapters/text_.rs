//! `DisplayFromStr` 适配器：用 `Display` / `FromStr` 在目标类型与字符串之间转换。
//!
//! 目标类型自身只需要实现 `Display`（编码）与 `FromStr`（解码），因此像
//! `IpAddr`、`SocketAddr`、`PathBuf` 这类「自身不是叶子 `TokenKind`、但文本可逆」
//! 的类型可以直接读写为 wire 字符串。

use alloc::string::String;
use core::{alloc::Allocator, fmt::Display, marker::PhantomData, str::FromStr};

use crate::allocator::Global;
use crate::message::{
    AdapterDecode, DecodeAction, DecodeCtx, DefaultProvider, EncodeAction, EncodeValue, TagWidth,
    TokenEvent, TokenKind, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder,
    TrMessageEncoder, TrMessageError, ValueRef,
};

use super::owned_actions_::OwnedActionsEncoder_;

/// 用目标类型的 [`Display`] / [`FromStr`] 实现把值读写为 wire 字符串的叶子适配器。
///
/// # 行为
///
/// - **编码**：`T: Display`；用 `Display` 合成临时字符串后作为
///   [`EncodeValue::OwnedString`] 发出单个 `WriteValue { kind: String }` 动作
///   （经 owned 动作缓冲重放，见 [`FromInto`](super::FromInto) 的说明）。
/// - **解码**：`T: FromStr`；只接受 `TokenEvent::Value { kind: TokenKind::String,
///   value: ValueRef::String(..) }`。其它事件返回 [`TrMessageError::WrongType`]；
///   文本解析失败返回 [`TrMessageError::validation_failed`] 且静态消息为
///   `"DisplayFromStr"`。`FromStr::Err` 不做额外约束，具体错误文本不进入错误载荷
///   （`TrMessageError` 保持 `Copy` 与语义种类稳定）。
/// - **缺省值**：`initial_value` 返回 `None`（没有缺省字符串可解析）。
/// - **allocator**：`Alloc = Global`；`AdapterDecode` 对任意父 allocator 都构造
///   `DecodeCtx<Global, DefaultProvider>` 子上下文。
///
/// # Examples
///
/// ```
/// use core::net::IpAddr;
/// use abs_denco::adapters::DisplayFromStr;
/// use abs_denco::message::{
///     DuplicatePolicy, EncodeAck, EncodeAction, EncodeValue, MessageConfig, OptionRepr,
///     OrderPolicy, TokenEvent, TokenKind, TrEncode, TrMessageEncoder, UnknownPolicy, ValueRef,
/// };
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let ip: IpAddr = "127.0.0.1".parse().expect("测试用 IP 合法");
/// let mut generator = <DisplayFromStr as TrEncode<IpAddr>>::encoder_with_ctx(&ip, config);
/// let action = generator.next();
/// assert_eq!(
///     action,
///     EncodeAction::WriteValue {
///         kind: TokenKind::String,
///         value: EncodeValue::OwnedString("127.0.0.1".into()),
///     }
/// );
/// generator.ack(EncodeAck::Value);
/// assert_eq!(generator.next(), EncodeAction::Done);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayFromStr;

impl<T: Display + ?Sized> TrEncode<T> for DisplayFromStr {
    fn encoder_with_ctx<'v, C>(value: &'v T, _ctx: C) -> impl TrMessageEncoder<'v, Value = T>
    where
        C: TrEncodeCtx,
        T: 'v,
    {
        use core::fmt::Write as _;

        let mut text = String::new();
        // 向 String 写入 Display 不会失败；忽略返回值以免引入 panic 路径。
        let _ = write!(&mut text, "{value}");
        let actions = alloc::vec![EncodeAction::WriteValue {
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(text),
        }];
        OwnedActionsEncoder_::<'v, T>::new_(actions)
    }
}

/// `DisplayFromStr` 的解析状态机：等待一个 String 事件并交给 `FromStr`。
struct FromStrDecoder_<T> {
    got_: Option<T>,
    marker_: PhantomData<fn() -> T>,
}

impl<T: FromStr> TrMessageDecoder for FromStrDecoder_<T> {
    type Output = T;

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
                let parsed = text
                    .parse::<T>()
                    .map_err(|_| TrMessageError::validation_failed("DisplayFromStr"))?;
                self.got_ = Some(parsed);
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

impl<T: FromStr> TrDecode<T> for DisplayFromStr {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = T>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        FromStrDecoder_ {
            got_: None,
            marker_: PhantomData,
        }
    }
}

impl<Outer: Allocator, T: FromStr> AdapterDecode<Outer, T> for DisplayFromStr {
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        // 继承父上下文的动态/回溯预算，保证嵌套在字段里的回溯适配器仍能看到
        // `DecodeCtx::with_dynamic_budget` 设置的预算。
        DecodeCtx::default_alloc(parent.message_config())
            .with_dynamic_budget(parent.dynamic_budget())
    }
}
