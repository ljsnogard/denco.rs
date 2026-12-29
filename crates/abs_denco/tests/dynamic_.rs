//! `dynamic` feature 的公开语义集成测试。
//!
//! 覆盖：`Value` 编解码与重复 key 策略、`Extension` 降级与 downcast、`Recording`
//! 捕获/span/与 `Value` 互转、`replay_into` 全 typed 协议（struct/map/enum/Option/
//! seq/leaf/SkipValue/值域收敛/错误偏移）、动态子机混用、`Layer`/`LayerDecoder`/
//! `LayerEncoder`/`Limits` 路径与限额、回溯适配器与动态预算。
//!
//! Integration tests for the `dynamic` feature: `Value` codec/duplicate policies,
//! `Extension` fallback/downcast, `Recording` capture/spans/`Value` conversion,
//! full typed replay protocol, layer/limits paths, and backtracking adapters with
//! the dynamic buffer budget.

#![cfg(feature = "dynamic")]

use std::{alloc::Global, string::String, vec::Vec};

use abs_denco::adapters::Same;
use abs_denco::dynamic::{
    DefaultOnError, Extension, ExtensionValue, Layer, LayerDecoder, LayerEncoder, Limits,
    OneOrMany, PickFirst, PreferMany, PreferOne, Recording, RecordingNode, SourceSpan, Value,
    VecSkipError, bytes_in, replay_into, string_in,
};
use abs_denco::message::{
    AdapterDecode, DecodeAction, DecodeCtx, DefaultProvider, DuplicatePolicy, DynamicBudget,
    ElemKind, EncodeAck, EncodeAction, EncodeValue, ErrorAttachment, FieldKey, MessageConfig,
    OptionRepr, OrderPolicy, TagWidth, TokenEvent, TokenKind, TokenKindMask, TrDecode, TrDecodeCtx,
    TrEncode, TrEncodeCtx, TrEncodeExt, TrMessageDecoder, TrMessageEncoder, TrMessageError,
    UnknownPolicy, ValueRef,
};

// ============================================================================
// 配置与 wire 辅助 / Config and wire helpers
// ============================================================================

/// 构造 JSON 风格默认消息配置（Any / Error / Error / Absent）。
fn config_() -> MessageConfig {
    MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Absent,
    }
}

/// 构造带重复策略的消息配置。
fn config_dup_(duplicate: DuplicatePolicy) -> MessageConfig {
    MessageConfig {
        duplicate,
        ..config_()
    }
}

/// 构造带未知字段策略的消息配置。
fn config_unknown_(unknown: UnknownPolicy) -> MessageConfig {
    MessageConfig {
        unknown,
        ..config_()
    }
}

/// 构造 Fixed 顺序配置。
fn config_fixed_() -> MessageConfig {
    MessageConfig {
        order: OrderPolicy::Fixed,
        ..config_()
    }
}

/// 测试用 wire 树：模拟格式产品机在动态动作下读到的 token 序列。
#[derive(Clone, Debug, PartialEq)]
enum Wire {
    Null,
    Bool(bool),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    F32(f32),
    F64(f64),
    Char(char),
    Str(String),
    Bytes(Vec<u8>),
    Seq(Vec<Wire>),
    Map(Vec<(Wire, Wire)>),
}

/// 字符串 key 的便捷构造。
fn wstr_(text: &str) -> Wire {
    Wire::Str(text.to_string())
}

/// 把 `Value<Global>` 转成 wire 树（扩展值按 fallback 降级）。
fn wire_of_value_(value: &Value<Global>) -> Wire {
    match value {
        Value::Null => Wire::Null,
        Value::Bool(v) => Wire::Bool(*v),
        Value::U8(v) => Wire::U8(*v),
        Value::U16(v) => Wire::U16(*v),
        Value::U32(v) => Wire::U32(*v),
        Value::U64(v) => Wire::U64(*v),
        Value::U128(v) => Wire::U128(*v),
        Value::I8(v) => Wire::I8(*v),
        Value::I16(v) => Wire::I16(*v),
        Value::I32(v) => Wire::I32(*v),
        Value::I64(v) => Wire::I64(*v),
        Value::I128(v) => Wire::I128(*v),
        Value::F32(v) => Wire::F32(*v),
        Value::F64(v) => Wire::F64(*v),
        Value::Char(v) => Wire::Char(*v),
        Value::String(s) => Wire::Str(s.as_str().to_string()),
        Value::Bytes(b) => Wire::Bytes(b.to_vec()),
        Value::Seq(items) => Wire::Seq(items.iter().map(wire_of_value_).collect()),
        Value::Map(entries) => Wire::Map(
            entries
                .iter()
                .map(|(k, v)| (wire_of_value_(k), wire_of_value_(v)))
                .collect(),
        ),
        Value::Extension(ext) => wire_of_value_(ext.fallback()),
    }
}

/// 把 wire 标量节点转成 `TokenEvent::Value`（`Null` 返回 `TokenEvent::Null`）。
fn wire_scalar_event_<'w>(node: &'w Wire) -> Result<TokenEvent<'w>, TrMessageError> {
    Ok(match node {
        Wire::Null => TokenEvent::Null,
        Wire::Bool(v) => TokenEvent::Value {
            kind: TokenKind::Bool,
            value: ValueRef::Bool(*v),
        },
        Wire::U8(v) => TokenEvent::Value {
            kind: TokenKind::U8,
            value: ValueRef::U8(*v),
        },
        Wire::U16(v) => TokenEvent::Value {
            kind: TokenKind::U16,
            value: ValueRef::U16(*v),
        },
        Wire::U32(v) => TokenEvent::Value {
            kind: TokenKind::U32,
            value: ValueRef::U32(*v),
        },
        Wire::U64(v) => TokenEvent::Value {
            kind: TokenKind::U64,
            value: ValueRef::U64(*v),
        },
        Wire::U128(v) => TokenEvent::Value {
            kind: TokenKind::U128,
            value: ValueRef::U128(*v),
        },
        Wire::I8(v) => TokenEvent::Value {
            kind: TokenKind::I8,
            value: ValueRef::I8(*v),
        },
        Wire::I16(v) => TokenEvent::Value {
            kind: TokenKind::I16,
            value: ValueRef::I16(*v),
        },
        Wire::I32(v) => TokenEvent::Value {
            kind: TokenKind::I32,
            value: ValueRef::I32(*v),
        },
        Wire::I64(v) => TokenEvent::Value {
            kind: TokenKind::I64,
            value: ValueRef::I64(*v),
        },
        Wire::I128(v) => TokenEvent::Value {
            kind: TokenKind::I128,
            value: ValueRef::I128(*v),
        },
        Wire::F32(v) => TokenEvent::Value {
            kind: TokenKind::F32,
            value: ValueRef::F32(*v),
        },
        Wire::F64(v) => TokenEvent::Value {
            kind: TokenKind::F64,
            value: ValueRef::F64(*v),
        },
        Wire::Char(v) => TokenEvent::Value {
            kind: TokenKind::Char,
            value: ValueRef::Char(*v),
        },
        Wire::Str(s) => TokenEvent::Value {
            kind: TokenKind::String,
            value: ValueRef::String(s.as_str()),
        },
        Wire::Bytes(b) => TokenEvent::Value {
            kind: TokenKind::Bytes,
            value: ValueRef::Bytes(b.as_slice()),
        },
        Wire::Seq(_) | Wire::Map(_) => return Err(TrMessageError::UnexpectedToken),
    })
}

/// 动态 wire 驱动帧。
enum WireFrame_<'a> {
    Seq_ {
        items_: &'a [Wire],
        next_: usize,
    },
    Map_ {
        entries_: &'a [(Wire, Wire)],
        next_: usize,
        awaiting_: bool,
    },
}

/// 手写的动态 token 驱动：响应 `NeedAny*` 动作，按 `[start, end)` 伪偏移发
/// `SourceSpan`（每个标量 / key 占 1 字节，容器开闭括号各占 1 字节）。
struct WireDriver_<'a> {
    root_: &'a Wire,
    root_taken_: bool,
    frames_: Vec<WireFrame_<'a>>,
    offset_: usize,
}

impl<'a> WireDriver_<'a> {
    fn new_(root_: &'a Wire) -> Self {
        WireDriver_ {
            root_,
            root_taken_: false,
            frames_: Vec::new(),
            offset_: 0usize,
        }
    }

    /// 取当前值位置的节点。
    fn take_node_(&mut self) -> Option<&'a Wire> {
        if self.frames_.is_empty() {
            if self.root_taken_ {
                return None;
            }
            self.root_taken_ = true;
            return Some(self.root_);
        }
        match self.frames_.last_mut()? {
            WireFrame_::Seq_ { items_, next_ } => {
                let node = items_.get(*next_)?;
                *next_ += 1usize;
                Some(node)
            }
            WireFrame_::Map_ {
                entries_,
                next_,
                awaiting_,
            } => {
                if !*awaiting_ {
                    return None;
                }
                let node = &entries_.get(*next_)?.1;
                *awaiting_ = false;
                *next_ += 1usize;
                Some(node)
            }
        }
    }

    /// 发一个动态值事件（标量 / null / 容器 begin）。
    fn emit_node_<D: TrMessageDecoder>(
        &mut self,
        decoder: &mut D,
        node: &'a Wire,
    ) -> Result<DecodeAction, TrMessageError> {
        match node {
            Wire::Seq(items) => {
                let start = self.offset_;
                self.offset_ += 1usize;
                let _ = decoder.on_event(TokenEvent::SourceSpan { start, end: start })?;
                let action = decoder.on_event(TokenEvent::SeqBegin { count: None })?;
                self.frames_.push(WireFrame_::Seq_ {
                    items_: items.as_slice(),
                    next_: 0usize,
                });
                Ok(action)
            }
            Wire::Map(entries) => {
                let start = self.offset_;
                self.offset_ += 1usize;
                let _ = decoder.on_event(TokenEvent::SourceSpan { start, end: start })?;
                let action = decoder.on_event(TokenEvent::MapBegin { count: None })?;
                self.frames_.push(WireFrame_::Map_ {
                    entries_: entries.as_slice(),
                    next_: 0usize,
                    awaiting_: false,
                });
                Ok(action)
            }
            scalar => {
                let start = self.offset_;
                self.offset_ += 1usize;
                let _ = decoder.on_event(TokenEvent::SourceSpan {
                    start,
                    end: start + 1usize,
                })?;
                let event = wire_scalar_event_(scalar)?;
                decoder.on_event(event)
            }
        }
    }

    /// 发一个动态 map key 事件（nil key 发 `Value{Unit, Null}`）。
    fn emit_key_<D: TrMessageDecoder>(
        &mut self,
        decoder: &mut D,
        key: &'a Wire,
    ) -> Result<DecodeAction, TrMessageError> {
        let start = self.offset_;
        self.offset_ += 1usize;
        let _ = decoder.on_event(TokenEvent::SourceSpan {
            start,
            end: start + 1usize,
        })?;
        if matches!(key, Wire::Null) {
            return decoder.on_event(TokenEvent::Value {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            });
        }
        let event = wire_scalar_event_(key)?;
        decoder.on_event(event)
    }
}

/// 用动态 wire 驱动解码器：模拟格式产品机对 `NeedAny*` 的响应。
fn drive_wire_<T, D: TrMessageDecoder<Output = T>>(
    mut decoder: D,
    wire: &Wire,
) -> Result<T, TrMessageError> {
    let mut driver = WireDriver_::new_(wire);
    let mut action = decoder.start();
    loop {
        match action {
            DecodeAction::Done => {
                if !driver.root_taken_ || !driver.frames_.is_empty() {
                    return Err(TrMessageError::UnexpectedToken);
                }
                return decoder
                    .finish()
                    .map_err(|_| TrMessageError::UnexpectedToken);
            }
            DecodeAction::NeedAny => {
                let Some(node) = driver.take_node_() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                action = driver.emit_node_(&mut decoder, node)?;
            }
            DecodeAction::NeedSeqBegin => {
                // typed `NeedSeqBegin` 只在根位置使用（例如 `VecSkipError` 的 start）。
                if driver.root_taken_ || !driver.frames_.is_empty() {
                    return Err(TrMessageError::UnexpectedToken);
                }
                let Wire::Seq(items) = driver.root_ else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                driver.root_taken_ = true;
                driver.offset_ += 1usize;
                let items_: &[Wire] = items.as_slice();
                let next_action = decoder.on_event(TokenEvent::SeqBegin {
                    count: Some(items_.len()),
                })?;
                driver.frames_.push(WireFrame_::Seq_ {
                    items_,
                    next_: 0usize,
                });
                action = next_action;
            }
            DecodeAction::NeedAnyElemOrEnd => {
                let (items_, next_) = match driver.frames_.last() {
                    Some(WireFrame_::Seq_ { items_, next_ }) => (*items_, *next_),
                    _ => return Err(TrMessageError::UnexpectedToken),
                };
                if let Some(item) = items_.get(next_) {
                    if let Some(WireFrame_::Seq_ { next_, .. }) = driver.frames_.last_mut() {
                        *next_ += 1usize;
                    }
                    action = driver.emit_node_(&mut decoder, item)?;
                } else {
                    driver.frames_.pop();
                    driver.offset_ += 1usize;
                    let end = driver.offset_;
                    let _ = decoder.on_event(TokenEvent::SourceSpan { start: end, end })?;
                    action = decoder.on_event(TokenEvent::SeqEnd)?;
                }
            }
            DecodeAction::NeedAnyEntryOrEnd => {
                let (entries_, next_, awaiting_) = match driver.frames_.last() {
                    Some(WireFrame_::Map_ {
                        entries_,
                        next_,
                        awaiting_,
                    }) => (*entries_, *next_, *awaiting_),
                    _ => return Err(TrMessageError::UnexpectedToken),
                };
                if awaiting_ {
                    return Err(TrMessageError::UnexpectedToken);
                }
                if let Some((key, _)) = entries_.get(next_) {
                    if let Some(WireFrame_::Map_ { awaiting_, .. }) = driver.frames_.last_mut() {
                        *awaiting_ = true;
                    }
                    action = driver.emit_key_(&mut decoder, key)?;
                } else {
                    driver.frames_.pop();
                    driver.offset_ += 1usize;
                    let end = driver.offset_;
                    let _ = decoder.on_event(TokenEvent::SourceSpan { start: end, end })?;
                    action = decoder.on_event(TokenEvent::MapEnd)?;
                }
            }
            _ => return Err(TrMessageError::UnexpectedToken),
        }
    }
}

// ============================================================================
// 编码动作收集辅助 / Encode-action collection helpers
// ============================================================================

/// `EncodeAction` 对应的 ack（`Done` / `Fail` 无 ack）。
fn ack_for_(action: &EncodeAction<'_>) -> Option<EncodeAck> {
    Some(match action {
        EncodeAction::WriteStructBegin { .. } => EncodeAck::StructBegin,
        EncodeAction::WriteStructEnd => EncodeAck::StructEnd,
        EncodeAction::WriteSeqBegin { .. } => EncodeAck::SeqBegin,
        EncodeAction::WriteSeqEnd => EncodeAck::SeqEnd,
        EncodeAction::WriteMapBegin { .. } => EncodeAck::MapBegin,
        EncodeAction::WriteMapEnd => EncodeAck::MapEnd,
        EncodeAction::WriteEntryBegin { .. } | EncodeAction::WriteEntryBeginOneOf { .. } => {
            EncodeAck::EntryBegin
        }
        EncodeAction::WriteEntryEnd => EncodeAck::EntryEnd,
        EncodeAction::WriteEntry { .. } => EncodeAck::Entry,
        EncodeAction::WriteVariantTag { .. } => EncodeAck::VariantTag,
        EncodeAction::WriteEnumHead { .. } => EncodeAck::EnumHead,
        EncodeAction::WriteEnumEnd => EncodeAck::EnumEnd,
        EncodeAction::WriteFieldBegin { .. } => EncodeAck::FieldBegin,
        EncodeAction::WriteFieldEnd => EncodeAck::FieldEnd,
        EncodeAction::WriteField { .. } => EncodeAck::Field,
        EncodeAction::WriteValue { .. } => EncodeAck::Value,
        EncodeAction::Fail(_) | EncodeAction::Done => return None,
    })
}

/// 把 generator 驱动到 `Done` / `Fail`，收集动作（每动作后立即 ack）。
fn collect_actions_<'v, G: TrMessageEncoder<'v>>(mut generator_: G) -> Vec<EncodeAction<'v>> {
    let mut actions = Vec::new();
    loop {
        let action = generator_.next();
        let ack = ack_for_(&action);
        let terminal = matches!(action, EncodeAction::Done | EncodeAction::Fail(_));
        actions.push(action);
        if terminal {
            return actions;
        }
        if let Some(ack) = ack {
            generator_.ack(ack);
        }
    }
}

/// 便捷：默认配置下编码自身实现的类型。
fn encode_actions_<'v, T: TrEncode<T>>(value: &'v T) -> Vec<EncodeAction<'v>> {
    collect_actions_(value.encoder_with_ctx(config_()))
}

// ============================================================================
// typed 子机（模拟 derive 生成的静态协议）/ Typed machines for replay tests
// ============================================================================

/// 测试结构：`{ a: u32, b: String }`。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Point {
    a_: u32,
    b_: String,
}

/// struct 解码状态。
#[derive(Clone, Copy, PartialEq, Eq)]
enum PointState_ {
    Start_,
    Fields_,
    ValueA_,
    ValueB_,
    Done_,
}

/// 模拟 derive 的 struct 解码机：支持 Name/Tag/Index 字段 key、Any/Fixed 顺序、
/// Unknown/First/Last/Error 重复策略与 `SkipValue`（未知/重复字段跳过）。
struct PointDecoder_ {
    config_: MessageConfig,
    state_: PointState_,
    seen_: u8,
    last_: Option<usize>,
    a_: Option<u32>,
    b_: Option<String>,
    output_: Option<Point>,
}

impl PointDecoder_ {
    fn new_(config_: MessageConfig) -> Self {
        PointDecoder_ {
            config_,
            state_: PointState_::Start_,
            seen_: 0,
            last_: None,
            a_: None,
            b_: None,
            output_: None,
        }
    }

    /// 按 schema 把 `FieldKey` 映射为字段下标。
    fn field_index_(key: FieldKey<'_>) -> Option<usize> {
        match key {
            FieldKey::Name("a") | FieldKey::Tag(1) | FieldKey::Index(0) => Some(0usize),
            FieldKey::Name("b") | FieldKey::Tag(2) | FieldKey::Index(1) => Some(1usize),
            _ => None,
        }
    }
}

impl TrMessageDecoder for PointDecoder_ {
    type Output = Point;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: TagWidth::U16,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (PointState_::Start_, TokenEvent::StructBegin { .. }) => {
                self.state_ = PointState_::Fields_;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (PointState_::Fields_, TokenEvent::FieldKey(key)) => {
                let Some(index) = Self::field_index_(key) else {
                    return match self.config_.unknown {
                        UnknownPolicy::Skip => Ok(DecodeAction::SkipValue),
                        UnknownPolicy::Error => Err(TrMessageError::UnknownField),
                    };
                };
                if self.seen_ & (1u8 << index) != 0u8 {
                    match self.config_.duplicate {
                        DuplicatePolicy::Error => return Err(TrMessageError::DuplicateField),
                        DuplicatePolicy::First => return Ok(DecodeAction::SkipValue),
                        DuplicatePolicy::Last => {}
                    }
                }
                if self.config_.order == OrderPolicy::Fixed
                    && let Some(last) = self.last_
                    && index <= last
                {
                    return Err(TrMessageError::OrderViolation);
                }
                self.last_ = Some(index);
                self.seen_ |= 1u8 << index;
                match index {
                    0usize => {
                        self.state_ = PointState_::ValueA_;
                        Ok(DecodeAction::NeedValue {
                            kind: TokenKind::U32,
                        })
                    }
                    1usize => {
                        self.state_ = PointState_::ValueB_;
                        Ok(DecodeAction::NeedValue {
                            kind: TokenKind::String,
                        })
                    }
                    _ => Err(TrMessageError::UnexpectedToken),
                }
            }
            (PointState_::ValueA_, TokenEvent::Value { kind, value }) => {
                if kind != TokenKind::U32 {
                    return Err(TrMessageError::WrongType);
                }
                let ValueRef::U32(value) = value else {
                    return Err(TrMessageError::WrongType);
                };
                self.a_ = Some(value);
                self.state_ = PointState_::Fields_;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (PointState_::ValueB_, TokenEvent::Value { kind, value }) => {
                if kind != TokenKind::String {
                    return Err(TrMessageError::WrongType);
                }
                let ValueRef::String(text) = value else {
                    return Err(TrMessageError::WrongType);
                };
                self.b_ = Some(text.to_string());
                self.state_ = PointState_::Fields_;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (PointState_::Fields_, TokenEvent::StructEnd) => {
                let Some(a) = self.a_.take() else {
                    return Err(TrMessageError::MissingField);
                };
                let Some(b) = self.b_.take() else {
                    return Err(TrMessageError::MissingField);
                };
                self.output_ = Some(Point { a_: a, b_: b });
                self.state_ = PointState_::Done_;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.output_ {
            Some(point) => Ok(point),
            None => Err(self),
        }
    }
}

/// 字符串 key map 的解码机：`Vec<(String, u32)>`。
struct MapU32Decoder_ {
    state_: u8,
    key_: Option<String>,
    entries_: Vec<(String, u32)>,
    done_: bool,
}

impl MapU32Decoder_ {
    fn new_() -> Self {
        MapU32Decoder_ {
            state_: 0,
            key_: None,
            entries_: Vec::new(),
            done_: false,
        }
    }
}

impl TrMessageDecoder for MapU32Decoder_ {
    type Output = Vec<(String, u32)>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (0u8, TokenEvent::MapBegin { .. }) => {
                self.state_ = 1u8;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ElemKind::Value(TokenKind::String),
                })
            }
            (
                1u8,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.key_ = Some(text.to_string());
                self.state_ = 2u8;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U32,
                })
            }
            (
                2u8,
                TokenEvent::Value {
                    kind: TokenKind::U32,
                    value: ValueRef::U32(value),
                },
            ) => {
                let Some(key) = self.key_.take() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                self.entries_.push((key, value));
                self.state_ = 1u8;
                Ok(DecodeAction::NeedEntryOrEnd {
                    key: ElemKind::Value(TokenKind::String),
                })
            }
            (1u8, TokenEvent::MapEnd) => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.entries_)
        } else {
            Err(self)
        }
    }
}

/// `Vec<u32>` 的解码机（typed `Vec` 语义）。
struct VecU32Decoder_ {
    state_: u8,
    items_: Vec<u32>,
    done_: bool,
}

impl VecU32Decoder_ {
    fn new_() -> Self {
        VecU32Decoder_ {
            state_: 0,
            items_: Vec::new(),
            done_: false,
        }
    }
}

impl TrMessageDecoder for VecU32Decoder_ {
    type Output = Vec<u32>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (0u8, TokenEvent::SeqBegin { .. }) => {
                self.state_ = 1u8;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U32),
                    allow_null: false,
                })
            }
            (
                1u8,
                TokenEvent::Value {
                    kind: TokenKind::U32,
                    value: ValueRef::U32(value),
                },
            ) => {
                self.items_.push(value);
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U32),
                    allow_null: false,
                })
            }
            (1u8, TokenEvent::SeqEnd) => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.items_)
        } else {
            Err(self)
        }
    }
}

/// `Option<Vec<u32>>` 的容器型 Option 解码机（`NeedSeqBeginOrNull`）。
struct OptVecDecoder_ {
    state_: u8,
    items_: Vec<u32>,
    output_: Option<Option<Vec<u32>>>,
}

impl OptVecDecoder_ {
    fn new_() -> Self {
        OptVecDecoder_ {
            state_: 0,
            items_: Vec::new(),
            output_: None,
        }
    }
}

impl TrMessageDecoder for OptVecDecoder_ {
    type Output = Option<Vec<u32>>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBeginOrNull
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (0u8, TokenEvent::Null) => {
                self.output_ = Some(None);
                Ok(DecodeAction::Done)
            }
            (0u8, TokenEvent::SeqBegin { .. }) => {
                self.state_ = 1u8;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U32),
                    allow_null: false,
                })
            }
            (
                1u8,
                TokenEvent::Value {
                    kind: TokenKind::U32,
                    value: ValueRef::U32(value),
                },
            ) => {
                self.items_.push(value);
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U32),
                    allow_null: false,
                })
            }
            (1u8, TokenEvent::SeqEnd) => {
                self.output_ = Some(Some(self.items_.clone()));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.output_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 测试 enum：`Unit` / `Num(u32)` / `Pair(u32, String)`。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Shape {
    Unit,
    Num(u32),
    Pair(u32, String),
}

/// 模拟 derive 的 enum 解码机（Array2 / Map1 均适用）。
struct ShapeDecoder_ {
    state_: u8,
    variant_: Option<u8>,
    pair_first_: Option<u32>,
    pair_items_: usize,
    output_: Option<Shape>,
}

impl ShapeDecoder_ {
    fn new_() -> Self {
        ShapeDecoder_ {
            state_: 0,
            variant_: None,
            pair_first_: None,
            pair_items_: 0,
            output_: None,
        }
    }
}

impl TrMessageDecoder for ShapeDecoder_ {
    type Output = Shape;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedEnumHead
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (0u8, TokenEvent::EnumBegin { .. }) => {
                self.state_ = 1u8;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: TagWidth::U16,
                })
            }
            (1u8, TokenEvent::VariantName("Unit")) | (1u8, TokenEvent::VariantTag(0)) => {
                self.variant_ = Some(0u8);
                self.state_ = 2u8;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::Unit,
                })
            }
            (1u8, TokenEvent::VariantName("Num")) | (1u8, TokenEvent::VariantTag(1)) => {
                self.variant_ = Some(1u8);
                self.state_ = 2u8;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U32,
                })
            }
            (1u8, TokenEvent::VariantName("Pair")) | (1u8, TokenEvent::VariantTag(2)) => {
                self.variant_ = Some(2u8);
                self.state_ = 3u8;
                Ok(DecodeAction::NeedSeqBegin)
            }
            (1u8, _) => Err(TrMessageError::UnknownVariant),
            (
                2u8,
                TokenEvent::Value {
                    kind: TokenKind::Unit,
                    value: ValueRef::Null,
                },
            ) if self.variant_ == Some(0u8) => {
                self.output_ = Some(Shape::Unit);
                self.state_ = 5u8;
                Ok(DecodeAction::NeedEnumEnd)
            }
            (
                2u8,
                TokenEvent::Value {
                    kind: TokenKind::U32,
                    value: ValueRef::U32(value),
                },
            ) if self.variant_ == Some(1u8) => {
                self.output_ = Some(Shape::Num(value));
                self.state_ = 5u8;
                Ok(DecodeAction::NeedEnumEnd)
            }
            (3u8, TokenEvent::SeqBegin { .. }) => {
                self.state_ = 4u8;
                self.pair_items_ = 0usize;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U32),
                    allow_null: false,
                })
            }
            (
                4u8,
                TokenEvent::Value {
                    kind: TokenKind::U32,
                    value: ValueRef::U32(value),
                },
            ) if self.pair_items_ == 0usize => {
                self.pair_first_ = Some(value);
                self.pair_items_ = 1usize;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::String),
                    allow_null: false,
                })
            }
            (
                4u8,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) if self.pair_items_ == 1usize => {
                let Some(first) = self.pair_first_.take() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                self.output_ = Some(Shape::Pair(first, text.to_string()));
                self.state_ = 4u8;
                Ok(DecodeAction::NeedSeqEnd)
            }
            (4u8, TokenEvent::SeqEnd) => {
                self.state_ = 5u8;
                Ok(DecodeAction::NeedEnumEnd)
            }
            (5u8, TokenEvent::EnumEnd) => Ok(DecodeAction::Done),
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.output_ {
            Some(shape) => Ok(shape),
            None => Err(self),
        }
    }
}

/// 标量探测解码机：请求 `NeedValue{kind}` 或 `NeedValueOneOf{mask}`，记录收到的
/// `(kind, value)` 以便断言重放收敛结果。
#[derive(Clone, Debug, PartialEq)]
enum ProbeOut_ {
    Null,
    Bool(bool),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    F32(f32),
    F64(f64),
    Char(char),
    String(String),
    Bytes(Vec<u8>),
}

/// 探测请求类型。
enum ProbeRequest_ {
    Kind_(TokenKind),
    OneOf_(TokenKindMask),
}

/// 标量探测解码机。
struct ProbeDecoder_ {
    request_: ProbeRequest_,
    got_: Option<(TokenKind, ProbeOut_)>,
}

impl ProbeDecoder_ {
    fn kind_(kind_: TokenKind) -> Self {
        ProbeDecoder_ {
            request_: ProbeRequest_::Kind_(kind_),
            got_: None,
        }
    }

    fn one_of_(kinds_: TokenKindMask) -> Self {
        ProbeDecoder_ {
            request_: ProbeRequest_::OneOf_(kinds_),
            got_: None,
        }
    }
}

impl TrMessageDecoder for ProbeDecoder_ {
    type Output = (TokenKind, ProbeOut_);

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        match self.request_ {
            ProbeRequest_::Kind_(kind_) => DecodeAction::NeedValue { kind: kind_ },
            ProbeRequest_::OneOf_(kinds_) => DecodeAction::NeedValueOneOf { kinds: kinds_ },
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value { kind, value } => {
                self.got_ = Some((kind, probe_out_(value)));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 把借用的 `ValueRef` 复制成可断言的所有权快照。
fn probe_out_(value: ValueRef<'_>) -> ProbeOut_ {
    match value {
        ValueRef::Null => ProbeOut_::Null,
        ValueRef::Bool(v) => ProbeOut_::Bool(v),
        ValueRef::U8(v) => ProbeOut_::U8(v),
        ValueRef::U16(v) => ProbeOut_::U16(v),
        ValueRef::U32(v) => ProbeOut_::U32(v),
        ValueRef::U64(v) => ProbeOut_::U64(v),
        ValueRef::U128(v) => ProbeOut_::U128(v),
        ValueRef::I8(v) => ProbeOut_::I8(v),
        ValueRef::I16(v) => ProbeOut_::I16(v),
        ValueRef::I32(v) => ProbeOut_::I32(v),
        ValueRef::I64(v) => ProbeOut_::I64(v),
        ValueRef::I128(v) => ProbeOut_::I128(v),
        ValueRef::F32(v) => ProbeOut_::F32(v),
        ValueRef::F64(v) => ProbeOut_::F64(v),
        ValueRef::Char(v) => ProbeOut_::Char(v),
        ValueRef::String(text) => ProbeOut_::String(text.to_string()),
        ValueRef::Bytes(data) => ProbeOut_::Bytes(data.to_vec()),
    }
}

/// 记录并重放 `Value` 作为 struct 字段的混用解码机（typed 父机转发动态子机动作）。
struct MixedValueStruct;

/// 混用解码机（`Value` 字段）。
struct MixedValueDecoder_<D> {
    child_: Option<D>,
    value_: Option<Value<Global>>,
    state_: u8,
}

impl<D: TrMessageDecoder<Output = Value<Global>>> TrMessageDecoder for MixedValueDecoder_<D> {
    type Output = Value<Global>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: TagWidth::U16,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match self.state_ {
            0u8 => match event {
                TokenEvent::StructBegin { .. } => {
                    self.state_ = 1u8;
                    Ok(DecodeAction::NeedFieldOrEnd)
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            1u8 => match event {
                TokenEvent::FieldKey(FieldKey::Name("v")) => {
                    let Some(child) = self.child_.as_ref() else {
                        return Err(TrMessageError::UnexpectedToken);
                    };
                    self.state_ = 2u8;
                    Ok(child.start())
                }
                TokenEvent::StructEnd => {
                    if self.value_.is_none() {
                        return Err(TrMessageError::MissingField);
                    }
                    self.state_ = 3u8;
                    Ok(DecodeAction::Done)
                }
                _ => Err(TrMessageError::UnknownField),
            },
            2u8 => {
                let Some(child) = self.child_.as_mut() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    return Ok(action);
                }
                let Some(child) = self.child_.take() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                let value = child
                    .finish()
                    .map_err(|_| TrMessageError::UnexpectedToken)?;
                self.value_ = Some(value);
                self.state_ = 1u8;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.value_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

impl TrDecode<Value<Global>> for MixedValueStruct {
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Value<Global>>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        let child = Value::<Global>::decoder_with_ctx(
            DecodeCtx::<Global, DefaultProvider>::default_alloc(ctx.message_config())
                .with_dynamic_budget(ctx.dynamic_budget()),
        );
        MixedValueDecoder_ {
            child_: Some(child),
            value_: None,
            state_: 0u8,
        }
    }
}

/// 模拟 derive 的 `Vec<Value>` 解码机：typed Seq 帧 + 动态子机混用。
struct VecValueDecoder_<D, F> {
    factory_: F,
    child_: Option<D>,
    items_: Vec<Value<Global>>,
    state_: u8,
    fresh_: bool,
    done_: bool,
}

impl<D, F> VecValueDecoder_<D, F>
where
    D: TrMessageDecoder<Output = Value<Global>>,
    F: FnMut() -> D,
{
    fn new_(factory_: F) -> Self {
        VecValueDecoder_ {
            factory_,
            child_: None,
            items_: Vec::new(),
            state_: 0u8,
            fresh_: false,
            done_: false,
        }
    }
}

impl<D, F> TrMessageDecoder for VecValueDecoder_<D, F>
where
    D: TrMessageDecoder<Output = Value<Global>>,
    F: FnMut() -> D,
{
    type Output = Vec<Value<Global>>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match self.state_ {
            0u8 => match event {
                TokenEvent::SeqBegin { .. } => {
                    let child = (self.factory_)();
                    let action = child.start();
                    self.child_ = Some(child);
                    self.state_ = 1u8;
                    self.fresh_ = true;
                    Ok(action)
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            1u8 => {
                // 只有「刚创建新元素子机、尚未进入其嵌套容器」时，`SeqEnd` 才属于
                // 外层序列；否则它是嵌套容器元素的结束事件，需转发给子机。
                if self.fresh_ && matches!(event, TokenEvent::SeqEnd) {
                    self.child_ = None;
                    self.state_ = 2u8;
                    self.done_ = true;
                    return Ok(DecodeAction::Done);
                }
                let Some(child) = self.child_.as_mut() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                let action = child.on_event(event)?;
                if action != DecodeAction::Done {
                    self.fresh_ = false;
                    return Ok(action);
                }
                let Some(child) = self.child_.take() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                let value = child
                    .finish()
                    .map_err(|_| TrMessageError::UnexpectedToken)?;
                self.items_.push(value);
                // 新元素子机（typed 父机总是把子机 `start()` 动作原样转发）。
                let child = (self.factory_)();
                let action = child.start();
                self.child_ = Some(child);
                self.fresh_ = true;
                Ok(action)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.items_)
        } else {
            Err(self)
        }
    }
}

/// 模拟 tuple 解码机：固定 arity 的序列（用于 `SeqBegin count` 与多余节点）。
struct TupleOneDecoder_ {
    got_: Option<u32>,
    done_: bool,
}

impl TupleOneDecoder_ {
    fn new_() -> Self {
        TupleOneDecoder_ {
            got_: None,
            done_: false,
        }
    }
}

impl TrMessageDecoder for TupleOneDecoder_ {
    type Output = u32;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.got_, event) {
            (None, TokenEvent::SeqBegin { count }) => {
                if let Some(count) = count
                    && count != 1usize
                {
                    return Err(TrMessageError::CountMismatch);
                }
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U32),
                    allow_null: false,
                })
            }
            (
                None,
                TokenEvent::Value {
                    kind: TokenKind::U32,
                    value: ValueRef::U32(value),
                },
            ) => {
                self.got_ = Some(value);
                Ok(DecodeAction::NeedSeqEnd)
            }
            (Some(_), TokenEvent::SeqEnd) => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match (self.got_, self.done_) {
            (Some(value), true) => Ok(value),
            _ => Err(self),
        }
    }
}

/// 解码一个值后立即返回 `Done`（用于验证 seq 未消费完的多余节点检测）。
struct OneElemThenDoneDecoder_ {
    got_: Option<u32>,
}

impl OneElemThenDoneDecoder_ {
    fn new_() -> Self {
        OneElemThenDoneDecoder_ { got_: None }
    }
}

impl TrMessageDecoder for OneElemThenDoneDecoder_ {
    type Output = u32;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::SeqBegin { .. } => Ok(DecodeAction::NeedElemOrEnd {
                elem: ElemKind::Value(TokenKind::U32),
                allow_null: false,
            }),
            TokenEvent::Value {
                kind: TokenKind::U32,
                value: ValueRef::U32(value),
            } => {
                self.got_ = Some(value);
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 连续请求两个值的解码机（用于验证记录节点不足）。
struct TwoValuesDecoder_ {
    first_: Option<u32>,
    second_: Option<u32>,
}

impl TwoValuesDecoder_ {
    fn new_() -> Self {
        TwoValuesDecoder_ {
            first_: None,
            second_: None,
        }
    }
}

impl TrMessageDecoder for TwoValuesDecoder_ {
    type Output = (u32, u32);

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U32,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U32,
                value: ValueRef::U32(value),
            } => {
                if self.first_.is_none() {
                    self.first_ = Some(value);
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U32,
                    })
                } else if self.second_.is_none() {
                    self.second_ = Some(value);
                    Ok(DecodeAction::Done)
                } else {
                    Err(TrMessageError::UnexpectedToken)
                }
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match (self.first_, self.second_) {
            (Some(first), Some(second)) => Ok((first, second)),
            _ => Err(self),
        }
    }
}

// ============================================================================
// 适配器测试用类型 / Test-local adapter types
// ============================================================================

/// 把布尔值映射为 `u32` 的适配器（用于让 `PickFirst` 的某个候选失败）。
struct AsBoolU32;

/// `AsBoolU32` 的解码机。
struct AsBoolU32Decoder_ {
    got_: Option<u32>,
}

impl TrMessageDecoder for AsBoolU32Decoder_ {
    type Output = u32;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::Bool,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::Bool,
                value: ValueRef::Bool(value),
            } => {
                self.got_ = Some(if value { 1u32 } else { 0u32 });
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

impl TrDecode<u32> for AsBoolU32 {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = u32>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        AsBoolU32Decoder_ { got_: None }
    }
}

impl<Outer: core::alloc::Allocator> AdapterDecode<Outer, u32> for AsBoolU32 {
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        DecodeCtx::<Global, DefaultProvider>::default_alloc(parent.message_config())
            .with_dynamic_budget(parent.dynamic_budget())
    }
}

impl TrEncode<u32> for AsBoolU32 {
    fn encoder_with_ctx<'v, C>(value: &'v u32, ctx: C) -> impl TrMessageEncoder<'v, Value = u32>
    where
        C: TrEncodeCtx,
        u32: 'v,
    {
        AsBoolU32Encoder_ {
            value_: *value,
            done_: false,
            marker_: core::marker::PhantomData,
            _ctx: ctx.message_config(),
        }
    }
}

/// `AsBoolU32` 的编码器。
struct AsBoolU32Encoder_ {
    value_: u32,
    done_: bool,
    marker_: core::marker::PhantomData<u32>,
    _ctx: MessageConfig,
}

impl<'v> TrMessageEncoder<'v> for AsBoolU32Encoder_ {
    type Value = u32;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            return EncodeAction::Done;
        }
        EncodeAction::WriteValue {
            kind: TokenKind::Bool,
            value: EncodeValue::Bool(self.value_ != 0u32),
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if ack == EncodeAck::Value {
            self.done_ = true;
        }
    }
}

/// 带缺省初值 `9` 的 `u32` 适配器（用于 `DefaultOnError`/`PickFirst`/`OneOrMany`
/// 的 `initial_value` 转发）。
struct WithInitialU32;

/// `WithInitialU32` 的解码机：只接受 `U32` 值。
struct WithInitialU32Decoder_ {
    got_: Option<u32>,
}

impl TrMessageDecoder for WithInitialU32Decoder_ {
    type Output = u32;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U32,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U32,
                value: ValueRef::U32(value),
            } => {
                self.got_ = Some(value);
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

impl TrDecode<u32> for WithInitialU32 {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = u32>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        WithInitialU32Decoder_ { got_: None }
    }

    fn initial_value<C>(_ctx: &C) -> Option<u32>
    where
        C: TrDecodeCtx<Alloc = Global>,
    {
        Some(9u32)
    }
}

impl<Outer: core::alloc::Allocator> AdapterDecode<Outer, u32> for WithInitialU32 {
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        DecodeCtx::<Global, DefaultProvider>::default_alloc(parent.message_config())
            .with_dynamic_budget(parent.dynamic_budget())
    }
}

impl TrEncode<u32> for WithInitialU32 {
    fn encoder_with_ctx<'v, C>(value: &'v u32, ctx: C) -> impl TrMessageEncoder<'v, Value = u32>
    where
        C: TrEncodeCtx,
        u32: 'v,
    {
        let _ = ctx.message_config();
        AsBoolU32Encoder_ {
            value_: *value,
            done_: false,
            marker_: core::marker::PhantomData,
            _ctx: config_(),
        }
    }
}

/// 扩展值示例：端口号，wire 降级为 `U16`。
struct PortExt(u16);

impl Extension for PortExt {
    const NAME: &'static str = "port";

    fn fallback<A: core::alloc::Allocator + Clone>(&self, _alloc: A) -> Value<A> {
        Value::U16(self.0)
    }
}

/// 另一扩展类型（用于断言 downcast 类型不匹配）。
struct OtherExt;

impl Extension for OtherExt {
    const NAME: &'static str = "other";

    fn fallback<A: core::alloc::Allocator + Clone>(&self, _alloc: A) -> Value<A> {
        Value::Bool(true)
    }
}

// ============================================================================
// 测试 / Tests
// ============================================================================

/// 从 `Value` 构造无 span 记录值。
fn rec_(value: &Value<Global>) -> Recording<Global> {
    Recording::from_value(value)
}

/// 取错误的附件（无附件时返回空附件）。
fn attachment_of_(error: TrMessageError) -> ErrorAttachment {
    error.attachment().cloned().unwrap_or_default()
}

/// 取错误的路径文本（无路径时返回 `None`）。
fn path_of_(error: TrMessageError) -> Option<String> {
    let attachment = error.attachment()?;
    if attachment.path().is_empty() {
        None
    } else {
        Some(attachment.path().to_string())
    }
}

/// 取错误的偏移。
fn offset_of_(error: TrMessageError) -> Option<usize> {
    error
        .attachment()
        .and_then(|attachment| attachment.offset())
}

/// 拒绝任何 `SourceSpan` 的 typed 叶子解码机（验证 typed 重放不发 SourceSpan）。
struct NoSpanU32Decoder_ {
    got_: Option<u32>,
}

impl NoSpanU32Decoder_ {
    fn new_() -> Self {
        NoSpanU32Decoder_ { got_: None }
    }
}

impl TrMessageDecoder for NoSpanU32Decoder_ {
    type Output = u32;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U32,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U32,
                value: ValueRef::U32(value),
            } => {
                self.got_ = Some(value);
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 测试局部 `DecodeAny` 标记实现可被静态断言。
/// Test that a local `DecodeAny` marker implementation can be asserted statically.
///
/// - 手段 / Method: 为测试局部配置类型实现空的 `DecodeAny`。
/// - 判定 / Verdict: `assert_decode_any_` 编译通过。
#[test]
fn decode_any_marker_() {
    struct LocalConfig;
    impl abs_denco::dynamic::DecodeAny for LocalConfig {}

    fn assert_decode_any_<T: abs_denco::dynamic::DecodeAny>() {}
    assert_decode_any_::<LocalConfig>();
}

/// 测试 `SourceSpan` 的构造与长度辅助。
/// Test `SourceSpan` construction and length helpers.
///
/// - 手段 / Method: 构造 span 并读取 `start` / `end` / `len` / `is_empty`。
/// - 判定 / Verdict: 字段与长度符合 `[start, end)` 语义。
#[test]
fn source_span_helpers_() {
    let span = SourceSpan::new(3usize, 8usize);
    assert_eq!(span.start, 3usize);
    assert_eq!(span.end, 8usize);
    assert_eq!(span.len(), 5usize);
    assert!(!span.is_empty());
    assert!(SourceSpan::new(4usize, 4usize).is_empty());
    assert_eq!(SourceSpan::default(), SourceSpan::new(0usize, 0usize));
}

/// 测试 `Value<A>` 动态解码与 wire 语义树逐节点一致（含嵌套容器与保序 map）。
/// Test that dynamic `Value<A>` decoding matches the wire semantic tree.
///
/// - 手段 / Method: 构造含各标量、字符串、字节、嵌套序列与 map 的 `Value`，转成
///   wire 后用 `Value` 解码器驱动。
/// - 判定 / Verdict: 解码结果与期望 `Value` 精确相等（保序、保留完整 kind）。
#[test]
fn value_decode_matches_wire_tree_() {
    let expected = Value::Map(vec![
        (Value::String(string_in("null", Global)), Value::Null),
        (Value::String(string_in("bool", Global)), Value::Bool(true)),
        (Value::String(string_in("u8", Global)), Value::U8(7)),
        (Value::String(string_in("u16", Global)), Value::U16(300)),
        (Value::String(string_in("u32", Global)), Value::U32(70_000)),
        (
            Value::String(string_in("u64", Global)),
            Value::U64(5_000_000_000),
        ),
        (
            Value::String(string_in("u128", Global)),
            Value::U128(u128::MAX),
        ),
        (Value::String(string_in("i8", Global)), Value::I8(-7)),
        (Value::String(string_in("i16", Global)), Value::I16(-300)),
        (Value::String(string_in("i32", Global)), Value::I32(-70_000)),
        (
            Value::String(string_in("i64", Global)),
            Value::I64(-5_000_000_000),
        ),
        (
            Value::String(string_in("i128", Global)),
            Value::I128(i128::MIN),
        ),
        (Value::String(string_in("f32", Global)), Value::F32(1.5)),
        (Value::String(string_in("f64", Global)), Value::F64(2.25)),
        (Value::String(string_in("char", Global)), Value::Char('中')),
        (
            Value::String(string_in("str", Global)),
            Value::String(string_in("text", Global)),
        ),
        (
            Value::String(string_in("bytes", Global)),
            Value::Bytes(bytes_in(&[1u8, 2u8, 3u8], Global)),
        ),
        (
            Value::String(string_in("seq", Global)),
            Value::Seq(vec![
                Value::U32(1),
                Value::Map(vec![(
                    Value::String(string_in("inner", Global)),
                    Value::Bool(false),
                )]),
            ]),
        ),
    ]);
    let wire = wire_of_value_(&expected);
    let decoder = Value::<Global>::decoder_with_ctx(DecodeCtx::value(config_(), Global));
    let value = drive_wire_(decoder, &wire).expect("动态解码应成功");
    assert_eq!(value, expected);
}

/// 测试 `Value` 解码按 `DuplicatePolicy` 处理重复 map key（Error / First / Last）。
/// Test that `Value` decoding applies `DuplicatePolicy` to duplicate map keys.
///
/// - 手段 / Method: 对含重复 `"a"` 的 wire map 分别以 Error / First / Last 配置驱动。
/// - 判定 / Verdict: Error 报 `DuplicateField`；First 保留首次值；Last 保留首次位置
///   但取最后一次的值。
#[test]
fn value_decode_duplicate_policies_() {
    let wire = Wire::Map(vec![
        (wstr_("a"), Wire::U32(1)),
        (wstr_("a"), Wire::U32(2)),
        (wstr_("b"), Wire::U32(3)),
    ]);
    let error = drive_wire_(
        Value::<Global>::decoder_with_ctx(DecodeCtx::value(
            config_dup_(DuplicatePolicy::Error),
            Global,
        )),
        &wire,
    )
    .expect_err("Error 策略应拒绝重复 key");
    assert_eq!(error, TrMessageError::DuplicateField);
    assert!(error.attachment().is_none());

    let first = drive_wire_(
        Value::<Global>::decoder_with_ctx(DecodeCtx::value(
            config_dup_(DuplicatePolicy::First),
            Global,
        )),
        &wire,
    )
    .expect("First 策略应成功");
    assert_eq!(
        first,
        Value::Map(vec![
            (Value::String(string_in("a", Global)), Value::U32(1)),
            (Value::String(string_in("b", Global)), Value::U32(3)),
        ])
    );

    let last = drive_wire_(
        Value::<Global>::decoder_with_ctx(DecodeCtx::value(
            config_dup_(DuplicatePolicy::Last),
            Global,
        )),
        &wire,
    )
    .expect("Last 策略应成功");
    assert_eq!(
        last,
        Value::Map(vec![
            (Value::String(string_in("a", Global)), Value::U32(2)),
            (Value::String(string_in("b", Global)), Value::U32(3)),
        ])
    );
}

/// 测试 `Value` 访问器与 `Value::Extension` 的 fallback 编码。
/// Test `Value` accessors and fallback encoding of `Value::Extension`.
///
/// - 手段 / Method: 构造 map / seq / 标量 `Value`，读取 `get` / `as_*` / `into_*`；
///   对扩展值驱动编码器收集动作。
/// - 判定 / Verdict: 访问器返回预期值；扩展值编码为 fallback 的 `WriteValue`。
#[test]
fn value_helpers_and_extension_encode_() {
    let map = Value::Map(vec![
        (
            Value::String(string_in("s", Global)),
            Value::string("hi", Global),
        ),
        (Value::String(string_in("n", Global)), Value::U32(7)),
        (Value::String(string_in("b", Global)), Value::Bool(true)),
        (Value::String(string_in("f", Global)), Value::F32(1.5)),
    ]);
    assert_eq!(map.get("s").and_then(Value::as_str), Some("hi"));
    assert_eq!(map.get("n").and_then(Value::as_u64), Some(7u64));
    assert_eq!(map.get("n").and_then(Value::as_i64), Some(7i64));
    assert_eq!(map.get("b").and_then(Value::as_bool), Some(true));
    assert_eq!(map.get("f").and_then(Value::as_f64), Some(1.5f64));
    assert!(map.get("missing").is_none());
    assert!(map.get_value(&Value::U32(7)).is_none());

    let seq = Value::Seq(vec![Value::U8(1), Value::U8(2)]);
    assert_eq!(seq.as_seq().map(|items| items.len()), Some(2usize));
    assert_eq!(seq.get_index(1usize), Some(&Value::U8(2)));
    assert_eq!(seq.into_seq().map(|items| items.len()), Some(2usize));

    let bytes = Value::bytes(&[9u8, 8u8], Global);
    assert_eq!(bytes.as_bytes(), Some(&[9u8, 8u8][..]));

    let ext = Value::Extension(ExtensionValue::new(
        PortExt(8080),
        Value::<Global>::U16(8080),
    ));
    let actions = encode_actions_(&ext);
    assert_eq!(
        actions,
        vec![
            EncodeAction::WriteValue {
                kind: TokenKind::U16,
                value: EncodeValue::U16(8080),
            },
            EncodeAction::Done,
        ]
    );
}

/// 测试 `ExtensionValue` 的名称/类型身份/downcast/fallback/相等性。
/// Test `ExtensionValue` name/type id/downcast/fallback/equality.
///
/// - 手段 / Method: 用 `PortExt` 构造扩展原子并读取各访问器，再与同值/异值比较。
/// - 判定 / Verdict: downcast 命中类型返回载荷，异类型返回 None；名称/TypeId/fallback
///   正确；相等性按名称/TypeId/fallback 比较。
#[test]
fn extension_value_downcast_and_fallback_() {
    let value = ExtensionValue::new(PortExt(443), Value::<Global>::U16(443));
    assert_eq!(value.name(), "port");
    assert_eq!(value.type_id(), core::any::TypeId::of::<PortExt>());
    assert_eq!(
        value.downcast_ref::<PortExt>().map(|port| port.0),
        Some(443)
    );
    assert!(value.downcast_ref::<OtherExt>().is_none());
    assert!(value.downcast_ref::<u16>().is_none());
    assert_eq!(value.fallback(), &Value::U16(443));
    assert_eq!(value.clone(), value);
    assert_eq!(
        value,
        ExtensionValue::new(PortExt(80), Value::<Global>::U16(443)),
        "PartialEq 只比较名称/TypeId/fallback，不比较载荷内容"
    );
    let other = ExtensionValue::new(OtherExt, Value::<Global>::Bool(true));
    assert_ne!(value, other);
    assert_eq!(other.name(), "other");
    assert_eq!(value.into_fallback(), Value::<Global>::U16(443));
}

/// 测试 `Recording` 捕获记录源位置 span、保序 map 与 `Value` 互转。
/// Test `Recording` capture spans, ordered maps and `Value` conversions.
///
/// - 手段 / Method: 用动态 wire 驱动 `Recording` 解码器捕获
///   `[U64(1), {"k": true}]`，检查根/元素/子 map/key/value 的 span；再 `to_value_in`
///   与 `from_value` 互转并与原 wire 语义值比较。
/// - 判定 / Verdict: span 等于伪偏移计算值（根 [0,7)、元素 [1,2) 与 [2,6) 等）；
///   `to_value_in` 还原语义值；带 span 与无 span 的记录值 `PartialEq` 相等。
#[test]
fn recording_capture_spans_and_value_roundtrip_() {
    let wire = Wire::Seq(vec![
        Wire::U64(1),
        Wire::Map(vec![(wstr_("k"), Wire::Bool(true))]),
    ]);
    let decoder = <Recording<Global> as TrDecode<Recording<Global>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global),
    );
    let recording = drive_wire_(decoder, &wire).expect("捕获应成功");
    match recording.root() {
        RecordingNode::Seq { items, span } => {
            assert_eq!(*span, Some(SourceSpan::new(0usize, 7usize)));
            assert_eq!(items.len(), 2usize);
            assert_eq!(items[0usize].span(), Some(SourceSpan::new(1usize, 2usize)));
            assert_eq!(items[1usize].span(), Some(SourceSpan::new(2usize, 6usize)));
            match &items[1usize] {
                RecordingNode::Map { entries, .. } => {
                    assert_eq!(entries.len(), 1usize);
                    assert_eq!(
                        entries[0usize].0.span(),
                        Some(SourceSpan::new(3usize, 4usize))
                    );
                    assert_eq!(
                        entries[0usize].1.span(),
                        Some(SourceSpan::new(4usize, 5usize))
                    );
                }
                other => panic!("应为 map 节点：{other:?}"),
            }
        }
        other => panic!("应为序列节点：{other:?}"),
    }
    let expected = Value::Seq(vec![
        Value::U64(1),
        Value::Map(vec![(
            Value::String(string_in("k", Global)),
            Value::Bool(true),
        )]),
    ]);
    assert_eq!(recording.to_value_in(Global), expected);
    let spanless = rec_(&expected);
    assert!(spanless.root().span().is_none());
    assert_eq!(recording, spanless, "PartialEq 忽略 span");
    assert_eq!(recording.to_value_in(Global), recording.to_value());
}

/// 测试 `Recording` 解码原样保留重复 map key（不受 `DuplicatePolicy` 影响）。
/// Test that `Recording` decoding preserves duplicate map keys regardless of policy.
///
/// - 手段 / Method: 在 `DuplicatePolicy::Error` 配置下用动态 wire 驱动 `Recording`
///   解码器捕获含重复 `"a"` 的 map。
/// - 判定 / Verdict: 捕获成功，记录树有 2 个 entry，保留原始顺序。
#[test]
fn recording_keeps_duplicate_keys_() {
    let wire = Wire::Map(vec![(wstr_("a"), Wire::U32(1)), (wstr_("a"), Wire::U32(2))]);
    let decoder = <Recording<Global> as TrDecode<Recording<Global>>>::decoder_with_ctx(
        DecodeCtx::value(config_dup_(DuplicatePolicy::Error), Global),
    );
    let recording = drive_wire_(decoder, &wire).expect("Recording 应原样保留重复 key");
    match recording.root() {
        RecordingNode::Map { entries, .. } => {
            assert_eq!(entries.len(), 2usize);
            assert_eq!(
                recording.to_value_in(Global),
                Value::Map(vec![
                    (Value::String(string_in("a", Global)), Value::U32(1)),
                    (Value::String(string_in("a", Global)), Value::U32(2)),
                ])
            );
        }
        other => panic!("应为 map 节点：{other:?}"),
    }
}

/// 测试 `Recording` 捕获遵循 `DynamicBudget`，超限返回 `LimitExceeded("buffer")`。
/// Test that `Recording` capture enforces `DynamicBudget` and reports `LimitExceeded`.
///
/// - 手段 / Method: 把预算设为 8 字节后捕获一个 `U64`（估算开销 16 字节）。
/// - 判定 / Verdict: 返回 `TrMessageError::limit_exceeded("buffer")`。
#[test]
fn recording_decode_budget_() {
    let wire = Wire::U64(1);
    let decoder = <Recording<Global> as TrDecode<Recording<Global>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(8usize)),
    );
    let error = drive_wire_(decoder, &wire).expect_err("小预算应拒绝捕获");
    assert_eq!(error, TrMessageError::limit_exceeded("buffer"));

    // 预算足够时成功。
    let decoder = <Recording<Global> as TrDecode<Recording<Global>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(64usize)),
    );
    let recording = drive_wire_(decoder, &wire).expect("预算足够应成功");
    assert_eq!(recording.to_value_in(Global), Value::U64(1));
}

/// 测试 `Recording` 编码动作序列（含重复 key 与扩展值 fallback）。
/// Test `Recording` encode action sequence including duplicate keys and extension fallback.
///
/// - 手段 / Method: 由 `Value::Map`（重复 key）与扩展值构造 `Recording` 并收集动作。
/// - 判定 / Verdict: 产生 `WriteMapBegin` → 两次 entry → `WriteMapEnd`；扩展值写 fallback。
#[test]
fn recording_encode_actions_() {
    let value = Value::Map(vec![
        (Value::String(string_in("a", Global)), Value::U32(1)),
        (Value::String(string_in("a", Global)), Value::U32(2)),
    ]);
    let recording = rec_(&value);
    let actions = encode_actions_(&recording);
    assert_eq!(
        actions,
        vec![
            EncodeAction::WriteMapBegin { count: 2usize },
            EncodeAction::WriteEntryBegin {
                kind: TokenKind::String,
                value: EncodeValue::String("a"),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(1),
            },
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteEntryBegin {
                kind: TokenKind::String,
                value: EncodeValue::String("a"),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(2),
            },
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteMapEnd,
            EncodeAction::Done,
        ]
    );

    let ext = Value::Extension(ExtensionValue::new(PortExt(80), Value::U16(80)));
    let recording = rec_(&ext);
    assert_eq!(
        encode_actions_(&recording),
        vec![
            EncodeAction::WriteValue {
                kind: TokenKind::U16,
                value: EncodeValue::U16(80),
            },
            EncodeAction::Done,
        ]
    );
}

/// 用 `NeedValue{kind}` 探测重放后的 `(kind, value)`。
fn replay_probe_kind_(
    value: &Value<Global>,
    kind: TokenKind,
) -> Result<(TokenKind, ProbeOut_), TrMessageError> {
    replay_into(ProbeDecoder_::kind_(kind), &rec_(value))
}

/// 用 `NeedValueOneOf{mask}` 探测重放后的 `(kind, value)`。
fn replay_probe_one_of_(
    value: &Value<Global>,
    mask: TokenKindMask,
) -> Result<(TokenKind, ProbeOut_), TrMessageError> {
    replay_into(ProbeDecoder_::one_of_(mask), &rec_(value))
}

/// 测试 struct（map 布局）重放：Any 顺序、未知字段 Skip 与未知字段 Error 的原偏移。
/// Test struct replay (map layout): Any order, unknown-field Skip and Error offsets.
///
/// - 手段 / Method: 把含未知字段的记录重放给 `PointDecoder_`（Skip / Error 配置）；
///   为 Error 情况给未知字段 key 节点设 span `[5, 9)`。
/// - 判定 / Verdict: Skip 跳过未知子树并成功得到 `Point`；Error 返回 `UnknownField`
///   且附件偏移等于未知 key 的起始偏移 5。
#[test]
fn replay_struct_any_unknown_skip_and_offset_() {
    let recording = rec_(&Value::Map(vec![
        (Value::String(string_in("a", Global)), Value::U32(1)),
        (
            Value::String(string_in("zzz", Global)),
            Value::Seq(vec![Value::U32(9), Value::Bool(true)]),
        ),
        (
            Value::String(string_in("b", Global)),
            Value::String(string_in("ok", Global)),
        ),
    ]));
    let point: Point = replay_into(
        PointDecoder_::new_(config_unknown_(UnknownPolicy::Skip)),
        &recording,
    )
    .expect("未知字段应被 SkipValue 跳过");
    assert_eq!(
        point,
        Point {
            a_: 1u32,
            b_: "ok".to_string(),
        }
    );

    let recording = Recording::<Global>::new(RecordingNode::Map {
        entries: vec![(
            RecordingNode::String {
                value: string_in("zzz", Global),
                span: Some(SourceSpan::new(5usize, 9usize)),
            },
            RecordingNode::U32 {
                value: 0u32,
                span: Some(SourceSpan::new(10usize, 11usize)),
            },
        )],
        span: Some(SourceSpan::new(0usize, 20usize)),
    });
    let error = replay_into::<Point, _, _>(
        PointDecoder_::new_(config_unknown_(UnknownPolicy::Error)),
        &recording,
    )
    .expect_err("未知字段 Error 策略应报错");
    assert_eq!(error, TrMessageError::UnknownField);
    assert_eq!(offset_of_(error), Some(5usize));
}

/// 测试 struct 重放的重复字段策略（First / Last / Error）与重复 key 原偏移。
/// Test duplicate-field policies (First / Last / Error) and duplicate key offset.
///
/// - 手段 / Method: 把含重复 `"a"` 的记录分别重放给 First / Last / Error 配置的
///   `PointDecoder_`；Error 情况给第二个 key 节点设 span 起点 10。
/// - 判定 / Verdict: First 取 1、Last 取 2 且都得到完整 `Point`；Error 报
///   `DuplicateField` 且偏移为 10。
#[test]
fn replay_struct_duplicate_policies_and_offset_() {
    let recording = rec_(&Value::Map(vec![
        (Value::String(string_in("a", Global)), Value::U32(1)),
        (Value::String(string_in("a", Global)), Value::U32(2)),
        (
            Value::String(string_in("b", Global)),
            Value::String(string_in("ok", Global)),
        ),
    ]));
    let first: Point = replay_into(
        PointDecoder_::new_(config_dup_(DuplicatePolicy::First)),
        &recording,
    )
    .expect("First 应跳过重复值");
    assert_eq!(
        first,
        Point {
            a_: 1u32,
            b_: "ok".to_string()
        }
    );
    let last: Point = replay_into(
        PointDecoder_::new_(config_dup_(DuplicatePolicy::Last)),
        &recording,
    )
    .expect("Last 应覆盖为最后一次值");
    assert_eq!(
        last,
        Point {
            a_: 2u32,
            b_: "ok".to_string()
        }
    );

    let recording = Recording::<Global>::new(RecordingNode::Map {
        entries: vec![
            (
                RecordingNode::String {
                    value: string_in("a", Global),
                    span: Some(SourceSpan::new(1usize, 2usize)),
                },
                RecordingNode::U32 {
                    value: 1u32,
                    span: Some(SourceSpan::new(3usize, 4usize)),
                },
            ),
            (
                RecordingNode::String {
                    value: string_in("a", Global),
                    span: Some(SourceSpan::new(10usize, 11usize)),
                },
                RecordingNode::U32 {
                    value: 2u32,
                    span: Some(SourceSpan::new(12usize, 13usize)),
                },
            ),
        ],
        span: Some(SourceSpan::new(0usize, 15usize)),
    });
    let error = replay_into::<Point, _, _>(
        PointDecoder_::new_(config_dup_(DuplicatePolicy::Error)),
        &recording,
    )
    .expect_err("Error 策略应拒绝重复字段");
    assert_eq!(error, TrMessageError::DuplicateField);
    assert_eq!(offset_of_(error), Some(10usize));
}

/// 测试 struct 的 Fixed 顺序检查与 MP Array 布局（`FieldKey::Index`）重放。
/// Test struct Fixed-order checking and MP array-layout (`FieldKey::Index`) replay.
///
/// - 手段 / Method: Fixed 配置下分别重放乱序 map 与按序的 Seq 记录；Seq 记录用
///   `[U64(1), "ok"]` 触发 `FieldKey::Index` 回放。
/// - 判定 / Verdict: 乱序报 `OrderViolation`；顺序 map 与 Seq 布局都得到完整 `Point`。
#[test]
fn replay_struct_fixed_order_and_array_layout_() {
    let bad = rec_(&Value::Map(vec![
        (
            Value::String(string_in("b", Global)),
            Value::String(string_in("ok", Global)),
        ),
        (Value::String(string_in("a", Global)), Value::U32(1)),
    ]));
    let error = replay_into::<Point, _, _>(PointDecoder_::new_(config_fixed_()), &bad)
        .expect_err("Fixed 顺序下乱序应报错");
    assert_eq!(error, TrMessageError::OrderViolation);

    let good = rec_(&Value::Map(vec![
        (Value::String(string_in("a", Global)), Value::U32(1)),
        (
            Value::String(string_in("b", Global)),
            Value::String(string_in("ok", Global)),
        ),
    ]));
    let point: Point =
        replay_into(PointDecoder_::new_(config_fixed_()), &good).expect("Fixed 顺序下按序应成功");
    assert_eq!(
        point,
        Point {
            a_: 1u32,
            b_: "ok".to_string()
        }
    );

    let array = rec_(&Value::Seq(vec![
        Value::U64(1),
        Value::String(string_in("ok", Global)),
    ]));
    let point: Point = replay_into(PointDecoder_::new_(config_fixed_()), &array)
        .expect("Seq 记录应按 Index 服务 struct");
    assert_eq!(
        point,
        Point {
            a_: 1u32,
            b_: "ok".to_string()
        }
    );
}

/// 测试自由 map 重放（String key 的 `NeedEntryOrEnd` 与值类型收敛）。
/// Test free-map replay (`NeedEntryOrEnd` with String keys and value coercion).
///
/// - 手段 / Method: 用 `Value::Map`（key 为 String、值为 `U64`）作为记录重放给
///   `MapU32Decoder_`（请求 `ElemKind::Value(String)` 与 `NeedValue{U32}`）。
/// - 判定 / Verdict: 得到保序的 `Vec<(String, u32)>`，`U64` 值收敛为 `U32` 解码。
#[test]
fn replay_map_() {
    let recording = rec_(&Value::Map(vec![
        (Value::String(string_in("k1", Global)), Value::U64(1)),
        (Value::String(string_in("k2", Global)), Value::U64(2)),
    ]));
    let entries: Vec<(String, u32)> =
        replay_into(MapU32Decoder_::new_(), &recording).expect("map 重放应成功");
    assert_eq!(
        entries,
        vec![("k1".to_string(), 1u32), ("k2".to_string(), 2u32)]
    );
}

/// 测试序列与容器型 Option（`NeedSeqBeginOrNull`）重放。
/// Test sequence and container-Option (`NeedSeqBeginOrNull`) replay.
///
/// - 手段 / Method: 把 Seq 记录重放给 `VecU32Decoder_`；把 Null 与 Seq 记录分别重放给
///   `OptVecDecoder_`。
/// - 判定 / Verdict: 序列得到 `[1, 2]`；Option 分别为 `None` 与 `Some([5])`。
#[test]
fn replay_seq_and_option_() {
    let recording = rec_(&Value::Seq(vec![Value::U64(1), Value::U64(2)]));
    let items: Vec<u32> = replay_into(VecU32Decoder_::new_(), &recording).expect("序列重放应成功");
    assert_eq!(items, vec![1u32, 2u32]);

    let recording = rec_(&Value::Null);
    let none: Option<Vec<u32>> =
        replay_into(OptVecDecoder_::new_(), &recording).expect("Null 应服务 OrNull");
    assert_eq!(none, None);

    let recording = rec_(&Value::Seq(vec![Value::U64(5)]));
    let some: Option<Vec<u32>> =
        replay_into(OptVecDecoder_::new_(), &recording).expect("Seq 应服务 OrNull");
    assert_eq!(some, Some(vec![5u32]));
}

/// 测试 typed 标量重放的值域收敛与拒绝规则。
/// Test value-domain coercion and rejection rules of typed scalar replay.
///
/// - 手段 / Method: 对多种记录标量使用 `ProbeDecoder_` 请求具体 kind（整数→整数、
///   整数→浮点、F64→F32、String→Char、整数 Seq→Bytes、Null 等）。
/// - 判定 / Verdict: 合法收敛返回目标 kind 与值；越界/不精确/类型不符返回 `WrongType`。
#[test]
fn replay_leaf_coercions_() {
    assert_eq!(
        replay_probe_kind_(&Value::U64(7), TokenKind::U16),
        Ok((TokenKind::U16, ProbeOut_::U16(7)))
    );
    assert_eq!(
        replay_probe_kind_(&Value::I64(-3), TokenKind::I8),
        Ok((TokenKind::I8, ProbeOut_::I8(-3)))
    );
    assert_eq!(
        replay_probe_kind_(&Value::U64(300), TokenKind::U8),
        Err(TrMessageError::WrongType),
        "300 超出 u8 范围不得截断"
    );
    assert_eq!(
        replay_probe_kind_(&Value::I64(-1), TokenKind::U16),
        Err(TrMessageError::WrongType),
        "负整数不能收敛为无符号"
    );
    assert_eq!(
        replay_probe_kind_(&Value::U64(2), TokenKind::F32),
        Ok((TokenKind::F32, ProbeOut_::F32(2.0)))
    );
    assert_eq!(
        replay_probe_kind_(&Value::U64(2), TokenKind::F64),
        Ok((TokenKind::F64, ProbeOut_::F64(2.0)))
    );
    assert_eq!(
        replay_probe_kind_(&Value::F64(0.5), TokenKind::F32),
        Ok((TokenKind::F32, ProbeOut_::F32(0.5)))
    );
    assert_eq!(
        replay_probe_kind_(&Value::F64(0.1), TokenKind::F32),
        Err(TrMessageError::WrongType),
        "0.1 不能精确表示为 f32，不得静默截断"
    );
    assert_eq!(
        replay_probe_kind_(&Value::String(string_in("z", Global)), TokenKind::Char),
        Ok((TokenKind::Char, ProbeOut_::Char('z')))
    );
    assert_eq!(
        replay_probe_kind_(&Value::String(string_in("zz", Global)), TokenKind::Char),
        Err(TrMessageError::WrongType)
    );
    assert_eq!(
        replay_probe_kind_(
            &Value::Seq(vec![Value::U64(1), Value::U64(2), Value::U64(255)]),
            TokenKind::Bytes
        ),
        Ok((TokenKind::Bytes, ProbeOut_::Bytes(vec![1u8, 2u8, 255u8])))
    );
    assert_eq!(
        replay_probe_kind_(&Value::Seq(vec![Value::U64(256)]), TokenKind::Bytes),
        Err(TrMessageError::WrongType)
    );
    assert_eq!(
        replay_probe_kind_(&Value::Bool(true), TokenKind::U32),
        Err(TrMessageError::WrongType)
    );
    assert_eq!(
        replay_probe_kind_(&Value::U64(7), TokenKind::Bool),
        Err(TrMessageError::WrongType)
    );
    assert_eq!(
        replay_probe_kind_(&Value::Null, TokenKind::String),
        Ok((TokenKind::String, ProbeOut_::Null)),
        "leaf Option 的 None：Value{{kind, Null}}"
    );
    assert_eq!(
        replay_probe_kind_(&Value::Null, TokenKind::Unit),
        Ok((TokenKind::Unit, ProbeOut_::Null))
    );
}

/// 测试 `NeedValueOneOf` 按 mask 与记录标量收敛（整数族 first-fit、字符串/Char、
/// 浮点族、拒绝）。
/// Test `NeedValueOneOf` convergence against the mask (integer first-fit, string/char,
/// floats, rejections).
///
/// - 手段 / Method: 用 `ProbeDecoder_::one_of_` 对记录标量发起 `NeedValueOneOf`。
/// - 判定 / Verdict: 整数按声明顺序收敛到首个可容纳 kind；字符串/浮点按族收敛；
///   不在 mask 内或类型不符返回 `WrongType`。
#[test]
fn replay_value_one_of_() {
    let int_mask = TokenKindMask::U16.union(TokenKindMask::U32);
    assert_eq!(
        replay_probe_one_of_(&Value::U64(7), int_mask),
        Ok((TokenKind::U16, ProbeOut_::U16(7)))
    );
    assert_eq!(
        replay_probe_one_of_(&Value::U64(70_000), int_mask),
        Ok((TokenKind::U32, ProbeOut_::U32(70_000)))
    );
    assert_eq!(
        replay_probe_one_of_(&Value::U64(5_000_000_000), int_mask),
        Err(TrMessageError::WrongType)
    );

    let mixed_mask = TokenKindMask::U16.union(TokenKindMask::STRING);
    assert_eq!(
        replay_probe_one_of_(&Value::String(string_in("7", Global)), mixed_mask),
        Ok((TokenKind::String, ProbeOut_::String("7".to_string())))
    );
    assert_eq!(
        replay_probe_one_of_(&Value::U64(7), mixed_mask),
        Ok((TokenKind::U16, ProbeOut_::U16(7)))
    );
    assert_eq!(
        replay_probe_one_of_(&Value::Bool(true), mixed_mask),
        Err(TrMessageError::WrongType)
    );

    assert_eq!(
        replay_probe_one_of_(&Value::String(string_in("x", Global)), TokenKindMask::CHAR),
        Ok((TokenKind::Char, ProbeOut_::Char('x')))
    );
    assert_eq!(
        replay_probe_one_of_(&Value::String(string_in("xy", Global)), TokenKindMask::CHAR),
        Err(TrMessageError::WrongType)
    );

    assert_eq!(
        replay_probe_one_of_(&Value::F64(0.5), TokenKindMask::F32),
        Ok((TokenKind::F32, ProbeOut_::F32(0.5)))
    );
    assert_eq!(
        replay_probe_one_of_(&Value::F64(0.1), TokenKindMask::F32),
        Err(TrMessageError::WrongType)
    );
    assert_eq!(
        replay_probe_one_of_(&Value::U64(2), TokenKindMask::F32),
        Err(TrMessageError::WrongType),
        "one-of 的整数族不会收敛为浮点（与 token 层按 wire 族收敛一致）"
    );

    let float_mask = TokenKindMask::F64.union(TokenKindMask::U64);
    assert_eq!(
        replay_probe_one_of_(&Value::F64(1.5), float_mask),
        Ok((TokenKind::F64, ProbeOut_::F64(1.5)))
    );
    assert_eq!(
        replay_probe_one_of_(&Value::U64(3), float_mask),
        Ok((TokenKind::U64, ProbeOut_::U64(3)))
    );
}

/// 测试 enum 重放：Array2（名字 / tag）与 Map1（名字 / tag）。
/// Test enum replay: Array2 (name / tag) and Map1 (name / tag).
///
/// - 手段 / Method: 把 `["Unit", null]`、`["Num", 5]`、`["Pair", [1, "x"]]`、
///   `[1, 5]`、`{"Num": 5}`、`{2: [1, "x"]}` 等记录重放给 `ShapeDecoder_`。
/// - 判定 / Verdict: 分别解码为 `Unit` / `Num(5)` / `Pair(1, "x")`；`U16` 标识发
///   `VariantTag`，字符串标识发 `VariantName`，`U64` 值收敛为 `U32`。
#[test]
fn replay_enum_array2_and_map1_() {
    let shape: Shape = replay_into(
        ShapeDecoder_::new_(),
        &rec_(&Value::Seq(vec![
            Value::String(string_in("Unit", Global)),
            Value::Null,
        ])),
    )
    .expect("Array2 unit 应成功");
    assert_eq!(shape, Shape::Unit);

    let shape: Shape = replay_into(
        ShapeDecoder_::new_(),
        &rec_(&Value::Seq(vec![
            Value::String(string_in("Num", Global)),
            Value::U64(5),
        ])),
    )
    .expect("Array2 newtype 应成功");
    assert_eq!(shape, Shape::Num(5));

    let shape: Shape = replay_into(
        ShapeDecoder_::new_(),
        &rec_(&Value::Seq(vec![
            Value::String(string_in("Pair", Global)),
            Value::Seq(vec![Value::U64(1), Value::String(string_in("x", Global))]),
        ])),
    )
    .expect("Array2 tuple 应成功");
    assert_eq!(shape, Shape::Pair(1, "x".to_string()));

    let shape: Shape = replay_into(
        ShapeDecoder_::new_(),
        &rec_(&Value::Seq(vec![Value::U16(1), Value::U16(5)])),
    )
    .expect("Array2 tag 应成功");
    assert_eq!(shape, Shape::Num(5));

    let shape: Shape = replay_into(
        ShapeDecoder_::new_(),
        &rec_(&Value::Map(vec![(
            Value::String(string_in("Num", Global)),
            Value::U64(5),
        )])),
    )
    .expect("Map1 name 应成功");
    assert_eq!(shape, Shape::Num(5));

    let shape: Shape = replay_into(
        ShapeDecoder_::new_(),
        &rec_(&Value::Map(vec![(
            Value::U16(2),
            Value::Seq(vec![Value::U64(1), Value::String(string_in("x", Global))]),
        )])),
    )
    .expect("Map1 tag 应成功");
    assert_eq!(shape, Shape::Pair(1, "x".to_string()));
}

/// 测试 enum 重放：Bare 形状返回 `unsupported`、未知 variant 返回 `UnknownVariant`
/// 且带原偏移。
/// Test enum replay: Bare shape reports `unsupported`, unknown variant reports
/// `UnknownVariant` with the original offset.
///
/// - 手段 / Method: 把带 span 的标量 `U16(1)` 记录重放给 `ShapeDecoder_`；把
///   `["Nope", null]`（variant 节点 span 起点 4）重放给 `ShapeDecoder_`。
/// - 判定 / Verdict: 标量记录报 `unsupported("recording enum bare")` 且偏移为 3；
///   未知 variant 报 `UnknownVariant` 且偏移为 4。
#[test]
fn replay_enum_bare_and_unknown_variant_() {
    let recording = Recording::<Global>::new(RecordingNode::U16 {
        value: 1u16,
        span: Some(SourceSpan::new(3usize, 5usize)),
    });
    let error = replay_into::<Shape, _, _>(ShapeDecoder_::new_(), &recording)
        .expect_err("标量记录不支持 Bare enum");
    assert_eq!(error, TrMessageError::unsupported("recording enum bare"));
    assert_eq!(offset_of_(error), Some(3usize));

    let recording = Recording::<Global>::new(RecordingNode::Seq {
        items: vec![
            RecordingNode::String {
                value: string_in("Nope", Global),
                span: Some(SourceSpan::new(4usize, 8usize)),
            },
            RecordingNode::Null {
                span: Some(SourceSpan::new(9usize, 10usize)),
            },
        ],
        span: Some(SourceSpan::new(1usize, 11usize)),
    });
    let error = replay_into::<Shape, _, _>(ShapeDecoder_::new_(), &recording)
        .expect_err("未知 variant 应报错");
    assert_eq!(error, TrMessageError::UnknownVariant);
    assert_eq!(offset_of_(error), Some(4usize));
}

/// 测试重放错误偏移与节点不足/多余/形状不符错误。
/// Test replay error offsets and missing/extra/mismatch failures.
///
/// - 手段 / Method: 用带 span 的记录分别触发：元素类型不符（`Vec<u32>`）、缺字段
///   （`Point`）、tuple 计数不符、decoder 提前 `Done`、连续取两值但记录不足、根形状
///   不符、扩展 fallback 重放。
/// - 判定 / Verdict: 各错误种类正确，附件偏移等于出错节点的 `span.start`（缺字段为
///   容器起始偏移）；扩展值按 fallback 解码。
#[test]
fn replay_error_offsets_and_shape_errors_() {
    // 元素类型不符：第二个元素是 String，偏移为其 span 起点 10。
    let recording = Recording::<Global>::new(RecordingNode::Seq {
        items: vec![
            RecordingNode::U32 {
                value: 1u32,
                span: Some(SourceSpan::new(1usize, 2usize)),
            },
            RecordingNode::String {
                value: string_in("bad", Global),
                span: Some(SourceSpan::new(10usize, 15usize)),
            },
        ],
        span: Some(SourceSpan::new(0usize, 16usize)),
    });
    let error = replay_into::<Vec<u32>, _, _>(VecU32Decoder_::new_(), &recording)
        .expect_err("String 不能解码为 u32");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(offset_of_(error), Some(10usize));

    // 缺字段：StructEnd 处报 MissingField，偏移为 struct 记录起点 0。
    let recording = Recording::<Global>::new(RecordingNode::Map {
        entries: vec![(
            RecordingNode::String {
                value: string_in("a", Global),
                span: Some(SourceSpan::new(2usize, 3usize)),
            },
            RecordingNode::U32 {
                value: 1u32,
                span: Some(SourceSpan::new(4usize, 5usize)),
            },
        )],
        span: Some(SourceSpan::new(0usize, 12usize)),
    });
    let error = replay_into::<Point, _, _>(PointDecoder_::new_(config_()), &recording)
        .expect_err("缺字段应报错");
    assert_eq!(error, TrMessageError::MissingField);
    assert_eq!(offset_of_(error), Some(0usize));

    // tuple 计数不符：Seq 根 span 起点 4。
    let recording = Recording::<Global>::new(RecordingNode::Seq {
        items: vec![
            RecordingNode::U32 {
                value: 1u32,
                span: Some(SourceSpan::new(5usize, 6usize)),
            },
            RecordingNode::U32 {
                value: 2u32,
                span: Some(SourceSpan::new(7usize, 8usize)),
            },
        ],
        span: Some(SourceSpan::new(4usize, 9usize)),
    });
    let error = replay_into::<u32, _, _>(TupleOneDecoder_::new_(), &recording)
        .expect_err("arity 1 的 tuple 不应接受 2 元素");
    assert_eq!(error, TrMessageError::CountMismatch);
    assert_eq!(offset_of_(error), Some(4usize));

    // decoder 提前 Done：Seq 帧尚未消费完 -> UnexpectedToken（附根起点 6）。
    let recording = Recording::<Global>::new(RecordingNode::Seq {
        items: vec![
            RecordingNode::U32 {
                value: 1u32,
                span: Some(SourceSpan::new(7usize, 8usize)),
            },
            RecordingNode::U32 {
                value: 2u32,
                span: Some(SourceSpan::new(9usize, 10usize)),
            },
        ],
        span: Some(SourceSpan::new(6usize, 11usize)),
    });
    let error = replay_into::<u32, _, _>(OneElemThenDoneDecoder_::new_(), &recording)
        .expect_err("提前 Done 应报多余节点");
    assert_eq!(error, TrMessageError::UnexpectedToken);
    assert_eq!(offset_of_(error), Some(6usize));

    // 节点不足：连续请求两个值但记录只有一个 U32（span 起点 7）。
    let recording = Recording::<Global>::new(RecordingNode::U32 {
        value: 1u32,
        span: Some(SourceSpan::new(7usize, 8usize)),
    });
    let error = replay_into::<(u32, u32), _, _>(TwoValuesDecoder_::new_(), &recording)
        .expect_err("记录不足应报错");
    assert_eq!(error, TrMessageError::UnexpectedToken);
    assert_eq!(offset_of_(error), Some(7usize));

    // 根形状不符：标量记录（span 起点 3）服务 NeedStructBegin。
    let recording = Recording::<Global>::new(RecordingNode::U32 {
        value: 1u32,
        span: Some(SourceSpan::new(3usize, 4usize)),
    });
    let error = replay_into::<Point, _, _>(PointDecoder_::new_(config_()), &recording)
        .expect_err("标量不能服务 struct");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(offset_of_(error), Some(3usize));

    // 扩展值 fallback 重放：U16(8080)。
    let recording = rec_(&Value::Extension(ExtensionValue::new(
        PortExt(8080),
        Value::<Global>::U16(8080),
    )));
    let got = replay_into(ProbeDecoder_::kind_(TokenKind::U16), &recording)
        .expect("扩展值应按 fallback 重放");
    assert_eq!(got, (TokenKind::U16, ProbeOut_::U16(8080)));
}

/// 测试重放给动态子机时发出 `SourceSpan`（保留 span），重放给 typed 子机时不发。
/// Test that replay emits `SourceSpan` for dynamic children (preserving spans) and not
/// for typed children.
///
/// - 手段 / Method: 捕获带 span 的记录 `[U64(1), {"k": true}]` 后分别重放给
///   `Recording` 子机、`Value` 子机与拒绝 `SourceSpan` 的 `NoSpanU32Decoder_`。
/// - 判定 / Verdict: `Recording` 子机还原相同的根/子节点 span 且语义相等；`Value`
///   子机得到相同语义值；typed 子机成功（未收到 SourceSpan）。
#[test]
fn replay_dynamic_child_spans_() {
    let wire = Wire::Seq(vec![
        Wire::U64(1),
        Wire::Map(vec![(wstr_("k"), Wire::Bool(true))]),
    ]);
    let capture = <Recording<Global> as TrDecode<Recording<Global>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global),
    );
    let recording = drive_wire_(capture, &wire).expect("捕获应成功");
    let expected = recording.to_value_in(Global);

    let decoder = <Recording<Global> as TrDecode<Recording<Global>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global),
    );
    let replayed: Recording<Global> =
        replay_into(decoder, &recording).expect("重放给 Recording 应成功");
    assert_eq!(replayed, recording, "语义值应相等");
    assert_eq!(replayed.root().span(), recording.root().span());
    let expected_spans = match recording.root() {
        RecordingNode::Seq { items, .. } => {
            items.iter().map(|item| item.span()).collect::<Vec<_>>()
        }
        _ => unreachable!(),
    };
    let replayed_spans = match replayed.root() {
        RecordingNode::Seq { items, .. } => {
            items.iter().map(|item| item.span()).collect::<Vec<_>>()
        }
        _ => unreachable!(),
    };
    assert_eq!(replayed_spans, expected_spans, "子节点 span 应保留");

    let decoder = Value::<Global>::decoder_with_ctx(DecodeCtx::value(config_(), Global));
    let value: Value<Global> = replay_into(decoder, &recording).expect("重放给 Value 应成功");
    assert_eq!(value, expected);

    let recording = Recording::<Global>::new(RecordingNode::U32 {
        value: 7u32,
        span: Some(SourceSpan::new(2usize, 5usize)),
    });
    let value: u32 =
        replay_into(NoSpanU32Decoder_::new_(), &recording).expect("typed 重放不应发 SourceSpan");
    assert_eq!(value, 7u32);
}

/// 测试 typed 父机与动态子机混用：struct 的 `Value` 字段与 `Vec<Value>`。
/// Test mixing typed parents with dynamic children: a struct `Value` field and
/// `Vec<Value>`.
///
/// - 手段 / Method: 把 `{"v": [1, {"x": true}]}` 重放给 `MixedValueStruct`；把
///   `[1, "a", [2]]` 重放给 `VecValueDecoder_`（typed Seq 帧 + 动态元素子机）。
/// - 判定 / Verdict: 前者得到字段值 `Value`；后者得到 3 个元素且嵌套序列与标量一致，
///   验证 `NeedAny` 在 Seq 耗尽时合成 `SeqEnd` 且不破坏嵌套容器。
#[test]
fn replay_mixed_typed_and_dynamic_children_() {
    let field_value = Value::Seq(vec![
        Value::U64(1),
        Value::Map(vec![(
            Value::String(string_in("x", Global)),
            Value::Bool(true),
        )]),
    ]);
    let recording = rec_(&Value::Map(vec![(
        Value::String(string_in("v", Global)),
        field_value.clone(),
    )]));
    let decoder = <MixedValueStruct as TrDecode<Value<Global>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global),
    );
    let value: Value<Global> = replay_into(decoder, &recording).expect("混用 struct 应成功");
    assert_eq!(value, field_value);

    let items = vec![
        Value::U64(1),
        Value::String(string_in("a", Global)),
        Value::Seq(vec![Value::U64(2)]),
    ];
    let recording = rec_(&Value::Seq(items.clone()));
    let factory = || Value::<Global>::decoder_with_ctx(DecodeCtx::value(config_(), Global));
    let decoder = VecValueDecoder_::new_(factory);
    let out: Vec<Value<Global>> = replay_into(decoder, &recording).expect("Vec<Value> 应成功");
    assert_eq!(out, items);
}

// ============================================================================
// Layer / Limits 测试 / Layer and Limits tests
// ============================================================================

/// 拒绝 `NeedValue{U32}` 动作的 layer。
struct RejectNeedValueU32_;

impl Layer for RejectNeedValueU32_ {
    fn on_decode_action(&mut self, action: DecodeAction) -> Result<DecodeAction, TrMessageError> {
        if matches!(
            action,
            DecodeAction::NeedValue {
                kind: TokenKind::U32
            }
        ) {
            Err(TrMessageError::validation_failed("no u32"))
        } else {
            Ok(action)
        }
    }
}

/// 把 `NeedValue{U32}` 改写成 `NeedValue{U16}` 的 layer。
struct RewriteU32ToU16_;

impl Layer for RewriteU32ToU16_ {
    fn on_decode_action(&mut self, action: DecodeAction) -> Result<DecodeAction, TrMessageError> {
        Ok(match action {
            DecodeAction::NeedValue {
                kind: TokenKind::U32,
            } => DecodeAction::NeedValue {
                kind: TokenKind::U16,
            },
            other => other,
        })
    }
}

/// 拒绝任何字符串值事件的 layer。
struct RejectStrings_;

impl Layer for RejectStrings_ {
    fn on_decode_event(&mut self, event: &TokenEvent<'_>) -> Result<(), TrMessageError> {
        if matches!(
            event,
            TokenEvent::Value {
                value: ValueRef::String(_),
                ..
            }
        ) {
            Err(TrMessageError::validation_failed("no string"))
        } else {
            Ok(())
        }
    }
}

/// 拒绝 `WriteValue{U32(13)}` 编码动作的 layer。
struct RejectValue13_;

impl Layer for RejectValue13_ {
    fn on_encode_action(&mut self, action: &EncodeAction<'_>) -> Result<(), TrMessageError> {
        if matches!(
            action,
            EncodeAction::WriteValue {
                value: EncodeValue::U32(13u32),
                ..
            }
        ) {
            Err(TrMessageError::validation_failed("no 13"))
        } else {
            Ok(())
        }
    }
}

/// 记录编码 ack 的 layer。
struct AckRecorder_ {
    acks_: Vec<EncodeAck>,
}

impl Layer for AckRecorder_ {
    fn on_encode_ack(&mut self, ack: EncodeAck) {
        self.acks_.push(ack);
    }
}

/// 空操作 layer。
struct NoopLayer_;

impl Layer for NoopLayer_ {}

/// 在字段 `b` 的字符串值上返回已带偏移 7 的错误（验证路径补全保留已有偏移）。
struct OffsetErrDecoder_;

impl TrMessageDecoder for OffsetErrDecoder_ {
    type Output = ();

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: TagWidth::U16,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::StructBegin { .. } => Ok(DecodeAction::NeedFieldOrEnd),
            TokenEvent::FieldKey(FieldKey::Name("b")) => Ok(DecodeAction::NeedValue {
                kind: TokenKind::String,
            }),
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(_),
            } => Err(TrMessageError::WrongType.attach_missing(None, Some(7usize))),
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        Ok(())
    }
}

/// 依次发出 struct/field/value 动作的自定义 generator（用于测试编码路径 `$.f`）。
struct FieldWriterGen_ {
    step_: u8,
}

impl<'v> TrMessageEncoder<'v> for FieldWriterGen_ {
    type Value = ();

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        let step = self.step_;
        self.step_ = self.step_.saturating_add(1u8);
        match step {
            0u8 => EncodeAction::WriteStructBegin {
                count: 1usize,
                key_width: TagWidth::U16,
            },
            1u8 => EncodeAction::WriteFieldBegin {
                field: abs_denco::message::FieldRef {
                    index: 0usize,
                    name: "f",
                    tag: 1u32,
                },
                key_width: TagWidth::U16,
            },
            2u8 => EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(13u32),
            },
            3u8 => EncodeAction::WriteFieldEnd,
            4u8 => EncodeAction::WriteStructEnd,
            _ => EncodeAction::Done,
        }
    }

    fn ack(&mut self, _ack: EncodeAck) {}
}

/// 测试 `LayerDecoder` 的路径、事件/动作拒绝、动作改写与保留已有偏移。
/// Test `LayerDecoder` paths, event/action rejection, action rewriting and keeping an
/// existing offset.
///
/// - 手段 / Method: 用 `RejectStrings_` / `Limits` / `RejectNeedValueU32_` /
///   `RewriteU32ToU16_` / `OffsetErrDecoder_` 包裹 typed 子机并喂入手工事件。
/// - 判定 / Verdict: 事件与动作错误带 `$.b` / `$[1]` / `$.a` 路径；被改写的动作确实
///   影响后续事件；inner 已带偏移 7 的错误在补路径后仍保留 7。
#[test]
fn layer_decoder_paths_reject_rewrite_and_offset_() {
    // 事件拒绝：字符串在字段 b 被拒绝，路径 $.b。
    let mut decoder = LayerDecoder::new(PointDecoder_::new_(config_()), RejectStrings_);
    assert_eq!(
        decoder.start(),
        DecodeAction::NeedStructBegin {
            key_width: TagWidth::U16
        }
    );
    assert!(
        decoder
            .on_event(TokenEvent::StructBegin { count: None })
            .is_ok()
    );
    assert!(
        decoder
            .on_event(TokenEvent::FieldKey(FieldKey::Name("a")))
            .is_ok()
    );
    assert!(
        decoder
            .on_event(TokenEvent::Value {
                kind: TokenKind::U32,
                value: ValueRef::U32(1),
            })
            .is_ok()
    );
    assert!(
        decoder
            .on_event(TokenEvent::FieldKey(FieldKey::Name("b")))
            .is_ok()
    );
    let error = decoder
        .on_event(TokenEvent::Value {
            kind: TokenKind::String,
            value: ValueRef::String("long"),
        })
        .expect_err("layer 应拒绝字符串");
    assert_eq!(error, TrMessageError::validation_failed("no string"));
    assert_eq!(path_of_(error), Some("$.b".to_string()));
    assert_eq!(decoder.path().to_string(), "$.b");

    // 动作拒绝：字段 a 需要 U32 时 action layer 拒绝，路径 $.a。
    let mut decoder = LayerDecoder::new(PointDecoder_::new_(config_()), RejectNeedValueU32_);
    decoder
        .on_event(TokenEvent::StructBegin { count: None })
        .expect("StructBegin 应通过");
    let error = decoder
        .on_event(TokenEvent::FieldKey(FieldKey::Name("a")))
        .expect_err("NeedValue{U32} 应被 action layer 拒绝");
    assert_eq!(error, TrMessageError::validation_failed("no u32"));
    assert_eq!(path_of_(error), Some("$.a".to_string()));

    // 动作改写：NeedValue{U32} → NeedValue{U16}，随后 U16 事件使 inner 报 WrongType。
    let mut decoder = LayerDecoder::new(PointDecoder_::new_(config_()), RewriteU32ToU16_);
    decoder
        .on_event(TokenEvent::StructBegin { count: None })
        .expect("StructBegin 应通过");
    let action = decoder
        .on_event(TokenEvent::FieldKey(FieldKey::Name("a")))
        .expect("FieldKey 应通过");
    assert_eq!(
        action,
        DecodeAction::NeedValue {
            kind: TokenKind::U16
        }
    );
    let error = decoder
        .on_event(TokenEvent::Value {
            kind: TokenKind::U16,
            value: ValueRef::U16(7),
        })
        .expect_err("inner 只接受 U32，U16 应报错");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(path_of_(error), Some("$.a".to_string()));

    // 保留已有偏移：inner 已带 offset 7，layer 只补路径 $.b。
    let mut decoder = LayerDecoder::new(OffsetErrDecoder_, NoopLayer_);
    decoder
        .on_event(TokenEvent::StructBegin { count: None })
        .expect("StructBegin 应通过");
    decoder
        .on_event(TokenEvent::FieldKey(FieldKey::Name("b")))
        .expect("FieldKey 应通过");
    let error = decoder
        .on_event(TokenEvent::Value {
            kind: TokenKind::String,
            value: ValueRef::String("x"),
        })
        .expect_err("inner 应报错");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(path_of_(error), Some("$.b".to_string()));
    assert_eq!(offset_of_(error), Some(7usize));

    // Limits 路径 $[1]：max_events = 2，第三个事件（第二个元素）触发。
    let mut decoder = LayerDecoder::new(
        VecU32Decoder_::new_(),
        Limits::default().with_max_events(2usize),
    );
    decoder
        .on_event(TokenEvent::SeqBegin { count: None })
        .expect("SeqBegin 为第 1 个事件");
    assert_eq!(decoder.path().to_string(), "$");
    decoder
        .on_event(TokenEvent::Value {
            kind: TokenKind::U32,
            value: ValueRef::U32(0),
        })
        .expect("首个元素为第 2 个事件");
    assert_eq!(decoder.path().to_string(), "$[0]");
    let error = decoder
        .on_event(TokenEvent::Value {
            kind: TokenKind::U32,
            value: ValueRef::U32(1),
        })
        .expect_err("第 3 个事件超过 max_events");
    assert_eq!(error, TrMessageError::limit_exceeded("max_events"));
    assert_eq!(path_of_(error), Some("$[1]".to_string()));
}

/// 测试 `Limits` 在动态通道（包裹 `Value` 解码器）下的深度/字符串/字节/事件限额
/// 与路径，以及 `reset` 复位。
/// Test `Limits` depth/string/bytes/events limits and paths on the dynamic channel, plus
/// `reset`.
///
/// - 手段 / Method: 用 `LayerDecoder` 包裹 `Value` 解码器并配合动态 wire 驱动，分别
///   触发四类限额；另直接对 `Limits` 调用 `on_decode_event` 后 `reset`。
/// - 判定 / Verdict: 分别返回 `LimitExceeded("max_depth" | "max_string_len" |
///   "max_bytes_len" | "max_events")`，路径为 `$[0][0]` / `$[1]` / `$[0]` / `$[1]`；
///   复位后计数重新开始。
#[test]
fn layer_decoder_limits_dynamic_paths_() {
    // max_depth：三层嵌套，limit=2 -> 第三层 SeqBegin 报错，路径 $[0][0]。
    let wire = Wire::Seq(vec![Wire::Seq(vec![Wire::Seq(vec![Wire::U32(1)])])]);
    let decoder = LayerDecoder::new(
        Value::<Global>::decoder_with_ctx(DecodeCtx::value(config_(), Global)),
        Limits::default().with_max_depth(2usize),
    );
    let error = drive_wire_(decoder, &wire).expect_err("三层嵌套应超过 max_depth");
    assert_eq!(error, TrMessageError::limit_exceeded("max_depth"));
    assert_eq!(path_of_(error), Some("$[0][0]".to_string()));

    // max_string_len：第二个元素字符串超长，路径 $[1]。
    let wire = Wire::Seq(vec![Wire::U32(1), wstr_("hello")]);
    let decoder = LayerDecoder::new(
        Value::<Global>::decoder_with_ctx(DecodeCtx::value(config_(), Global)),
        Limits::default().with_max_string_len(3usize),
    );
    let error = drive_wire_(decoder, &wire).expect_err("字符串超长应被拒绝");
    assert_eq!(error, TrMessageError::limit_exceeded("max_string_len"));
    assert_eq!(path_of_(error), Some("$[1]".to_string()));

    // max_bytes_len：首元素字节串超长，路径 $[0]。
    let wire = Wire::Seq(vec![Wire::Bytes(vec![1u8, 2u8, 3u8, 4u8])]);
    let decoder = LayerDecoder::new(
        Value::<Global>::decoder_with_ctx(DecodeCtx::value(config_(), Global)),
        Limits::default().with_max_bytes_len(2usize),
    );
    let error = drive_wire_(decoder, &wire).expect_err("字节串超长应被拒绝");
    assert_eq!(error, TrMessageError::limit_exceeded("max_bytes_len"));
    assert_eq!(path_of_(error), Some("$[0]".to_string()));

    // max_events：SeqBegin + 两个 Value = 3 个语义事件（SourceSpan 不计）。
    let wire = Wire::Seq(vec![Wire::U32(1), Wire::U32(2)]);
    let decoder = LayerDecoder::new(
        Value::<Global>::decoder_with_ctx(DecodeCtx::value(config_(), Global)),
        Limits::default().with_max_events(2usize),
    );
    let error = drive_wire_(decoder, &wire).expect_err("事件总数超限应被拒绝");
    assert_eq!(error, TrMessageError::limit_exceeded("max_events"));
    assert_eq!(path_of_(error), Some("$[1]".to_string()));

    // 默认 Limits 全关：同样的三层嵌套可成功解码。
    let decoder = LayerDecoder::new(
        Value::<Global>::decoder_with_ctx(DecodeCtx::value(config_(), Global)),
        Limits::default(),
    );
    let value = drive_wire_(
        decoder,
        &wire_of_value_(&Value::Seq(vec![Value::Seq(vec![Value::U32(1)])])),
    )
    .expect("默认 Limits 不应限制");
    assert_eq!(value, Value::Seq(vec![Value::Seq(vec![Value::U32(1)])]));

    // reset：手动喂事件后复位计数。
    let mut limits = Limits::default().with_max_events(1usize);
    assert_eq!(limits.max_events(), Some(1usize));
    assert_eq!(limits.max_depth(), None);
    assert_eq!(limits.max_string_len(), None);
    assert_eq!(limits.max_bytes_len(), None);
    limits
        .on_decode_event(&TokenEvent::Value {
            kind: TokenKind::U32,
            value: ValueRef::U32(1),
        })
        .expect("第 1 个事件合法");
    let error = limits
        .on_decode_event(&TokenEvent::Value {
            kind: TokenKind::U32,
            value: ValueRef::U32(2),
        })
        .expect_err("第 2 个事件超限");
    assert_eq!(error, TrMessageError::limit_exceeded("max_events"));
    limits.reset();
    limits
        .on_decode_event(&TokenEvent::Value {
            kind: TokenKind::U32,
            value: ValueRef::U32(3),
        })
        .expect("reset 后计数应重新开始");
}

/// 测试 `LayerEncoder` 的拒绝路径（seq 元素 / map value / struct 字段）、inner `Fail`
/// 透传与 ack 通知。
/// Test `LayerEncoder` rejection paths (seq element / map value / struct field), inner
/// `Fail` passthrough and ack notification.
///
/// - 手段 / Method: 分别用 `RejectValue13_` 包裹 `Value`/自定义 generator 驱动编码，
///   再用 `NoopLayer_` 验证 inner `WriteMapBegin` 后的非标量 key `Fail` 路径；最后用
///   `AckRecorder_` 手动驱动并 ack。
/// - 判定 / Verdict: 拒绝转为 `EncodeAction::Fail(ValidationFailed("no 13"))`，路径
///   分别为 `$[1]` / `$["k"]` / `$.f`；inner `Fail` 保留 `Unsupported("map key")` 并
///   补路径 `$[1]`；layer 收到 `EncodeAck::Value`。
#[test]
fn layer_encoder_reject_fail_paths_and_ack_() {
    // seq 元素拒绝：路径 $[1]。
    let value = Value::Seq(vec![Value::U32(1), Value::U32(13)]);
    let generator = <Value<Global> as TrEncode<Value<Global>>>::encoder_with_ctx(&value, config_());
    let mut encoder = LayerEncoder::new(generator, RejectValue13_);
    let first = encoder.next();
    assert_eq!(first, EncodeAction::WriteSeqBegin { count: 2usize });
    encoder.ack(EncodeAck::SeqBegin);
    let second = encoder.next();
    assert_eq!(
        second,
        EncodeAction::WriteValue {
            kind: TokenKind::U32,
            value: EncodeValue::U32(1),
        }
    );
    assert_eq!(encoder.path().to_string(), "$[0]");
    encoder.ack(EncodeAck::Value);
    match encoder.next() {
        EncodeAction::Fail(error) => {
            assert_eq!(error, TrMessageError::validation_failed("no 13"));
            assert_eq!(path_of_(error), Some("$[1]".to_string()));
        }
        other => panic!("应返回 Fail：{other:?}"),
    }
    assert_eq!(encoder.path().to_string(), "$[1]");

    // map value 拒绝：路径 $["k"]。
    let value = Value::Map(vec![(
        Value::String(string_in("k", Global)),
        Value::U32(13),
    )]);
    let generator = <Value<Global> as TrEncode<Value<Global>>>::encoder_with_ctx(&value, config_());
    let mut encoder = LayerEncoder::new(generator, RejectValue13_);
    assert_eq!(
        encoder.next(),
        EncodeAction::WriteMapBegin { count: 1usize }
    );
    encoder.ack(EncodeAck::MapBegin);
    assert_eq!(
        encoder.next(),
        EncodeAction::WriteEntryBegin {
            kind: TokenKind::String,
            value: EncodeValue::String("k"),
        }
    );
    encoder.ack(EncodeAck::EntryBegin);
    match encoder.next() {
        EncodeAction::Fail(error) => {
            assert_eq!(error, TrMessageError::validation_failed("no 13"));
            assert_eq!(path_of_(error), Some("$[\"k\"]".to_string()));
        }
        other => panic!("应返回 Fail：{other:?}"),
    }

    // struct 字段拒绝：路径 $.f（自定义 generator）。
    let mut encoder = LayerEncoder::new(FieldWriterGen_ { step_: 0u8 }, RejectValue13_);
    assert!(matches!(
        encoder.next(),
        EncodeAction::WriteStructBegin { .. }
    ));
    encoder.ack(EncodeAck::StructBegin);
    assert!(matches!(
        encoder.next(),
        EncodeAction::WriteFieldBegin { .. }
    ));
    assert_eq!(encoder.path().to_string(), "$.f");
    encoder.ack(EncodeAck::FieldBegin);
    match encoder.next() {
        EncodeAction::Fail(error) => {
            assert_eq!(error, TrMessageError::validation_failed("no 13"));
            assert_eq!(path_of_(error), Some("$.f".to_string()));
        }
        other => panic!("应返回 Fail：{other:?}"),
    }

    // inner Fail 透传：map 的非标量 key 由 tree encoder 直接 Fail。
    let value = Value::Seq(vec![
        Value::U32(1),
        Value::Map(vec![(Value::Seq(vec![Value::U8(1)]), Value::U32(2))]),
    ]);
    let generator = <Value<Global> as TrEncode<Value<Global>>>::encoder_with_ctx(&value, config_());
    let actions = collect_actions_(LayerEncoder::new(generator, NoopLayer_));
    assert_eq!(
        actions.len(),
        4usize,
        "应为 WriteSeqBegin / WriteValue / WriteMapBegin / Fail"
    );
    assert_eq!(
        actions[0usize],
        EncodeAction::WriteSeqBegin { count: 2usize }
    );
    assert_eq!(
        actions[2usize],
        EncodeAction::WriteMapBegin { count: 1usize }
    );
    match actions[3usize] {
        EncodeAction::Fail(error) => {
            assert_eq!(error, TrMessageError::unsupported("map key"));
            assert_eq!(path_of_(error), Some("$[1]".to_string()));
        }
        ref other => panic!("应为 Fail：{other:?}"),
    }

    // ack 通知：layer 收到 WriteValue 的 ack。
    let value = Value::U32(7);
    let generator = <Value<Global> as TrEncode<Value<Global>>>::encoder_with_ctx(&value, config_());
    let mut encoder = LayerEncoder::new(generator, AckRecorder_ { acks_: Vec::new() });
    assert_eq!(
        encoder.next(),
        EncodeAction::WriteValue {
            kind: TokenKind::U32,
            value: EncodeValue::U32(7),
        }
    );
    encoder.ack(EncodeAck::Value);
    assert_eq!(encoder.next(), EncodeAction::Done);
    let (_, layer) = encoder.into_parts();
    assert_eq!(layer.acks_, vec![EncodeAck::Value]);
}

// ============================================================================
// 回溯适配器测试 / Backtracking adapter tests
// ============================================================================

/// 默认 `DecodeCtx`（Global、默认预算）。
fn ctx_() -> DecodeCtx<Global, DefaultProvider> {
    DecodeCtx::<Global, DefaultProvider>::default_alloc(config_())
}

/// 测试 `PickFirst`：候选成功、全失败错误聚合（保留首错误偏移）、`initial_value`
/// 与编码使用首个候选、Global 投影保留预算。
/// Test `PickFirst`: candidate success, aggregated errors (keeping first offset),
/// `initial_value`, first-candidate encoding, and budget-preserving Global projection.
///
/// - 手段 / Method: 以 `(AsBoolU32, Same)` 解 `U64(7)`；以 `(AsBoolU32, AsBoolU32)`
///   解带 span 的 `U64(7)`；查询 `initial_value`；收集 `(AsBoolU32, Same)` 编码动作；
///   检查 `AdapterDecode::decode_ctx` 保留预算。
/// - 判定 / Verdict: 第二候选成功得 7；全失败返回首错误（偏移 4）且 `alternatives`
///   含 1 个同种错误；`initial_value = Some(9)`；编码发 Bool；子上下文预算为 32。
#[test]
fn pick_first_success_aggregation_initial_and_encode_() {
    let decoder = <PickFirst<(AsBoolU32, Same)> as TrDecode<u32>>::decoder_with_ctx(ctx_());
    let value: u32 =
        replay_into(decoder, &rec_(&Value::U64(7))).expect("AsBoolU32 失败后 Same 应成功");
    assert_eq!(value, 7u32);

    let recording = Recording::<Global>::new(RecordingNode::U64 {
        value: 7u64,
        span: Some(SourceSpan::new(4usize, 5usize)),
    });
    let decoder = <PickFirst<(AsBoolU32, AsBoolU32)> as TrDecode<u32>>::decoder_with_ctx(ctx_());
    let error = replay_into::<u32, _, _>(decoder, &recording).expect_err("两个候选都应失败");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(offset_of_(error), Some(4usize));
    let attachment = attachment_of_(error);
    assert_eq!(attachment.alternatives().len(), 1usize);
    assert_eq!(attachment.alternatives()[0usize], TrMessageError::WrongType);

    assert_eq!(
        <PickFirst<(WithInitialU32, AsBoolU32)> as TrDecode<u32>>::initial_value(&ctx_()),
        Some(9u32)
    );

    let generator =
        <PickFirst<(AsBoolU32, Same)> as TrEncode<u32>>::encoder_with_ctx(&7u32, config_());
    let actions = collect_actions_(generator);
    assert_eq!(
        actions,
        vec![
            EncodeAction::WriteValue {
                kind: TokenKind::Bool,
                value: EncodeValue::Bool(true),
            },
            EncodeAction::Done,
        ]
    );

    let parent =
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(32usize));
    let child = <PickFirst<(AsBoolU32, Same)> as AdapterDecode<Global, u32>>::decode_ctx(&parent);
    assert_eq!(child.dynamic_budget().max_buffer_bytes, 32usize);
}

/// 测试 `PickFirst` 捕获遵循动态预算，超限返回 `LimitExceeded("buffer")`。
/// Test that `PickFirst` capture respects the dynamic budget and reports
/// `LimitExceeded("buffer")`.
///
/// - 手段 / Method: 用 8 字节预算构造 `PickFirst` 解码器，通过 `drive_wire_` 喂入
///   `String("hello")`（估算开销 16 + 5 > 8）。
/// - 判定 / Verdict: 返回 `TrMessageError::limit_exceeded("buffer")`。
#[test]
fn pick_first_budget_() {
    let decoder = <PickFirst<(AsBoolU32, Same)> as TrDecode<u32>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(8usize)),
    );
    let error = drive_wire_(decoder, &wstr_("hello")).expect_err("小预算应拒绝捕获");
    assert_eq!(error, TrMessageError::limit_exceeded("buffer"));
}

/// 测试 `DefaultOnError`：成功走内层、失败回退 `initial_value` 或 `T::default()`、
/// 捕获预算错误直接传播、编码委托内层、子上下文转发。
/// Test `DefaultOnError`: inner success, fallback to `initial_value` or `T::default()`,
/// budget errors propagate, encoding delegates, and child context forwards.
///
/// - 手段 / Method: 用 `AsBoolU32` / `WithInitialU32` 解 `Bool(true)`、字符串；
///   8 字节预算下驱动 `String`；收集编码动作；检查 `AdapterDecode::decode_ctx`。
/// - 判定 / Verdict: `Bool(true) → 1`；`AsBoolU32` 失败得 `u32::default() = 0`；
///   `WithInitialU32` 失败得 9；预算错误直接返回 `LimitExceeded("buffer")`；编码发
///   Bool；子上下文保留预算 32。
#[test]
fn default_on_error_fallback_and_encode_() {
    let decoder = <DefaultOnError<AsBoolU32> as TrDecode<u32>>::decoder_with_ctx(ctx_());
    let value: u32 =
        replay_into(decoder, &rec_(&Value::Bool(true))).expect("内层应成功解码 Bool(true)");
    assert_eq!(value, 1u32);

    let decoder = <DefaultOnError<AsBoolU32> as TrDecode<u32>>::decoder_with_ctx(ctx_());
    let value: u32 = replay_into(decoder, &rec_(&Value::String(string_in("x", Global))))
        .expect("内层失败应回退 default");
    assert_eq!(value, 0u32);

    let decoder = <DefaultOnError<WithInitialU32> as TrDecode<u32>>::decoder_with_ctx(ctx_());
    let value: u32 = replay_into(decoder, &rec_(&Value::String(string_in("x", Global))))
        .expect("内层失败应回退 initial_value");
    assert_eq!(value, 9u32);

    assert_eq!(
        <DefaultOnError<WithInitialU32> as TrDecode<u32>>::initial_value(&ctx_()),
        Some(9u32)
    );

    let generator =
        <DefaultOnError<AsBoolU32> as TrEncode<u32>>::encoder_with_ctx(&5u32, config_());
    assert_eq!(
        collect_actions_(generator),
        vec![
            EncodeAction::WriteValue {
                kind: TokenKind::Bool,
                value: EncodeValue::Bool(true),
            },
            EncodeAction::Done,
        ]
    );

    // 捕获阶段预算超限直接传播，不触发回退。
    let decoder = <DefaultOnError<AsBoolU32> as TrDecode<u32>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(8usize)),
    );
    let error = drive_wire_(decoder, &wstr_("hello")).expect_err("小预算应拒绝捕获");
    assert_eq!(error, TrMessageError::limit_exceeded("buffer"));

    let parent =
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(32usize));
    let child = <DefaultOnError<AsBoolU32> as AdapterDecode<Global, u32>>::decode_ctx(&parent);
    assert_eq!(child.dynamic_budget().max_buffer_bytes, 32usize);
}

/// 测试 `OneOrMany`：Seq 走集合解码、非 Seq 包成单元素、元素错误带偏移传播、
/// `initial_value` 转发、`PreferOne`/`PreferMany` 编码选择与预算。
/// Test `OneOrMany`: Seq collection decode, single-element wrap, element errors with
/// offset, `initial_value` forwarding, `PreferOne`/`PreferMany` encoding and budget.
///
/// - 手段 / Method: 用 `(Same)` 解 Seq 与标量；用带 span 的 Seq 触发第二元素错误；
///   查询 `initial_value`；收集 `PreferOne`（len 1/2）与 `PreferMany`（len 1）动作；
///   8 字节预算驱动捕获。
/// - 判定 / Verdict: 分别得 `[1, 2]` 与 `[7]`；元素错误 `WrongType` 偏移 5；
///   `initial_value = Some([9])`；编码动作严格符合单值/序列选择；预算错误传播。
#[test]
fn one_or_many_decode_encode_and_budget_() {
    let decoder = <OneOrMany<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(ctx_());
    let value: Vec<u32> = replay_into(
        decoder,
        &rec_(&Value::Seq(vec![Value::U64(1), Value::U64(2)])),
    )
    .expect("Seq 记录应逐元素解码");
    assert_eq!(value, vec![1u32, 2u32]);

    let decoder = <OneOrMany<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(ctx_());
    let value: Vec<u32> =
        replay_into(decoder, &rec_(&Value::U64(7))).expect("非 Seq 记录应包成单元素");
    assert_eq!(value, vec![7u32]);

    let recording = Recording::<Global>::new(RecordingNode::Seq {
        items: vec![
            RecordingNode::U32 {
                value: 1u32,
                span: Some(SourceSpan::new(1usize, 2usize)),
            },
            RecordingNode::String {
                value: string_in("bad", Global),
                span: Some(SourceSpan::new(5usize, 8usize)),
            },
        ],
        span: Some(SourceSpan::new(0usize, 9usize)),
    });
    let decoder = <OneOrMany<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(ctx_());
    let error =
        replay_into::<Vec<u32>, _, _>(decoder, &recording).expect_err("第二元素失败应向上传播");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(offset_of_(error), Some(5usize));

    assert_eq!(
        <OneOrMany<WithInitialU32> as TrDecode<Vec<u32>>>::initial_value(&ctx_()),
        Some(vec![9u32])
    );

    let single = vec![7u32];
    assert_eq!(
        collect_actions_(
            <OneOrMany<Same, PreferOne> as TrEncode<Vec<u32>>>::encoder_with_ctx(
                &single,
                config_(),
            )
        ),
        vec![
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(7),
            },
            EncodeAction::Done,
        ]
    );

    let many = vec![1u32, 2u32];
    assert_eq!(
        collect_actions_(
            <OneOrMany<Same, PreferOne> as TrEncode<Vec<u32>>>::encoder_with_ctx(&many, config_(),)
        ),
        vec![
            EncodeAction::WriteSeqBegin { count: 2usize },
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(1),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(2),
            },
            EncodeAction::WriteSeqEnd,
            EncodeAction::Done,
        ]
    );

    assert_eq!(
        collect_actions_(
            <OneOrMany<Same, PreferMany> as TrEncode<Vec<u32>>>::encoder_with_ctx(
                &single,
                config_(),
            )
        ),
        vec![
            EncodeAction::WriteSeqBegin { count: 1usize },
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(7),
            },
            EncodeAction::WriteSeqEnd,
            EncodeAction::Done,
        ]
    );

    let decoder = <OneOrMany<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(8usize)),
    );
    let error = drive_wire_(decoder, &Wire::Seq(vec![Wire::U64(1)])).expect_err("小预算应拒绝捕获");
    assert_eq!(error, TrMessageError::limit_exceeded("buffer"));

    let parent =
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(32usize));
    let child = <OneOrMany<Same> as AdapterDecode<Global, Vec<u32>>>::decode_ctx(&parent);
    assert_eq!(child.dynamic_budget().max_buffer_bytes, 32usize);
}

/// 测试 `VecSkipError`：失败元素跳过、其余保序保留、空序列、Span 捕获、元素预算
/// 错误传播、编码逐元素与 `initial_value = None`。
/// Test `VecSkipError`: skipping failed elements, preserving the rest in order, empty
/// seq, span capture, element budget errors, encoding, and `initial_value = None`.
///
/// - 手段 / Method: 用 `VecSkipError<Same>` 重放含坏元素的记录（含带 span 捕获）、空
///   序列；用 20 字节预算驱动含超长字符串元素的 wire；收集编码动作并查询
///   `initial_value`；检查 `AdapterDecode` 保留预算。
/// - 判定 / Verdict: 得到 `[1, 3]` / `[]`；元素预算超限返回 `LimitExceeded("buffer")`
///   而非跳过；编码为逐元素序列；`initial_value = None`；子上下文预算 32。
#[test]
fn vec_skip_error_skip_encode_and_budget_() {
    let recording = rec_(&Value::Seq(vec![
        Value::U64(1),
        Value::String(string_in("bad", Global)),
        Value::U64(3),
    ]));
    let decoder = <VecSkipError<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(ctx_());
    let value: Vec<u32> = replay_into(decoder, &recording).expect("失败元素应被跳过");
    assert_eq!(value, vec![1u32, 3u32]);

    // 带 span 捕获后重放：元素 SourceSpan 不影响结果。
    let wire = Wire::Seq(vec![Wire::U64(1), Wire::Str("bad".into()), Wire::U64(3)]);
    let capture = <Recording<Global> as TrDecode<Recording<Global>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global),
    );
    let recording = drive_wire_(capture, &wire).expect("捕获应成功");
    let decoder = <VecSkipError<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(ctx_());
    let value: Vec<u32> = replay_into(decoder, &recording).expect("带 span 记录应跳过坏元素");
    assert_eq!(value, vec![1u32, 3u32]);

    let decoder = <VecSkipError<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(ctx_());
    let value: Vec<u32> =
        replay_into(decoder, &rec_(&Value::Seq(Vec::new()))).expect("空序列应成功");
    assert!(value.is_empty());

    // 元素捕获预算：元素 1 成本 16，元素 2（String 8 字节）成本 24 > 20 -> 传播错误。
    let decoder = <VecSkipError<Same> as TrDecode<Vec<u32>>>::decoder_with_ctx(
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(20usize)),
    );
    let wire = Wire::Seq(vec![Wire::U64(1), wstr_("abcdefgh")]);
    let error = drive_wire_(decoder, &wire).expect_err("元素捕获超预算应报错");
    assert_eq!(error, TrMessageError::limit_exceeded("buffer"));

    let many = vec![1u32, 2u32];
    assert_eq!(
        collect_actions_(
            <VecSkipError<Same> as TrEncode<Vec<u32>>>::encoder_with_ctx(&many, config_())
        ),
        vec![
            EncodeAction::WriteSeqBegin { count: 2usize },
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(1),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::U32,
                value: EncodeValue::U32(2),
            },
            EncodeAction::WriteSeqEnd,
            EncodeAction::Done,
        ]
    );

    assert_eq!(
        <VecSkipError<Same> as TrDecode<Vec<u32>>>::initial_value(&ctx_()),
        None
    );

    let parent =
        DecodeCtx::value(config_(), Global).with_dynamic_budget(DynamicBudget::new(32usize));
    let child = <VecSkipError<Same> as AdapterDecode<Global, Vec<u32>>>::decode_ctx(&parent);
    assert_eq!(child.dynamic_budget().max_buffer_bytes, 32usize);
}

/// map key 解码机：key 为具体 `U16` 或 `ValueOneOf(U16 | String)`，值 `u32`；
/// key 统一渲染成 `String` 便于断言收敛结果。
struct KeyMapDecoder_ {
    one_of_: bool,
    state_: u8,
    key_: Option<String>,
    entries_: Vec<(String, u32)>,
    done_: bool,
}

impl KeyMapDecoder_ {
    fn new_(one_of_: bool) -> Self {
        KeyMapDecoder_ {
            one_of_,
            state_: 0u8,
            key_: None,
            entries_: Vec::new(),
            done_: false,
        }
    }

    fn key_elem_(&self) -> ElemKind {
        if self.one_of_ {
            ElemKind::ValueOneOf(TokenKindMask::U16.union(TokenKindMask::STRING))
        } else {
            ElemKind::Value(TokenKind::U16)
        }
    }
}

impl TrMessageDecoder for KeyMapDecoder_ {
    type Output = Vec<(String, u32)>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (0u8, TokenEvent::MapBegin { .. }) => {
                self.state_ = 1u8;
                let key = self.key_elem_();
                Ok(DecodeAction::NeedEntryOrEnd { key })
            }
            (1u8, TokenEvent::Value { kind, value }) => {
                let rendered = match (kind, value) {
                    (TokenKind::U16, ValueRef::U16(value)) => value.to_string(),
                    (TokenKind::String, ValueRef::String(text)) if self.one_of_ => text.to_string(),
                    _ => return Err(TrMessageError::WrongType),
                };
                self.key_ = Some(rendered);
                self.state_ = 2u8;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U32,
                })
            }
            (
                2u8,
                TokenEvent::Value {
                    kind: TokenKind::U32,
                    value: ValueRef::U32(value),
                },
            ) => {
                let Some(key) = self.key_.take() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                self.entries_.push((key, value));
                self.state_ = 1u8;
                let key = self.key_elem_();
                Ok(DecodeAction::NeedEntryOrEnd { key })
            }
            (1u8, TokenEvent::MapEnd) => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.entries_)
        } else {
            Err(self)
        }
    }
}

/// `Vec` 元素为 `ValueOneOf(U16 | String)` 的解码机；元素渲染为 `String`。
struct OneOfSeqDecoder_ {
    state_: u8,
    items_: Vec<String>,
    done_: bool,
}

impl OneOfSeqDecoder_ {
    fn new_() -> Self {
        OneOfSeqDecoder_ {
            state_: 0u8,
            items_: Vec::new(),
            done_: false,
        }
    }
}

impl TrMessageDecoder for OneOfSeqDecoder_ {
    type Output = Vec<String>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        let elem = ElemKind::ValueOneOf(TokenKindMask::U16.union(TokenKindMask::STRING));
        match (self.state_, event) {
            (0u8, TokenEvent::SeqBegin { .. }) => {
                self.state_ = 1u8;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem,
                    allow_null: false,
                })
            }
            (1u8, TokenEvent::Value { kind, value }) => {
                match (kind, value) {
                    (TokenKind::U16, ValueRef::U16(value)) => self.items_.push(value.to_string()),
                    (TokenKind::String, ValueRef::String(text)) => {
                        self.items_.push(text.to_string())
                    }
                    _ => return Err(TrMessageError::WrongType),
                }
                Ok(DecodeAction::NeedElemOrEnd {
                    elem,
                    allow_null: false,
                })
            }
            (1u8, TokenEvent::SeqEnd) => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.items_)
        } else {
            Err(self)
        }
    }
}

/// 测试 `NeedEntryOrEnd` 的具体 / 无 tag 联合 key 重放，以及 `ElemKind::ValueOneOf`
/// 的序列元素重放（整数族按值收敛、字符串族按记录 kind）。
/// Test concrete / untagged-union map-key replay and `ElemKind::ValueOneOf` sequence
/// elements (integer first-fit and string kind).
///
/// - 手段 / Method: 对 `KeyMapDecoder_`（具体 `U16` 与 `ValueOneOf(U16|String)`）重放
///   含 `U64` / `String` key 的记录；对 `OneOfSeqDecoder_` 重放 `[U64(3), "x"]`。
/// - 判定 / Verdict: 具体 `U16` key 由 `U64` 收敛；联合 key 字符串与整数分别按记录
///   kind 收敛；序列元素得到 `["3", "x"]`。
#[test]
fn replay_map_key_and_one_of_elem_() {
    let recording = rec_(&Value::Map(vec![(Value::U64(7), Value::U64(9))]));
    let entries: Vec<(String, u32)> =
        replay_into(KeyMapDecoder_::new_(false), &recording).expect("U64 key 应收敛为 U16");
    assert_eq!(entries, vec![("7".to_string(), 9u32)]);

    let recording = rec_(&Value::Map(vec![(
        Value::String(string_in("k", Global)),
        Value::U64(1),
    )]));
    let entries: Vec<(String, u32)> =
        replay_into(KeyMapDecoder_::new_(true), &recording).expect("字符串 key 应按 String 重放");
    assert_eq!(entries, vec![("k".to_string(), 1u32)]);

    let recording = rec_(&Value::Map(vec![(Value::U64(7), Value::U64(2))]));
    let entries: Vec<(String, u32)> =
        replay_into(KeyMapDecoder_::new_(true), &recording).expect("整数 key 应收敛为 U16");
    assert_eq!(entries, vec![("7".to_string(), 2u32)]);

    let recording = rec_(&Value::Seq(vec![
        Value::U64(3),
        Value::String(string_in("x", Global)),
    ]));
    let items: Vec<String> =
        replay_into(OneOfSeqDecoder_::new_(), &recording).expect("ValueOneOf 元素应成功");
    assert_eq!(items, vec!["3".to_string(), "x".to_string()]);
}

/// 测试 `LayerDecoder` 的 map key 路径 `$["k"]`。
/// Test the map-key path `$["k"]` in `LayerDecoder`.
///
/// - 手段 / Method: 用 `Limits::default().with_max_string_len(0)` 包裹
///   `MapU32Decoder_`，喂入 `MapBegin` 与 key `"k"`。
/// - 判定 / Verdict: key 字符串长度超限返回 `LimitExceeded("max_string_len")`，路径为
///   `$["k"]`。
#[test]
fn layer_decoder_map_key_path_() {
    let mut decoder = LayerDecoder::new(
        MapU32Decoder_::new_(),
        Limits::default().with_max_string_len(0usize),
    );
    decoder
        .on_event(TokenEvent::MapBegin { count: None })
        .expect("MapBegin 应通过");
    let error = decoder
        .on_event(TokenEvent::Value {
            kind: TokenKind::String,
            value: ValueRef::String("k"),
        })
        .expect_err("key 字符串长度为 1，应超过 max_string_len(0)");
    assert_eq!(error, TrMessageError::limit_exceeded("max_string_len"));
    assert_eq!(path_of_(error), Some("$[\"k\"]".to_string()));
}
