//! `Layer` 事件中间件：解码/编码两侧的观察、拒绝与（schema 合法的）改写。
//!
//! [`LayerDecoder`] 包裹任意 [`TrMessageDecoder`]，[`LayerEncoder`] 包裹任意
//! [`TrMessageEncoder`]；二者维护结构化路径栈（`$.field`、`$.seq[1]`、
//! `$["key"]`），在 layer 或 inner 返回错误时用
//! [`TrMessageError::attach_missing`] 补上路径（保留重放记录的原偏移）。
//!
//! [`Limits`] 是内置的解码侧限额 layer：`max_depth` / `max_events` /
//! `max_string_len` / `max_bytes_len`，默认全部关闭；超限返回
//! [`TrMessageError::limit_exceeded`]。
//!
//! typed 路径只保证观察、路径、限额与 schema 合法的改写安全；任意重写/丢弃事件
//! 可能让 typed parser 报错，完整改写面向动态通道。生成状态机不变。

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use crate::message::{
    DecodeAction, EncodeAck, EncodeAction, EncodeValue, ErrorPath, FieldKey, TagWidth, TokenEvent,
    TokenKind, TrMessageDecoder, TrMessageEncoder, TrMessageError, ValueRef,
};

/// 解码/编码事件中间件。
///
/// 默认实现全部放行（`Ok` / 原样返回 action）。实现者可以：
///
/// - [`on_decode_event`](Self::on_decode_event)：观察或拒绝解码事件（例如
///   [`Limits`]）；
/// - [`on_decode_action`](Self::on_decode_action)：观察或改写子机返回的动作；
/// - [`on_encode_action`](Self::on_encode_action)：观察或拒绝编码动作；
/// - [`on_encode_ack`](Self::on_encode_ack)：观察编码 ack。
///
/// 解码侧 `start()` 返回的初始动作不经过 `on_decode_action`（`start` 是只读
/// 方法）；其余动作都会经过。layer 返回的错误由包裹器附加当前路径。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{Layer, Limits};
/// use abs_denco::message::{TokenEvent, TrMessageError, ValueRef};
///
/// /// 拒绝任何长度超过 4 的字符串。
/// struct ShortStrings;
/// impl Layer for ShortStrings {
///     fn on_decode_event(&mut self, event: &TokenEvent<'_>) -> Result<(), TrMessageError> {
///         if let TokenEvent::Value { value: ValueRef::String(text), .. } = event
///             && text.len() > 4usize
///         {
///             return Err(TrMessageError::validation_failed("string too long"));
///         }
///         Ok(())
///     }
/// }
///
/// let layer = Limits::default().with_max_events(16usize);
/// assert!(layer.max_events() == Some(16usize));
/// ```
pub trait Layer {
    /// 观察解码事件；返回 `Err` 拒绝。
    fn on_decode_event(&mut self, _event: &TokenEvent<'_>) -> Result<(), TrMessageError> {
        Ok(())
    }

    /// 观察或改写子机返回的解码动作。
    fn on_decode_action(&mut self, action: DecodeAction) -> Result<DecodeAction, TrMessageError> {
        Ok(action)
    }

    /// 观察编码动作；返回 `Err` 拒绝（由包裹器转为 `EncodeAction::Fail`）。
    fn on_encode_action(&mut self, _action: &EncodeAction<'_>) -> Result<(), TrMessageError> {
        Ok(())
    }

    /// 观察编码 ack。
    fn on_encode_ack(&mut self, _ack: EncodeAck) {}
}

/// 路径片段（内部构造 [`ErrorPath`] 用）。
#[derive(Clone)]
enum Segment_ {
    Field_(String),
    Index_(usize),
}

/// 路径栈帧。
#[derive(Clone)]
enum PathFrame_ {
    Struct_ {
        field_: Option<Segment_>,
    },
    Seq_ {
        next_: usize,
        current_: Option<usize>,
        pending_: bool,
    },
    Map_ {
        key_: Option<String>,
        expecting_key_: bool,
    },
    Enum_,
}

/// 由帧栈构造结构化路径。
fn path_from_frames_(frames: &[PathFrame_]) -> ErrorPath {
    let mut path = ErrorPath::new();
    for frame in frames {
        match frame {
            PathFrame_::Struct_ {
                field_: Some(Segment_::Field_(name)),
            } => path.push_field(name.clone()),
            PathFrame_::Struct_ {
                field_: Some(Segment_::Index_(index)),
            } => path.push_index(*index),
            PathFrame_::Struct_ { field_: None } => {}
            PathFrame_::Seq_ {
                current_: Some(index),
                ..
            } => path.push_index(*index),
            PathFrame_::Seq_ { current_: None, .. } => {}
            PathFrame_::Map_ {
                key_: Some(key), ..
            } => path.push_key(key.clone()),
            PathFrame_::Map_ { key_: None, .. } => {}
            PathFrame_::Enum_ => {}
        }
    }
    path
}

/// 把解码事件对应的路径信息更新到帧栈（事件到达、喂给 inner 之前）。
fn decode_pre_event_(frames: &mut [PathFrame_], event: &TokenEvent<'_>) {
    // 序列元素起始事件：为父 Seq 帧记录当前元素下标。
    let element_start = matches!(
        event,
        TokenEvent::Value { .. }
            | TokenEvent::Null
            | TokenEvent::SeqBegin { .. }
            | TokenEvent::StructBegin { .. }
            | TokenEvent::MapBegin { .. }
            | TokenEvent::EnumBegin { .. }
    );
    if element_start
        && let Some(PathFrame_::Seq_ {
            next_,
            current_,
            pending_,
        }) = frames.last_mut()
        && *pending_
    {
        *current_ = Some(*next_);
        *next_ = next_.saturating_add(1usize);
        *pending_ = false;
    }
    match event {
        TokenEvent::FieldKey(key) => {
            if let Some(PathFrame_::Struct_ { field_ }) = frames.last_mut() {
                *field_ = Some(match key {
                    FieldKey::Name(name) => Segment_::Field_((*name).to_string()),
                    FieldKey::Tag(tag) => Segment_::Field_(format!("#{tag}")),
                    FieldKey::Index(index) => Segment_::Index_(*index),
                });
            }
        }
        TokenEvent::Value { value, .. } => {
            if let Some(PathFrame_::Map_ {
                key_,
                expecting_key_,
            }) = frames.last_mut()
                && *expecting_key_
            {
                *key_ = Some(value_key_text_(*value));
                *expecting_key_ = false;
            }
        }
        TokenEvent::Null => {
            if let Some(PathFrame_::Map_ {
                key_,
                expecting_key_,
            }) = frames.last_mut()
                && *expecting_key_
            {
                *key_ = Some("<null>".to_string());
                *expecting_key_ = false;
            }
        }
        TokenEvent::StructEnd => {
            if let Some(PathFrame_::Struct_ { field_ }) = frames.last_mut() {
                *field_ = None;
            }
        }
        TokenEvent::SeqEnd => {
            if let Some(PathFrame_::Seq_ {
                current_, pending_, ..
            }) = frames.last_mut()
            {
                *current_ = None;
                *pending_ = false;
            }
        }
        TokenEvent::MapEnd => {
            if let Some(PathFrame_::Map_ {
                key_,
                expecting_key_,
            }) = frames.last_mut()
            {
                *key_ = None;
                *expecting_key_ = false;
            }
        }
        _ => {}
    }
}

/// 容器开始/结束后的帧栈 push/pop。
fn decode_post_event_(frames: &mut Vec<PathFrame_>, event: &TokenEvent<'_>) {
    match event {
        TokenEvent::StructBegin { .. } => frames.push(PathFrame_::Struct_ { field_: None }),
        TokenEvent::SeqBegin { .. } => frames.push(PathFrame_::Seq_ {
            next_: 0usize,
            current_: None,
            pending_: false,
        }),
        TokenEvent::MapBegin { .. } => frames.push(PathFrame_::Map_ {
            key_: None,
            expecting_key_: false,
        }),
        TokenEvent::EnumBegin { .. } => frames.push(PathFrame_::Enum_),
        TokenEvent::StructEnd => {
            if matches!(frames.last(), Some(PathFrame_::Struct_ { .. })) {
                frames.pop();
            }
        }
        TokenEvent::SeqEnd => {
            if matches!(frames.last(), Some(PathFrame_::Seq_ { .. })) {
                frames.pop();
            }
        }
        TokenEvent::MapEnd => {
            if matches!(frames.last(), Some(PathFrame_::Map_ { .. })) {
                frames.pop();
            }
        }
        TokenEvent::EnumEnd => {
            if matches!(frames.last(), Some(PathFrame_::Enum_)) {
                frames.pop();
            }
        }
        _ => {}
    }
}

/// 记录「下一个事件是 map key / seq 元素」的动作提示。
fn observe_decode_action_(frames: &mut [PathFrame_], action: DecodeAction) {
    match action {
        DecodeAction::NeedEntryOrEnd { .. } | DecodeAction::NeedAnyEntryOrEnd => {
            if let Some(PathFrame_::Map_ { expecting_key_, .. }) = frames.last_mut() {
                *expecting_key_ = true;
            }
        }
        DecodeAction::NeedElemOrEnd { .. } | DecodeAction::NeedAnyElemOrEnd => {
            if let Some(PathFrame_::Seq_ { pending_, .. }) = frames.last_mut() {
                *pending_ = true;
            }
        }
        _ => {}
    }
}

/// 包裹解码子机并维护路径/转发 layer 的中间件。
///
/// `on_event` 顺序：先更新路径提示 → `layer.on_decode_event` → `inner.on_event`
/// → 更新帧栈 → `layer.on_decode_action`（可改写返回动作）。layer 或 inner 返回的
/// 错误都会以当前路径 `attach_missing(Some(path), None)` 补齐附件，保留已有偏移。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{LayerDecoder, Limits};
/// use abs_denco::message::{
///     DecodeAction, TagWidth, TokenEvent, TrMessageDecoder, TrMessageError,
/// };
///
/// struct AnyDecoder;
/// impl TrMessageDecoder for AnyDecoder {
///     type Output = ();
///     const TAG_WIDTH: TagWidth = TagWidth::U16;
///     fn start(&self) -> DecodeAction { DecodeAction::NeedValue { kind: abs_denco::message::TokenKind::U8 } }
///     fn on_event(&mut self, _event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
///         Ok(DecodeAction::Done)
///     }
///     fn finish(self) -> Result<(), Self> { Ok(()) }
/// }
///
/// let mut decoder = LayerDecoder::new(AnyDecoder, Limits::default().with_max_events(8usize));
/// assert_eq!(decoder.start(), DecodeAction::NeedValue { kind: abs_denco::message::TokenKind::U8 });
/// ```
pub struct LayerDecoder<D: TrMessageDecoder, L: Layer> {
    inner_: D,
    layer_: L,
    frames_: Vec<PathFrame_>,
}

impl<D: TrMessageDecoder, L: Layer> LayerDecoder<D, L> {
    /// 用子机与 layer 构造包裹器。
    pub fn new(inner: D, layer: L) -> Self {
        LayerDecoder {
            inner_: inner,
            layer_: layer,
            frames_: Vec::new(),
        }
    }

    /// 返回当前路径（诊断用）。
    pub fn path(&self) -> ErrorPath {
        path_from_frames_(&self.frames_)
    }

    /// 借用内层子机。
    pub fn inner(&self) -> &D {
        &self.inner_
    }

    /// 可变借用内层子机。
    pub fn inner_mut(&mut self) -> &mut D {
        &mut self.inner_
    }

    /// 借用 layer。
    pub fn layer(&self) -> &L {
        &self.layer_
    }

    /// 可变借用 layer。
    pub fn layer_mut(&mut self) -> &mut L {
        &mut self.layer_
    }

    /// 拆回内层子机与 layer。
    pub fn into_parts(self) -> (D, L) {
        (self.inner_, self.layer_)
    }

    /// 用当前路径补附件。
    fn attach_(&self, error: TrMessageError) -> TrMessageError {
        error.attach_missing(Some(path_from_frames_(&self.frames_)), None)
    }
}

impl<D: TrMessageDecoder, L: Layer> TrMessageDecoder for LayerDecoder<D, L> {
    type Output = D::Output;

    const TAG_WIDTH: TagWidth = D::TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        // `start` 为只读方法：初始动作不经过 layer，直接透传。
        self.inner_.start()
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        decode_pre_event_(&mut self.frames_, &event);
        if let Err(error) = self.layer_.on_decode_event(&event) {
            return Err(self.attach_(error));
        }
        let action = match self.inner_.on_event(event) {
            Ok(action) => action,
            Err(error) => return Err(self.attach_(error)),
        };
        decode_post_event_(&mut self.frames_, &event);
        let action = match self.layer_.on_decode_action(action) {
            Ok(action) => action,
            Err(error) => return Err(self.attach_(error)),
        };
        observe_decode_action_(&mut self.frames_, action);
        Ok(action)
    }

    fn finish(self) -> Result<Self::Output, Self> {
        let LayerDecoder {
            inner_,
            layer_,
            frames_,
        } = self;
        match inner_.finish() {
            Ok(output) => Ok(output),
            Err(inner_) => Err(LayerDecoder {
                inner_,
                layer_,
                frames_,
            }),
        }
    }
}

/// 编码动作对应的路径更新（进入 layer 之前）。
fn encode_pre_action_(frames: &mut [PathFrame_], action: &EncodeAction<'_>) {
    let ending = matches!(
        action,
        EncodeAction::WriteStructEnd
            | EncodeAction::WriteSeqEnd
            | EncodeAction::WriteMapEnd
            | EncodeAction::WriteEnumEnd
    );
    if ending {
        clear_current_(frames);
        return;
    }
    if matches!(action, EncodeAction::WriteFieldEnd) {
        if let Some(PathFrame_::Struct_ { field_ }) = frames.last_mut() {
            *field_ = None;
        }
        return;
    }
    if matches!(action, EncodeAction::WriteEntryEnd) {
        if let Some(PathFrame_::Map_ { key_, .. }) = frames.last_mut() {
            *key_ = None;
        }
        return;
    }
    match action {
        EncodeAction::WriteFieldBegin { field, .. } | EncodeAction::WriteField { field, .. } => {
            if let Some(PathFrame_::Struct_ { field_: slot }) = frames.last_mut() {
                *slot = Some(Segment_::Field_(field.name.to_string()));
            }
        }
        EncodeAction::WriteEntryBegin { kind, value } => {
            if let Some(PathFrame_::Map_ { key_, .. }) = frames.last_mut() {
                *key_ = Some(encode_key_text_(*kind, value));
            }
        }
        EncodeAction::WriteEntryBeginOneOf { kind, value, .. } => {
            if let Some(PathFrame_::Map_ { key_, .. }) = frames.last_mut() {
                *key_ = Some(encode_key_text_(*kind, value));
            }
        }
        EncodeAction::WriteEntry { key_kind, key, .. } => {
            if let Some(PathFrame_::Map_ { key_, .. }) = frames.last_mut() {
                *key_ = Some(encode_key_text_(*key_kind, key));
            }
        }
        EncodeAction::WriteValue { .. }
        | EncodeAction::WriteSeqBegin { .. }
        | EncodeAction::WriteStructBegin { .. }
        | EncodeAction::WriteMapBegin { .. }
        | EncodeAction::WriteEnumHead { .. } => {
            if let Some(PathFrame_::Seq_ {
                next_, current_, ..
            }) = frames.last_mut()
            {
                *current_ = Some(*next_);
                *next_ = next_.saturating_add(1usize);
            }
        }
        _ => {}
    }
}

/// 清空当前帧的「子位置」信息（容器/字段/entry 收尾）。
fn clear_current_(frames: &mut [PathFrame_]) {
    match frames.last_mut() {
        Some(PathFrame_::Struct_ { field_ }) => *field_ = None,
        Some(PathFrame_::Seq_ { current_, .. }) => *current_ = None,
        Some(PathFrame_::Map_ { key_, .. }) => *key_ = None,
        _ => {}
    }
}

/// 编码容器帧 push/pop。
fn encode_post_action_(frames: &mut Vec<PathFrame_>, action: &EncodeAction<'_>) {
    match action {
        EncodeAction::WriteStructBegin { .. } => {
            frames.push(PathFrame_::Struct_ { field_: None });
        }
        EncodeAction::WriteSeqBegin { .. } => frames.push(PathFrame_::Seq_ {
            next_: 0usize,
            current_: None,
            pending_: false,
        }),
        EncodeAction::WriteMapBegin { .. } => frames.push(PathFrame_::Map_ {
            key_: None,
            expecting_key_: false,
        }),
        EncodeAction::WriteEnumHead { .. } => frames.push(PathFrame_::Enum_),
        EncodeAction::WriteStructEnd => {
            if matches!(frames.last(), Some(PathFrame_::Struct_ { .. })) {
                frames.pop();
            }
        }
        EncodeAction::WriteSeqEnd => {
            if matches!(frames.last(), Some(PathFrame_::Seq_ { .. })) {
                frames.pop();
            }
        }
        EncodeAction::WriteMapEnd => {
            if matches!(frames.last(), Some(PathFrame_::Map_ { .. })) {
                frames.pop();
            }
        }
        EncodeAction::WriteEnumEnd => {
            if matches!(frames.last(), Some(PathFrame_::Enum_)) {
                frames.pop();
            }
        }
        _ => {}
    }
}

/// 包裹编码 generator：观察动作、拒绝时转为 [`EncodeAction::Fail`] 并附路径。
///
/// - inner 返回 [`EncodeAction::Fail`] 时原样透传并补当前路径（只补缺失附件）；
/// - layer 拒绝时返回 `EncodeAction::Fail(error.attach_missing(path))`；
/// - `ack` 转发给 inner 并通知 layer。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{Layer, LayerEncoder};
/// use abs_denco::message::{EncodeAck, EncodeAction, TagWidth, TrMessageEncoder};
///
/// struct DoneEncoder;
/// impl<'v> TrMessageEncoder<'v> for DoneEncoder {
///     type Value = ();
///     const TAG_WIDTH: TagWidth = TagWidth::U16;
///     fn next(&mut self) -> EncodeAction<'v> { EncodeAction::Done }
///     fn ack(&mut self, _ack: EncodeAck) {}
/// }
///
/// struct NoopLayer;
/// impl Layer for NoopLayer {}
///
/// let mut encoder = LayerEncoder::new(DoneEncoder, NoopLayer);
/// assert_eq!(encoder.next(), EncodeAction::Done);
/// ```
pub struct LayerEncoder<'v, G: TrMessageEncoder<'v>, L: Layer> {
    inner_: G,
    layer_: L,
    frames_: Vec<PathFrame_>,
    marker_: core::marker::PhantomData<&'v ()>,
}

impl<'v, G: TrMessageEncoder<'v>, L: Layer> LayerEncoder<'v, G, L> {
    /// 用 generator 与 layer 构造包裹器。
    pub fn new(inner: G, layer: L) -> Self {
        LayerEncoder {
            inner_: inner,
            layer_: layer,
            frames_: Vec::new(),
            marker_: core::marker::PhantomData,
        }
    }

    /// 返回当前路径（诊断用）。
    pub fn path(&self) -> ErrorPath {
        path_from_frames_(&self.frames_)
    }

    /// 借用内层 generator。
    pub fn inner(&self) -> &G {
        &self.inner_
    }

    /// 借用 layer。
    pub fn layer(&self) -> &L {
        &self.layer_
    }

    /// 拆回内层 generator 与 layer。
    pub fn into_parts(self) -> (G, L) {
        (self.inner_, self.layer_)
    }

    /// 用当前路径补附件。
    fn attach_(&self, error: TrMessageError) -> TrMessageError {
        error.attach_missing(Some(path_from_frames_(&self.frames_)), None)
    }
}

impl<'v, G: TrMessageEncoder<'v>, L: Layer> TrMessageEncoder<'v> for LayerEncoder<'v, G, L> {
    type Value = G::Value;

    const TAG_WIDTH: TagWidth = G::TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        let action = self.inner_.next();
        if let EncodeAction::Fail(error) = &action {
            // inner 侧错误：透传并补当前路径（保留已有附件）。
            return EncodeAction::Fail(self.attach_(*error));
        }
        encode_pre_action_(&mut self.frames_, &action);
        if let Err(error) = self.layer_.on_encode_action(&action) {
            return EncodeAction::Fail(self.attach_(error));
        }
        encode_post_action_(&mut self.frames_, &action);
        action
    }

    fn ack(&mut self, ack: EncodeAck) {
        self.inner_.ack(ack);
        self.layer_.on_encode_ack(ack);
    }
}

/// 把解码事件里的 map key 渲染成路径文本。
fn value_key_text_(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::String(text) => text.to_string(),
        ValueRef::Bytes(data) => format!("<bytes:{}>", data.len()),
        ValueRef::Bool(value) => {
            if value {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        ValueRef::U8(value) => value.to_string(),
        ValueRef::U16(value) => value.to_string(),
        ValueRef::U32(value) => value.to_string(),
        ValueRef::U64(value) => value.to_string(),
        ValueRef::U128(value) => value.to_string(),
        ValueRef::I8(value) => value.to_string(),
        ValueRef::I16(value) => value.to_string(),
        ValueRef::I32(value) => value.to_string(),
        ValueRef::I64(value) => value.to_string(),
        ValueRef::I128(value) => value.to_string(),
        ValueRef::F32(value) => format!("{value}"),
        ValueRef::F64(value) => format!("{value}"),
        ValueRef::Char(value) => value.to_string(),
        ValueRef::Null => "<null>".to_string(),
    }
}

/// 把编码动作里的 map key 渲染成路径文本。
fn encode_key_text_(kind: TokenKind, value: &EncodeValue<'_>) -> String {
    let _ = kind;
    match value {
        EncodeValue::String(text) => (*text).to_string(),
        EncodeValue::OwnedString(text) => text.clone(),
        EncodeValue::Bytes(data) => format!("<bytes:{}>", data.len()),
        EncodeValue::OwnedBytes(data) => format!("<bytes:{}>", data.len()),
        EncodeValue::Bool(value) => {
            if *value {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        EncodeValue::U8(value) => value.to_string(),
        EncodeValue::U16(value) => value.to_string(),
        EncodeValue::U32(value) => value.to_string(),
        EncodeValue::U64(value) => value.to_string(),
        EncodeValue::U128(value) => value.to_string(),
        EncodeValue::I8(value) => value.to_string(),
        EncodeValue::I16(value) => value.to_string(),
        EncodeValue::I32(value) => value.to_string(),
        EncodeValue::I64(value) => value.to_string(),
        EncodeValue::I128(value) => value.to_string(),
        EncodeValue::F32(value) => format!("{value}"),
        EncodeValue::F64(value) => format!("{value}"),
        EncodeValue::Char(value) => value.to_string(),
        EncodeValue::Null => "<null>".to_string(),
    }
}

/// 解码侧限额 layer。
///
/// 所有限额默认关闭（`None`），用 builder 方法开启：
///
/// - `max_depth`：容器嵌套深度（`StructBegin` / `SeqBegin` / `MapBegin` /
///   `EnumBegin` 使深度 +1，对应 End 事件 -1；根容器深度为 1）；
/// - `max_events`：收到的解码事件总数（含 `SourceSpan`）；
/// - `max_string_len`：`ValueRef::String` 的字节长度；
/// - `max_bytes_len`：`ValueRef::Bytes` 的字节长度。
///
/// 超限返回 `TrMessageError::limit_exceeded("max_depth" | "max_events" |
/// "max_string_len" | "max_bytes_len")`；路径由 [`LayerDecoder`] 附加。只作用于
/// 解码侧（编码侧为默认放行）。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{Layer, Limits};
/// use abs_denco::message::{TokenEvent, TrMessageError};
///
/// let mut limits = Limits::default()
///     .with_max_depth(2usize)
///     .with_max_events(32usize)
///     .with_max_string_len(8usize)
///     .with_max_bytes_len(16usize);
/// assert_eq!(limits.max_depth(), Some(2usize));
/// assert_eq!(limits.max_events(), Some(32usize));
/// assert_eq!(limits.max_string_len(), Some(8usize));
/// assert_eq!(limits.max_bytes_len(), Some(16usize));
///
/// limits.on_decode_event(&TokenEvent::SeqBegin { count: None }).expect("深度 1 合法");
/// limits.on_decode_event(&TokenEvent::SeqBegin { count: None }).expect("深度 2 合法");
/// let error = limits
///     .on_decode_event(&TokenEvent::SeqBegin { count: None })
///     .expect_err("深度 3 超限");
/// assert_eq!(error, TrMessageError::limit_exceeded("max_depth"));
/// ```
#[derive(Clone, Debug, Default)]
pub struct Limits {
    max_depth_: Option<usize>,
    max_events_: Option<usize>,
    max_string_len_: Option<usize>,
    max_bytes_len_: Option<usize>,
    depth_: usize,
    events_: usize,
}

impl Limits {
    /// 构造全部关闭的限额（等价于 [`Limits::default`]）。
    pub fn new() -> Self {
        Limits::default()
    }

    /// 设置容器嵌套深度上限。
    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth_ = Some(max_depth);
        self
    }

    /// 设置事件总数上限。
    pub fn with_max_events(mut self, max_events: usize) -> Self {
        self.max_events_ = Some(max_events);
        self
    }

    /// 设置字符串字节长度上限。
    pub fn with_max_string_len(mut self, max_string_len: usize) -> Self {
        self.max_string_len_ = Some(max_string_len);
        self
    }

    /// 设置字节串字节长度上限。
    pub fn with_max_bytes_len(mut self, max_bytes_len: usize) -> Self {
        self.max_bytes_len_ = Some(max_bytes_len);
        self
    }

    /// 当前深度上限。
    pub fn max_depth(&self) -> Option<usize> {
        self.max_depth_
    }

    /// 当前事件总数上限。
    pub fn max_events(&self) -> Option<usize> {
        self.max_events_
    }

    /// 当前字符串长度上限。
    pub fn max_string_len(&self) -> Option<usize> {
        self.max_string_len_
    }

    /// 当前字节串长度上限。
    pub fn max_bytes_len(&self) -> Option<usize> {
        self.max_bytes_len_
    }

    /// 重置运行期计数（复用同一个 `Limits` 再次包裹解码器时使用）。
    pub fn reset(&mut self) {
        self.depth_ = 0usize;
        self.events_ = 0usize;
    }
}

impl Layer for Limits {
    fn on_decode_event(&mut self, event: &TokenEvent<'_>) -> Result<(), TrMessageError> {
        // `SourceSpan` 是动态动作下的源位置元数据，不计入事件总数与长度/深度。
        if matches!(event, TokenEvent::SourceSpan { .. }) {
            return Ok(());
        }
        self.events_ = self.events_.saturating_add(1usize);
        if let Some(max) = self.max_events_
            && self.events_ > max
        {
            return Err(TrMessageError::limit_exceeded("max_events"));
        }
        match event {
            TokenEvent::StructBegin { .. }
            | TokenEvent::SeqBegin { .. }
            | TokenEvent::MapBegin { .. }
            | TokenEvent::EnumBegin { .. } => {
                self.depth_ = self.depth_.saturating_add(1usize);
                if let Some(max) = self.max_depth_
                    && self.depth_ > max
                {
                    return Err(TrMessageError::limit_exceeded("max_depth"));
                }
            }
            TokenEvent::StructEnd
            | TokenEvent::SeqEnd
            | TokenEvent::MapEnd
            | TokenEvent::EnumEnd => {
                self.depth_ = self.depth_.saturating_sub(1usize);
            }
            TokenEvent::Value {
                value: ValueRef::String(text),
                ..
            } => {
                if let Some(max) = self.max_string_len_
                    && text.len() > max
                {
                    return Err(TrMessageError::limit_exceeded("max_string_len"));
                }
            }
            TokenEvent::Value {
                value: ValueRef::Bytes(data),
                ..
            } => {
                if let Some(max) = self.max_bytes_len_
                    && data.len() > max
                {
                    return Err(TrMessageError::limit_exceeded("max_bytes_len"));
                }
            }
            _ => {}
        }
        Ok(())
    }
}
