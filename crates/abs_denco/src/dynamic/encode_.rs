//! 动态树编码状态机：`Value<A>` 与 `Recording<A>` 共用。
//!
//! 编码使用标准编码动作：标量 / null 走 [`EncodeAction::WriteValue`]，序列走
//! `WriteSeqBegin` → 元素 → `WriteSeqEnd`，map 走 `WriteMapBegin` →
//! `WriteEntryBegin` → 值 → `WriteEntryEnd` → `WriteMapEnd`。`Extension` 一律
//! 解析为 fallback 后编码；非标量 map key 返回
//! [`EncodeAction::Fail`]（`unsupported("map key")`）。
//!
//! 生成器内部用显式任务栈遍历值树，不递归调用栈；状态推进发生在
//! [`TrMessageEncoder::next`]，`ack` 只做协议占位（与产品机的调用顺序同步）。

use alloc::vec::Vec;
use core::{alloc::Allocator, marker::PhantomData};

use super::{
    recording_::Recording,
    tree_::{Entries_, Items_, NodeRef_},
    value_::Value,
};
use crate::message::{
    EncodeAck, EncodeAction, EncodeValue, MessageConfig, TagWidth, TokenKind, TrMessageEncoder,
    TrMessageError,
};

/// 值树根视图：`Value` / `Recording` 统一编码入口。
pub(super) trait EncodeRoot_<'v, A: Allocator>: Sized + 'v {
    /// 返回根节点读视图。
    fn root_ref_(&'v self) -> NodeRef_<'v, A>;
}

impl<'v, A: Allocator + 'v> EncodeRoot_<'v, A> for Value<A> {
    fn root_ref_(&'v self) -> NodeRef_<'v, A> {
        NodeRef_::Val_(self)
    }
}

impl<'v, A: Allocator + 'v> EncodeRoot_<'v, A> for Recording<A> {
    fn root_ref_(&'v self) -> NodeRef_<'v, A> {
        NodeRef_::Rec_(self.root())
    }
}

/// 编码任务（显式栈）。
enum Task_<'v, A: Allocator> {
    Node_(NodeRef_<'v, A>),
    SeqItems_ {
        items_: Items_<'v, A>,
        next_: usize,
    },
    MapEntries_ {
        entries_: Entries_<'v, A>,
        next_: usize,
        key_phase_: bool,
    },
    MapEntryEnd_,
}

/// 通用树编码器。
pub(super) struct TreeEncoder_<'v, A: Allocator + 'v, V: EncodeRoot_<'v, A>> {
    stack_: Vec<Task_<'v, A>>,
    marker_: PhantomData<&'v V>,
}

impl<'v, A: Allocator + 'v, V: EncodeRoot_<'v, A>> TreeEncoder_<'v, A, V> {
    /// 用根值构造编码器（`MessageConfig` 目前不参与树编码，保留入口一致性）。
    pub(super) fn new_(value: &'v V, _config: MessageConfig) -> Self {
        TreeEncoder_ {
            stack_: alloc::vec![Task_::Node_(value.root_ref_())],
            marker_: PhantomData,
        }
    }

    /// 把一个值节点转为 `WriteValue` 动作；容器转 begin 动作并压入后续任务。
    fn next_(&mut self) -> EncodeAction<'v> {
        loop {
            let Some(task) = self.stack_.pop() else {
                return EncodeAction::Done;
            };
            match task {
                Task_::Node_(node) => {
                    let resolved = node.resolve_();
                    if resolved.is_null_() {
                        return EncodeAction::WriteValue {
                            kind: TokenKind::Unit,
                            value: EncodeValue::Null,
                        };
                    }
                    if let Some(scalar) = resolved.scalar_() {
                        return EncodeAction::WriteValue {
                            kind: scalar.kind_(),
                            value: EncodeValue::from(scalar.value_ref_()),
                        };
                    }
                    if let Some(items_) = resolved.seq_items_() {
                        self.stack_.push(Task_::SeqItems_ { items_, next_: 0 });
                        return EncodeAction::WriteSeqBegin {
                            count: items_.len_(),
                        };
                    }
                    if let Some(entries_) = resolved.map_entries_() {
                        self.stack_.push(Task_::MapEntries_ {
                            entries_,
                            next_: 0,
                            key_phase_: true,
                        });
                        return EncodeAction::WriteMapBegin {
                            count: entries_.len_(),
                        };
                    }
                    // 节点形状穷尽（Null / 标量 / Seq / Map，Extension 已解析）。
                    return EncodeAction::Fail(TrMessageError::UnexpectedToken);
                }
                Task_::SeqItems_ { items_, next_ } => {
                    if next_ < items_.len_() {
                        let Some(item) = items_.get_(next_) else {
                            return EncodeAction::Fail(TrMessageError::UnexpectedToken);
                        };
                        self.stack_.push(Task_::SeqItems_ {
                            items_,
                            next_: next_ + 1usize,
                        });
                        self.stack_.push(Task_::Node_(item));
                        continue;
                    }
                    return EncodeAction::WriteSeqEnd;
                }
                Task_::MapEntries_ {
                    entries_,
                    next_,
                    key_phase_,
                } => {
                    if key_phase_ {
                        if next_ >= entries_.len_() {
                            return EncodeAction::WriteMapEnd;
                        }
                        let Some((key_node, _)) = entries_.get_(next_) else {
                            return EncodeAction::Fail(TrMessageError::UnexpectedToken);
                        };
                        let resolved = key_node.resolve_();
                        let (kind, value) = if resolved.is_null_() {
                            (TokenKind::Unit, EncodeValue::Null)
                        } else if let Some(scalar) = resolved.scalar_() {
                            (scalar.kind_(), EncodeValue::from(scalar.value_ref_()))
                        } else {
                            // 非标量 key 没有跨格式的 map key 表示。
                            return EncodeAction::Fail(TrMessageError::unsupported("map key"));
                        };
                        self.stack_.push(Task_::MapEntries_ {
                            entries_,
                            next_,
                            key_phase_: false,
                        });
                        return EncodeAction::WriteEntryBegin { kind, value };
                    }
                    let Some((_, value_node)) = entries_.get_(next_) else {
                        return EncodeAction::Fail(TrMessageError::UnexpectedToken);
                    };
                    self.stack_.push(Task_::MapEntries_ {
                        entries_,
                        next_: next_ + 1usize,
                        key_phase_: true,
                    });
                    self.stack_.push(Task_::MapEntryEnd_);
                    self.stack_.push(Task_::Node_(value_node));
                }
                Task_::MapEntryEnd_ => return EncodeAction::WriteEntryEnd,
            }
        }
    }
}

impl<'v, A: Allocator + 'v, V: EncodeRoot_<'v, A>> TrMessageEncoder<'v> for TreeEncoder_<'v, A, V> {
    type Value = V;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        self.next_()
    }

    fn ack(&mut self, _ack: EncodeAck) {
        // 状态在 `next` 中推进；这里无需额外处理。
    }
}
