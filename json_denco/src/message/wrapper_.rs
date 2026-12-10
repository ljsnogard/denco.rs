//! 用户入口 wrapper：把 parser/generator、产品机状态与格式配置打包成
//! `TrDecoder` / `TrEncoder`，用户无需自己持有内部状态。
//!
//! raw 机器（[`JsonMessageDecoder`]/[`JsonMessageEncoder`]）保持不变，继续面向
//! 驱动、测试与高级用法；本模块的 wrapper 面向 derive 生成的用户入口
//! （见 `dev-notes/2026-12-05-derive-user-entry.md` 方案 A）。

use abs_denco::{
    de::TrDecoder,
    en::TrEncoder,
    message::{TrMessageDecoder, TrMessageEncoder},
};

use crate::JsonEncodeError;

use super::{
    config_::JsonFormatConfig,
    decode_::{JsonDecodeState, JsonMessageDecoder},
    encode_::{JsonEncodeState, JsonMessageEncoder},
    error_::JsonMessageDecodeError,
};

/// JSON 用户入口解码器：持有 parser、解码状态与格式配置。
///
/// 实现 [`TrDecoder<P::Output>`]：`T` 由 parser 的 `Output` 决定，用户不需要写
/// `TrDecoder<T>` 的 turbofish。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{DecodeAction, TagWidth, TokenEvent, TrMessageDecoder, TrMessageError};
/// use json_denco::message::{JsonDecoder, JsonFormatConfig};
///
/// /// 一个立即完成的最小 parser（仅用于演示 wrapper 构造）。
/// struct DoneParser;
///
/// impl TrMessageDecoder for DoneParser {
///     type Output = ();
///     const TAG_WIDTH: TagWidth = TagWidth::U16;
///
///     fn start(&self) -> DecodeAction {
///         DecodeAction::Done
///     }
///
///     fn on_event(&mut self, _event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
///         Ok(DecodeAction::Done)
///     }
///
///     fn finish(self) -> Result<(), Self> {
///         Ok(())
///     }
/// }
///
/// let decoder = JsonDecoder::new(DoneParser, JsonFormatConfig::compact_default());
/// let _ = decoder;
/// ```
pub struct JsonDecoder<P: TrMessageDecoder> {
    parser_: P,
    state_: JsonDecodeState,
    config_: JsonFormatConfig,
}

impl<P: TrMessageDecoder> JsonDecoder<P> {
    /// 用 parser 与 JSON 格式配置构造用户入口解码器。
    ///
    /// 解码状态由 wrapper 内部创建；`config` 会被复制保存。
    pub fn new(parser: P, config: JsonFormatConfig) -> Self {
        JsonDecoder {
            parser_: parser,
            state_: JsonDecodeState::new(),
            config_: config,
        }
    }
}

impl<P: TrMessageDecoder> TrDecoder<P::Output> for JsonDecoder<P> {
    type Error = JsonMessageDecodeError;

    type Machine<'a>
        = JsonMessageDecoder<'a, P>
    where
        Self: 'a;

    type Output = P::Output;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonMessageDecoder::new(&mut self.parser_, &mut self.state_, &self.config_)
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let JsonDecoder {
            parser_,
            state_,
            config_,
        } = self;
        match parser_.finish() {
            Ok(output) => Ok(output),
            Err(parser_) => Err(JsonDecoder {
                parser_,
                state_,
                config_,
            }),
        }
    }
}

/// JSON 用户入口编码器：持有 generator、编码状态与格式配置。
///
/// `TrMessageEncoder` 当前不携带源值类型，因此 `impl<'v, G, T> TrEncoder<T>`
/// 对任意 `T` 成立；推荐通过 [`TrEncode::encoder_with_ctx`](abs_denco::TrEncode::encoder_with_ctx)
/// 从源值 `T` 构造 generator，并在封装入口处把实参类型 `T` 传给 driver，
/// 避免手写叶子机器与 `T` 漂移。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{EncodeAck, EncodeAction, TagWidth, TrMessageEncoder};
/// use json_denco::message::{JsonEncoder, JsonFormatConfig};
///
/// /// 一个立即完成的最小 generator（仅用于演示 wrapper 构造）。
/// struct DoneGen;
///
/// impl<'v> TrMessageEncoder<'v> for DoneGen {
///     const TAG_WIDTH: TagWidth = TagWidth::U16;
///
///     fn next(&mut self) -> EncodeAction<'v> {
///         EncodeAction::Done
///     }
///
///     fn ack(&mut self, _ack: EncodeAck) {}
/// }
///
/// let encoder = JsonEncoder::new(DoneGen, JsonFormatConfig::compact_default());
/// let _ = encoder;
/// ```
pub struct JsonEncoder<'v, G: TrMessageEncoder<'v>> {
    generator_: G,
    state_: JsonEncodeState<'v>,
    config_: JsonFormatConfig,
}

impl<'v, G: TrMessageEncoder<'v>> JsonEncoder<'v, G> {
    /// 用 generator 与 JSON 格式配置构造用户入口编码器。
    ///
    /// 编码状态由 wrapper 内部创建；`config` 会被复制保存。
    pub fn new(generator: G, config: JsonFormatConfig) -> Self {
        JsonEncoder {
            generator_: generator,
            state_: JsonEncodeState::new(),
            config_: config,
        }
    }
}

impl<'v, G, T> TrEncoder<T> for JsonEncoder<'v, G>
where
    G: TrMessageEncoder<'v>,
{
    type Error = JsonEncodeError;

    type Machine<'a>
        = JsonMessageEncoder<'a, 'v, G>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonMessageEncoder::new(&mut self.generator_, &mut self.state_, &self.config_)
    }
}
