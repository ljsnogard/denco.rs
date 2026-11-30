//! 端到端编码流水线：derive 生成的状态机 → 格式 token → 驱动 → IO。
//!
//! 本模块把“一个对象如何被编码”拆成可检查的层：
//!
//! 1. **类型状态机**（`UserState`，手写模拟 derive 生成）：保存字段索引和子状态；
//! 2. **格式 token 编码器**（`FormatEncode` / `MpFormat`）：只把小 token 写进
//!    `TokenBuf`，不接触 IO；
//! 3. **`EncodeCtx`**：把格式编码器和 token 缓冲组合起来，提供 `set_token` /
//!    `flush_token`；
//! 4. **驱动**：把 `&mut [u8]` 交给 `EncodeState::step`，把 `NeedOutput` 的
//!    `written` 字节写到 `std::io` 或 buffex 段；
//! 5. **IO**：`std::io::Write` / buffex `TrBuffWrite`。
//!
//! 关键契约：格式层永远不向驱动“索要”输出缓冲；它只把完整 token 写进调用方
//! 提供的 `TokenBuf`。真正借出 `&mut [u8]` 的是驱动，借给 `step`。

use std::{
    fmt,
    io::Write,
    string::String,
    vec::Vec,
};

/// 小 token 缓冲；格式编码器把完整的 map header、标量、字符串头写到这里。
///
/// 它不需要容纳整个字符串：字符串正文由类型状态机直接从 `&str` 分片拷贝；
/// 长度必须覆盖格式的单个 token（MessagePack 最长标量 9 字节）。
#[derive(Debug)]
pub struct TokenBuf {
    bytes_: [u8; 32],
    len_: usize,
}

impl TokenBuf {
    /// 创建空 token 缓冲。
    pub fn new() -> Self {
        Self {
            bytes_: [0u8; 32],
            len_: 0,
        }
    }

    fn clear_(&mut self) {
        self.len_ = 0;
    }

    fn push_(&mut self, byte: u8) {
        self.bytes_[self.len_] = byte;
        self.len_ += 1;
    }

    fn extend_(&mut self, bytes: &[u8]) {
        let end = self.len_ + bytes.len();
        self.bytes_[self.len_..end].copy_from_slice(bytes);
        self.len_ = end;
    }

    /// 当前 token 的字节。
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes_[..self.len_]
    }

    /// 当前 token 长度。
    pub fn len(&self) -> usize {
        self.len_
    }

    /// 当前 token 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len_ == 0
    }
}

impl Default for TokenBuf {
    fn default() -> Self {
        Self::new()
    }
}

/// 格式编码错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatError {
    message_: String,
}

impl FormatError {
    /// 用一段文本构造错误。
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message_: message.to_string(),
        }
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message_)
    }
}

impl std::error::Error for FormatError {}

/// 状态机 / 格式错误。
#[derive(Debug)]
pub enum EncodeError {
    /// 格式层拒绝该值。
    Format(FormatError),
    /// 状态机或驱动协议错误。
    Protocol(String),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format(error) => write!(formatter, "{error}"),
            Self::Protocol(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for EncodeError {}

/// 结构体在格式层的表示方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructMode {
    /// 带字段名的 map / object。
    Named,
    /// 不带字段名的位置数组 / tuple。
    Positional,
}

/// 格式层：只把小 token 写进 `TokenBuf`，不接触 IO、不持有输出缓冲。
pub trait FormatEncode {
    /// 当前结构体表示方式。
    fn struct_mode(&self) -> StructMode;

    /// 写结构头：Named 写 map 头，Positional 写 array 头。
    fn struct_header(&mut self, token: &mut TokenBuf, len: usize) -> Result<(), FormatError>;

    /// 写字段头：Named 写字段名（含键分隔符），Positional 不写任何字节。
    fn field_header(
        &mut self,
        token: &mut TokenBuf,
        index: usize,
        name: &str,
    ) -> Result<(), FormatError>;

    /// 写无符号整数。
    fn u64(&mut self, token: &mut TokenBuf, value: u64) -> Result<(), FormatError>;

    /// 写字符串头。
    fn str_header(&mut self, token: &mut TokenBuf, len: usize) -> Result<(), FormatError>;

    /// 写序列头。
    fn seq_header(&mut self, token: &mut TokenBuf, len: usize) -> Result<(), FormatError>;

    /// 写结构尾（map 的 `}` 等；MessagePack 为空）。
    fn end_struct(&mut self, token: &mut TokenBuf) -> Result<(), FormatError>;
}

/// MessagePack 格式编码器。
pub struct MpFormat {
    mode_: StructMode,
}

impl MpFormat {
    /// 带字段名。
    pub fn named() -> Self {
        Self {
            mode_: StructMode::Named,
        }
    }

    /// 不带字段名的位置数组。
    pub fn positional() -> Self {
        Self {
            mode_: StructMode::Positional,
        }
    }

    /// 指定模式。
    pub fn new(mode: StructMode) -> Self {
        Self { mode_: mode }
    }
}

impl Default for MpFormat {
    fn default() -> Self {
        Self::positional()
    }
}

impl FormatEncode for MpFormat {
    fn struct_mode(&self) -> StructMode {
        self.mode_
    }

    fn struct_header(&mut self, token: &mut TokenBuf, len: usize) -> Result<(), FormatError> {
        if len > 0x0f {
            return Err(FormatError::new("probe only supports structs up to 15 fields"));
        }
        token.clear_();
        token.push_(match self.mode_ {
            StructMode::Named => 0x80 | len as u8,
            StructMode::Positional => 0x90 | len as u8,
        });
        Ok(())
    }

    fn field_header(
        &mut self,
        token: &mut TokenBuf,
        _index: usize,
        name: &str,
    ) -> Result<(), FormatError> {
        token.clear_();
        if self.mode_ == StructMode::Named {
            if name.len() > 0x1f {
                return Err(FormatError::new("probe only supports short field names"));
            }
            token.push_(0xa0 | name.len() as u8);
            token.extend_(name.as_bytes());
        }
        Ok(())
    }

    fn u64(&mut self, token: &mut TokenBuf, value: u64) -> Result<(), FormatError> {
        token.clear_();
        if value <= 0x7f {
            token.push_(value as u8);
        } else if value <= u8::MAX as u64 {
            token.push_(0xcc);
            token.push_(value as u8);
        } else if value <= u16::MAX as u64 {
            token.push_(0xcd);
            token.extend_(&(value as u16).to_be_bytes());
        } else if value <= u32::MAX as u64 {
            token.push_(0xce);
            token.extend_(&(value as u32).to_be_bytes());
        } else {
            token.push_(0xcf);
            token.extend_(&value.to_be_bytes());
        }
        Ok(())
    }

    fn str_header(&mut self, token: &mut TokenBuf, len: usize) -> Result<(), FormatError> {
        token.clear_();
        if len <= 0x1f {
            token.push_(0xa0 | len as u8);
        } else if len <= u8::MAX as usize {
            token.push_(0xd9);
            token.push_(len as u8);
        } else if len <= u16::MAX as usize {
            token.push_(0xda);
            token.extend_(&(len as u16).to_be_bytes());
        } else {
            return Err(FormatError::new("probe only supports strings up to u16::MAX"));
        }
        Ok(())
    }

    fn seq_header(&mut self, token: &mut TokenBuf, len: usize) -> Result<(), FormatError> {
        if len > 0x0f {
            return Err(FormatError::new("probe only supports arrays up to 15 elements"));
        }
        token.clear_();
        token.push_(0x90 | len as u8);
        Ok(())
    }

    fn end_struct(&mut self, token: &mut TokenBuf) -> Result<(), FormatError> {
        token.clear_();
        Ok(())
    }
}

/// 编码上下文：格式编码器 + 当前 token。
///
/// `TokenBuf` 由上下文持有并在 `step` 之间保留；`out` 由驱动每次传入。
pub struct EncodeCtx<'a, F> {
    format_: &'a mut F,
    token_: TokenBuf,
    token_position_: usize,
}

impl<'a, F: FormatEncode> EncodeCtx<'a, F> {
    /// 用格式编码器构造上下文。
    pub fn new(format: &'a mut F) -> Self {
        Self {
            format_: format,
            token_: TokenBuf::new(),
            token_position_: 0,
        }
    }

    /// 让格式编码器写一个新 token。
    pub fn set_token<G>(&mut self, writer: G) -> Result<(), EncodeError>
    where
        G: FnOnce(&mut F, &mut TokenBuf) -> Result<(), FormatError>,
    {
        self.token_.clear_();
        self.token_position_ = 0;
        writer(self.format_, &mut self.token_).map_err(EncodeError::Format)
    }

    /// 把当前 token 的剩余部分拷入 `out`，返回写入字节数。
    pub fn flush_token(&mut self, out: &mut [u8]) -> usize {
        let remaining = self.token_.len() - self.token_position_;
        let count = remaining.min(out.len());
        out[..count].copy_from_slice(
            &self.token_.as_slice()[self.token_position_..self.token_position_ + count],
        );
        self.token_position_ += count;
        count
    }

    /// 当前 token 是否已经全部写出。
    pub fn token_done(&self) -> bool {
        self.token_position_ >= self.token_.len()
    }

    /// 当前是否还有未写完的 token。
    pub fn has_pending_token(&self) -> bool {
        self.token_position_ < self.token_.len()
    }

    /// 当前格式的结构体表示方式。
    pub fn struct_mode(&self) -> StructMode {
        self.format_.struct_mode()
    }

    /// 清空当前 token（下个阶段会写新 token）。
    pub fn clear_token(&mut self) {
        self.token_position_ = 0;
        self.token_.clear_();
    }
}

/// 编码一步的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeStep {
    /// 值已完整；`written` 是本次写入 `out` 的字节数。
    Done {
        /// 本次写入字节数。
        written: usize,
    },
    /// 输出缓冲已满；`written` 是本次写入字节数，调用方应刷出后继续。
    NeedOutput {
        /// 本次写入字节数。
        written: usize,
        /// 下一次建议的输出大小。
        hint: usize,
    },
}

/// 一个类型对应的编码状态机。
pub trait EncodeState {
    /// 推进状态机；`out` 由驱动借出。
    fn step<F: FormatEncode>(
        &mut self,
        context: &mut EncodeCtx<'_, F>,
        out: &mut [u8],
    ) -> Result<EncodeStep, EncodeError>;
}

/// 一个可以被编码到任意格式的值。
pub trait EncodeValue {
    /// 本值的状态机类型。
    type State<'a>: EncodeState
    where
        Self: 'a;

    /// 创建状态机。
    fn start<'a>(&'a self) -> Self::State<'a>;
}

//-- ---- 标量状态机 -----------------------------------------------------------

/// `u64` 的编码状态机：token 可能跨多个 `step` 才能写完。
pub struct U64State {
    value_: u64,
    token_ready_: bool,
}

impl U64State {
    /// 从值构造。
    pub fn new(value: u64) -> Self {
        Self {
            value_: value,
            token_ready_: false,
        }
    }
}

impl EncodeState for U64State {
    fn step<F: FormatEncode>(
        &mut self,
        context: &mut EncodeCtx<'_, F>,
        out: &mut [u8],
    ) -> Result<EncodeStep, EncodeError> {
        if out.is_empty() {
            return Ok(EncodeStep::NeedOutput {
                written: 0,
                hint: 1,
            });
        }
        if !self.token_ready_ {
            context.set_token(|format, token| format.u64(token, self.value_))?;
            self.token_ready_ = true;
        }
        let written = context.flush_token(out);
        if context.token_done() {
            self.token_ready_ = false;
            Ok(EncodeStep::Done { written })
        } else {
            Ok(EncodeStep::NeedOutput {
                written,
                hint: 1,
            })
        }
    }
}

impl EncodeValue for u64 {
    type State<'a>
        = U64State
    where
        Self: 'a;

    fn start<'a>(&'a self) -> Self::State<'a> {
        U64State::new(*self)
    }
}

//-- ---- 字符串状态机 ---------------------------------------------------------

/// `str` 的编码状态机：头 token + 正文字节分片。
pub struct StrState<'a> {
    value_: &'a str,
    header_ready_: bool,
    body_position_: usize,
}

impl<'a> StrState<'a> {
    /// 从字符串构造。
    pub fn new(value: &'a str) -> Self {
        Self {
            value_: value,
            header_ready_: false,
            body_position_: 0,
        }
    }
}

impl EncodeState for StrState<'_> {
    fn step<F: FormatEncode>(
        &mut self,
        context: &mut EncodeCtx<'_, F>,
        out: &mut [u8],
    ) -> Result<EncodeStep, EncodeError> {
        if out.is_empty() {
            return Ok(EncodeStep::NeedOutput {
                written: 0,
                hint: 1,
            });
        }
        let mut written = 0usize;
        if !self.header_ready_ {
            context.set_token(|format, token| format.str_header(token, self.value_.len()))?;
            self.header_ready_ = true;
        }
        written += context.flush_token(&mut out[written..]);
        if !context.token_done() {
            return Ok(EncodeStep::NeedOutput {
                written,
                hint: 1,
            });
        }
        let body = self.value_.as_bytes();
        if self.body_position_ < body.len() {
            let remaining = body.len() - self.body_position_;
            let space = out.len() - written;
            let count = remaining.min(space);
            out[written..written + count].copy_from_slice(
                &body[self.body_position_..self.body_position_ + count],
            );
            self.body_position_ += count;
            written += count;
        }
        if self.body_position_ >= body.len() {
            self.header_ready_ = false;
            Ok(EncodeStep::Done { written })
        } else {
            Ok(EncodeStep::NeedOutput {
                written,
                hint: 1,
            })
        }
    }
}

impl EncodeValue for &str {
    type State<'b>
        = StrState<'b>
    where
        Self: 'b;

    fn start<'b>(&'b self) -> Self::State<'b> {
        StrState::new(self)
    }
}

//-- ---- 序列状态机 -----------------------------------------------------------

/// `&[u32]` 的编码状态机：序列头 + 每个元素的 `U64State`。
pub struct U32SliceState<'a> {
    values_: &'a [u32],
    header_ready_: bool,
    index_: usize,
    element_: U64State,
}

impl<'a> U32SliceState<'a> {
    /// 从切片构造。
    pub fn new(values: &'a [u32]) -> Self {
        Self {
            values_: values,
            header_ready_: false,
            index_: 0,
            element_: U64State::new(0),
        }
    }
}

impl EncodeState for U32SliceState<'_> {
    fn step<F: FormatEncode>(
        &mut self,
        context: &mut EncodeCtx<'_, F>,
        out: &mut [u8],
    ) -> Result<EncodeStep, EncodeError> {
        if out.is_empty() {
            return Ok(EncodeStep::NeedOutput {
                written: 0,
                hint: 1,
            });
        }
        let mut written = 0usize;
        if !self.header_ready_ {
            context.set_token(|format, token| format.seq_header(token, self.values_.len()))?;
            self.header_ready_ = true;
            written += context.flush_token(&mut out[written..]);
            if !context.token_done() {
                return Ok(EncodeStep::NeedOutput {
                    written,
                    hint: 1,
                });
            }
        }
        while self.index_ < self.values_.len() {
            if written == out.len() {
                return Ok(EncodeStep::NeedOutput {
                    written,
                    hint: 1,
                });
            }
            self.element_ = U64State::new(u64::from(self.values_[self.index_]));
            match self.element_.step(context, &mut out[written..])? {
                EncodeStep::Done { written: count } => {
                    written += count;
                    self.index_ += 1;
                }
                EncodeStep::NeedOutput { written: count, .. } => {
                    return Ok(EncodeStep::NeedOutput {
                        written: written + count,
                        hint: 1,
                    });
                }
            }
        }
        Ok(EncodeStep::Done { written })
    }
}

//-- ---- 结构体状态机（手写模拟 derive 生成） --------------------------------

/// 一个三层结构体：`id: u64`、`name: String`、`tags: Vec<u32>`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// 用户 id。
    pub id: u64,
    /// 用户名。
    pub name: String,
    /// 标签。
    pub tags: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserStage {
    StructHeader,
    Field,
    EndStruct,
    Done,
}

enum UserFieldState<'a> {
    Id(U64State),
    Name(StrState<'a>),
    Tags(U32SliceState<'a>),
}

/// derive 会生成的 `User` 编码状态机：结构头 + 字段(索引/子状态) + 结构尾。
///
/// 字段名不是独立阶段：`FormatEncode::field_header` 决定 Named 模式写名字、
/// Positional 模式写 0 字节。因此同一份状态机同时支持 map 与 tuple 表示。
pub struct UserState<'a> {
    value_: &'a User,
    stage_: UserStage,
    field_index_: usize,
    field_header_ready_: bool,
    field_state_: UserFieldState<'a>,
}

impl<'a> UserState<'a> {
    /// 从 `User` 构造；对应 derive 生成的 `start()`。
    pub fn new(value: &'a User) -> Self {
        Self {
            value_: value,
            stage_: UserStage::StructHeader,
            field_index_: 0,
            field_header_ready_: false,
            field_state_: UserFieldState::Id(U64State::new(value.id)),
        }
    }

    fn field_name_(&self) -> &'static str {
        match self.field_index_ {
            0 => "id",
            1 => "name",
            2 => "tags",
            _ => unreachable!("User has exactly three fields"),
        }
    }

    fn start_field_(&mut self, index: usize) {
        self.field_index_ = index;
        self.field_header_ready_ = false;
        self.field_state_ = match index {
            0 => UserFieldState::Id(U64State::new(self.value_.id)),
            1 => UserFieldState::Name(StrState::new(&self.value_.name)),
            2 => UserFieldState::Tags(U32SliceState::new(&self.value_.tags)),
            _ => unreachable!("User has exactly three fields"),
        };
    }
}

impl EncodeState for UserState<'_> {
    fn step<F: FormatEncode>(
        &mut self,
        context: &mut EncodeCtx<'_, F>,
        out: &mut [u8],
    ) -> Result<EncodeStep, EncodeError> {
        if out.is_empty() {
            return Ok(EncodeStep::NeedOutput {
                written: 0,
                hint: 1,
            });
        }
        let mut written = 0usize;
        loop {
            if written == out.len() {
                return Ok(EncodeStep::NeedOutput {
                    written,
                    hint: 1,
                });
            }
            match self.stage_ {
                UserStage::StructHeader => {
                    if !context.has_pending_token() {
                        context.set_token(|format, token| format.struct_header(token, 3))?;
                    }
                    written += context.flush_token(&mut out[written..]);
                    if context.token_done() {
                        self.start_field_(0);
                        self.stage_ = UserStage::Field;
                    } else {
                        return Ok(EncodeStep::NeedOutput {
                            written,
                            hint: 1,
                        });
                    }
                }
                UserStage::Field => {
                    if !self.field_header_ready_ {
                        if !context.has_pending_token() {
                            let index = self.field_index_;
                            let name = self.field_name_();
                            context.set_token(|format, token| {
                                format.field_header(token, index, name)
                            })?;
                        }
                        written += context.flush_token(&mut out[written..]);
                        if !context.token_done() {
                            return Ok(EncodeStep::NeedOutput {
                                written,
                                hint: 1,
                            });
                        }
                        self.field_header_ready_ = true;
                    }
                    let step = match &mut self.field_state_ {
                        UserFieldState::Id(state) => state.step(context, &mut out[written..])?,
                        UserFieldState::Name(state) => state.step(context, &mut out[written..])?,
                        UserFieldState::Tags(state) => state.step(context, &mut out[written..])?,
                    };
                    match step {
                        EncodeStep::Done { written: count } => {
                            written += count;
                            let next = self.field_index_ + 1;
                            if next == 3 {
                                self.stage_ = UserStage::EndStruct;
                            } else {
                                self.start_field_(next);
                            }
                        }
                        EncodeStep::NeedOutput { written: count, .. } => {
                            return Ok(EncodeStep::NeedOutput {
                                written: written + count,
                                hint: 1,
                            });
                        }
                    }
                }
                UserStage::EndStruct => {
                    if !context.has_pending_token() {
                        context.set_token(|format, token| format.end_struct(token))?;
                    }
                    written += context.flush_token(&mut out[written..]);
                    if context.token_done() {
                        self.stage_ = UserStage::Done;
                    } else {
                        return Ok(EncodeStep::NeedOutput {
                            written,
                            hint: 1,
                        });
                    }
                }
                UserStage::Done => return Ok(EncodeStep::Done { written }),
            }
        }
    }
}

impl EncodeValue for User {
    type State<'a>
        = UserState<'a>
    where
        Self: 'a;

    fn start<'a>(&'a self) -> Self::State<'a> {
        UserState::new(self)
    }
}

//-- ---- 驱动 ----------------------------------------------------------------

/// 用 `std::io::Write` 驱动一个对象的状态机；`chunk` 是每次借出的输出大小。
///
/// # Errors
///
/// 格式错误、状态机协议错误或底层写入失败时返回错误。
pub fn encode_sync<V, F, W>(
    value: &V,
    format: &mut F,
    writer: &mut W,
    chunk: usize,
) -> Result<(), EncodeError>
where
    V: EncodeValue + ?Sized,
    F: FormatEncode,
    W: Write,
{
    let mut state = value.start();
    let mut context = EncodeCtx::new(format);
    let mut out = vec![0u8; chunk.max(1)];
    loop {
        match state.step(&mut context, &mut out)? {
            EncodeStep::Done { written } => {
                writer
                    .write_all(&out[..written])
                    .map_err(|error| EncodeError::Protocol(format!("std::io write: {error}")))?;
                return Ok(());
            }
            EncodeStep::NeedOutput { written, .. } => {
                writer
                    .write_all(&out[..written])
                    .map_err(|error| EncodeError::Protocol(format!("std::io write: {error}")))?;
            }
        }
    }
}
