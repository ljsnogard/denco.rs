//! 中立记录树 `Recording<A>`、节点 `RecordingNode<A>` 与源位置 `SourceSpan`。
//!
//! `Recording<A>` 由动态解码器在 `NeedAny*` 动作下捕获：它保留语义值树、每个节点
//! 的可选源位置 span、容器保序、**原样保留重复 map key**，以及 `Extension` 节点。
//! 记录值可像普通用户类型一样作为字段类型（`impl TrDecode for Recording<A>`），
//! 也可由回溯适配器捕获后重放给任意 typed / 动态子机。
//!
//! # 保真边界
//!
//! `Recording` 是**语义**记录，不承诺字节级 round-trip：数字文本、宽度标记、
//! 容器长度头等 wire 细节不保留；需要字节保真时使用格式的 raw 扩展。每个节点
//! 的 `span` 记录输入累计字节偏移（`Option`，无源位置时为 `None`）。
//!
//! # 重复 key
//!
//! 记录树不套用 `DuplicatePolicy`：重复 key 原样保留（与 [`Value`](super::Value)
//! 的可配置去重不同），拒绝或去重由重放目标决定。

use alloc::vec::Vec;
use core::{alloc::Allocator, fmt};

use super::{
    decode_::CaptureDecoder_, encode_::TreeEncoder_, extension_::ExtensionValue, value_::Value,
};
use crate::allocator::Global;
use crate::message::{
    TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx, TrMessageDecoder, TrMessageEncoder,
};

/// 节点在输入中的源位置（累计字节偏移，自本次解码开始计）。
///
/// 标量与显式 null 节点记录 `[start, end)`；容器节点 `start` 为容器起始偏移
/// （`{` / `[` 或 MP 头起始），`end` 在收到容器结束标记时更新为结束偏移
/// （JSON 为 `}` / `]` 之后；MP 为最后一个元素 / entry 之后）。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::SourceSpan;
///
/// let span = SourceSpan { start: 3usize, end: 8usize };
/// assert_eq!(span.len(), 5usize);
/// assert_eq!(SourceSpan::new(3usize, 8usize), span);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceSpan {
    /// 值在输入中的起始累计字节偏移。
    pub start: usize,
    /// 值在输入中的结束累计字节偏移（容器 begin 时为 `start`，结束后更新）。
    pub end: usize,
}

impl SourceSpan {
    /// 构造源位置。
    pub const fn new(start: usize, end: usize) -> Self {
        SourceSpan { start, end }
    }

    /// 字节长度（`end - start`，对未闭合容器为 0）。
    pub const fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// 是否为空 span。
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// 中立记录树节点。
///
/// 变体保留精确标量 kind（`U8`..`U128` / `I8`..`I128` / `F32` / `F64` / `Bool` /
/// `Char`）、`String`、`Bytes`、保序 `Seq` / `Map`（保留重复 key）与 `Extension`；
/// 每个节点带可选 [`SourceSpan`]。`PartialEq` 比较语义值树，**忽略 span**；
/// `Extension` 比较名称、`TypeId` 与 fallback。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{Recording, RecordingNode, SourceSpan, Value};
/// use std::alloc::Global;
///
/// let value = Value::<Global>::Seq(vec![Value::U8(1), Value::U8(2)]);
/// let recording = Recording::from_value(&value);
/// match recording.root() {
///     RecordingNode::Seq { items, span } => {
///         assert_eq!(items.len(), 2usize);
///         assert!(span.is_none());
///     }
///     other => panic!("应为序列节点：{other:?}"),
/// }
/// assert_eq!(recording.to_value(), value);
/// assert_eq!(SourceSpan::new(0usize, 1usize).len(), 1usize);
/// ```
pub enum RecordingNode<A: Allocator = Global> {
    /// 显式 null。
    Null {
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 布尔值。
    Bool {
        /// 值。
        value: bool,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 无符号 8 位整数。
    U8 {
        /// 值。
        value: u8,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 无符号 16 位整数。
    U16 {
        /// 值。
        value: u16,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 无符号 32 位整数。
    U32 {
        /// 值。
        value: u32,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 无符号 64 位整数。
    U64 {
        /// 值。
        value: u64,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 无符号 128 位整数。
    U128 {
        /// 值。
        value: u128,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 有符号 8 位整数。
    I8 {
        /// 值。
        value: i8,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 有符号 16 位整数。
    I16 {
        /// 值。
        value: i16,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 有符号 32 位整数。
    I32 {
        /// 值。
        value: i32,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 有符号 64 位整数。
    I64 {
        /// 值。
        value: i64,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 有符号 128 位整数。
    I128 {
        /// 值。
        value: i128,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 32 位浮点数。
    F32 {
        /// 值。
        value: f32,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 64 位浮点数。
    F64 {
        /// 值。
        value: f64,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 单个 Unicode 标量。
    Char {
        /// 值。
        value: char,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// UTF-8 字符串。
    String {
        /// 值。
        value: abs_str::String<A>,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 字节串。
    Bytes {
        /// 值。
        value: Vec<u8, A>,
        /// 源位置。
        span: Option<SourceSpan>,
    },
    /// 序列（保序）。
    Seq {
        /// 元素。
        items: Vec<RecordingNode<A>, A>,
        /// 源位置（`end` 在容器结束后更新）。
        span: Option<SourceSpan>,
    },
    /// map（保序、原样保留重复 key）。
    Map {
        /// 保序 entry（保留重复 key）。
        entries: Vec<(RecordingNode<A>, RecordingNode<A>), A>,
        /// 源位置（`end` 在容器结束后更新）。
        span: Option<SourceSpan>,
    },
    /// 扩展值；编码与重放时降级为 fallback。
    Extension {
        /// 扩展原子。
        value: ExtensionValue<A>,
        /// 源位置。
        span: Option<SourceSpan>,
    },
}

impl<A: Allocator> RecordingNode<A> {
    /// 返回本节点的源位置（无源位置时为 `None`）。
    pub fn span(&self) -> Option<SourceSpan> {
        match self {
            RecordingNode::Null { span }
            | RecordingNode::Bool { span, .. }
            | RecordingNode::U8 { span, .. }
            | RecordingNode::U16 { span, .. }
            | RecordingNode::U32 { span, .. }
            | RecordingNode::U64 { span, .. }
            | RecordingNode::U128 { span, .. }
            | RecordingNode::I8 { span, .. }
            | RecordingNode::I16 { span, .. }
            | RecordingNode::I32 { span, .. }
            | RecordingNode::I64 { span, .. }
            | RecordingNode::I128 { span, .. }
            | RecordingNode::F32 { span, .. }
            | RecordingNode::F64 { span, .. }
            | RecordingNode::Char { span, .. }
            | RecordingNode::String { span, .. }
            | RecordingNode::Bytes { span, .. }
            | RecordingNode::Seq { span, .. }
            | RecordingNode::Map { span, .. }
            | RecordingNode::Extension { span, .. } => *span,
        }
    }

    /// 修改本节点的源位置（用于测试或调整记录元数据）。
    pub fn set_span(&mut self, span: Option<SourceSpan>) {
        match self {
            RecordingNode::Null { span: slot }
            | RecordingNode::Bool { span: slot, .. }
            | RecordingNode::U8 { span: slot, .. }
            | RecordingNode::U16 { span: slot, .. }
            | RecordingNode::U32 { span: slot, .. }
            | RecordingNode::U64 { span: slot, .. }
            | RecordingNode::U128 { span: slot, .. }
            | RecordingNode::I8 { span: slot, .. }
            | RecordingNode::I16 { span: slot, .. }
            | RecordingNode::I32 { span: slot, .. }
            | RecordingNode::I64 { span: slot, .. }
            | RecordingNode::I128 { span: slot, .. }
            | RecordingNode::F32 { span: slot, .. }
            | RecordingNode::F64 { span: slot, .. }
            | RecordingNode::Char { span: slot, .. }
            | RecordingNode::String { span: slot, .. }
            | RecordingNode::Bytes { span: slot, .. }
            | RecordingNode::Seq { span: slot, .. }
            | RecordingNode::Map { span: slot, .. }
            | RecordingNode::Extension { span: slot, .. } => *slot = span,
        }
    }

    /// 是否为 `Null` 节点。
    pub fn is_null(&self) -> bool {
        matches!(self, RecordingNode::Null { .. })
    }
}

impl<A: Allocator + Clone> Clone for RecordingNode<A> {
    fn clone(&self) -> Self {
        match self {
            RecordingNode::Null { span } => RecordingNode::Null { span: *span },
            RecordingNode::Bool { value, span } => RecordingNode::Bool {
                value: *value,
                span: *span,
            },
            RecordingNode::U8 { value, span } => RecordingNode::U8 {
                value: *value,
                span: *span,
            },
            RecordingNode::U16 { value, span } => RecordingNode::U16 {
                value: *value,
                span: *span,
            },
            RecordingNode::U32 { value, span } => RecordingNode::U32 {
                value: *value,
                span: *span,
            },
            RecordingNode::U64 { value, span } => RecordingNode::U64 {
                value: *value,
                span: *span,
            },
            RecordingNode::U128 { value, span } => RecordingNode::U128 {
                value: *value,
                span: *span,
            },
            RecordingNode::I8 { value, span } => RecordingNode::I8 {
                value: *value,
                span: *span,
            },
            RecordingNode::I16 { value, span } => RecordingNode::I16 {
                value: *value,
                span: *span,
            },
            RecordingNode::I32 { value, span } => RecordingNode::I32 {
                value: *value,
                span: *span,
            },
            RecordingNode::I64 { value, span } => RecordingNode::I64 {
                value: *value,
                span: *span,
            },
            RecordingNode::I128 { value, span } => RecordingNode::I128 {
                value: *value,
                span: *span,
            },
            RecordingNode::F32 { value, span } => RecordingNode::F32 {
                value: *value,
                span: *span,
            },
            RecordingNode::F64 { value, span } => RecordingNode::F64 {
                value: *value,
                span: *span,
            },
            RecordingNode::Char { value, span } => RecordingNode::Char {
                value: *value,
                span: *span,
            },
            RecordingNode::String { value, span } => RecordingNode::String {
                value: value.clone(),
                span: *span,
            },
            RecordingNode::Bytes { value, span } => RecordingNode::Bytes {
                value: value.clone(),
                span: *span,
            },
            RecordingNode::Seq { items, span } => RecordingNode::Seq {
                items: items.clone(),
                span: *span,
            },
            RecordingNode::Map { entries, span } => RecordingNode::Map {
                entries: entries.clone(),
                span: *span,
            },
            RecordingNode::Extension { value, span } => RecordingNode::Extension {
                value: value.clone(),
                span: *span,
            },
        }
    }
}

impl<A: Allocator> fmt::Debug for RecordingNode<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordingNode::Null { span } => f.debug_tuple("Null").field(span).finish(),
            RecordingNode::Bool { value, span } => {
                f.debug_tuple("Bool").field(value).field(span).finish()
            }
            RecordingNode::U8 { value, span } => {
                f.debug_tuple("U8").field(value).field(span).finish()
            }
            RecordingNode::U16 { value, span } => {
                f.debug_tuple("U16").field(value).field(span).finish()
            }
            RecordingNode::U32 { value, span } => {
                f.debug_tuple("U32").field(value).field(span).finish()
            }
            RecordingNode::U64 { value, span } => {
                f.debug_tuple("U64").field(value).field(span).finish()
            }
            RecordingNode::U128 { value, span } => {
                f.debug_tuple("U128").field(value).field(span).finish()
            }
            RecordingNode::I8 { value, span } => {
                f.debug_tuple("I8").field(value).field(span).finish()
            }
            RecordingNode::I16 { value, span } => {
                f.debug_tuple("I16").field(value).field(span).finish()
            }
            RecordingNode::I32 { value, span } => {
                f.debug_tuple("I32").field(value).field(span).finish()
            }
            RecordingNode::I64 { value, span } => {
                f.debug_tuple("I64").field(value).field(span).finish()
            }
            RecordingNode::I128 { value, span } => {
                f.debug_tuple("I128").field(value).field(span).finish()
            }
            RecordingNode::F32 { value, span } => {
                f.debug_tuple("F32").field(value).field(span).finish()
            }
            RecordingNode::F64 { value, span } => {
                f.debug_tuple("F64").field(value).field(span).finish()
            }
            RecordingNode::Char { value, span } => {
                f.debug_tuple("Char").field(value).field(span).finish()
            }
            RecordingNode::String { value, span } => f
                .debug_tuple("String")
                .field(&value.as_str())
                .field(span)
                .finish(),
            RecordingNode::Bytes { value, span } => f
                .debug_tuple("Bytes")
                .field(&value.as_slice())
                .field(span)
                .finish(),
            RecordingNode::Seq { items, span } => {
                f.debug_tuple("Seq").field(items).field(span).finish()
            }
            RecordingNode::Map { entries, span } => {
                f.debug_tuple("Map").field(entries).field(span).finish()
            }
            RecordingNode::Extension { value, span } => {
                f.debug_tuple("Extension").field(value).field(span).finish()
            }
        }
    }
}

impl<A: Allocator> PartialEq for RecordingNode<A> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (RecordingNode::Null { .. }, RecordingNode::Null { .. }) => true,
            (RecordingNode::Bool { value: left, .. }, RecordingNode::Bool { value: right, .. }) => {
                left == right
            }
            (RecordingNode::U8 { value: left, .. }, RecordingNode::U8 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::U16 { value: left, .. }, RecordingNode::U16 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::U32 { value: left, .. }, RecordingNode::U32 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::U64 { value: left, .. }, RecordingNode::U64 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::U128 { value: left, .. }, RecordingNode::U128 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::I8 { value: left, .. }, RecordingNode::I8 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::I16 { value: left, .. }, RecordingNode::I16 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::I32 { value: left, .. }, RecordingNode::I32 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::I64 { value: left, .. }, RecordingNode::I64 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::I128 { value: left, .. }, RecordingNode::I128 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::F32 { value: left, .. }, RecordingNode::F32 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::F64 { value: left, .. }, RecordingNode::F64 { value: right, .. }) => {
                left == right
            }
            (RecordingNode::Char { value: left, .. }, RecordingNode::Char { value: right, .. }) => {
                left == right
            }
            (
                RecordingNode::String { value: left, .. },
                RecordingNode::String { value: right, .. },
            ) => left == right,
            (
                RecordingNode::Bytes { value: left, .. },
                RecordingNode::Bytes { value: right, .. },
            ) => left == right,
            (RecordingNode::Seq { items: left, .. }, RecordingNode::Seq { items: right, .. }) => {
                left == right
            }
            (
                RecordingNode::Map { entries: left, .. },
                RecordingNode::Map { entries: right, .. },
            ) => left == right,
            (
                RecordingNode::Extension { value: left, .. },
                RecordingNode::Extension { value: right, .. },
            ) => left == right,
            _ => false,
        }
    }
}

/// 中立记录值：单根 [`RecordingNode`]。
///
/// `Recording<A>` 可通过 `TrDecode` 由动态协议捕获（带预算），也可由
/// [`from_value`](Self::from_value) 从内存值构造；`to_value` 还原为
/// [`Value<A>`]。语义值相等（`PartialEq`）忽略 span 与载荷。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{Recording, RecordingNode, Value};
/// use std::alloc::Global;
///
/// let recording = Recording::new(RecordingNode::U16 {
///     value: 7u16,
///     span: None,
/// });
/// assert_eq!(recording.to_value(), Value::<Global>::U16(7));
/// assert_eq!(recording.root().is_null(), false);
/// ```
pub struct Recording<A: Allocator = Global> {
    root_: RecordingNode<A>,
}

impl<A: Allocator> Recording<A> {
    /// 用根节点构造记录值。
    pub fn new(root: RecordingNode<A>) -> Self {
        Recording { root_: root }
    }

    /// 返回根节点引用（可访问 [`RecordingNode::span`]）。
    pub fn root(&self) -> &RecordingNode<A> {
        &self.root_
    }

    /// 取走根节点。
    pub fn into_root(self) -> RecordingNode<A> {
        self.root_
    }
}

impl<A: Allocator + Clone> Clone for Recording<A> {
    fn clone(&self) -> Self {
        Recording {
            root_: self.root_.clone(),
        }
    }
}

impl<A: Allocator> fmt::Debug for Recording<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Recording").field(&self.root_).finish()
    }
}

impl<A: Allocator> PartialEq for Recording<A> {
    fn eq(&self, other: &Self) -> bool {
        self.root_ == other.root_
    }
}

/// `Value` → `RecordingNode` 的迭代式转换任务（显式栈，不递归）。
enum FromValueTask_<'a, A: Allocator> {
    Value_(&'a Value<A>, A),
    SeqEnd_ { len_: usize, alloc_: A },
    MapEnd_ { len_: usize, alloc_: A },
}

/// `RecordingNode` → `Value` 的迭代式转换任务（显式栈，不递归）。
enum ToValueTask_<'a, A: Allocator> {
    Node_(&'a RecordingNode<A>, A),
    SeqEnd_ { len_: usize, alloc_: A },
    MapEnd_ { len_: usize, alloc_: A },
}

impl<A: Allocator + Clone> Recording<A> {
    /// 从内存值构造无 span 的记录树。
    ///
    /// 保留 `Extension` 节点；容器保持原顺序与重复 key。需要 `A: Default` 来
    /// 为新建容器取 allocator；若 allocator 没有 `Default`，使用
    /// [`from_value_in`](Self::from_value_in) 显式传入。
    pub fn from_value(value: &Value<A>) -> Self
    where
        A: Default,
    {
        Self::from_value_in(value, A::default())
    }

    /// 从内存值构造无 span 的记录树，容器使用 `alloc`（及其克隆）。
    pub fn from_value_in(value: &Value<A>, alloc: A) -> Self {
        let mut tasks: Vec<FromValueTask_<'_, A>> = Vec::new();
        let mut out: Vec<RecordingNode<A>> = Vec::new();
        tasks.push(FromValueTask_::Value_(value, alloc));
        while let Some(task) = tasks.pop() {
            match task {
                FromValueTask_::Value_(value, alloc) => match value {
                    Value::Null => out.push(RecordingNode::Null { span: None }),
                    Value::Bool(value) => out.push(RecordingNode::Bool {
                        value: *value,
                        span: None,
                    }),
                    Value::U8(value) => out.push(RecordingNode::U8 {
                        value: *value,
                        span: None,
                    }),
                    Value::U16(value) => out.push(RecordingNode::U16 {
                        value: *value,
                        span: None,
                    }),
                    Value::U32(value) => out.push(RecordingNode::U32 {
                        value: *value,
                        span: None,
                    }),
                    Value::U64(value) => out.push(RecordingNode::U64 {
                        value: *value,
                        span: None,
                    }),
                    Value::U128(value) => out.push(RecordingNode::U128 {
                        value: *value,
                        span: None,
                    }),
                    Value::I8(value) => out.push(RecordingNode::I8 {
                        value: *value,
                        span: None,
                    }),
                    Value::I16(value) => out.push(RecordingNode::I16 {
                        value: *value,
                        span: None,
                    }),
                    Value::I32(value) => out.push(RecordingNode::I32 {
                        value: *value,
                        span: None,
                    }),
                    Value::I64(value) => out.push(RecordingNode::I64 {
                        value: *value,
                        span: None,
                    }),
                    Value::I128(value) => out.push(RecordingNode::I128 {
                        value: *value,
                        span: None,
                    }),
                    Value::F32(value) => out.push(RecordingNode::F32 {
                        value: *value,
                        span: None,
                    }),
                    Value::F64(value) => out.push(RecordingNode::F64 {
                        value: *value,
                        span: None,
                    }),
                    Value::Char(value) => out.push(RecordingNode::Char {
                        value: *value,
                        span: None,
                    }),
                    Value::String(value) => out.push(RecordingNode::String {
                        value: value.clone(),
                        span: None,
                    }),
                    Value::Bytes(value) => out.push(RecordingNode::Bytes {
                        value: value.clone(),
                        span: None,
                    }),
                    Value::Extension(value) => out.push(RecordingNode::Extension {
                        value: value.clone(),
                        span: None,
                    }),
                    Value::Seq(items) => {
                        tasks.push(FromValueTask_::SeqEnd_ {
                            len_: items.len(),
                            alloc_: alloc.clone(),
                        });
                        for item in items.iter().rev() {
                            tasks.push(FromValueTask_::Value_(item, alloc.clone()));
                        }
                    }
                    Value::Map(entries) => {
                        tasks.push(FromValueTask_::MapEnd_ {
                            len_: entries.len(),
                            alloc_: alloc.clone(),
                        });
                        for (key, value) in entries.iter().rev() {
                            tasks.push(FromValueTask_::Value_(value, alloc.clone()));
                            tasks.push(FromValueTask_::Value_(key, alloc.clone()));
                        }
                    }
                },
                FromValueTask_::SeqEnd_ { len_, alloc_ } => {
                    let start = out.len().saturating_sub(len_);
                    let tail = out.split_off(start);
                    let mut items = Vec::with_capacity_in(len_, alloc_);
                    for node in tail {
                        items.push(node);
                    }
                    out.push(RecordingNode::Seq { items, span: None });
                }
                FromValueTask_::MapEnd_ { len_, alloc_ } => {
                    let count = len_.saturating_mul(2usize);
                    let start = out.len().saturating_sub(count);
                    let tail = out.split_off(start);
                    let mut entries = Vec::with_capacity_in(len_, alloc_);
                    let mut iter = tail.into_iter();
                    while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
                        entries.push((key, value));
                    }
                    out.push(RecordingNode::Map {
                        entries,
                        span: None,
                    });
                }
            }
        }
        match out.pop() {
            Some(node) => Recording { root_: node },
            // 任务机对任意输入都恰好产出一个根节点；此分支只为避免 unwrap。
            None => Recording {
                root_: RecordingNode::Null { span: None },
            },
        }
    }

    /// 转换为内存值（保留 `Extension` 节点）。
    ///
    /// 需要 `A: Default` 为新建容器取 allocator；否则使用
    /// [`to_value_in`](Self::to_value_in)。
    pub fn to_value(&self) -> Value<A>
    where
        A: Default,
    {
        self.to_value_in(A::default())
    }

    /// 转换为内存值，容器使用 `alloc`（及其克隆）。
    pub fn to_value_in(&self, alloc: A) -> Value<A> {
        let mut tasks: Vec<ToValueTask_<'_, A>> = Vec::new();
        let mut out: Vec<Value<A>> = Vec::new();
        tasks.push(ToValueTask_::Node_(&self.root_, alloc));
        while let Some(task) = tasks.pop() {
            match task {
                ToValueTask_::Node_(node, alloc) => match node {
                    RecordingNode::Null { .. } => out.push(Value::Null),
                    RecordingNode::Bool { value, .. } => out.push(Value::Bool(*value)),
                    RecordingNode::U8 { value, .. } => out.push(Value::U8(*value)),
                    RecordingNode::U16 { value, .. } => out.push(Value::U16(*value)),
                    RecordingNode::U32 { value, .. } => out.push(Value::U32(*value)),
                    RecordingNode::U64 { value, .. } => out.push(Value::U64(*value)),
                    RecordingNode::U128 { value, .. } => out.push(Value::U128(*value)),
                    RecordingNode::I8 { value, .. } => out.push(Value::I8(*value)),
                    RecordingNode::I16 { value, .. } => out.push(Value::I16(*value)),
                    RecordingNode::I32 { value, .. } => out.push(Value::I32(*value)),
                    RecordingNode::I64 { value, .. } => out.push(Value::I64(*value)),
                    RecordingNode::I128 { value, .. } => out.push(Value::I128(*value)),
                    RecordingNode::F32 { value, .. } => out.push(Value::F32(*value)),
                    RecordingNode::F64 { value, .. } => out.push(Value::F64(*value)),
                    RecordingNode::Char { value, .. } => out.push(Value::Char(*value)),
                    RecordingNode::String { value, .. } => out.push(Value::String(value.clone())),
                    RecordingNode::Bytes { value, .. } => out.push(Value::Bytes(value.clone())),
                    RecordingNode::Extension { value, .. } => {
                        out.push(Value::Extension(value.clone()))
                    }
                    RecordingNode::Seq { items, .. } => {
                        tasks.push(ToValueTask_::SeqEnd_ {
                            len_: items.len(),
                            alloc_: alloc.clone(),
                        });
                        for item in items.iter().rev() {
                            tasks.push(ToValueTask_::Node_(item, alloc.clone()));
                        }
                    }
                    RecordingNode::Map { entries, .. } => {
                        tasks.push(ToValueTask_::MapEnd_ {
                            len_: entries.len(),
                            alloc_: alloc.clone(),
                        });
                        for (key, value) in entries.iter().rev() {
                            tasks.push(ToValueTask_::Node_(value, alloc.clone()));
                            tasks.push(ToValueTask_::Node_(key, alloc.clone()));
                        }
                    }
                },
                ToValueTask_::SeqEnd_ { len_, alloc_ } => {
                    let start = out.len().saturating_sub(len_);
                    let tail = out.split_off(start);
                    let mut items = Vec::with_capacity_in(len_, alloc_);
                    for node in tail {
                        items.push(node);
                    }
                    out.push(Value::Seq(items));
                }
                ToValueTask_::MapEnd_ { len_, alloc_ } => {
                    let count = len_.saturating_mul(2usize);
                    let start = out.len().saturating_sub(count);
                    let tail = out.split_off(start);
                    let mut entries = Vec::with_capacity_in(len_, alloc_);
                    let mut iter = tail.into_iter();
                    while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
                        entries.push((key, value));
                    }
                    out.push(Value::Map(entries));
                }
            }
        }
        match out.pop() {
            Some(value) => value,
            None => Value::Null,
        }
    }
}

impl<A: Allocator> TrDecode for Recording<A> {
    type Alloc = A;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        // Recording 捕获遵循父上下文动态预算；重复 key 原样保留。
        CaptureDecoder_::new_(ctx.provider(), ctx.dynamic_budget())
    }
}

impl<A: Allocator> TrEncode for Recording<A> {
    fn encoder_with_ctx<'v, C>(value: &'v Self, ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        TreeEncoder_::new_(value, ctx.message_config())
    }
}

impl<A: Allocator> Recording<A> {
    /// 构造格式无关 generator（derive 嵌套用户类型入口）。
    #[doc(hidden)]
    pub fn denco_encoder<'v>(
        &'v self,
        config: &crate::message::MessageConfig,
    ) -> impl TrMessageEncoder<'v, Value = Self> + use<'v, A> {
        <Self as TrEncode<Self>>::encoder_with_ctx(self, *config)
    }

    /// 用显式 allocator provider 构造 parser（derive 嵌套用户类型入口）。
    #[doc(hidden)]
    pub fn __denco_decoder_in_<P: crate::message::AllocProvider<A> + Clone>(
        provider: P,
        config: &crate::message::MessageConfig,
    ) -> impl TrMessageDecoder<Output = Self> + use<A, P> {
        <Self as TrDecode<Self>>::decoder_with_ctx(crate::message::DecodeCtx::new(
            *config, provider,
        ))
    }
}

impl<A: Allocator + Default> Recording<A> {
    /// 构造格式无关 parser（derive 嵌套用户类型入口；allocator 取 `A::default()`）。
    #[doc(hidden)]
    pub fn denco_decoder(
        config: &crate::message::MessageConfig,
    ) -> impl TrMessageDecoder<Output = Self> + use<A> {
        <Self as TrDecode<Self>>::decoder_with_ctx(crate::message::DecodeCtx::<
            A,
            crate::message::DefaultProvider,
        >::default_alloc(*config))
    }
}

impl<A: Allocator + Clone> Recording<A> {
    /// 用显式 allocator 值构造 parser（derive 嵌套用户类型入口）。
    #[doc(hidden)]
    pub fn denco_decoder_in(
        alloc: A,
        config: &crate::message::MessageConfig,
    ) -> impl TrMessageDecoder<Output = Self> + use<A> {
        <Self as TrDecode<Self>>::decoder_with_ctx(crate::message::DecodeCtx::value(*config, alloc))
    }
}
