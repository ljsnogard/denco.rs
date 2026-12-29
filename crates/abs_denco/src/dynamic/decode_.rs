//! 动态解码的通用显式栈状态机：`Value<A>` 与 `Recording<A>` 共用。
//!
//! 状态机只响应动态动作（[`DecodeAction::NeedAny`] /
//! [`DecodeAction::NeedAnyElemOrEnd`] / [`DecodeAction::NeedAnyEntryOrEnd`]）的
//! 对应事件，用显式 `Vec` 栈维护容器帧，不递归调用栈。`Value` 与 `Recording`
//! 的差别收敛到 [`DynNode_`]：
//!
//! - span：`RecordingNode` 记录每个节点的 `Option<SourceSpan>`；`Value` 忽略；
//! - 重复 map key：`Value` 按 `DuplicatePolicy` 去重/报错；`Recording` 原样保留；
//! - 预算：`Recording` 与回溯捕获按 `DynamicBudget` 计数；`Value` 不限制。
//!
//! 本文件不对外导出；`CaptureDecoder_` 是回溯适配器使用的内部 helper。

use alloc::vec::Vec;
use core::alloc::Allocator;

use super::{
    recording_::{Recording, RecordingNode, SourceSpan},
    value_::scalar_value_,
};
use crate::message::{
    AllocProvider, DecodeAction, DuplicatePolicy, DynamicBudget, TagWidth, TokenEvent, TokenKind,
    TrMessageDecoder, TrMessageError, ValueRef,
};

/// 动态节点构造接口：把动态事件/子树转成具体节点类型。
pub(super) trait DynNode_<A: Allocator>: Sized {
    /// 由标量事件构造节点；`kind` 与 `value` 变体不一致时返回 `WrongType`。
    fn from_scalar_(
        kind: TokenKind,
        value: ValueRef<'_>,
        span: Option<SourceSpan>,
        alloc: A,
    ) -> Result<Self, TrMessageError>;

    /// 构造显式 null 节点。
    fn from_null_(span: Option<SourceSpan>) -> Self;

    /// 构造序列节点。
    fn from_seq_(items: Vec<Self, A>, span: Option<SourceSpan>) -> Self;

    /// 构造 map 节点。
    fn from_map_(entries: Vec<(Self, Self), A>, span: Option<SourceSpan>) -> Self;
}

/// 校验 `TokenKind` 与 `ValueRef` 变体是否匹配（显式 null 容忍任意 kind）。
fn scalar_matches_(kind: TokenKind, value: ValueRef<'_>) -> bool {
    match value {
        ValueRef::Null => true,
        ValueRef::Bool(_) => kind == TokenKind::Bool,
        ValueRef::U8(_) => kind == TokenKind::U8,
        ValueRef::U16(_) => kind == TokenKind::U16,
        ValueRef::U32(_) => kind == TokenKind::U32,
        ValueRef::U64(_) => kind == TokenKind::U64,
        ValueRef::U128(_) => kind == TokenKind::U128,
        ValueRef::I8(_) => kind == TokenKind::I8,
        ValueRef::I16(_) => kind == TokenKind::I16,
        ValueRef::I32(_) => kind == TokenKind::I32,
        ValueRef::I64(_) => kind == TokenKind::I64,
        ValueRef::I128(_) => kind == TokenKind::I128,
        ValueRef::F32(_) => kind == TokenKind::F32,
        ValueRef::F64(_) => kind == TokenKind::F64,
        ValueRef::Char(_) => kind == TokenKind::Char,
        ValueRef::String(_) => kind == TokenKind::String,
        ValueRef::Bytes(_) => kind == TokenKind::Bytes,
    }
}

/// 单个标量节点的近似缓冲开销（节点基础开销 + 字符串/字节长度）。
fn scalar_cost_(value: ValueRef<'_>) -> usize {
    match value {
        ValueRef::Null => 8usize,
        ValueRef::String(text) => 16usize.saturating_add(text.len()),
        ValueRef::Bytes(data) => 16usize.saturating_add(data.len()),
        _ => 16usize,
    }
}

/// 一个容器节点的近似基础开销。
const CONTAINER_COST_: usize = 16usize;

impl<A: Allocator> DynNode_<A> for super::value_::Value<A> {
    fn from_scalar_(
        kind: TokenKind,
        value: ValueRef<'_>,
        _span: Option<SourceSpan>,
        alloc: A,
    ) -> Result<Self, TrMessageError> {
        if !scalar_matches_(kind, value) {
            return Err(TrMessageError::WrongType);
        }
        scalar_value_(kind, value, alloc)
    }

    fn from_null_(_span: Option<SourceSpan>) -> Self {
        super::value_::Value::Null
    }

    fn from_seq_(items: Vec<Self, A>, _span: Option<SourceSpan>) -> Self {
        super::value_::Value::Seq(items)
    }

    fn from_map_(entries: Vec<(Self, Self), A>, _span: Option<SourceSpan>) -> Self {
        super::value_::Value::Map(entries)
    }
}

impl<A: Allocator> DynNode_<A> for RecordingNode<A> {
    fn from_scalar_(
        kind: TokenKind,
        value: ValueRef<'_>,
        span: Option<SourceSpan>,
        alloc: A,
    ) -> Result<Self, TrMessageError> {
        match (kind, value) {
            (_, ValueRef::Null) => Ok(RecordingNode::Null { span }),
            (TokenKind::Bool, ValueRef::Bool(value)) => Ok(RecordingNode::Bool { value, span }),
            (TokenKind::U8, ValueRef::U8(value)) => Ok(RecordingNode::U8 { value, span }),
            (TokenKind::U16, ValueRef::U16(value)) => Ok(RecordingNode::U16 { value, span }),
            (TokenKind::U32, ValueRef::U32(value)) => Ok(RecordingNode::U32 { value, span }),
            (TokenKind::U64, ValueRef::U64(value)) => Ok(RecordingNode::U64 { value, span }),
            (TokenKind::U128, ValueRef::U128(value)) => Ok(RecordingNode::U128 { value, span }),
            (TokenKind::I8, ValueRef::I8(value)) => Ok(RecordingNode::I8 { value, span }),
            (TokenKind::I16, ValueRef::I16(value)) => Ok(RecordingNode::I16 { value, span }),
            (TokenKind::I32, ValueRef::I32(value)) => Ok(RecordingNode::I32 { value, span }),
            (TokenKind::I64, ValueRef::I64(value)) => Ok(RecordingNode::I64 { value, span }),
            (TokenKind::I128, ValueRef::I128(value)) => Ok(RecordingNode::I128 { value, span }),
            (TokenKind::F32, ValueRef::F32(value)) => Ok(RecordingNode::F32 { value, span }),
            (TokenKind::F64, ValueRef::F64(value)) => Ok(RecordingNode::F64 { value, span }),
            (TokenKind::Char, ValueRef::Char(value)) => Ok(RecordingNode::Char { value, span }),
            (TokenKind::String, ValueRef::String(text)) => Ok(RecordingNode::String {
                value: super::value_::string_in(text, alloc),
                span,
            }),
            (TokenKind::Bytes, ValueRef::Bytes(data)) => Ok(RecordingNode::Bytes {
                value: super::value_::bytes_in(data, alloc),
                span,
            }),
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn from_null_(span: Option<SourceSpan>) -> Self {
        RecordingNode::Null { span }
    }

    fn from_seq_(items: Vec<Self, A>, span: Option<SourceSpan>) -> Self {
        RecordingNode::Seq { items, span }
    }

    fn from_map_(entries: Vec<(Self, Self), A>, span: Option<SourceSpan>) -> Self {
        RecordingNode::Map { entries, span }
    }
}

/// 动态解码器的容器帧。
enum Frame_<A: Allocator, N> {
    Seq_ {
        items_: Vec<N, A>,
        span_start_: Option<usize>,
    },
    Map_ {
        entries_: Vec<(N, N), A>,
        key_: Option<N>,
        span_start_: Option<usize>,
    },
}

/// 通用动态树解码器（显式栈）。
pub(super) struct TreeDecoder_<A: Allocator, P: AllocProvider<A>, N> {
    provider_: P,
    stack_: Vec<Frame_<A, N>, A>,
    root_: Option<N>,
    pending_span_: Option<SourceSpan>,
    duplicate_: Option<DuplicatePolicy>,
    budget_: usize,
    used_: usize,
}

impl<A: Allocator, P: AllocProvider<A>, N> TreeDecoder_<A, P, N>
where
    N: DynNode_<A> + PartialEq,
{
    /// 构造解码器：`budget` 为 `None` 表示不限制缓冲；`duplicate` 为 `None` 表示
    /// map 原样保留重复 key。
    pub(super) fn new_(
        provider: P,
        budget: Option<DynamicBudget>,
        duplicate: Option<DuplicatePolicy>,
    ) -> Self {
        let stack_alloc = provider.alloc();
        TreeDecoder_ {
            provider_: provider,
            stack_: Vec::new_in(stack_alloc),
            root_: None,
            pending_span_: None,
            duplicate_: duplicate,
            budget_: budget.map_or(usize::MAX, |value| value.max_buffer_bytes),
            used_: 0usize,
        }
    }

    /// 当前应返回的动作。
    fn current_action_(&self) -> DecodeAction {
        if self.root_.is_some() && self.stack_.is_empty() {
            return DecodeAction::Done;
        }
        match self.stack_.last() {
            Some(Frame_::Seq_ { .. }) => DecodeAction::NeedAnyElemOrEnd,
            Some(Frame_::Map_ { key_, .. }) => {
                if key_.is_some() {
                    DecodeAction::NeedAny
                } else {
                    DecodeAction::NeedAnyEntryOrEnd
                }
            }
            None => DecodeAction::NeedAny,
        }
    }

    /// 记入近似缓冲开销；超过预算返回 `LimitExceeded("buffer")`。
    fn charge_(&mut self, bytes: usize) -> Result<(), TrMessageError> {
        self.used_ = self.used_.saturating_add(bytes);
        if self.used_ > self.budget_ {
            Err(TrMessageError::limit_exceeded("buffer"))
        } else {
            Ok(())
        }
    }

    /// 取走当前挂起的 span。
    fn take_span_(&mut self) -> Option<SourceSpan> {
        self.pending_span_.take()
    }

    /// 由容器起始偏移与结束标记构造容器 span。
    fn container_span_(
        span_start: Option<usize>,
        end_marker: Option<SourceSpan>,
    ) -> Option<SourceSpan> {
        let start = span_start?;
        let end = end_marker.map_or(start, |marker| marker.end);
        Some(SourceSpan { start, end })
    }

    /// 把一个已完成的值节点交付给父帧（或作为根）。
    fn deliver_(&mut self, node: N) -> Result<DecodeAction, TrMessageError> {
        if self.stack_.is_empty() {
            if self.root_.is_some() {
                return Err(TrMessageError::UnexpectedToken);
            }
            self.root_ = Some(node);
            return Ok(DecodeAction::Done);
        }
        let duplicate = self.duplicate_;
        match self.stack_.last_mut() {
            Some(Frame_::Seq_ { items_, .. }) => {
                items_.push(node);
                Ok(DecodeAction::NeedAnyElemOrEnd)
            }
            Some(Frame_::Map_ { entries_, key_, .. }) => {
                let Some(key) = key_.take() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                if let Some(policy) = duplicate
                    && let Some(index) = entries_.iter().position(|(existing, _)| *existing == key)
                {
                    return match policy {
                        DuplicatePolicy::Error => Err(TrMessageError::DuplicateField),
                        DuplicatePolicy::First => Ok(DecodeAction::NeedAnyEntryOrEnd),
                        DuplicatePolicy::Last => {
                            entries_[index].1 = node;
                            Ok(DecodeAction::NeedAnyEntryOrEnd)
                        }
                    };
                }
                entries_.push((key, node));
                Ok(DecodeAction::NeedAnyEntryOrEnd)
            }
            None => Err(TrMessageError::UnexpectedToken),
        }
    }

    /// 当前栈顶是否为「等待 map key」。
    fn awaiting_key_(&self) -> bool {
        matches!(self.stack_.last(), Some(Frame_::Map_ { key_: None, .. }))
    }

    /// 当前栈顶是否为 seq。
    fn top_is_seq_(&self) -> bool {
        matches!(self.stack_.last(), Some(Frame_::Seq_ { .. }))
    }

    /// 当前栈顶是否为 map。
    fn top_is_map_(&self) -> bool {
        matches!(self.stack_.last(), Some(Frame_::Map_ { .. }))
    }

    /// 消费一个事件并返回下一步动作。
    fn on_event_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.root_.is_some() && self.stack_.is_empty() {
            return Err(TrMessageError::UnexpectedToken);
        }
        match event {
            TokenEvent::SourceSpan { start, end } => {
                self.pending_span_ = Some(SourceSpan { start, end });
                Ok(self.current_action_())
            }
            TokenEvent::Value { kind, value } => {
                let span = self.take_span_();
                let cost = scalar_cost_(value);
                if self.awaiting_key_() {
                    self.charge_(cost)?;
                    let alloc = self.provider_.alloc();
                    let node = N::from_scalar_(kind, value, span, alloc)?;
                    if let Some(Frame_::Map_ { key_, .. }) = self.stack_.last_mut() {
                        *key_ = Some(node);
                        return Ok(DecodeAction::NeedAny);
                    }
                    return Err(TrMessageError::UnexpectedToken);
                }
                self.charge_(cost)?;
                let alloc = self.provider_.alloc();
                let node = N::from_scalar_(kind, value, span, alloc)?;
                self.deliver_(node)
            }
            TokenEvent::Null => {
                let span = self.take_span_();
                self.charge_(8usize)?;
                let node = N::from_null_(span);
                if self.awaiting_key_() {
                    if let Some(Frame_::Map_ { key_, .. }) = self.stack_.last_mut() {
                        *key_ = Some(node);
                        return Ok(DecodeAction::NeedAny);
                    }
                    return Err(TrMessageError::UnexpectedToken);
                }
                self.deliver_(node)
            }
            TokenEvent::SeqBegin { .. } => {
                if self.awaiting_key_() {
                    // map key 必须是标量；复合 key 是格式错误。
                    return Err(TrMessageError::UnexpectedToken);
                }
                let span = self.take_span_();
                let span_start = span.map(|value| value.start);
                self.pending_span_ = None;
                self.charge_(CONTAINER_COST_)?;
                let alloc = self.provider_.alloc();
                self.stack_.push(Frame_::Seq_ {
                    items_: Vec::new_in(alloc),
                    span_start_: span_start,
                });
                Ok(DecodeAction::NeedAnyElemOrEnd)
            }
            TokenEvent::MapBegin { .. } => {
                if self.awaiting_key_() {
                    // map 的 key 位置不能嵌套容器。
                    return Err(TrMessageError::UnexpectedToken);
                }
                let span = self.take_span_();
                let span_start = span.map(|value| value.start);
                self.pending_span_ = None;
                self.charge_(CONTAINER_COST_)?;
                let alloc = self.provider_.alloc();
                self.stack_.push(Frame_::Map_ {
                    entries_: Vec::new_in(alloc),
                    key_: None,
                    span_start_: span_start,
                });
                Ok(DecodeAction::NeedAnyEntryOrEnd)
            }
            TokenEvent::SeqEnd => {
                if !self.top_is_seq_() {
                    return Err(TrMessageError::UnexpectedToken);
                }
                let end_marker = self.take_span_();
                let Some(Frame_::Seq_ {
                    items_,
                    span_start_,
                }) = self.stack_.pop()
                else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                let span = Self::container_span_(span_start_, end_marker);
                let node = N::from_seq_(items_, span);
                self.deliver_(node)
            }
            TokenEvent::MapEnd => {
                if !self.top_is_map_() {
                    return Err(TrMessageError::UnexpectedToken);
                }
                let end_marker = self.take_span_();
                let Some(Frame_::Map_ {
                    entries_,
                    key_,
                    span_start_,
                }) = self.stack_.pop()
                else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                if key_.is_some() {
                    // map 缺少 entry value。
                    return Err(TrMessageError::UnexpectedToken);
                }
                let span = Self::container_span_(span_start_, end_marker);
                let node = N::from_map_(entries_, span);
                self.deliver_(node)
            }
            // 动态动作不会产生 typed 结构事件。
            TokenEvent::StructBegin { .. }
            | TokenEvent::StructEnd
            | TokenEvent::FieldKey(_)
            | TokenEvent::VariantTag(_)
            | TokenEvent::VariantName(_)
            | TokenEvent::EnumBegin { .. }
            | TokenEvent::EnumEnd => Err(TrMessageError::UnexpectedToken),
        }
    }

    /// 取走已完成解码的根节点（仅在返回过 `Done` 后有效）。
    pub(super) fn take_root_(&mut self) -> Option<N> {
        if self.stack_.is_empty() {
            self.root_.take()
        } else {
            None
        }
    }
}

impl<A: Allocator, P: AllocProvider<A>, N> TrMessageDecoder for TreeDecoder_<A, P, N>
where
    N: DynNode_<A> + PartialEq,
{
    type Output = N;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        self.current_action_()
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        self.on_event_(event)
    }

    fn finish(mut self) -> Result<Self::Output, Self> {
        if self.stack_.is_empty()
            && let Some(root) = self.root_.take()
        {
            return Ok(root);
        }
        Err(self)
    }
}

/// 回溯适配器使用的内部捕获器：把任意一个值按 `NeedAny*` 动作录制成
/// [`Recording<A>`]，并遵循 `DynamicBudget`。
///
/// 适配器在 `start()` 返回 [`DecodeAction::NeedAny`]，把首个事件原样交给
/// [`feed_`](CaptureDecoder_::feed_)；返回 `Done` 后用
/// [`take_recording_`](CaptureDecoder_::take_recording_) 取走记录值。
pub(super) struct CaptureDecoder_<A: Allocator, P: AllocProvider<A>> {
    inner_: TreeDecoder_<A, P, RecordingNode<A>>,
    done_: bool,
}

impl<A: Allocator, P: AllocProvider<A>> CaptureDecoder_<A, P> {
    /// 构造捕获器：`budget` 限制近似缓冲字节数。
    pub(super) fn new_(provider: P, budget: DynamicBudget) -> Self {
        CaptureDecoder_ {
            inner_: TreeDecoder_::new_(provider, Some(budget), None),
            done_: false,
        }
    }

    /// 捕获器在 `start()` 应返回的动作。
    pub(super) fn start_action_(&self) -> DecodeAction {
        DecodeAction::NeedAny
    }

    /// 喂入一个事件；返回 `Done` 表示根值已经捕获完成。
    pub(super) fn feed_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        let action = self.inner_.on_event_(event)?;
        if action == DecodeAction::Done {
            self.done_ = true;
        }
        Ok(action)
    }

    /// 取走已完成的记录值。
    pub(super) fn take_recording_(&mut self) -> Option<Recording<A>> {
        if self.done_ {
            self.inner_.take_root_().map(Recording::new)
        } else {
            None
        }
    }
}

impl<A: Allocator, P: AllocProvider<A>> TrMessageDecoder for CaptureDecoder_<A, P> {
    type Output = Recording<A>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        self.start_action_()
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        self.feed_(event)
    }

    fn finish(mut self) -> Result<Self::Output, Self> {
        match self.take_recording_() {
            Some(recording) => Ok(recording),
            None => Err(self),
        }
    }
}
