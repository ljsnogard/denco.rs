//! 动态层内部的统一节点视图：把 `RecordingNode<A>` 与 `Value<A>` 折叠成读视图，
//! 并把扩展值解析为 wire 降级值。
//!
//! 编码与重放只关心「有效值」：`RecordingNode::Extension` / `Value::Extension`
//! 一律解析为 fallback（保留记录节点的源位置 span）。本文件不对外导出。

use core::alloc::Allocator;

use super::{
    recording_::{RecordingNode, SourceSpan},
    value_::Value,
};
use crate::message::{TokenKind, ValueRef};

/// 解析后的节点读视图。
///
/// `Fallback_` 表示从扩展值的 fallback `Value` 得到的视图，`Some(span)` 为原始
/// 记录节点携带的源位置（`Value::Extension` 没有 span）。
pub(super) enum NodeRef_<'a, A: Allocator> {
    /// 直接引用 `RecordingNode`。
    Rec_(&'a RecordingNode<A>),
    /// 直接引用 `Value`。
    Val_(&'a Value<A>),
    /// 扩展值 fallback 的 `Value` 视图（可带原记录节点的 span）。
    Fallback_(&'a Value<A>, Option<SourceSpan>),
}

impl<'a, A: Allocator> Clone for NodeRef_<'a, A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, A: Allocator> Copy for NodeRef_<'a, A> {}

impl<'a, A: Allocator> NodeRef_<'a, A> {
    /// 若为扩展值，则沿 fallback 链解析到非扩展视图（保留最外层 span）。
    pub(super) fn resolve_(self) -> Self {
        match self {
            NodeRef_::Rec_(RecordingNode::Extension { value, span }) => {
                resolve_value_(value.fallback(), *span)
            }
            NodeRef_::Val_(Value::Extension(value)) => resolve_value_(value.fallback(), None),
            NodeRef_::Fallback_(value, span) => resolve_value_(value, span),
            other => other,
        }
    }

    /// 原始 span（不解析扩展；需要解析后的 span 用 [`effective_span_`](Self::effective_span_)）。
    pub(super) fn span_(self) -> Option<SourceSpan> {
        match self {
            NodeRef_::Rec_(node) => node.span(),
            NodeRef_::Val_(_) => None,
            NodeRef_::Fallback_(_, span) => span,
        }
    }

    /// 解析扩展后的 span。
    pub(super) fn effective_span_(self) -> Option<SourceSpan> {
        self.resolve_().span_()
    }

    /// 是否为 null。
    pub(super) fn is_null_(self) -> bool {
        matches!(
            self.resolve_(),
            NodeRef_::Rec_(RecordingNode::Null { .. })
                | NodeRef_::Val_(Value::Null)
                | NodeRef_::Fallback_(Value::Null, _)
        )
    }

    /// 若为标量（含 String / Bytes），取出标量视图。
    pub(super) fn scalar_(self) -> Option<Scalar_<'a>> {
        match self.resolve_() {
            NodeRef_::Rec_(node) => match node {
                RecordingNode::Bool { value, .. } => Some(Scalar_::Bool(*value)),
                RecordingNode::U8 { value, .. } => Some(Scalar_::U8(*value)),
                RecordingNode::U16 { value, .. } => Some(Scalar_::U16(*value)),
                RecordingNode::U32 { value, .. } => Some(Scalar_::U32(*value)),
                RecordingNode::U64 { value, .. } => Some(Scalar_::U64(*value)),
                RecordingNode::U128 { value, .. } => Some(Scalar_::U128(*value)),
                RecordingNode::I8 { value, .. } => Some(Scalar_::I8(*value)),
                RecordingNode::I16 { value, .. } => Some(Scalar_::I16(*value)),
                RecordingNode::I32 { value, .. } => Some(Scalar_::I32(*value)),
                RecordingNode::I64 { value, .. } => Some(Scalar_::I64(*value)),
                RecordingNode::I128 { value, .. } => Some(Scalar_::I128(*value)),
                RecordingNode::F32 { value, .. } => Some(Scalar_::F32(*value)),
                RecordingNode::F64 { value, .. } => Some(Scalar_::F64(*value)),
                RecordingNode::Char { value, .. } => Some(Scalar_::Char(*value)),
                RecordingNode::String { value, .. } => Some(Scalar_::String(value.as_str())),
                RecordingNode::Bytes { value, .. } => Some(Scalar_::Bytes(value.as_slice())),
                _ => None,
            },
            NodeRef_::Val_(value) | NodeRef_::Fallback_(value, _) => match value {
                Value::Bool(value) => Some(Scalar_::Bool(*value)),
                Value::U8(value) => Some(Scalar_::U8(*value)),
                Value::U16(value) => Some(Scalar_::U16(*value)),
                Value::U32(value) => Some(Scalar_::U32(*value)),
                Value::U64(value) => Some(Scalar_::U64(*value)),
                Value::U128(value) => Some(Scalar_::U128(*value)),
                Value::I8(value) => Some(Scalar_::I8(*value)),
                Value::I16(value) => Some(Scalar_::I16(*value)),
                Value::I32(value) => Some(Scalar_::I32(*value)),
                Value::I64(value) => Some(Scalar_::I64(*value)),
                Value::I128(value) => Some(Scalar_::I128(*value)),
                Value::F32(value) => Some(Scalar_::F32(*value)),
                Value::F64(value) => Some(Scalar_::F64(*value)),
                Value::Char(value) => Some(Scalar_::Char(*value)),
                Value::String(value) => Some(Scalar_::String(value.as_str())),
                Value::Bytes(value) => Some(Scalar_::Bytes(value.as_slice())),
                _ => None,
            },
        }
    }

    /// 若为序列，返回元素视图。
    pub(super) fn seq_items_(self) -> Option<Items_<'a, A>> {
        match self.resolve_() {
            NodeRef_::Rec_(RecordingNode::Seq { items, .. }) => {
                Some(Items_::Rec_(items.as_slice()))
            }
            NodeRef_::Val_(Value::Seq(items)) | NodeRef_::Fallback_(Value::Seq(items), _) => {
                Some(Items_::Val_(items.as_slice()))
            }
            _ => None,
        }
    }

    /// 若为 map，返回 entry 视图。
    pub(super) fn map_entries_(self) -> Option<Entries_<'a, A>> {
        match self.resolve_() {
            NodeRef_::Rec_(RecordingNode::Map { entries, .. }) => {
                Some(Entries_::Rec_(entries.as_slice()))
            }
            NodeRef_::Val_(Value::Map(entries)) | NodeRef_::Fallback_(Value::Map(entries), _) => {
                Some(Entries_::Val_(entries.as_slice()))
            }
            _ => None,
        }
    }
}

/// 沿 fallback 链解析 `Value`；保留最外层是否有 span。
fn resolve_value_<'a, A: Allocator>(
    value: &'a Value<A>,
    span: Option<SourceSpan>,
) -> NodeRef_<'a, A> {
    let mut current = value;
    loop {
        match current {
            Value::Extension(extension) => current = extension.fallback(),
            _ => return NodeRef_::Fallback_(current, span),
        }
    }
}

/// 序列元素视图。
pub(super) enum Items_<'a, A: Allocator> {
    /// 元素来自 `RecordingNode` 序列。
    Rec_(&'a [RecordingNode<A>]),
    /// 元素来自 `Value` 序列。
    Val_(&'a [Value<A>]),
}

impl<'a, A: Allocator> Clone for Items_<'a, A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, A: Allocator> Copy for Items_<'a, A> {}

impl<'a, A: Allocator> Items_<'a, A> {
    /// 元素个数。
    pub(super) fn len_(self) -> usize {
        match self {
            Items_::Rec_(items) => items.len(),
            Items_::Val_(items) => items.len(),
        }
    }

    /// 按下标取元素视图（未解析扩展）。
    pub(super) fn get_(self, index: usize) -> Option<NodeRef_<'a, A>> {
        match self {
            Items_::Rec_(items) => items.get(index).map(NodeRef_::Rec_),
            Items_::Val_(items) => items.get(index).map(NodeRef_::Val_),
        }
    }
}

/// map entry 视图。
pub(super) enum Entries_<'a, A: Allocator> {
    /// entry 来自 `RecordingNode` map。
    Rec_(&'a [(RecordingNode<A>, RecordingNode<A>)]),
    /// entry 来自 `Value` map。
    Val_(&'a [(Value<A>, Value<A>)]),
}

impl<'a, A: Allocator> Clone for Entries_<'a, A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, A: Allocator> Copy for Entries_<'a, A> {}

impl<'a, A: Allocator> Entries_<'a, A> {
    /// entry 个数。
    pub(super) fn len_(self) -> usize {
        match self {
            Entries_::Rec_(entries) => entries.len(),
            Entries_::Val_(entries) => entries.len(),
        }
    }

    /// 按下标取 `(key, value)` 视图（未解析扩展）。
    pub(super) fn get_(self, index: usize) -> Option<(NodeRef_<'a, A>, NodeRef_<'a, A>)> {
        match self {
            Entries_::Rec_(entries) => entries
                .get(index)
                .map(|(key, value)| (NodeRef_::Rec_(key), NodeRef_::Rec_(value))),
            Entries_::Val_(entries) => entries
                .get(index)
                .map(|(key, value)| (NodeRef_::Val_(key), NodeRef_::Val_(value))),
        }
    }
}

/// 标量读视图（字符串 / 字节借用原始节点）。
#[derive(Clone, Copy, Debug)]
pub(super) enum Scalar_<'a> {
    /// 布尔值。
    Bool(bool),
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
    /// 单个 Unicode 标量。
    Char(char),
    /// UTF-8 字符串切片。
    String(&'a str),
    /// 字节切片。
    Bytes(&'a [u8]),
}

impl<'a> Scalar_<'a> {
    /// 返回对应的具体 `TokenKind`。
    pub(super) fn kind_(self) -> TokenKind {
        match self {
            Scalar_::Bool(_) => TokenKind::Bool,
            Scalar_::U8(_) => TokenKind::U8,
            Scalar_::U16(_) => TokenKind::U16,
            Scalar_::U32(_) => TokenKind::U32,
            Scalar_::U64(_) => TokenKind::U64,
            Scalar_::U128(_) => TokenKind::U128,
            Scalar_::I8(_) => TokenKind::I8,
            Scalar_::I16(_) => TokenKind::I16,
            Scalar_::I32(_) => TokenKind::I32,
            Scalar_::I64(_) => TokenKind::I64,
            Scalar_::I128(_) => TokenKind::I128,
            Scalar_::F32(_) => TokenKind::F32,
            Scalar_::F64(_) => TokenKind::F64,
            Scalar_::Char(_) => TokenKind::Char,
            Scalar_::String(_) => TokenKind::String,
            Scalar_::Bytes(_) => TokenKind::Bytes,
        }
    }

    /// 返回可喂给 `TokenEvent::Value` 的借用引用。
    pub(super) fn value_ref_(self) -> ValueRef<'a> {
        match self {
            Scalar_::Bool(value) => ValueRef::Bool(value),
            Scalar_::U8(value) => ValueRef::U8(value),
            Scalar_::U16(value) => ValueRef::U16(value),
            Scalar_::U32(value) => ValueRef::U32(value),
            Scalar_::U64(value) => ValueRef::U64(value),
            Scalar_::U128(value) => ValueRef::U128(value),
            Scalar_::I8(value) => ValueRef::I8(value),
            Scalar_::I16(value) => ValueRef::I16(value),
            Scalar_::I32(value) => ValueRef::I32(value),
            Scalar_::I64(value) => ValueRef::I64(value),
            Scalar_::I128(value) => ValueRef::I128(value),
            Scalar_::F32(value) => ValueRef::F32(value),
            Scalar_::F64(value) => ValueRef::F64(value),
            Scalar_::Char(value) => ValueRef::Char(value),
            Scalar_::String(value) => ValueRef::String(value),
            Scalar_::Bytes(value) => ValueRef::Bytes(value),
        }
    }

    /// 是否为整数族标量（`U8..=U128` / `I8..=I128`）。
    pub(super) fn is_integer_(self) -> bool {
        matches!(
            self,
            Scalar_::U8(_)
                | Scalar_::U16(_)
                | Scalar_::U32(_)
                | Scalar_::U64(_)
                | Scalar_::U128(_)
                | Scalar_::I8(_)
                | Scalar_::I16(_)
                | Scalar_::I32(_)
                | Scalar_::I64(_)
                | Scalar_::I128(_)
        )
    }

    /// 以非负整数形式取值（无符号或非负有符号）；负数 / 非整数返回 `None`。
    pub(super) fn uint_(self) -> Option<u128> {
        match self {
            Scalar_::U8(value) => Some(u128::from(value)),
            Scalar_::U16(value) => Some(u128::from(value)),
            Scalar_::U32(value) => Some(u128::from(value)),
            Scalar_::U64(value) => Some(u128::from(value)),
            Scalar_::U128(value) => Some(value),
            Scalar_::I8(value) => u128::try_from(value).ok(),
            Scalar_::I16(value) => u128::try_from(value).ok(),
            Scalar_::I32(value) => u128::try_from(value).ok(),
            Scalar_::I64(value) => u128::try_from(value).ok(),
            Scalar_::I128(value) => u128::try_from(value).ok(),
            _ => None,
        }
    }

    /// 以有符号整数形式取值（有符号或可放下的无符号）；超范围 / 非整数返回 `None`。
    pub(super) fn sint_(self) -> Option<i128> {
        match self {
            Scalar_::I8(value) => Some(i128::from(value)),
            Scalar_::I16(value) => Some(i128::from(value)),
            Scalar_::I32(value) => Some(i128::from(value)),
            Scalar_::I64(value) => Some(i128::from(value)),
            Scalar_::I128(value) => Some(value),
            Scalar_::U8(value) => Some(i128::from(value)),
            Scalar_::U16(value) => Some(i128::from(value)),
            Scalar_::U32(value) => Some(i128::from(value)),
            Scalar_::U64(value) => Some(i128::from(value)),
            Scalar_::U128(value) => i128::try_from(value).ok(),
            _ => None,
        }
    }

    /// 以 `f64` 形式取值（整数会被精确/近似扩宽；字符串等返回 `None`）。
    pub(super) fn to_f64_(self) -> Option<f64> {
        match self {
            Scalar_::F32(value) => Some(f64::from(value)),
            Scalar_::F64(value) => Some(value),
            Scalar_::U8(value) => Some(f64::from(value)),
            Scalar_::U16(value) => Some(f64::from(value)),
            Scalar_::U32(value) => Some(f64::from(value)),
            Scalar_::U64(value) => Some(value as f64),
            Scalar_::U128(value) => Some(value as f64),
            Scalar_::I8(value) => Some(f64::from(value)),
            Scalar_::I16(value) => Some(f64::from(value)),
            Scalar_::I32(value) => Some(f64::from(value)),
            Scalar_::I64(value) => Some(value as f64),
            Scalar_::I128(value) => Some(value as f64),
            _ => None,
        }
    }

    /// 以 `f32` 形式取值（`F64` 只有在有限且能精确表示为 `f32` 时才返回）。
    pub(super) fn to_f32_(self) -> Option<f32> {
        match self {
            Scalar_::F32(value) => Some(value),
            Scalar_::F64(value) => {
                // 只接受有限且能精确表示为 f32 的值，避免静默精度截断。
                if !value.is_finite() {
                    return None;
                }
                let narrowed = value as f32;
                let widened = f64::from(narrowed);
                if widened == value {
                    Some(narrowed)
                } else {
                    None
                }
            }
            Scalar_::U8(value) => Some(f32::from(value)),
            Scalar_::U16(value) => Some(f32::from(value)),
            Scalar_::U32(value) => Some(value as f32),
            Scalar_::U64(value) => Some(value as f32),
            Scalar_::U128(value) => Some(value as f32),
            Scalar_::I8(value) => Some(f32::from(value)),
            Scalar_::I16(value) => Some(f32::from(value)),
            Scalar_::I32(value) => Some(value as f32),
            Scalar_::I64(value) => Some(value as f32),
            Scalar_::I128(value) => Some(value as f32),
            _ => None,
        }
    }
}
