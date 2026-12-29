//! JSON 复合层解码产品机：把 JSON token 层与
//! `abs_denco::message::TrMessageDecoder` 组装起来。
//!
//! 产品机是唯一知道窗口与累计偏移的层：它把 JSON 字节解析成语义 token 喂给
//! parser，把 parser 返回的 [`DecodeAction`] 翻译成下一次 token 读取，并在错误处
//! 附加绝对偏移。parser 只看到 [`TokenEvent`]，事件里的 `ValueRef` 借用本模块
//! 的 scratch 槽，只在本次 `on_event` 内有效。
//!
//! token 层跨 feed 状态全部保存在 [`JsonDecodeState`]：容器栈（含各自逗号状态）、
//! 活跃叶子/字段名/变体名 decoder、`null` 字面量匹配进度、待消费的冒号与累计
//! 偏移。对象字段名与 enum variant 名走同一套字符串 decoder；数组/对象元素之间
//! 的逗号状态分别保存在各自容器帧里。
//!
//! 叶子解码覆盖 P1 全部标量（`u8`..`u128` / `i8`..`i128` / `f32`/`f64` /
//! `bool` / `char` / `()`）与既有 `String` / `Bytes`：数字与布尔走
//! [`super::leaf_`] 的跨 feed codec（严格 JSON 数字语法 + 目标类型范围检查），
//! `char` 复用字符串 decoder 解码后校验标量数量，`()` 走 `null` 字面量路径。
//!
//! [`DecodeAction::SkipValue`]（未知字段 / 重复字段策略）由本模块的跨 feed
//! `JsonSkipState` 实现：先跳空白，再按 `null`/`true`/`false` 字面量、数字、
//! 字符串、对象/数组（括号深度 + in_string + escape 扫描）跳过恰好一个完整
//! JSON 值；扫描是**宽松**的，不校验键/逗号/冒号等内部语法。
//!
//! # 动态动作与源位置
//!
//! [`DecodeAction::NeedAny`] / [`DecodeAction::NeedAnyElemOrEnd`] /
//! [`DecodeAction::NeedAnyEntryOrEnd`] 由手写动态状态机（`Value` / `Recording` /
//! 回溯适配器）使用；typed parser 不构造它们。动态路径下 token 层在值事件前发
//! [`TokenEvent::SourceSpan`]：标量/值的 `[start, end)` 用累计字节偏移，容器
//! begin 前发 `{start, end: start}`，容器 end 事件前再发
//! `{start: end_offset, end: end_offset}`（`end_offset` 为消费 `]`/`}` 之后的
//! 累计偏移）；动态 map 的字符串 key 也带 `[key_start, key_end)` span。typed 动作
//! 不发 span，typed 与动态帧可以混用（帧本身共用同一套逗号状态）。
//!
//! 动态数值按 canonical kind 输出：非负整数优先 `U64`（装不下再 `U128`）、负整数
//! 优先 `I64`（装不下再 `I128`）、小数/指数为 `F64`；显式 `null` 发
//! [`TokenEvent::Null`]（不是 `Value { kind: Unit, value: Null }`）。

use alloc::{alloc::Global, vec::Vec};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    message::{
        DecodeAction, ElemKind, FieldKey, OptionRepr, TokenEvent, TokenKind, TokenKindMask,
        TrMessageDecoder, TrMessageError, ValueRef,
    },
};
use abs_str::String;

use crate::{
    JsonDecodeError, JsonDecodeKind,
    de::{BytesDecoder, StrDecoder},
};

use super::{
    config_::JsonFormatConfig,
    error_::{JsonMessageDecodeError, JsonMessageDecodeKind},
    leaf_::{BoolDecoder, NumberDecoder, ScalarOutput, char_from_text_},
    one_of_::{IntProbe, IntProbeKind, OneOfPlan, plan_, resolve_int_},
};

/// 容器内「逗号状态」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommaState {
    /// 还没有任何字段/元素。
    Start,
    /// 刚刚完成一个字段/元素，下一个之前需要逗号。
    AfterValue,
    /// 已消费逗号，下一个必须是字段/元素（`]`/`}` 是尾逗号，非法）。
    AfterComma,
}

/// JSON 容器帧。
enum ContainerFrame {
    Struct {
        entries_: usize,
        comma_: CommaState,
    },
    Seq {
        entries_: usize,
        comma_: CommaState,
    },
    /// 自由 map：`entries_` 在 entry 的 value 完成后才 +1（`pending_` 标记
    /// 「key 已发、value 正在读」）。
    Map {
        entries_: usize,
        comma_: CommaState,
        pending_: bool,
    },
}

/// 跨 feed 的叶子解码器（标量 codec 见 [`super::leaf_`]，字符串/字节数组复用
/// json_denco 既有的 owned leaf codec）。
enum LeafDecoder {
    /// 整数 / 浮点数字（内部按 `TokenKind` 做目标语法与范围检查）。
    Number(NumberDecoder),
    /// `true` / `false` 字面量。
    Bool(BoolDecoder),
    /// `char`：先按 JSON 字符串解码，再校验标量数量。
    Char(StrDecoder<Global>),
    /// `String`。
    Str(StrDecoder<Global>),
    /// `Bytes`（JSON 数字数组）。
    Bytes(BytesDecoder<Global>),
}

/// 叶子解码输出（owned；先落 scratch 再借出 `ValueRef`）。
enum LeafOutput {
    /// 标量（整数 / 浮点 / bool / char）。
    Scalar(ScalarOutput),
    /// 字符串（落 scratch 后借出）。
    Str(String<Global>),
    /// 字节数组（落 scratch 后借出）。
    Bytes(Vec<u8>),
}

/// 叶子解码器已报「完成」但取不出输出的防御错误。
fn incomplete_output_error_() -> JsonDecodeError {
    JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, 0usize, 0usize)
}

impl LeafDecoder {
    /// 按语义种类创建叶子解码器；`Unit` 不走这里（`null` 字面量单独匹配）。
    fn new_for_(kind: TokenKind) -> Option<Self> {
        match kind {
            TokenKind::U8
            | TokenKind::U16
            | TokenKind::U32
            | TokenKind::U64
            | TokenKind::U128
            | TokenKind::I8
            | TokenKind::I16
            | TokenKind::I32
            | TokenKind::I64
            | TokenKind::I128
            | TokenKind::F32
            | TokenKind::F64 => NumberDecoder::new_(kind).map(LeafDecoder::Number),
            TokenKind::Bool => Some(LeafDecoder::Bool(BoolDecoder::new_())),
            TokenKind::Char => Some(LeafDecoder::Char(StrDecoder::new())),
            TokenKind::String => Some(LeafDecoder::Str(StrDecoder::new())),
            TokenKind::Bytes => Some(LeafDecoder::Bytes(BytesDecoder::new())),
            TokenKind::Unit => None,
        }
    }

    /// 动态协议（`NeedAny`）的任意数字解码器：按 canonical kind 输出。
    fn new_any_() -> Self {
        LeafDecoder::Number(NumberDecoder::new_any_())
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        match self {
            LeafDecoder::Number(decoder) => decoder.feed_(rx),
            LeafDecoder::Bool(decoder) => decoder.feed_(rx),
            LeafDecoder::Char(decoder) => decoder.machine().feed(rx),
            LeafDecoder::Str(decoder) => decoder.machine().feed(rx),
            LeafDecoder::Bytes(decoder) => decoder.machine().feed(rx),
        }
    }

    /// 取出解码输出。
    ///
    /// 状态未完成、`char` 不是恰好一个标量、数字装不进目标类型等情况都通过
    /// `Err` 返回；错误位置由调用方按「token 结束处」rebase。
    fn take_output_(self) -> Result<LeafOutput, JsonDecodeError> {
        match self {
            LeafDecoder::Number(decoder) => decoder.finish_().map(LeafOutput::Scalar),
            LeafDecoder::Bool(decoder) => decoder
                .value_()
                .map(|value_| LeafOutput::Scalar(ScalarOutput::Bool(value_)))
                .ok_or_else(incomplete_output_error_),
            LeafDecoder::Char(decoder) => {
                let text = decoder
                    .try_into_output()
                    .map_err(|_| incomplete_output_error_())?;
                let value = char_from_text_(&text)?;
                Ok(LeafOutput::Scalar(ScalarOutput::Char(value)))
            }
            LeafDecoder::Str(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::Str)
                .map_err(|_| incomplete_output_error_()),
            LeafDecoder::Bytes(decoder) => decoder
                .try_into_output()
                .map(LeafOutput::Bytes)
                .map_err(|_| incomplete_output_error_()),
        }
    }
}

/// 叶子值落槽位置：让 `ValueRef::String/Bytes` 与字段名借用产品机自有的 scratch。
enum ScratchValue {
    Empty,
    Str(String<Global>),
    Bytes(Vec<u8>),
}

/// 正在解码的字符串 token 的派发目标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyTarget {
    /// struct 字段名（消费冒号后发 `FieldKey(Name)`）。
    FieldName,
    /// enum variant 名。
    VariantName,
    /// 自由 map 的 key：按该整数/String kind 解析并发出 `Value` 事件。
    MapKey(TokenKind),
    /// 动态 map 的 key：JSON 对象 key 恒为 String，带 `SourceSpan` 发出
    /// `Value { kind: String, .. }`。
    DynamicMapKey,
}

/// 字段名 / map key 之后待消费冒号的语义目标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColonTarget {
    /// struct 字段名：消费冒号后发 `FieldKey(Name)`。
    Field,
    /// 自由 map 的 key：消费冒号后直接进入 entry value 的动作。
    MapEntry,
}

/// `null` 字面量完成后的派发目标。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NullTarget {
    /// leaf `Option<T>`：发 `Value { kind, value: Null }`。
    Leaf(TokenKind),
    /// 容器型 `Option`：发 [`TokenEvent::Null`]（无 kind）。
    Container,
    /// 动态协议（`NeedAny`）：先发 `SourceSpan`，再发 [`TokenEvent::Null`]。
    Dynamic,
}

/// `null` 字面量的跨 feed 匹配进度。
struct NullMatcher {
    pos_: usize,
    target_: NullTarget,
    /// 动态路径的起始累计字节偏移（typed 路径为 `None`）。
    span_start_: Option<usize>,
}

/// `SkipValue` 的推进结果（`read_` 相对本次 `feed`）。
enum SkipStatus {
    Progress { read_: usize, needed_: usize },
    Done { read_: usize },
}

/// 跳过时匹配的字面量种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipLiteral {
    Null,
    True,
    False,
}

impl SkipLiteral {
    fn bytes_(self) -> &'static [u8] {
        match self {
            SkipLiteral::Null => b"null",
            SkipLiteral::True => b"true",
            SkipLiteral::False => b"false",
        }
    }
}

/// `SkipValue` 的跨 feed 状态机阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipStage {
    /// 跳过值前空白（复用 JSON 空白定义）。
    Ws,
    /// 读值首字节并决定形态。
    First,
    /// 对象/数组/字符串扫描：括号深度 + in_string + escape。
    Scan,
    /// 字面量（`null`/`true`/`false`）逐字节匹配。
    Literal { literal_: SkipLiteral, pos_: usize },
    /// 数字扫描（字符集 `[-+.0-9eE]`，遇到集合外字符结束且不消费）。
    Number,
}

/// `SkipValue` 的跨 feed 跳过状态机（Phase B 的宽松 JSON 跳过策略）。
///
/// 对象/数组用「括号深度 + in_string + escape」扫描：字符串内的括号不参与
/// 深度；深度归零即被跳过值结束。不校验键/逗号/冒号等内部语法，因此非法
/// JSON 的嵌套值可能被「吞掉」更多输入（测试中如实记录该行为）。
struct JsonSkipState {
    stage_: SkipStage,
    depth_: usize,
    in_string_: bool,
    escape_: bool,
}

impl JsonSkipState {
    fn new_() -> Self {
        JsonSkipState {
            stage_: SkipStage::Ws,
            depth_: 0usize,
            in_string_: false,
            escape_: false,
        }
    }

    /// 跳过恰好一个完整 JSON 值。
    fn feed_(&mut self, rx: &[u8]) -> Result<SkipStatus, JsonDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                SkipStage::Ws => {
                    while read < rx.len() && is_ws_(rx[read]) {
                        read += 1usize;
                    }
                    if read == rx.len() {
                        return Ok(SkipStatus::Progress {
                            read_: read,
                            needed_: 1usize,
                        });
                    }
                    self.stage_ = SkipStage::First;
                }
                SkipStage::First => {
                    if read == rx.len() {
                        return Ok(SkipStatus::Progress {
                            read_: read,
                            needed_: 1usize,
                        });
                    }
                    match rx[read] {
                        b'{' | b'[' => {
                            self.depth_ = 1usize;
                            self.in_string_ = false;
                            self.escape_ = false;
                            read += 1usize;
                            self.stage_ = SkipStage::Scan;
                        }
                        b'"' => {
                            self.depth_ = 0usize;
                            self.in_string_ = true;
                            self.escape_ = false;
                            read += 1usize;
                            self.stage_ = SkipStage::Scan;
                        }
                        b'n' => {
                            read += 1usize;
                            self.stage_ = SkipStage::Literal {
                                literal_: SkipLiteral::Null,
                                pos_: 1usize,
                            };
                        }
                        b't' => {
                            read += 1usize;
                            self.stage_ = SkipStage::Literal {
                                literal_: SkipLiteral::True,
                                pos_: 1usize,
                            };
                        }
                        b'f' => {
                            read += 1usize;
                            self.stage_ = SkipStage::Literal {
                                literal_: SkipLiteral::False,
                                pos_: 1usize,
                            };
                        }
                        b'-' | b'0'..=b'9' => {
                            read += 1usize;
                            self.stage_ = SkipStage::Number;
                        }
                        _ => {
                            return Err(JsonDecodeError::new_(
                                JsonDecodeKind::InvalidSyntax,
                                read,
                                0usize,
                            ));
                        }
                    }
                }
                SkipStage::Scan => {
                    while read < rx.len() {
                        let byte = rx[read];
                        if self.in_string_ {
                            if self.escape_ {
                                self.escape_ = false;
                                read += 1usize;
                            } else if byte == b'\\' {
                                self.escape_ = true;
                                read += 1usize;
                            } else if byte == b'"' {
                                self.in_string_ = false;
                                read += 1usize;
                                if self.depth_ == 0usize {
                                    return Ok(SkipStatus::Done { read_: read });
                                }
                            } else {
                                read += 1usize;
                            }
                        } else if byte == b'"' {
                            self.in_string_ = true;
                            read += 1usize;
                        } else if byte == b'{' || byte == b'[' {
                            self.depth_ += 1usize;
                            read += 1usize;
                        } else if byte == b'}' || byte == b']' {
                            if self.depth_ == 0usize {
                                return Err(JsonDecodeError::new_(
                                    JsonDecodeKind::InvalidSyntax,
                                    read,
                                    0usize,
                                ));
                            }
                            self.depth_ -= 1usize;
                            read += 1usize;
                            if self.depth_ == 0usize {
                                return Ok(SkipStatus::Done { read_: read });
                            }
                        } else {
                            read += 1usize;
                        }
                    }
                    return Ok(SkipStatus::Progress {
                        read_: read,
                        needed_: 1usize,
                    });
                }
                SkipStage::Literal { literal_, pos_ } => {
                    let bytes = literal_.bytes_();
                    let mut pos = pos_;
                    while pos < bytes.len() && read < rx.len() {
                        if rx[read] != bytes[pos] {
                            return Err(JsonDecodeError::new_(
                                JsonDecodeKind::InvalidSyntax,
                                read,
                                0usize,
                            ));
                        }
                        read += 1usize;
                        pos += 1usize;
                    }
                    if pos < bytes.len() {
                        self.stage_ = SkipStage::Literal {
                            literal_,
                            pos_: pos,
                        };
                        return Ok(SkipStatus::Progress {
                            read_: read,
                            needed_: bytes.len() - pos,
                        });
                    }
                    return Ok(SkipStatus::Done { read_: read });
                }
                SkipStage::Number => {
                    while read < rx.len() && is_number_byte_(rx[read]) {
                        read += 1usize;
                    }
                    if read == rx.len() {
                        // 窗口耗尽：数字可能继续，需更多输入才能判定结束。
                        return Ok(SkipStatus::Progress {
                            read_: read,
                            needed_: 1usize,
                        });
                    }
                    return Ok(SkipStatus::Done { read_: read });
                }
            }
        }
    }
}

/// JSON 数字字符集（宽松：符号/小数点/指数标记与 digits）。
fn is_number_byte_(byte: u8) -> bool {
    matches!(byte, b'-' | b'+' | b'.' | b'0'..=b'9' | b'e' | b'E')
}

/// JSON 消息层解码状态：容器栈、跨 feed 的 token 解码器、scratch 与累计偏移。
///
/// 该类型只保存 token 层状态，不感知用户类型；一个状态实例可配合一个 parser
/// 使用（`JsonMessageDecoder::new`）。
///
/// # Examples
///
/// ```
/// use json_denco::message::JsonDecodeState;
///
/// let state = JsonDecodeState::new();
/// let default_state = JsonDecodeState::default();
/// // 两者都是空状态，可直接交给 `JsonMessageDecoder::new` 使用。
/// let _ = (state, default_state);
/// ```
pub struct JsonDecodeState {
    stack_: Vec<ContainerFrame>,
    /// 活跃叶子解码器（标量 / 字符串 / 字节数组）。
    active_value_: Option<LeafDecoder>,
    /// 活跃叶子是 OneOf 整数族的宽探测：完成时按该 mask 做值收敛。
    active_one_of_: Option<TokenKindMask>,
    /// 动态路径活跃叶子的起始累计字节偏移；完成时据此发 `SourceSpan`。
    active_span_: Option<usize>,
    /// 活跃字段名/variant 名解码器（JSON 字符串）。
    active_key_: Option<StrDecoder<Global>>,
    /// 动态 map 字符串 key 的起始累计字节偏移。
    key_span_start_: Option<usize>,
    /// 活跃字符串 token 的派发目标。
    key_target_: KeyTarget,
    /// `ValueRef`/字段名借用的临时槽（owned 输出；只在本次 `on_event` 内借出）。
    scratch_: ScratchValue,
    /// `null` 字面量匹配进度（kind 为最终要发出的语义种类）。
    null_: Option<NullMatcher>,
    /// 字段名 / map key 之后等待冒号；值是冒号完成后的派发目标。
    colon_pending_: Option<ColonTarget>,
    /// 活跃 `SkipValue` 状态机（未知/重复字段跳过，可能跨 feed）。
    skip_: Option<JsonSkipState>,
    /// 自解码开始累计消费的字节数。
    total_: usize,
    /// 当前动作；`None` 表示尚未取首个动作。
    action_: Option<DecodeAction>,
}

impl JsonDecodeState {
    /// 创建一个空的解码状态。
    pub fn new() -> Self {
        JsonDecodeState {
            stack_: Vec::new(),
            active_value_: None,
            active_one_of_: None,
            active_span_: None,
            active_key_: None,
            key_span_start_: None,
            key_target_: KeyTarget::FieldName,
            scratch_: ScratchValue::Empty,
            null_: None,
            colon_pending_: None,
            skip_: None,
            total_: 0usize,
            action_: None,
        }
    }
}

impl Default for JsonDecodeState {
    fn default() -> Self {
        Self::new()
    }
}

/// 泛型化的 JSON 解码产品机：token 层状态 + parser 引用 + 格式配置引用。
///
/// 产品机是唯一知道窗口与累计偏移的层；`P` 只看到语义 token 与动作。成功时
/// 产品机不直接产出用户类型：调用方需在机器释放后调用 `parser.finish()` 取回
/// 输出。
pub struct JsonMessageDecoder<'a, P: TrMessageDecoder> {
    parser_: &'a mut P,
    state_: &'a mut JsonDecodeState,
    config_: &'a JsonFormatConfig,
}

impl<'a, P: TrMessageDecoder> JsonMessageDecoder<'a, P> {
    /// 用 parser、解码状态与 JSON 格式配置构造产品机。
    ///
    /// 构造时会把 `parser.start()` 记入状态作为首个动作；
    /// `config.message.option_repr` 决定 `Option` 的 `null` 表示。
    pub fn new(
        parser: &'a mut P,
        state: &'a mut JsonDecodeState,
        config: &'a JsonFormatConfig,
    ) -> Self {
        if state.action_.is_none() {
            state.action_ = Some(parser.start());
        }
        JsonMessageDecoder {
            parser_: parser,
            state_: state,
            config_: config,
        }
    }
}

impl<P: TrMessageDecoder> TrDecodeMachine for JsonMessageDecoder<'_, P> {
    type Error = JsonMessageDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let parser_ = &mut *self.parser_;
        let state_ = &mut *self.state_;
        feed_impl_(parser_, state_, self.config_, rx)
    }
}

/// 解析器语义错误 → 消息层错误（绝对偏移 = 累计 + 本次已消费）。
fn message_error_(
    state_: &JsonDecodeState,
    error: TrMessageError,
    read: usize,
) -> JsonMessageDecodeError {
    JsonMessageDecodeError::new(
        JsonMessageDecodeKind::Message(error),
        read,
        state_.total_ + read,
    )
}

/// token 层错误 → 消息层错误（token 内 `read` 相对本次 feed 末尾做 rebase）。
fn token_error_(
    state_: &JsonDecodeState,
    error: JsonDecodeError,
    read: usize,
) -> JsonMessageDecodeError {
    JsonMessageDecodeError::new(
        JsonMessageDecodeKind::Token(error.kind()),
        error.read(),
        0usize,
    )
    .rebase_(read, state_.total_ + read)
}

/// 在本次 feed 已消费 `read` 字节处报 JSON 语法错误。
fn syntax_error_(state_: &JsonDecodeState, read: usize) -> JsonMessageDecodeError {
    token_error_(
        state_,
        JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, 0usize, 0usize),
        read,
    )
}

fn progress_(state_: &mut JsonDecodeState, read: usize, needed: usize) -> DecodeMachineStatus {
    state_.total_ += read;
    DecodeMachineStatus::Progress { read, needed }
}

/// JSON 结构性空白。
fn is_ws_(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// 跳过 JSON 空白；窗口耗尽返回 `true`（调用方应返回 `Progress`）。
fn skip_ws_(rx: &[u8], read: &mut usize) -> bool {
    while *read < rx.len() && is_ws_(rx[*read]) {
        *read += 1usize;
    }
    *read == rx.len()
}

/// 发事件并记录 parser 返回的动作；事件不借用状态。
fn emit_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut JsonDecodeState,
    event: TokenEvent<'_>,
    read: usize,
) -> Result<(), JsonMessageDecodeError> {
    let total_before = state_.total_;
    let outcome = parser_.on_event(event);
    let action = match outcome {
        Ok(action) => action,
        Err(error) => {
            return Err(JsonMessageDecodeError::new(
                JsonMessageDecodeKind::Message(error),
                read,
                total_before + read,
            ));
        }
    };
    state_.action_ = Some(action);
    Ok(())
}

/// 完成一个 seq 元素：计数 +1，并把 seq 的逗号状态置为「需要逗号」。
fn consume_element_(state_: &mut JsonDecodeState) {
    if let Some(ContainerFrame::Seq { entries_, comma_ }) = state_.stack_.last_mut() {
        *entries_ += 1usize;
        *comma_ = CommaState::AfterValue;
    }
}

/// 完成一个 struct 字段名：计数 +1，并置「需要逗号」，等待冒号与值。
fn consume_key_(state_: &mut JsonDecodeState) {
    if let Some(ContainerFrame::Struct { entries_, comma_ }) = state_.stack_.last_mut() {
        *entries_ += 1usize;
        *comma_ = CommaState::AfterValue;
    }
}

/// 当前 top seq 的逗号状态（非 seq 返回 `None`）。
fn current_seq_comma_(state_: &JsonDecodeState) -> Option<CommaState> {
    match state_.stack_.last() {
        Some(ContainerFrame::Seq { comma_, .. }) => Some(*comma_),
        _ => None,
    }
}

/// 设置 top seq 的逗号状态。
fn set_seq_comma_(state_: &mut JsonDecodeState, comma: CommaState) {
    if let Some(ContainerFrame::Seq { comma_, .. }) = state_.stack_.last_mut() {
        *comma_ = comma;
    }
}

/// 若当前动作是 seq 元素且已有元素，消费必要的逗号。
///
/// 返回 `Ok(true)` 表示窗口耗尽、调用方应返回 `Progress`。
fn take_seq_comma_(
    state_: &mut JsonDecodeState,
    rx: &[u8],
    read: &mut usize,
) -> Result<bool, JsonMessageDecodeError> {
    match current_seq_comma_(state_) {
        Some(CommaState::AfterValue) => {
            if skip_ws_(rx, read) {
                return Ok(true);
            }
            if rx[*read] != b',' {
                return Err(syntax_error_(state_, *read));
            }
            *read += 1usize;
            set_seq_comma_(state_, CommaState::AfterComma);
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// 把 scratch 借出为 `ValueRef`；`Empty` 只作为防御回退（正常路径不会命中）。
fn scratch_ref_(state_: &JsonDecodeState) -> ValueRef<'_> {
    match &state_.scratch_ {
        ScratchValue::Str(text) => ValueRef::String(text),
        ScratchValue::Bytes(bytes) => ValueRef::Bytes(bytes),
        ScratchValue::Empty => ValueRef::Null,
    }
}

/// 启动 `null` 字面量匹配。
fn start_null_(state_: &mut JsonDecodeState, kind: TokenKind) {
    state_.null_ = Some(NullMatcher {
        pos_: 0usize,
        target_: NullTarget::Leaf(kind),
        span_start_: None,
    });
}

/// 启动容器型 `Option` 的 `null` 匹配（完成后发 `TokenEvent::Null`）。
fn start_container_null_(state_: &mut JsonDecodeState) {
    state_.null_ = Some(NullMatcher {
        pos_: 0usize,
        target_: NullTarget::Container,
        span_start_: None,
    });
}

/// 发出 `SourceSpan`（动态动作专用）；parser 返回的 action 由随后的真实事件覆盖。
fn emit_span_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut JsonDecodeState,
    start: usize,
    end: usize,
    read: usize,
) -> Result<(), JsonMessageDecodeError> {
    emit_(parser_, state_, TokenEvent::SourceSpan { start, end }, read)
}

/// 启动动态 map 的字符串 key 解码；记录 key 起始累计偏移用于 `SourceSpan`。
fn start_dynamic_map_key_(state_: &mut JsonDecodeState, read: usize) {
    state_.key_target_ = KeyTarget::DynamicMapKey;
    state_.key_span_start_ = Some(state_.total_ + read);
    state_.active_key_ = Some(StrDecoder::new());
}

/// 动态协议（`NeedAny*`）下读取任意一个值。
///
/// 调用方已完成必要的逗号（若父帧是 seq）与空白跳过，且 `*read < rx.len()`。
/// 容器开始前立即发 `SourceSpan { start, end: start }`；标量与显式 `null` 的
/// `SourceSpan { start, end }` 在值事件前由其完成分支补发。动态动作下的
/// `Value`/`Null`/`SeqBegin`/`MapBegin` 之前都会先发对应的 `SourceSpan`。
fn dispatch_any_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut JsonDecodeState,
    rx: &[u8],
    read: &mut usize,
) -> Result<(), JsonMessageDecodeError> {
    let start = state_.total_ + *read;
    match rx[*read] {
        b'{' => {
            *read += 1usize;
            consume_element_(state_);
            state_.stack_.push(ContainerFrame::Map {
                entries_: 0usize,
                comma_: CommaState::Start,
                pending_: false,
            });
            emit_span_(parser_, state_, start, start, *read)?;
            emit_(parser_, state_, TokenEvent::MapBegin { count: None }, *read)?;
        }
        b'[' => {
            *read += 1usize;
            consume_element_(state_);
            state_.stack_.push(ContainerFrame::Seq {
                entries_: 0usize,
                comma_: CommaState::Start,
            });
            emit_span_(parser_, state_, start, start, *read)?;
            emit_(parser_, state_, TokenEvent::SeqBegin { count: None }, *read)?;
        }
        b'n' => {
            state_.null_ = Some(NullMatcher {
                pos_: 0usize,
                target_: NullTarget::Dynamic,
                span_start_: Some(start),
            });
        }
        b't' | b'f' => {
            state_.active_span_ = Some(start);
            state_.active_value_ = Some(LeafDecoder::Bool(BoolDecoder::new_()));
        }
        b'"' => {
            state_.active_span_ = Some(start);
            state_.active_value_ = Some(LeafDecoder::Str(StrDecoder::new()));
        }
        b'-' | b'0'..=b'9' => {
            state_.active_span_ = Some(start);
            state_.active_value_ = Some(LeafDecoder::new_any_());
        }
        _ => return Err(syntax_error_(state_, *read)),
    }
    Ok(())
}

/// 按语义种类启动叶子解码；`Unit` 走 `null` 匹配。
fn start_leaf_(
    state_: &mut JsonDecodeState,
    kind: TokenKind,
    read: usize,
) -> Result<(), JsonMessageDecodeError> {
    match kind {
        TokenKind::Unit => {
            start_null_(state_, kind);
            Ok(())
        }
        _ => match LeafDecoder::new_for_(kind) {
            Some(decoder) => {
                state_.active_value_ = Some(decoder);
                Ok(())
            }
            None => Err(message_error_(
                state_,
                TrMessageError::UnexpectedToken,
                read,
            )),
        },
    }
}

/// 启动 OneOf 整数族的宽探测：非负数字用 `u128`、负号开头用 `i128`。
///
/// 探测完成后由 `resolve_int_` 按 mask 收敛到具体 kind；`active_one_of_` 只在
/// 解码成功后设置，避免错误路径留下残留状态。
fn start_int_probe_(
    state_: &mut JsonDecodeState,
    mask: TokenKindMask,
    probe: IntProbeKind,
    read: usize,
) -> Result<(), JsonMessageDecodeError> {
    let kind = match probe {
        IntProbeKind::Unsigned => TokenKind::U128,
        IntProbeKind::Signed => TokenKind::I128,
    };
    start_leaf_(state_, kind, read)?;
    state_.active_one_of_ = Some(mask);
    Ok(())
}

/// 自由 map 的 key kind 是否受 JSON 对象模型支持：只有 `String` 与整数 kind。
///
/// bool / char / float / unit / `Bytes` 作为 key 由 token 层报
/// [`JsonMessageDecodeKind::UnsupportedMapKey`]。
fn map_key_supported_(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::String
            | TokenKind::U8
            | TokenKind::U16
            | TokenKind::U32
            | TokenKind::U64
            | TokenKind::U128
            | TokenKind::I8
            | TokenKind::I16
            | TokenKind::I32
            | TokenKind::I64
            | TokenKind::I128
    )
}

/// JSON 对象 key 接受单叶子形状，并返回要解析的 concrete kind。
///
/// 无 tag 联合（`ValueOneOf`，自定义 key 类型）在 JSON 下无法区分 `"42"` 是
/// 数字文本还是字符串，容器形状也不属于对象 key 模型：两者都返回 `None`，
/// 由调用方报 [`JsonMessageDecodeKind::UnsupportedMapKey`]。
fn map_key_value_kind_(key: ElemKind) -> Option<TokenKind> {
    match key {
        ElemKind::Value(kind) if map_key_supported_(kind) => Some(kind),
        _ => None,
    }
}

/// 自由 map key 不支持时的 token 层格式错误。
fn unsupported_map_key_error_(state_: &JsonDecodeState, read: usize) -> JsonMessageDecodeError {
    JsonMessageDecodeError::new(
        JsonMessageDecodeKind::UnsupportedMapKey,
        read,
        state_.total_ + read,
    )
}

/// 构造 map key 十进制解析错误（错误定位由调用方按 token 结束处补齐）。
fn key_parse_error_(kind: JsonDecodeKind) -> JsonDecodeError {
    JsonDecodeError::new_(kind, 0usize, 0usize)
}

/// 目标类型范围错误。
fn key_range_error_() -> JsonDecodeError {
    key_parse_error_(JsonDecodeKind::OutOfRange)
}

/// 解析无符号十进制文本：只接受数字字符，累积超过 `u128` 报 `NumberOverflow`。
fn parse_unsigned_key_(text: &str) -> Result<u128, JsonDecodeError> {
    if text.is_empty() {
        return Err(key_parse_error_(JsonDecodeKind::InvalidSyntax));
    }
    let mut magnitude = 0u128;
    for byte in text.bytes() {
        if !byte.is_ascii_digit() {
            return Err(key_parse_error_(JsonDecodeKind::InvalidSyntax));
        }
        magnitude = magnitude
            .checked_mul(10u128)
            .and_then(|value| value.checked_add(u128::from(byte - b'0')))
            .ok_or_else(|| key_parse_error_(JsonDecodeKind::NumberOverflow))?;
    }
    Ok(magnitude)
}

/// 解析有符号十进制文本：可选前导 `-`；超出 `i128` 载体报 `NumberOverflow`。
fn parse_signed_key_(text: &str) -> Result<i128, JsonDecodeError> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let magnitude = parse_unsigned_key_(digits)?;
    if negative {
        let min_magnitude = 1u128 << 127usize;
        if magnitude > min_magnitude {
            return Err(key_parse_error_(JsonDecodeKind::NumberOverflow));
        }
        if magnitude == min_magnitude {
            return Ok(i128::MIN);
        }
        return Ok(-(magnitude as i128));
    }
    if magnitude > i128::MAX as u128 {
        return Err(key_parse_error_(JsonDecodeKind::NumberOverflow));
    }
    Ok(magnitude as i128)
}

/// 按整数 kind 解析 JSON 对象 key 的十进制文本，并做目标类型范围检查。
fn parse_map_key_integer_(
    kind: TokenKind,
    text: &str,
) -> Result<ValueRef<'static>, JsonDecodeError> {
    let unsigned = || parse_unsigned_key_(text);
    let signed = || parse_signed_key_(text);
    let value = match kind {
        TokenKind::U8 => ValueRef::U8(u8::try_from(unsigned()?).map_err(|_| key_range_error_())?),
        TokenKind::U16 => {
            ValueRef::U16(u16::try_from(unsigned()?).map_err(|_| key_range_error_())?)
        }
        TokenKind::U32 => {
            ValueRef::U32(u32::try_from(unsigned()?).map_err(|_| key_range_error_())?)
        }
        TokenKind::U64 => {
            ValueRef::U64(u64::try_from(unsigned()?).map_err(|_| key_range_error_())?)
        }
        TokenKind::U128 => ValueRef::U128(unsigned()?),
        TokenKind::I8 => ValueRef::I8(i8::try_from(signed()?).map_err(|_| key_range_error_())?),
        TokenKind::I16 => ValueRef::I16(i16::try_from(signed()?).map_err(|_| key_range_error_())?),
        TokenKind::I32 => ValueRef::I32(i32::try_from(signed()?).map_err(|_| key_range_error_())?),
        TokenKind::I64 => ValueRef::I64(i64::try_from(signed()?).map_err(|_| key_range_error_())?),
        TokenKind::I128 => ValueRef::I128(signed()?),
        // 调用方已用 `map_key_supported_` 过滤；这里只做防御。
        _ => return Err(key_parse_error_(JsonDecodeKind::InvalidSyntax)),
    };
    Ok(value)
}

/// 启动自由 map 的 key 字符串解码（JSON 对象 key 一律是字符串 token）。
fn start_map_key_(state_: &mut JsonDecodeState, kind: TokenKind) {
    state_.key_target_ = KeyTarget::MapKey(kind);
    state_.active_key_ = Some(StrDecoder::new());
}

/// 关闭 top Map 帧并发 `MapEnd`。
fn close_map_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut JsonDecodeState,
    read: usize,
) -> Result<(), JsonMessageDecodeError> {
    let Some(ContainerFrame::Map { .. }) = state_.stack_.pop() else {
        return Err(message_error_(
            state_,
            TrMessageError::UnexpectedToken,
            read,
        ));
    };
    emit_(parser_, state_, TokenEvent::MapEnd, read)
}

/// 关闭 top Struct 帧并发 `StructEnd`。
fn close_struct_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut JsonDecodeState,
    read: usize,
) -> Result<(), JsonMessageDecodeError> {
    let Some(ContainerFrame::Struct { .. }) = state_.stack_.pop() else {
        return Err(message_error_(
            state_,
            TrMessageError::UnexpectedToken,
            read,
        ));
    };
    emit_(parser_, state_, TokenEvent::StructEnd, read)
}

/// 关闭 top Seq 帧并发 `SeqEnd`。
fn close_seq_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut JsonDecodeState,
    read: usize,
) -> Result<(), JsonMessageDecodeError> {
    let Some(ContainerFrame::Seq { .. }) = state_.stack_.pop() else {
        return Err(message_error_(
            state_,
            TrMessageError::UnexpectedToken,
            read,
        ));
    };
    emit_(parser_, state_, TokenEvent::SeqEnd, read)
}

/// 启动一个序列元素：leaf / 嵌套 struct / 嵌套 seq / 嵌套 map / 显式 null。
///
/// `ElemKind` 的 null 语义与消息层约定一致：leaf Option 元素发
/// `Value{kind,Null}`，容器 Option 元素发 `TokenEvent::Null`。
fn start_seq_elem_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut JsonDecodeState,
    elem: ElemKind,
    allow_null: bool,
    rx: &[u8],
    read: &mut usize,
) -> Result<(), JsonMessageDecodeError> {
    if allow_null && rx[*read] == b'n' {
        match elem {
            ElemKind::Value(kind) => start_null_(state_, kind),
            // OneOf 没有唯一内层 kind：nil 用 concrete `Unit`，不做候选间的
            // 隐式选择。
            ElemKind::ValueOneOf(_) => start_null_(state_, TokenKind::Unit),
            ElemKind::Struct { .. } | ElemKind::Seq | ElemKind::Map | ElemKind::Enum => {
                start_container_null_(state_);
            }
        }
        return Ok(());
    }
    match elem {
        ElemKind::Value(kind) => start_leaf_(state_, kind, *read),
        ElemKind::ValueOneOf(kinds) => match plan_(kinds, rx[*read]) {
            None => Err(message_error_(
                state_,
                TrMessageError::UnexpectedToken,
                *read,
            )),
            Some(OneOfPlan::Kind(TokenKind::Unit)) => {
                start_null_(state_, TokenKind::Unit);
                Ok(())
            }
            Some(OneOfPlan::Kind(kind)) => start_leaf_(state_, kind, *read),
            Some(OneOfPlan::Integer { mask, probe }) => {
                start_int_probe_(state_, mask, probe, *read)
            }
        },
        ElemKind::Struct { .. } => {
            if rx[*read] != b'{' {
                return Err(syntax_error_(state_, *read));
            }
            *read += 1usize;
            consume_element_(state_);
            state_.stack_.push(ContainerFrame::Struct {
                entries_: 0usize,
                comma_: CommaState::Start,
            });
            emit_(
                parser_,
                state_,
                TokenEvent::StructBegin { count: None },
                *read,
            )?;
            Ok(())
        }
        ElemKind::Seq => {
            if rx[*read] != b'[' {
                return Err(syntax_error_(state_, *read));
            }
            *read += 1usize;
            consume_element_(state_);
            state_.stack_.push(ContainerFrame::Seq {
                entries_: 0usize,
                comma_: CommaState::Start,
            });
            emit_(parser_, state_, TokenEvent::SeqBegin { count: None }, *read)?;
            Ok(())
        }
        ElemKind::Map => {
            // 自由 map 元素：与 `NeedMapBegin` 相同的 `{` 与 Map 帧；entry 与
            // `MapEnd` 由 `NeedEntryOrEnd` 推进，外层 Seq 逗号状态在
            // `consume_element_` 中置为 AfterValue。
            if rx[*read] != b'{' {
                return Err(syntax_error_(state_, *read));
            }
            *read += 1usize;
            consume_element_(state_);
            state_.stack_.push(ContainerFrame::Map {
                entries_: 0usize,
                comma_: CommaState::Start,
                pending_: false,
            });
            emit_(parser_, state_, TokenEvent::MapBegin { count: None }, *read)?;
            Ok(())
        }
        ElemKind::Enum => {
            // JSON enum 元素：无法从字节层与普通数组区分，但 JSON 的 enum wire
            // 恒为 array2，因此按 `[` 读头并发 `EnumBegin { wrap: Array2 }`。
            if rx[*read] != b'[' {
                return Err(syntax_error_(state_, *read));
            }
            *read += 1usize;
            consume_element_(state_);
            state_.stack_.push(ContainerFrame::Seq {
                entries_: 0usize,
                comma_: CommaState::Start,
            });
            emit_(
                parser_,
                state_,
                TokenEvent::EnumBegin {
                    wrap: ::abs_denco::message::EnumWrap::Array2,
                },
                *read,
            )?;
            Ok(())
        }
    }
}

fn feed_impl_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut JsonDecodeState,
    config_: &JsonFormatConfig,
    rx: &[u8],
) -> Result<DecodeMachineStatus, JsonMessageDecodeError> {
    let mut read = 0usize;
    loop {
        let action = match state_.action_ {
            Some(action) => action,
            None => {
                let action = parser_.start();
                state_.action_ = Some(action);
                action
            }
        };
        // 0) SkipValue：跳过一个完整 JSON 值（可能嵌套、跨 feed），完成后
        //    回到 `NeedFieldOrEnd`（未知/重复字段只可能出现在对象字段位置）。
        if state_.skip_.is_some() {
            let status = match state_.skip_.as_mut() {
                Some(skip_) => skip_.feed_(&rx[read..]),
                None => continue,
            };
            match status {
                Ok(SkipStatus::Progress {
                    read_: skip_read,
                    needed_: needed,
                }) => {
                    read += skip_read;
                    return Ok(progress_(state_, read, needed));
                }
                Ok(SkipStatus::Done { read_: skip_read }) => {
                    read += skip_read;
                    state_.skip_ = None;
                    state_.action_ = Some(DecodeAction::NeedFieldOrEnd);
                    continue;
                }
                Err(error) => {
                    return Err(token_error_(state_, error, read));
                }
            }
        }
        // 1) `null` 字面量（跨 feed 逐字节匹配）。
        if state_.null_.is_some() {
            let mut matched = 0usize;
            let mut done_target = None;
            if let Some(matcher) = state_.null_.as_mut() {
                let literal = b"null";
                while matcher.pos_ < literal.len() && read + matched < rx.len() {
                    if rx[read + matched] != literal[matcher.pos_] {
                        return Err(token_error_(
                            state_,
                            JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, matched, 0usize),
                            read,
                        ));
                    }
                    matched += 1usize;
                    matcher.pos_ += 1usize;
                }
                if matcher.pos_ == literal.len() {
                    done_target = Some((matcher.target_, matcher.span_start_));
                }
            }
            read += matched;
            match done_target {
                Some((NullTarget::Leaf(kind), _)) => {
                    state_.null_ = None;
                    consume_element_(state_);
                    emit_(
                        parser_,
                        state_,
                        TokenEvent::Value {
                            kind,
                            value: ValueRef::Null,
                        },
                        read,
                    )?;
                    continue;
                }
                Some((NullTarget::Container, _)) => {
                    state_.null_ = None;
                    consume_element_(state_);
                    emit_(parser_, state_, TokenEvent::Null, read)?;
                    continue;
                }
                Some((NullTarget::Dynamic, span_start)) => {
                    state_.null_ = None;
                    consume_element_(state_);
                    if let Some(start) = span_start {
                        let end = state_.total_ + read;
                        emit_span_(parser_, state_, start, end, read)?;
                    }
                    emit_(parser_, state_, TokenEvent::Null, read)?;
                    continue;
                }
                None => return Ok(progress_(state_, read, 1usize)),
            }
        }
        // 2) 活跃叶子（数字 / 字符串 / 字节数组）。
        if state_.active_value_.is_some() {
            let status = match state_.active_value_.as_mut() {
                Some(decoder) => decoder.feed_(&rx[read..]),
                None => continue,
            };
            match status {
                Ok(DecodeMachineStatus::Progress {
                    read: value_read,
                    needed,
                }) => {
                    read += value_read;
                    return Ok(progress_(state_, read, needed));
                }
                Ok(DecodeMachineStatus::Success {
                    read: value_read, ..
                }) => {
                    read += value_read;
                    let Some(decoder) = state_.active_value_.take() else {
                        continue;
                    };
                    let output = match decoder.take_output_() {
                        Ok(output) => output,
                        // 范围/标量数量等错误的位置在 token 结束处，即当前 `read`。
                        Err(error) => return Err(token_error_(state_, error, read)),
                    };
                    let one_of_mask = state_.active_one_of_.take();
                    let span_start = state_.active_span_.take();
                    consume_element_(state_);
                    let total_before = state_.total_;
                    if let Some(start) = span_start {
                        emit_span_(parser_, state_, start, total_before + read, read)?;
                    }
                    let event = if let Some(mask) = one_of_mask {
                        let probe = match output {
                            LeafOutput::Scalar(ScalarOutput::U128(value)) => {
                                IntProbe::Unsigned(value)
                            }
                            LeafOutput::Scalar(ScalarOutput::I128(value)) => {
                                IntProbe::Signed(value)
                            }
                            _ => {
                                return Err(token_error_(
                                    state_,
                                    JsonDecodeError::new_(
                                        JsonDecodeKind::InvalidSyntax,
                                        0usize,
                                        0usize,
                                    ),
                                    read,
                                ));
                            }
                        };
                        match resolve_int_(mask, probe) {
                            Some((kind, value)) => TokenEvent::Value { kind, value },
                            None => {
                                return Err(message_error_(
                                    state_,
                                    TrMessageError::UnexpectedToken,
                                    read,
                                ));
                            }
                        }
                    } else {
                        match output {
                            LeafOutput::Scalar(value) => value.event_(),
                            LeafOutput::Str(value) => {
                                state_.scratch_ = ScratchValue::Str(value);
                                TokenEvent::Value {
                                    kind: TokenKind::String,
                                    value: scratch_ref_(state_),
                                }
                            }
                            LeafOutput::Bytes(value) => {
                                state_.scratch_ = ScratchValue::Bytes(value);
                                TokenEvent::Value {
                                    kind: TokenKind::Bytes,
                                    value: scratch_ref_(state_),
                                }
                            }
                        }
                    };
                    let outcome = parser_.on_event(event);
                    let action = match outcome {
                        Ok(action) => action,
                        Err(error) => {
                            return Err(JsonMessageDecodeError::new(
                                JsonMessageDecodeKind::Message(error),
                                read,
                                total_before + read,
                            ));
                        }
                    };
                    state_.action_ = Some(action);
                    continue;
                }
                Err(error) => {
                    return Err(token_error_(state_, error, read));
                }
            }
        }
        // 3) 活跃字段名 / variant 名（JSON 字符串）。
        if state_.active_key_.is_some() {
            let status = match state_.active_key_.as_mut() {
                Some(decoder) => decoder.machine().feed(&rx[read..]),
                None => continue,
            };
            match status {
                Ok(DecodeMachineStatus::Progress {
                    read: key_read,
                    needed,
                }) => {
                    read += key_read;
                    return Ok(progress_(state_, read, needed));
                }
                Ok(DecodeMachineStatus::Success { read: key_read, .. }) => {
                    read += key_read;
                    let Some(decoder) = state_.active_key_.take() else {
                        continue;
                    };
                    let Some(text) = decoder.try_into_output().ok() else {
                        return Err(syntax_error_(state_, read));
                    };
                    state_.scratch_ = ScratchValue::Str(text);
                    match state_.key_target_ {
                        KeyTarget::FieldName => {
                            consume_key_(state_);
                            state_.colon_pending_ = Some(ColonTarget::Field);
                        }
                        KeyTarget::MapKey(kind) => {
                            // 先登记 pending 与冒号目标，再构造借用 scratch 的事件。
                            if let Some(ContainerFrame::Map { pending_, .. }) =
                                state_.stack_.last_mut()
                            {
                                *pending_ = true;
                            }
                            state_.colon_pending_ = Some(ColonTarget::MapEntry);
                            let event = if kind == TokenKind::String {
                                TokenEvent::Value {
                                    kind,
                                    value: scratch_ref_(state_),
                                }
                            } else {
                                let text = match &state_.scratch_ {
                                    ScratchValue::Str(text) => &**text,
                                    ScratchValue::Bytes(_) | ScratchValue::Empty => {
                                        return Err(syntax_error_(state_, read));
                                    }
                                };
                                let value = match parse_map_key_integer_(kind, text) {
                                    Ok(value) => value,
                                    Err(error) => {
                                        return Err(token_error_(state_, error, read));
                                    }
                                };
                                TokenEvent::Value { kind, value }
                            };
                            let total_before = state_.total_;
                            let outcome = parser_.on_event(event);
                            let action = match outcome {
                                Ok(action) => action,
                                Err(error) => {
                                    return Err(JsonMessageDecodeError::new(
                                        JsonMessageDecodeKind::Message(error),
                                        read,
                                        total_before + read,
                                    ));
                                }
                            };
                            state_.action_ = Some(action);
                        }
                        KeyTarget::DynamicMapKey => {
                            // 动态 map：key 是 String 叶子并带 `[key_start, key_end)`
                            // span；冒号仍由 `colon_pending_` 消费，value 动作由
                            // key 事件返回。
                            if let Some(ContainerFrame::Map { pending_, .. }) =
                                state_.stack_.last_mut()
                            {
                                *pending_ = true;
                            }
                            state_.colon_pending_ = Some(ColonTarget::MapEntry);
                            if let Some(start) = state_.key_span_start_.take() {
                                let end = state_.total_ + read;
                                emit_span_(parser_, state_, start, end, read)?;
                            }
                            let total_before = state_.total_;
                            let outcome = match &state_.scratch_ {
                                ScratchValue::Str(text) => parser_.on_event(TokenEvent::Value {
                                    kind: TokenKind::String,
                                    value: ValueRef::String(text),
                                }),
                                _ => return Err(syntax_error_(state_, read)),
                            };
                            let action = match outcome {
                                Ok(action) => action,
                                Err(error) => {
                                    return Err(JsonMessageDecodeError::new(
                                        JsonMessageDecodeKind::Message(error),
                                        read,
                                        total_before + read,
                                    ));
                                }
                            };
                            state_.action_ = Some(action);
                        }
                        KeyTarget::VariantName => {
                            consume_element_(state_);
                            let total_before = state_.total_;
                            let outcome = match &state_.scratch_ {
                                ScratchValue::Str(text) => {
                                    parser_.on_event(TokenEvent::VariantName(text))
                                }
                                _ => {
                                    return Err(syntax_error_(state_, read));
                                }
                            };
                            let action = match outcome {
                                Ok(action) => action,
                                Err(error) => {
                                    return Err(JsonMessageDecodeError::new(
                                        JsonMessageDecodeKind::Message(error),
                                        read,
                                        total_before + read,
                                    ));
                                }
                            };
                            state_.action_ = Some(action);
                        }
                    }
                    continue;
                }
                Err(error) => {
                    return Err(token_error_(state_, error, read));
                }
            }
        }
        // 4) 字段名 / map key 后待消费的冒号。
        if let Some(target) = state_.colon_pending_ {
            if skip_ws_(rx, &mut read) {
                return Ok(progress_(state_, read, 1usize));
            }
            if rx[read] != b':' {
                return Err(syntax_error_(state_, read));
            }
            read += 1usize;
            state_.colon_pending_ = None;
            match target {
                ColonTarget::Field => {
                    let total_before = state_.total_;
                    let outcome = match &state_.scratch_ {
                        ScratchValue::Str(text) => {
                            parser_.on_event(TokenEvent::FieldKey(FieldKey::Name(text)))
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    };
                    let action = match outcome {
                        Ok(action) => action,
                        Err(error) => {
                            return Err(JsonMessageDecodeError::new(
                                JsonMessageDecodeKind::Message(error),
                                read,
                                total_before + read,
                            ));
                        }
                    };
                    state_.action_ = Some(action);
                }
                // map entry：冒号已消费，entry value 的动作在下一轮派发。
                ColonTarget::MapEntry => {}
            }
            continue;
        }
        // 5) 动作派发。
        match action {
            DecodeAction::NeedStructBeginOrNull { key_width } => {
                // 容器型 Option：先探测 JSON `null`（跨 feed 匹配）。
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] == b'n' {
                    start_container_null_(state_);
                    continue;
                }
                state_.action_ = Some(DecodeAction::NeedStructBegin { key_width });
                continue;
            }
            DecodeAction::NeedSeqBeginOrNull => {
                // 容器型 Option：先探测 JSON `null`（跨 feed 匹配）。
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] == b'n' {
                    start_container_null_(state_);
                    continue;
                }
                state_.action_ = Some(DecodeAction::NeedSeqBegin);
                continue;
            }
            DecodeAction::NeedStructBegin { .. } => {
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] != b'{' {
                    return Err(syntax_error_(state_, read));
                }
                read += 1usize;
                consume_element_(state_);
                state_.stack_.push(ContainerFrame::Struct {
                    entries_: 0usize,
                    comma_: CommaState::Start,
                });
                emit_(
                    parser_,
                    state_,
                    TokenEvent::StructBegin { count: None },
                    read,
                )?;
            }
            DecodeAction::NeedSeqBegin => {
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] != b'[' {
                    return Err(syntax_error_(state_, read));
                }
                read += 1usize;
                consume_element_(state_);
                state_.stack_.push(ContainerFrame::Seq {
                    entries_: 0usize,
                    comma_: CommaState::Start,
                });
                emit_(parser_, state_, TokenEvent::SeqBegin { count: None }, read)?;
            }
            DecodeAction::NeedEnumHeadOrNull => {
                // 容器型 `Option<Enum>`：先探测 JSON `null`（跨 feed 匹配）。
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] == b'n' {
                    start_container_null_(state_);
                    continue;
                }
                state_.action_ = Some(DecodeAction::NeedEnumHead);
                continue;
            }
            DecodeAction::NeedEnumHead => {
                // JSON enum 外层恒为 array2（`["Variant", payload]`）。
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] != b'[' {
                    return Err(syntax_error_(state_, read));
                }
                read += 1usize;
                consume_element_(state_);
                state_.stack_.push(ContainerFrame::Seq {
                    entries_: 0usize,
                    comma_: CommaState::Start,
                });
                emit_(
                    parser_,
                    state_,
                    TokenEvent::EnumBegin {
                        wrap: ::abs_denco::message::EnumWrap::Array2,
                    },
                    read,
                )?;
            }
            DecodeAction::NeedEnumEnd => {
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] == b',' {
                    // 逗号后还有元素：固定 arity 的 union 元素超量。
                    return Err(syntax_error_(state_, read));
                }
                if rx[read] != b']' {
                    return Err(syntax_error_(state_, read));
                }
                read += 1usize;
                let Some(ContainerFrame::Seq { .. }) = state_.stack_.pop() else {
                    return Err(message_error_(
                        state_,
                        TrMessageError::UnexpectedToken,
                        read,
                    ));
                };
                emit_(parser_, state_, TokenEvent::EnumEnd, read)?;
            }
            DecodeAction::NeedMapBeginOrNull => {
                // 容器型 Option<map>：先探测 JSON `null`（跨 feed 匹配）。
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] == b'n' {
                    start_container_null_(state_);
                    continue;
                }
                state_.action_ = Some(DecodeAction::NeedMapBegin);
                continue;
            }
            DecodeAction::NeedMapBegin => {
                // 自由 map：JSON 对象 `{`。父帧是序列（union payload）时先消费逗号。
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] != b'{' {
                    return Err(syntax_error_(state_, read));
                }
                read += 1usize;
                consume_element_(state_);
                state_.stack_.push(ContainerFrame::Map {
                    entries_: 0usize,
                    comma_: CommaState::Start,
                    pending_: false,
                });
                emit_(parser_, state_, TokenEvent::MapBegin { count: None }, read)?;
            }
            DecodeAction::NeedEntryOrEnd { key } => {
                let comma = match state_.stack_.last_mut() {
                    Some(ContainerFrame::Map {
                        entries_,
                        comma_,
                        pending_,
                    }) => {
                        // 上一个 entry 的 value 已完成：推进计数与逗号状态。
                        if *pending_ {
                            *pending_ = false;
                            *entries_ += 1usize;
                            *comma_ = CommaState::AfterValue;
                        }
                        *comma_
                    }
                    _ => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                };
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                match comma {
                    CommaState::Start => match rx[read] {
                        b'}' => {
                            read += 1usize;
                            close_map_(parser_, state_, read)?;
                        }
                        b'"' => {
                            let Some(kind) = map_key_value_kind_(key) else {
                                return Err(unsupported_map_key_error_(state_, read));
                            };
                            start_map_key_(state_, kind);
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    },
                    CommaState::AfterValue => match rx[read] {
                        b'}' => {
                            read += 1usize;
                            close_map_(parser_, state_, read)?;
                        }
                        b',' => {
                            read += 1usize;
                            if let Some(ContainerFrame::Map { comma_, .. }) =
                                state_.stack_.last_mut()
                            {
                                *comma_ = CommaState::AfterComma;
                            }
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    },
                    CommaState::AfterComma => match rx[read] {
                        b'"' => {
                            let Some(kind) = map_key_value_kind_(key) else {
                                return Err(unsupported_map_key_error_(state_, read));
                            };
                            start_map_key_(state_, kind);
                        }
                        // 尾逗号 `{"a":1,}` 非法。
                        _ => return Err(syntax_error_(state_, read)),
                    },
                }
            }
            DecodeAction::NeedVariantTag { .. } => {
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] != b'"' {
                    return Err(syntax_error_(state_, read));
                }
                state_.key_target_ = KeyTarget::VariantName;
                state_.active_key_ = Some(StrDecoder::new());
            }
            DecodeAction::NeedFieldOrEnd => {
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                let (entries, comma) = match state_.stack_.last() {
                    Some(ContainerFrame::Struct { entries_, comma_ }) => (*entries_, *comma_),
                    _ => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                };
                match comma {
                    CommaState::Start => match rx[read] {
                        b'}' => {
                            read += 1usize;
                            close_struct_(parser_, state_, read)?;
                        }
                        b'"' => {
                            state_.key_target_ = KeyTarget::FieldName;
                            state_.active_key_ = Some(StrDecoder::new());
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    },
                    CommaState::AfterValue => match rx[read] {
                        b'}' => {
                            read += 1usize;
                            close_struct_(parser_, state_, read)?;
                        }
                        b',' if entries > 0usize => {
                            read += 1usize;
                            if let Some(ContainerFrame::Struct { comma_, .. }) =
                                state_.stack_.last_mut()
                            {
                                *comma_ = CommaState::AfterComma;
                            }
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    },
                    CommaState::AfterComma => match rx[read] {
                        b'"' => {
                            state_.key_target_ = KeyTarget::FieldName;
                            state_.active_key_ = Some(StrDecoder::new());
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    },
                }
            }
            DecodeAction::NeedValue { kind } => {
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                let null_like = kind == TokenKind::Unit
                    || (config_.message.option_repr == OptionRepr::Null && rx[read] == b'n');
                if null_like {
                    start_null_(state_, kind);
                } else {
                    start_leaf_(state_, kind, read)?;
                }
            }
            DecodeAction::NeedValueOneOf { kinds } => {
                if take_seq_comma_(state_, rx, &mut read)? {
                    return Ok(progress_(state_, read, 1usize));
                }
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                match plan_(kinds, rx[read]) {
                    // 首字符不是叶子 / 不在 mask 内 / 仍有歧义的候选：统一报
                    // `UnexpectedToken`。
                    None => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                    Some(OneOfPlan::Kind(TokenKind::Unit)) => {
                        start_null_(state_, TokenKind::Unit);
                    }
                    Some(OneOfPlan::Kind(kind)) => start_leaf_(state_, kind, read)?,
                    Some(OneOfPlan::Integer { mask, probe }) => {
                        start_int_probe_(state_, mask, probe, read)?;
                    }
                }
            }
            DecodeAction::NeedElemOrEnd { elem, allow_null } => {
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                match current_seq_comma_(state_) {
                    Some(CommaState::Start) => match rx[read] {
                        b']' => {
                            read += 1usize;
                            close_seq_(parser_, state_, read)?;
                        }
                        _ => {
                            start_seq_elem_(parser_, state_, elem, allow_null, rx, &mut read)?;
                        }
                    },
                    Some(CommaState::AfterValue) => match rx[read] {
                        b']' => {
                            read += 1usize;
                            close_seq_(parser_, state_, read)?;
                        }
                        b',' => {
                            read += 1usize;
                            set_seq_comma_(state_, CommaState::AfterComma);
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    },
                    Some(CommaState::AfterComma) => match rx[read] {
                        b']' => {
                            // 尾逗号：`[1,]` / `[1, ]` 非法。
                            return Err(syntax_error_(state_, read));
                        }
                        _ => {
                            start_seq_elem_(parser_, state_, elem, allow_null, rx, &mut read)?;
                        }
                    },
                    None => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                }
            }
            DecodeAction::NeedSeqEnd => {
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] == b',' {
                    // 逗号后还有元素：固定 arity 的 union/数组元素超量。
                    return Err(syntax_error_(state_, read));
                }
                if rx[read] != b']' {
                    return Err(syntax_error_(state_, read));
                }
                read += 1usize;
                close_seq_(parser_, state_, read)?;
            }
            DecodeAction::NeedStructEnd => {
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                if rx[read] != b'}' {
                    return Err(syntax_error_(state_, read));
                }
                read += 1usize;
                close_struct_(parser_, state_, read)?;
            }
            DecodeAction::SkipValue => {
                // 未知/重复字段：跳过一个完整 JSON 值，完成后由 skip 完成分支
                // 把动作设为 `NeedFieldOrEnd`。
                if state_.skip_.is_none() {
                    state_.skip_ = Some(JsonSkipState::new_());
                }
            }
            DecodeAction::NeedAny => {
                // 动态协议：任意值。标量/null 的完成分支会补发 `SourceSpan`，容器由
                // `dispatch_any_` 立即发 begin span。
                //
                // typed `Seq` 帧上的动态子机（如 `Vec<Value>`）：元素循环由父机
                // 返回 `NeedAny` 表达「下一个元素」；耗尽时（`]`）由 token 层合成
                // `SeqEnd`，且因为帧是 typed 的，不发结束 `SourceSpan`。
                if matches!(state_.stack_.last(), Some(ContainerFrame::Seq { .. })) {
                    if skip_ws_(rx, &mut read) {
                        return Ok(progress_(state_, read, 1usize));
                    }
                    match current_seq_comma_(state_) {
                        Some(CommaState::Start) => {
                            if rx[read] == b']' {
                                read += 1usize;
                                close_seq_(parser_, state_, read)?;
                                continue;
                            }
                            dispatch_any_(parser_, state_, rx, &mut read)?;
                        }
                        Some(CommaState::AfterValue) => match rx[read] {
                            b']' => {
                                read += 1usize;
                                close_seq_(parser_, state_, read)?;
                                continue;
                            }
                            b',' => {
                                read += 1usize;
                                set_seq_comma_(state_, CommaState::AfterComma);
                                continue;
                            }
                            _ => return Err(syntax_error_(state_, read)),
                        },
                        Some(CommaState::AfterComma) => {
                            // 尾逗号 `[1,]` 非法。
                            if rx[read] == b']' {
                                return Err(syntax_error_(state_, read));
                            }
                            dispatch_any_(parser_, state_, rx, &mut read)?;
                        }
                        None => {
                            return Err(message_error_(
                                state_,
                                TrMessageError::UnexpectedToken,
                                read,
                            ));
                        }
                    }
                } else {
                    // 非 seq 父帧（根 / struct 字段 / map value）：无逗号状态；直接读值。
                    if skip_ws_(rx, &mut read) {
                        return Ok(progress_(state_, read, 1usize));
                    }
                    dispatch_any_(parser_, state_, rx, &mut read)?;
                }
            }
            DecodeAction::NeedAnyElemOrEnd => {
                // 动态序列的元素位置：任意元素开始，或 `]` 结束（结束前发结束 span）。
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                match current_seq_comma_(state_) {
                    Some(CommaState::Start) => match rx[read] {
                        b']' => {
                            read += 1usize;
                            let end = state_.total_ + read;
                            emit_span_(parser_, state_, end, end, read)?;
                            close_seq_(parser_, state_, read)?;
                        }
                        _ => dispatch_any_(parser_, state_, rx, &mut read)?,
                    },
                    Some(CommaState::AfterValue) => match rx[read] {
                        b']' => {
                            read += 1usize;
                            let end = state_.total_ + read;
                            emit_span_(parser_, state_, end, end, read)?;
                            close_seq_(parser_, state_, read)?;
                        }
                        b',' => {
                            read += 1usize;
                            set_seq_comma_(state_, CommaState::AfterComma);
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    },
                    Some(CommaState::AfterComma) => match rx[read] {
                        // 尾逗号 `[1,]` 非法。
                        b']' => return Err(syntax_error_(state_, read)),
                        _ => dispatch_any_(parser_, state_, rx, &mut read)?,
                    },
                    None => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                }
            }
            DecodeAction::NeedAnyEntryOrEnd => {
                // 动态 map 的 entry 位置：`}` 结束（结束前发结束 span），否则只能
                // 是 JSON 对象字符串 key（复合/非字符串 key 均为 JSON 语法错误）。
                let comma = match state_.stack_.last_mut() {
                    Some(ContainerFrame::Map {
                        entries_,
                        comma_,
                        pending_,
                    }) => {
                        // 上一个 entry 的 value 已完成：推进计数与逗号状态。
                        if *pending_ {
                            *pending_ = false;
                            *entries_ += 1usize;
                            *comma_ = CommaState::AfterValue;
                        }
                        *comma_
                    }
                    _ => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                };
                if skip_ws_(rx, &mut read) {
                    return Ok(progress_(state_, read, 1usize));
                }
                match comma {
                    CommaState::Start => match rx[read] {
                        b'}' => {
                            read += 1usize;
                            let end = state_.total_ + read;
                            emit_span_(parser_, state_, end, end, read)?;
                            close_map_(parser_, state_, read)?;
                        }
                        b'"' => start_dynamic_map_key_(state_, read),
                        _ => return Err(syntax_error_(state_, read)),
                    },
                    CommaState::AfterValue => match rx[read] {
                        b'}' => {
                            read += 1usize;
                            let end = state_.total_ + read;
                            emit_span_(parser_, state_, end, end, read)?;
                            close_map_(parser_, state_, read)?;
                        }
                        b',' => {
                            read += 1usize;
                            if let Some(ContainerFrame::Map { comma_, .. }) =
                                state_.stack_.last_mut()
                            {
                                *comma_ = CommaState::AfterComma;
                            }
                        }
                        _ => return Err(syntax_error_(state_, read)),
                    },
                    CommaState::AfterComma => match rx[read] {
                        b'"' => start_dynamic_map_key_(state_, read),
                        // 尾逗号 `{"a":1,}` 或非法 key token 都是 JSON 语法错误。
                        _ => return Err(syntax_error_(state_, read)),
                    },
                }
            }
            DecodeAction::Done => {
                state_.total_ += read;
                return Ok(DecodeMachineStatus::Success {
                    read,
                    sum: state_.total_,
                });
            }
        }
    }
}
