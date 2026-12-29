//! JSON 标量叶子的编解码 codec（消息层内部实现）。
//!
//! 本模块回答「一个标量 token 的字节形态」：跨 feed 的数字语法扫描与目标类型
//! 范围检查、`true` / `false` 字面量匹配、`char` 的标量数量校验，以及编码侧文本
//! 的预渲染与窗口推进。它不持有产品机状态（容器栈 / 累计偏移 / scratch），也
//! 不负责 kind 之外的分派；产品机在 `decode_` / `encode_` 里按
//! [`abs_denco::message::TokenKind`] 与 [`abs_denco::message::ValueRef`] 选用。
//!
//! 数字语法严格按 JSON：整数部分是 `-?(0|[1-9][0-9]*)`，不允许前导零、`+`、
//! 十六进制；浮点目标额外允许小数与指数（`.` 后必须有数字、`e`/`E` 后必须有
//! 数字，指数可带符号）。整数目标的幅度统一用 `u128` 累积，幅度本身溢出报
//! [`JsonDecodeKind::NumberOverflow`]；值能解析但装不进目标类型报
//! [`JsonDecodeKind::OutOfRange`]。
//!
//! 编码侧的策略：
//!
//! * `u8`..=`u64` 由产品机直接交给既有 [`crate::en::U64Encoder`]（提升到 `u64`），
//!   不经过本模块；
//! * `u128`、`i8`..=`i128` 用 `alloc::format!` 的十进制 `Display` 预渲染（`i128::MIN`
//!   也正确），再按窗口写出；
//! * `f32` / `f64` 用 `Display` 预渲染成最短往返文本（`f32` 直接走 `f32`，不经
//!   `f64` 中转），NaN / ±Inf 报 [`JsonEncodeKind::UnsupportedFloat`]；
//! * `char` 预渲染成含两侧引号的 JSON 字符串字节（`"`、`\`、`\n`、`\t` 走短转义，
//!   其余 `< 0x20` 控制字符走 `\u00XX`，从而编码永不失败）。

use alloc::{format, vec::Vec};

use abs_denco::{
    de::DecodeMachineStatus,
    en::EncodeMachineStatus,
    message::{TokenEvent, TokenKind, ValueRef},
};

use crate::{JsonDecodeError, JsonDecodeKind, JsonEncodeError, JsonEncodeKind};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码：数字 / 布尔 / char 校验
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 数字 token 的目标类别：决定允许的语法与最终转换。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumberGoal {
    /// 无符号整数目标（`u8`..=`u128`）。
    Unsigned,
    /// 有符号整数目标（`i8`..=`i128`）。
    Signed,
    /// `f32` 目标。
    Float32,
    /// `f64` 目标。
    Float64,
    /// 动态协议（`NeedAny`）目标：整数按 `U64`/`U128`/`I64`/`I128` 收敛，
    /// 小数/指数按 `F64` 解析。
    Dynamic,
}

impl NumberGoal {
    /// 由语义种类取数字目标；非数字 kind 返回 `None`。
    fn from_kind_(kind: TokenKind) -> Option<Self> {
        match kind {
            TokenKind::U8 | TokenKind::U16 | TokenKind::U32 | TokenKind::U64 | TokenKind::U128 => {
                Some(NumberGoal::Unsigned)
            }
            TokenKind::I8 | TokenKind::I16 | TokenKind::I32 | TokenKind::I64 | TokenKind::I128 => {
                Some(NumberGoal::Signed)
            }
            TokenKind::F32 => Some(NumberGoal::Float32),
            TokenKind::F64 => Some(NumberGoal::Float64),
            _ => None,
        }
    }

    /// 是否浮点目标（允许小数/指数，且按文本 `parse`）。
    fn is_float_(self) -> bool {
        matches!(self, NumberGoal::Float32 | NumberGoal::Float64)
    }

    /// 是否动态数值目标（`NeedAny` 的任意数字）。
    fn is_dynamic_(self) -> bool {
        matches!(self, NumberGoal::Dynamic)
    }

    /// 是否收集完整数字文本（浮点目标与动态目标需要，用于小数/指数文本解析）。
    fn collects_text_(self) -> bool {
        self.is_float_() || self.is_dynamic_()
    }

    /// 是否允许小数/指数部分（浮点目标与动态目标）。
    fn allows_float_(self) -> bool {
        self.is_float_() || self.is_dynamic_()
    }
}

/// 数字扫描的跨 feed 阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumberStage {
    /// 期待负号或整数首数字。
    Start,
    /// 已读负号，期待整数首数字。
    Sign,
    /// 整数部分只有一个 `0`（后面不能再跟数字）。
    ZeroInteger,
    /// 整数部分已有非零开头数字（可继续跟数字）。
    Integer,
    /// 已读 `.`，期待小数首位。
    FracStart,
    /// 小数部分已有数字。
    Frac,
    /// 已读 `e` / `E`，期待指数符号或数字。
    ExpStart,
    /// 已读指数符号，期待指数数字。
    ExpSign,
    /// 指数部分已有数字。
    Exp,
    /// token 已结束。
    Done,
}

/// 把「符号 + 幅度」转成 `i128`。
///
/// 调用方已完成目标类型范围检查，因此 `magnitude` 不超过目标类型的
/// `MIN` 幅度；`i128::MIN` 的幅度 `2^127` 单独处理，避免取负溢出。
fn signed_from_parts_(negative: bool, magnitude: u128) -> i128 {
    if !negative {
        return magnitude as i128;
    }
    if magnitude == (i128::MAX as u128) + 1u128 {
        i128::MIN
    } else {
        -(magnitude as i128)
    }
}

/// 跨 feed 的 JSON 数字扫描器（整数与浮点共用）。
///
/// 整数目标只累积 `u128` 幅度，浮点目标把完整数字文本收集进 `text_`，结束时
/// 直接 `parse::<f32>()` / `parse::<f64>()`，不经过 `f64` 文本中转。
pub(super) struct NumberDecoder {
    kind_: TokenKind,
    goal_: NumberGoal,
    stage_: NumberStage,
    negative_: bool,
    magnitude_: u128,
    /// 动态目标下整数部分累积溢出 `u128`：若最终是浮点则忽略，若是整数则报
    /// `NumberOverflow`。
    integer_overflow_: bool,
    /// 是否已进入小数/指数部分（动态目标据此决定整数还是 `F64`）。
    saw_float_: bool,
    text_: Vec<u8>,
    /// 跨 feed 已消费的字节数（用于错误 `sum`）。
    consumed_: usize,
}

impl NumberDecoder {
    /// 为 `kind` 构造数字扫描器；非数字 kind 返回 `None`。
    pub(super) fn new_(kind: TokenKind) -> Option<Self> {
        let goal_ = NumberGoal::from_kind_(kind)?;
        Some(NumberDecoder {
            kind_: kind,
            goal_,
            stage_: NumberStage::Start,
            negative_: false,
            magnitude_: 0u128,
            integer_overflow_: false,
            saw_float_: false,
            text_: Vec::new(),
            consumed_: 0usize,
        })
    }

    /// 为动态协议（`NeedAny`）构造任意数字扫描器。
    ///
    /// 结束时不保留原始文本，按 canonical kind 输出：负整数优先 `I64`（装不下
    /// 再 `I128`）、非负整数优先 `U64`（装不下再 `U128`）、小数/指数 `F64`。
    pub(super) fn new_any_() -> Self {
        NumberDecoder {
            // 动态目标不使用 `kind_`；占位值仅为满足字段初始化。
            kind_: TokenKind::U64,
            goal_: NumberGoal::Dynamic,
            stage_: NumberStage::Start,
            negative_: false,
            magnitude_: 0u128,
            integer_overflow_: false,
            saw_float_: false,
            text_: Vec::new(),
            consumed_: 0usize,
        }
    }

    /// 构造带当前位置的语法错误。
    fn error_(&self, kind: JsonDecodeKind, read: usize) -> JsonDecodeError {
        JsonDecodeError::new_(kind, read, self.consumed_ + read)
    }

    /// 构造「值可解析但装不进目标类型」错误（位置在 token 末尾）。
    fn out_of_range_() -> JsonDecodeError {
        JsonDecodeError::new_(JsonDecodeKind::OutOfRange, 0usize, 0usize)
    }

    /// 构造「数字文本语法非法」错误（位置在 token 末尾）。
    fn invalid_syntax_() -> JsonDecodeError {
        JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, 0usize, 0usize)
    }

    /// 构造「整数文本超出 128 位」错误（位置在 token 末尾）。
    fn number_overflow_() -> JsonDecodeError {
        JsonDecodeError::new_(JsonDecodeKind::NumberOverflow, 0usize, 0usize)
    }

    /// token 完成：记录已消费字节并返回 `Success`。
    fn success_(&mut self, read: usize) -> DecodeMachineStatus {
        self.consumed_ += read;
        self.stage_ = NumberStage::Done;
        DecodeMachineStatus::Success {
            read,
            sum: self.consumed_,
        }
    }

    /// 累积整数部分的一个数字；浮点目标只收集文本。
    fn take_int_digit_(&mut self, byte: u8, read: usize) -> Result<(), JsonDecodeError> {
        if self.goal_.collects_text_() {
            self.text_.push(byte);
        }
        if self.goal_.is_float_() {
            return Ok(());
        }
        let digit = u128::from(byte - b'0');
        let next = self
            .magnitude_
            .checked_mul(10u128)
            .and_then(|current| current.checked_add(digit));
        match next {
            Some(next) => self.magnitude_ = next,
            None if self.goal_.is_dynamic_() => self.integer_overflow_ = true,
            None => return Err(self.error_(JsonDecodeKind::NumberOverflow, read)),
        }
        Ok(())
    }

    /// 处理整数部分的首个数字：区分单个 `0` 与非零开头。
    fn start_int_digit_(&mut self, byte: u8, read: usize) -> Result<(), JsonDecodeError> {
        if byte == b'0' {
            self.stage_ = NumberStage::ZeroInteger;
            if self.goal_.collects_text_() {
                self.text_.push(byte);
            }
            Ok(())
        } else {
            self.stage_ = NumberStage::Integer;
            self.take_int_digit_(byte, read)
        }
    }

    /// 推进一次数字扫描；token 结束时返回 `Success` 且不消费边界字节。
    pub(super) fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                NumberStage::Done => return Ok(self.success_(read)),
                NumberStage::Start => match rx.get(read) {
                    Some(&b'-') => {
                        self.negative_ = true;
                        if self.goal_.collects_text_() {
                            self.text_.push(b'-');
                        }
                        read += 1usize;
                        self.stage_ = NumberStage::Sign;
                    }
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.start_int_digit_(byte, read)?;
                        read += 1usize;
                    }
                    Some(_) => return Err(self.error_(JsonDecodeKind::InvalidSyntax, read)),
                    None => break,
                },
                NumberStage::Sign => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.start_int_digit_(byte, read)?;
                        read += 1usize;
                    }
                    Some(_) => return Err(self.error_(JsonDecodeKind::InvalidSyntax, read)),
                    None => break,
                },
                NumberStage::ZeroInteger => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        // 前导零：`01` / `00` 均非法。
                        return Err(self.error_(JsonDecodeKind::InvalidSyntax, read));
                    }
                    Some(&b'.') => {
                        if !self.goal_.allows_float_() {
                            return Err(self.error_(JsonDecodeKind::InvalidSyntax, read));
                        }
                        self.saw_float_ = true;
                        self.text_.push(b'.');
                        read += 1usize;
                        self.stage_ = NumberStage::FracStart;
                    }
                    Some(&byte) if byte == b'e' || byte == b'E' => {
                        if !self.goal_.allows_float_() {
                            return Err(self.error_(JsonDecodeKind::InvalidSyntax, read));
                        }
                        self.saw_float_ = true;
                        self.text_.push(byte);
                        read += 1usize;
                        self.stage_ = NumberStage::ExpStart;
                    }
                    Some(_) => return Ok(self.success_(read)),
                    None => break,
                },
                NumberStage::Integer => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.take_int_digit_(byte, read)?;
                        read += 1usize;
                    }
                    Some(&b'.') => {
                        if !self.goal_.allows_float_() {
                            return Err(self.error_(JsonDecodeKind::InvalidSyntax, read));
                        }
                        self.saw_float_ = true;
                        self.text_.push(b'.');
                        read += 1usize;
                        self.stage_ = NumberStage::FracStart;
                    }
                    Some(&byte) if byte == b'e' || byte == b'E' => {
                        if !self.goal_.allows_float_() {
                            return Err(self.error_(JsonDecodeKind::InvalidSyntax, read));
                        }
                        self.saw_float_ = true;
                        self.text_.push(byte);
                        read += 1usize;
                        self.stage_ = NumberStage::ExpStart;
                    }
                    Some(_) => return Ok(self.success_(read)),
                    None => break,
                },
                NumberStage::FracStart => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.text_.push(byte);
                        read += 1usize;
                        self.stage_ = NumberStage::Frac;
                    }
                    Some(_) => return Err(self.error_(JsonDecodeKind::InvalidSyntax, read)),
                    None => break,
                },
                NumberStage::Frac => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.text_.push(byte);
                        read += 1usize;
                    }
                    Some(&byte) if byte == b'e' || byte == b'E' => {
                        self.text_.push(byte);
                        read += 1usize;
                        self.stage_ = NumberStage::ExpStart;
                    }
                    Some(_) => return Ok(self.success_(read)),
                    None => break,
                },
                NumberStage::ExpStart => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.text_.push(byte);
                        read += 1usize;
                        self.stage_ = NumberStage::Exp;
                    }
                    Some(&byte) if byte == b'+' || byte == b'-' => {
                        self.text_.push(byte);
                        read += 1usize;
                        self.stage_ = NumberStage::ExpSign;
                    }
                    Some(_) => return Err(self.error_(JsonDecodeKind::InvalidSyntax, read)),
                    None => break,
                },
                NumberStage::ExpSign => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.text_.push(byte);
                        read += 1usize;
                        self.stage_ = NumberStage::Exp;
                    }
                    Some(_) => return Err(self.error_(JsonDecodeKind::InvalidSyntax, read)),
                    None => break,
                },
                NumberStage::Exp => match rx.get(read) {
                    Some(&byte) if byte.is_ascii_digit() => {
                        self.text_.push(byte);
                        read += 1usize;
                    }
                    Some(_) => return Ok(self.success_(read)),
                    None => break,
                },
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress {
            read,
            needed: 1usize,
        })
    }

    /// 完成数字 token：按目标类型做范围检查并转成 owned 标量。
    pub(super) fn finish_(self) -> Result<ScalarOutput, JsonDecodeError> {
        match self.goal_ {
            NumberGoal::Unsigned => self.finish_unsigned_(),
            NumberGoal::Signed => self.finish_signed_(),
            NumberGoal::Float32 => self.finish_float32_(),
            NumberGoal::Float64 => self.finish_float64_(),
            NumberGoal::Dynamic => self.finish_dynamic_(),
        }
    }

    /// 动态目标：按 canonical kind 输出任意 JSON 数字。
    fn finish_dynamic_(self) -> Result<ScalarOutput, JsonDecodeError> {
        if self.saw_float_ {
            let text = core::str::from_utf8(&self.text_).map_err(|_| Self::invalid_syntax_())?;
            let value = text.parse::<f64>().map_err(|_| Self::invalid_syntax_())?;
            if !value.is_finite() {
                return Err(Self::out_of_range_());
            }
            return Ok(ScalarOutput::F64(value));
        }
        if self.integer_overflow_ {
            return Err(Self::number_overflow_());
        }
        let magnitude = self.magnitude_;
        if self.negative_ {
            if magnitude <= (i64::MAX as u128) + 1u128 {
                let value = if magnitude == (i64::MAX as u128) + 1u128 {
                    i64::MIN
                } else {
                    -(magnitude as i64)
                };
                Ok(ScalarOutput::I64(value))
            } else if magnitude <= (i128::MAX as u128) + 1u128 {
                Ok(ScalarOutput::I128(signed_from_parts_(true, magnitude)))
            } else {
                Err(Self::number_overflow_())
            }
        } else if magnitude <= u64::MAX as u128 {
            Ok(ScalarOutput::U64(magnitude as u64))
        } else {
            Ok(ScalarOutput::U128(magnitude))
        }
    }

    /// 无符号目标：`-0` 按 0 接受，负非零或幅度超范围报 `OutOfRange`。
    fn finish_unsigned_(self) -> Result<ScalarOutput, JsonDecodeError> {
        if self.negative_ && self.magnitude_ != 0u128 {
            return Err(Self::out_of_range_());
        }
        let magnitude = self.magnitude_;
        let value = match self.kind_ {
            TokenKind::U8 => u8::try_from(magnitude).ok().map(ScalarOutput::U8),
            TokenKind::U16 => u16::try_from(magnitude).ok().map(ScalarOutput::U16),
            TokenKind::U32 => u32::try_from(magnitude).ok().map(ScalarOutput::U32),
            TokenKind::U64 => u64::try_from(magnitude).ok().map(ScalarOutput::U64),
            TokenKind::U128 => Some(ScalarOutput::U128(magnitude)),
            _ => None,
        };
        value.ok_or_else(Self::out_of_range_)
    }

    /// 有符号目标：正幅度 ≤ `MAX`、负幅度 ≤ `MAX + 1`（`iN::MIN` 允许）。
    fn finish_signed_(self) -> Result<ScalarOutput, JsonDecodeError> {
        let negative = self.negative_;
        let magnitude = self.magnitude_;
        let max_positive = match self.kind_ {
            TokenKind::I8 => i8::MAX as u128,
            TokenKind::I16 => i16::MAX as u128,
            TokenKind::I32 => i32::MAX as u128,
            TokenKind::I64 => i64::MAX as u128,
            TokenKind::I128 => i128::MAX as u128,
            _ => return Err(Self::out_of_range_()),
        };
        let limit = if negative {
            max_positive + 1u128
        } else {
            max_positive
        };
        if magnitude > limit {
            return Err(Self::out_of_range_());
        }
        let value = signed_from_parts_(negative, magnitude);
        let output = match self.kind_ {
            TokenKind::I8 => Some(ScalarOutput::I8(value as i8)),
            TokenKind::I16 => Some(ScalarOutput::I16(value as i16)),
            TokenKind::I32 => Some(ScalarOutput::I32(value as i32)),
            TokenKind::I64 => Some(ScalarOutput::I64(value as i64)),
            TokenKind::I128 => Some(ScalarOutput::I128(value)),
            _ => None,
        };
        output.ok_or_else(Self::out_of_range_)
    }

    /// 浮点目标：把收集到的数字文本直接 `parse`；非有限值报 `OutOfRange`。
    fn finish_float32_(self) -> Result<ScalarOutput, JsonDecodeError> {
        let text = core::str::from_utf8(&self.text_).map_err(|_| Self::invalid_syntax_())?;
        let value = text.parse::<f32>().map_err(|_| Self::invalid_syntax_())?;
        if !value.is_finite() {
            return Err(Self::out_of_range_());
        }
        Ok(ScalarOutput::F32(value))
    }

    /// 浮点目标：把收集到的数字文本直接 `parse`；非有限值报 `OutOfRange`。
    fn finish_float64_(self) -> Result<ScalarOutput, JsonDecodeError> {
        let text = core::str::from_utf8(&self.text_).map_err(|_| Self::invalid_syntax_())?;
        let value = text.parse::<f64>().map_err(|_| Self::invalid_syntax_())?;
        if !value.is_finite() {
            return Err(Self::out_of_range_());
        }
        Ok(ScalarOutput::F64(value))
    }
}

/// 跨 feed 的 `true` / `false` 字面量匹配器。
pub(super) struct BoolDecoder {
    word_: Option<&'static [u8]>,
    pos_: usize,
    value_: Option<bool>,
    /// 跨 feed 已消费的字节数（用于错误 `sum`）。
    consumed_: usize,
}

impl BoolDecoder {
    /// 构造一个空的布尔字面量匹配器。
    pub(super) fn new_() -> Self {
        BoolDecoder {
            word_: None,
            pos_: 0usize,
            value_: None,
            consumed_: 0usize,
        }
    }

    /// 构造带当前位置的语法错误。
    fn error_(&self, read: usize) -> JsonDecodeError {
        JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, read, self.consumed_ + read)
    }

    /// 推进一次字面量匹配；完整匹配后返回 `Success` 且不消费边界字节。
    pub(super) fn feed_(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, JsonDecodeError> {
        let mut read = 0usize;
        while let Some(&byte) = rx.get(read) {
            match self.word_ {
                None => {
                    let (word_, value_) = match byte {
                        b't' => (b"true" as &'static [u8], true),
                        b'f' => (b"false" as &'static [u8], false),
                        _ => return Err(self.error_(read)),
                    };
                    self.word_ = Some(word_);
                    self.value_ = Some(value_);
                    self.pos_ = 1usize;
                    read += 1usize;
                }
                Some(word_) => {
                    if word_.get(self.pos_) != Some(&byte) {
                        return Err(self.error_(read));
                    }
                    self.pos_ += 1usize;
                    read += 1usize;
                    if self.pos_ == word_.len() {
                        self.consumed_ += read;
                        return Ok(DecodeMachineStatus::Success {
                            read,
                            sum: self.consumed_,
                        });
                    }
                }
            }
        }
        self.consumed_ += read;
        Ok(DecodeMachineStatus::Progress {
            read,
            needed: 1usize,
        })
    }

    /// 匹配成功的布尔值；未完成时返回 `None`。
    pub(super) fn value_(&self) -> Option<bool> {
        self.value_
    }
}

/// 把字符串解码结果校验成 `char`：必须恰好一个 Unicode 标量。
pub(super) fn char_from_text_(text: &str) -> Result<char, JsonDecodeError> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(value), None) => Ok(value),
        _ => Err(JsonDecodeError::new_(
            JsonDecodeKind::InvalidChar,
            0usize,
            0usize,
        )),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 标量输出（owned）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 叶子标量的 owned 输出（不含借用字符串 / 字节串）。
///
/// 因为含 `f32` / `f64`，只派生 `PartialEq`（与 `ValueRef` 一致，不实现 `Eq`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ScalarOutput {
    /// 无符号 8 位整数。
    U8(u8),
    /// 无符号 16 位整数。
    U16(u16),
    /// 无符号 32 位整数。
    U32(u32),
    /// 无符号 64 位整数。
    U64(u64),
    /// 无符号 128 位整数。
    U128(u128),
    /// 有符号 8 位整数。
    I8(i8),
    /// 有符号 16 位整数。
    I16(i16),
    /// 有符号 32 位整数。
    I32(i32),
    /// 有符号 64 位整数。
    I64(i64),
    /// 有符号 128 位整数。
    I128(i128),
    /// 32 位浮点数。
    F32(f32),
    /// 64 位浮点数。
    F64(f64),
    /// 布尔值。
    Bool(bool),
    /// 单个 Unicode 标量。
    Char(char),
}

impl ScalarOutput {
    /// 转成消息层叶子事件（标量载荷全是 `Copy`，借用为 `'static`）。
    pub(super) fn event_(&self) -> TokenEvent<'static> {
        match *self {
            ScalarOutput::U8(value) => TokenEvent::Value {
                kind: TokenKind::U8,
                value: ValueRef::U8(value),
            },
            ScalarOutput::U16(value) => TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(value),
            },
            ScalarOutput::U32(value) => TokenEvent::Value {
                kind: TokenKind::U32,
                value: ValueRef::U32(value),
            },
            ScalarOutput::U64(value) => TokenEvent::Value {
                kind: TokenKind::U64,
                value: ValueRef::U64(value),
            },
            ScalarOutput::U128(value) => TokenEvent::Value {
                kind: TokenKind::U128,
                value: ValueRef::U128(value),
            },
            ScalarOutput::I8(value) => TokenEvent::Value {
                kind: TokenKind::I8,
                value: ValueRef::I8(value),
            },
            ScalarOutput::I16(value) => TokenEvent::Value {
                kind: TokenKind::I16,
                value: ValueRef::I16(value),
            },
            ScalarOutput::I32(value) => TokenEvent::Value {
                kind: TokenKind::I32,
                value: ValueRef::I32(value),
            },
            ScalarOutput::I64(value) => TokenEvent::Value {
                kind: TokenKind::I64,
                value: ValueRef::I64(value),
            },
            ScalarOutput::I128(value) => TokenEvent::Value {
                kind: TokenKind::I128,
                value: ValueRef::I128(value),
            },
            ScalarOutput::F32(value) => TokenEvent::Value {
                kind: TokenKind::F32,
                value: ValueRef::F32(value),
            },
            ScalarOutput::F64(value) => TokenEvent::Value {
                kind: TokenKind::F64,
                value: ValueRef::F64(value),
            },
            ScalarOutput::Bool(value) => TokenEvent::Value {
                kind: TokenKind::Bool,
                value: ValueRef::Bool(value),
            },
            ScalarOutput::Char(value) => TokenEvent::Value {
                kind: TokenKind::Char,
                value: ValueRef::Char(value),
            },
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码：文本预渲染 + 窗口推进
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 预渲染文本的窗口 writer：把完整字节序列按 `tx` 分片写出。
pub(super) struct TextWriter {
    bytes_: Vec<u8>,
    pos_: usize,
    total_: usize,
}

impl TextWriter {
    /// 用预渲染好的完整字节序列构造 writer。
    pub(super) fn new_(bytes: Vec<u8>) -> Self {
        TextWriter {
            bytes_: bytes,
            pos_: 0usize,
            total_: 0usize,
        }
    }

    /// 按窗口写出剩余文本；全部写完时返回 `Success`。
    pub(super) fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, JsonEncodeError> {
        if self.pos_ >= self.bytes_.len() {
            return Ok(EncodeMachineStatus::Success {
                written: 0usize,
                sum: self.total_,
            });
        }
        if tx.is_empty() {
            return Ok(EncodeMachineStatus::Progress {
                written: 0usize,
                needed: self.bytes_.len() - self.pos_,
            });
        }
        let take = (self.bytes_.len() - self.pos_).min(tx.len());
        tx[..take].copy_from_slice(&self.bytes_[self.pos_..self.pos_ + take]);
        self.pos_ += take;
        self.total_ += take;
        if self.pos_ == self.bytes_.len() {
            Ok(EncodeMachineStatus::Success {
                written: take,
                sum: self.total_,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written: take,
                needed: self.bytes_.len() - self.pos_,
            })
        }
    }
}

/// `u128` 的十进制文本。
pub(super) fn unsigned_text_(value: u128) -> Vec<u8> {
    format!("{value}").into_bytes()
}

/// 有符号整数的十进制文本（`i128::MIN` 也正确）。
pub(super) fn signed_text_(value: i128) -> Vec<u8> {
    format!("{value}").into_bytes()
}

/// `f32` 的 JSON 数字文本（`Display` 即最短往返）；非有限值报 `UnsupportedFloat`。
pub(super) fn float32_text_(value: f32) -> Result<Vec<u8>, JsonEncodeError> {
    if !value.is_finite() {
        return Err(JsonEncodeError::new_(
            JsonEncodeKind::UnsupportedFloat,
            0usize,
            0usize,
        ));
    }
    Ok(format!("{value}").into_bytes())
}

/// `f64` 的 JSON 数字文本（`Display` 即最短往返）；非有限值报 `UnsupportedFloat`。
pub(super) fn float64_text_(value: f64) -> Result<Vec<u8>, JsonEncodeError> {
    if !value.is_finite() {
        return Err(JsonEncodeError::new_(
            JsonEncodeKind::UnsupportedFloat,
            0usize,
            0usize,
        ));
    }
    Ok(format!("{value}").into_bytes())
}

/// `char` 的 JSON 字符串文本（含两侧引号）。
///
/// `"`、`\`、`\n`、`\t` 用短转义；其余 `< 0x20` 控制字符写成 `\u00XX`（保证
/// 编码不会因为控制字符失败）；其余字符直接写 UTF-8。
pub(super) fn char_text_(value: char) -> Vec<u8> {
    /// 小写十六进制数字字符表。
    const HEX: [u8; 16usize] = *b"0123456789abcdef";

    let mut out = Vec::with_capacity(6usize);
    out.push(b'"');
    match value {
        '"' => out.extend_from_slice(b"\\\""),
        '\\' => out.extend_from_slice(b"\\\\"),
        '\n' => out.extend_from_slice(b"\\n"),
        '\t' => out.extend_from_slice(b"\\t"),
        _ if u32::from(value) < 0x20u32 => {
            let code = u32::from(value);
            out.extend_from_slice(b"\\u00");
            out.push(HEX[((code >> 4u32) & 0x0fu32) as usize]);
            out.push(HEX[(code & 0x0fu32) as usize]);
        }
        _ => {
            let mut buffer = [0u8; 4usize];
            out.extend_from_slice(value.encode_utf8(&mut buffer).as_bytes());
        }
    }
    out.push(b'"');
    out
}
