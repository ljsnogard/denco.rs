//! `Recording` 重放驱动：把记录树当作「无字节的内存 token 源」，按子机的
//! [`DecodeAction`] 合成 [`TokenEvent`]。
//!
//! # 支持的动作
//!
//! - typed：`NeedValue` / `NeedValueOneOf` / `NeedStructBegin(~OrNull)` /
//!   `NeedSeqBegin(~OrNull)` / `NeedMapBegin(~OrNull)` / `NeedEnumHead(~OrNull)` /
//!   `NeedVariantTag` / `NeedFieldOrEnd` / `NeedElemOrEnd` / `NeedEntryOrEnd` /
//!   `NeedEnumEnd` / `NeedStructEnd` / `NeedSeqEnd` / `SkipValue` / `Done`；
//! - 动态：`NeedAny` / `NeedAnyElemOrEnd` / `NeedAnyEntryOrEnd`（仅对这些动作在
//!   值事件前发 [`TokenEvent::SourceSpan`]）。
//!
//! # 值域收敛
//!
//! 记录值可能来自任意格式（例如 JSON 动态捕获把整数记为 `U64`），重放给 typed
//! 子机时按目标 kind 做**范围检查**的收敛：
//!
//! - 整数 → 整数：目标 kind 范围检查（不静默截断）；
//! - 整数 → `F32` / `F64`：允许（与 JSON typed 接受整数作浮点一致）；
//! - `F64` → `F32`：仅当有限且能精确表示为 `f32`；
//! - `String`（单 Unicode 标量）→ `Char`；整数 `Seq` → `Bytes`（JSON 字节表示）；
//! - `NeedValueOneOf` 按 mask 与记录值收敛（整数族按声明顺序 first-fit）；
//! - 无法收敛时返回 [`TrMessageError::WrongType`]。
//!
//! # enum 包裹
//!
//! `NeedEnumHead` 按记录节点形状判断 wrap：`Seq` 且首元素为 String / 整数 →
//! `Array2`；`Map` 且恰 1 个 entry → `Map1`；其余形状返回
//! [`TrMessageError::unsupported`]（`"recording enum bare"`）。
//!
//! # 错误附件
//!
//! 重放失败时把当前记录节点的 `span.start` 写入错误附件（
//! `attach_missing(None, Some(offset))`），保留错误已有附件。

use alloc::vec::Vec;
use core::alloc::Allocator;

use super::{
    recording_::{Recording, RecordingNode},
    tree_::{Items_, NodeRef_, Scalar_},
};
use crate::message::{
    DecodeAction, ElemKind, EnumWrap, FieldKey, TokenEvent, TokenKind, TokenKindMask,
    TrMessageDecoder, TrMessageError, ValueRef,
};

/// 把记录值重放给一个全新的子机并取回输出。
///
/// `decoder` 通常由候选适配器的 `TrDecode::decoder_with_ctx` 构造；重放驱动不会
/// 修改记录值，失败时错误附件带上当前记录节点的起始偏移。
///
/// # Errors
///
/// 记录节点与子机请求形状不符（`WrongType` / `UnexpectedToken`）、节点不足或多余
/// （`UnexpectedToken`）、记录为不支持的 enum 形状（`unsupported`）、或子机自身返回
/// 的语义错误（附加当前记录节点 `span.start`）。
///
/// # Examples
///
/// ```
/// use abs_denco::dynamic::{replay_into, Recording, Value};
/// use abs_denco::message::{
///     DecodeCtx, DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, TrDecode,
///     UnknownPolicy,
/// };
/// use std::alloc::Global;
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let recording = Recording::from_value(&Value::<Global>::U32(7));
/// let decoder = Value::<Global>::decoder_with_ctx(DecodeCtx::value(config, Global));
/// let output: Value<Global> = replay_into(decoder, &recording).expect("重放应成功");
/// assert_eq!(output, Value::<Global>::U32(7));
/// ```
pub fn replay_into<T, D, A>(decoder: D, recording: &Recording<A>) -> Result<T, TrMessageError>
where
    D: TrMessageDecoder<Output = T>,
    A: Allocator,
{
    replay_node_(decoder, recording.root())
}

/// 把单个记录节点作为根值重放给子机（回溯适配器逐元素重放使用）。
pub(super) fn replay_node_<T, D, A>(
    decoder: D,
    node: &RecordingNode<A>,
) -> Result<T, TrMessageError>
where
    D: TrMessageDecoder<Output = T>,
    A: Allocator,
{
    replay_root_(decoder, NodeRef_::Rec_(node))
}

/// 以任意节点视图为根重放（回溯适配器逐元素 / 扩展 fallback 重放使用）。
pub(super) fn replay_node_ref_<T, D, A>(
    decoder: D,
    root: NodeRef_<'_, A>,
) -> Result<T, TrMessageError>
where
    D: TrMessageDecoder<Output = T>,
    A: Allocator,
{
    replay_root_(decoder, root)
}

/// 重放内部入口：以任意节点视图为根。
fn replay_root_<T, D, A>(mut decoder: D, root: NodeRef_<'_, A>) -> Result<T, TrMessageError>
where
    D: TrMessageDecoder<Output = T>,
    A: Allocator,
{
    let mut state = Replay_::new_(root);
    let mut action = decoder.start();
    loop {
        match action {
            DecodeAction::Done => {
                if !state.root_used_ || !state.frames_.is_empty() {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, state.root_));
                }
                return decoder
                    .finish()
                    .map_err(|_| attach_node_(TrMessageError::UnexpectedToken, state.root_));
            }
            other => {
                action = state.step_(other, &mut decoder)?;
            }
        }
    }
}

/// struct 帧的布局。
#[derive(Clone, Copy)]
enum StructLayout_ {
    /// 记录节点是 Map：字段 key 按记录 key 形状发 `Name` / `Tag`。
    Map_,
    /// 记录节点是 Seq（MP Array 布局）：字段 key 发 `Index`。
    Seq_,
}

/// enum 帧阶段。
#[derive(Clone, Copy)]
enum EnumPhase_ {
    /// 尚未发 variant 标识。
    Variant_,
    /// 已发 variant 标识，等待 payload。
    Payload_,
    /// payload 已消费。
    Done_,
}

/// 重放容器帧。
enum Frame_<'a, A: Allocator> {
    Seq_ {
        node_: NodeRef_<'a, A>,
        next_: usize,
    },
    Struct_ {
        node_: NodeRef_<'a, A>,
        next_: usize,
        awaiting_: bool,
        layout_: StructLayout_,
    },
    Map_ {
        node_: NodeRef_<'a, A>,
        next_: usize,
        awaiting_: bool,
    },
    Enum_ {
        node_: NodeRef_<'a, A>,
        phase_: EnumPhase_,
        variant_: Option<NodeRef_<'a, A>>,
        payload_: Option<NodeRef_<'a, A>>,
    },
}

impl<'a, A: Allocator> Clone for Frame_<'a, A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'a, A: Allocator> Copy for Frame_<'a, A> {}

/// 重放状态。
struct Replay_<'a, A: Allocator> {
    root_: NodeRef_<'a, A>,
    root_used_: bool,
    frames_: Vec<Frame_<'a, A>>,
}

/// 目标标量请求。
enum Target_ {
    /// 单一具体 kind。
    Kind_(TokenKind),
    /// 叶子级无 tag 联合。
    OneOf_(TokenKindMask),
}

/// 准备好的标量事件载荷。
enum Prepared_<'a> {
    /// 可直接借用的值。
    Borrowed_ {
        kind_: TokenKind,
        value_: ValueRef<'a>,
    },
    /// 由整数 `Seq` 合成的临时字节（JSON `Bytes` 表示）。
    TempBytes_(Vec<u8>),
}

/// 把错误附加到节点 `span.start`（只补缺失附件）。
fn attach_node_<A: Allocator>(error: TrMessageError, node: NodeRef_<'_, A>) -> TrMessageError {
    match node.effective_span_() {
        Some(span) => error.attach_missing(None, Some(span.start)),
        None => error,
    }
}

/// 喂一个事件给子机，并在错误时附加当前节点偏移。
fn feed_<D, A>(
    decoder: &mut D,
    event: TokenEvent<'_>,
    node: NodeRef_<'_, A>,
) -> Result<DecodeAction, TrMessageError>
where
    D: TrMessageDecoder,
    A: Allocator,
{
    decoder
        .on_event(event)
        .map_err(|error| attach_node_(error, node))
}

impl<'a, A: Allocator> Replay_<'a, A> {
    /// 以根视图构造重放状态（根若是扩展则先解析为 fallback）。
    fn new_(root: NodeRef_<'a, A>) -> Self {
        Replay_ {
            root_: root.resolve_(),
            root_used_: false,
            frames_: Vec::new(),
        }
    }

    /// 错误位置默认节点：当前栈顶容器，否则根。
    fn current_node_(&self) -> NodeRef_<'a, A> {
        match self.frames_.last() {
            Some(Frame_::Seq_ { node_, .. })
            | Some(Frame_::Struct_ { node_, .. })
            | Some(Frame_::Map_ { node_, .. })
            | Some(Frame_::Enum_ { node_, .. }) => *node_,
            None => self.root_,
        }
    }

    /// 节点不足 / 多余时的错误（附带当前容器或根的起始偏移）。
    fn missing_node_error_(&self) -> TrMessageError {
        attach_node_(TrMessageError::UnexpectedToken, self.current_node_())
    }

    /// 按当前值位置取下一个记录节点（并推进父帧下标 / 消解扩展）。
    fn take_value_(&mut self) -> Option<NodeRef_<'a, A>> {
        if self.frames_.is_empty() {
            if self.root_used_ {
                return None;
            }
            self.root_used_ = true;
            return Some(self.root_);
        }
        let top = *self.frames_.last()?;
        match top {
            Frame_::Seq_ { node_, next_ } => {
                let item = node_.seq_items_()?.get_(next_)?;
                if let Some(Frame_::Seq_ { next_, .. }) = self.frames_.last_mut() {
                    *next_ += 1usize;
                }
                Some(item.resolve_())
            }
            Frame_::Struct_ {
                node_,
                next_,
                awaiting_,
                layout_,
            } => {
                if !awaiting_ {
                    return None;
                }
                let value = match layout_ {
                    StructLayout_::Map_ => node_.map_entries_()?.get_(next_)?.1,
                    StructLayout_::Seq_ => node_.seq_items_()?.get_(next_)?,
                };
                if let Some(Frame_::Struct_ {
                    next_: slot_next,
                    awaiting_: slot_awaiting,
                    ..
                }) = self.frames_.last_mut()
                {
                    *slot_next += 1usize;
                    *slot_awaiting = false;
                }
                Some(value.resolve_())
            }
            Frame_::Map_ {
                node_,
                next_,
                awaiting_,
            } => {
                if !awaiting_ {
                    return None;
                }
                let value = node_.map_entries_()?.get_(next_)?.1;
                if let Some(Frame_::Map_ {
                    next_: slot_next,
                    awaiting_: slot_awaiting,
                    ..
                }) = self.frames_.last_mut()
                {
                    *slot_next += 1usize;
                    *slot_awaiting = false;
                }
                Some(value.resolve_())
            }
            Frame_::Enum_ {
                phase_, payload_, ..
            } => {
                if !matches!(phase_, EnumPhase_::Payload_) {
                    return None;
                }
                let payload = payload_?.resolve_();
                if let Some(Frame_::Enum_ { phase_, .. }) = self.frames_.last_mut() {
                    *phase_ = EnumPhase_::Done_;
                }
                Some(payload)
            }
        }
    }

    /// 动态动作下，在值事件前发 SourceSpan（若有 span）。
    fn emit_dynamic_span_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
        container: bool,
    ) -> Result<(), TrMessageError> {
        let Some(span) = node.span_() else {
            return Ok(());
        };
        let end = if container { span.start } else { span.end };
        let _ = feed_(
            decoder,
            TokenEvent::SourceSpan {
                start: span.start,
                end,
            },
            node,
        )?;
        Ok(())
    }

    /// 动态值事件（`NeedAny` 或动态序列元素）：按节点形状发 Value / Null /
    /// SeqBegin / MapBegin，并在需要时压入容器帧。
    fn emit_dynamic_value_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
    ) -> Result<DecodeAction, TrMessageError> {
        let resolved = node.resolve_();
        let container = resolved.seq_items_().is_some() || resolved.map_entries_().is_some();
        self.emit_dynamic_span_(decoder, resolved, container)?;
        if resolved.is_null_() {
            return feed_(decoder, TokenEvent::Null, resolved);
        }
        if let Some(scalar) = resolved.scalar_() {
            return feed_(
                decoder,
                TokenEvent::Value {
                    kind: scalar.kind_(),
                    value: scalar.value_ref_(),
                },
                resolved,
            );
        }
        if let Some(items) = resolved.seq_items_() {
            let action = feed_(
                decoder,
                TokenEvent::SeqBegin {
                    count: Some(items.len_()),
                },
                resolved,
            )?;
            self.frames_.push(Frame_::Seq_ {
                node_: resolved,
                next_: 0,
            });
            return Ok(action);
        }
        if let Some(entries) = resolved.map_entries_() {
            let action = feed_(
                decoder,
                TokenEvent::MapBegin {
                    count: Some(entries.len_()),
                },
                resolved,
            )?;
            self.frames_.push(Frame_::Map_ {
                node_: resolved,
                next_: 0,
                awaiting_: false,
            });
            return Ok(action);
        }
        Err(attach_node_(TrMessageError::WrongType, resolved))
    }

    /// 动态容器结束事件：发结束 SourceSpan 再发 SeqEnd / MapEnd。
    fn emit_dynamic_end_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
        sequence: bool,
    ) -> Result<DecodeAction, TrMessageError> {
        if let Some(span) = node.span_() {
            let _ = feed_(
                decoder,
                TokenEvent::SourceSpan {
                    start: span.end,
                    end: span.end,
                },
                node,
            )?;
        }
        let event = if sequence {
            TokenEvent::SeqEnd
        } else {
            TokenEvent::MapEnd
        };
        feed_(decoder, event, node)
    }

    /// 动态 map 的 key 事件：key 按 `Value` 发；nil key 发 `Value{Unit, Null}`。
    fn emit_dynamic_key_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        key: NodeRef_<'a, A>,
    ) -> Result<DecodeAction, TrMessageError> {
        let resolved = key.resolve_();
        if let Some(span) = resolved.span_() {
            let _ = feed_(
                decoder,
                TokenEvent::SourceSpan {
                    start: span.start,
                    end: span.end,
                },
                resolved,
            )?;
        }
        if resolved.is_null_() {
            return feed_(
                decoder,
                TokenEvent::Value {
                    kind: TokenKind::Unit,
                    value: ValueRef::Null,
                },
                resolved,
            );
        }
        let Some(scalar) = resolved.scalar_() else {
            return Err(attach_node_(TrMessageError::WrongType, resolved));
        };
        feed_(
            decoder,
            TokenEvent::Value {
                kind: scalar.kind_(),
                value: scalar.value_ref_(),
            },
            resolved,
        )
    }

    /// typed 标量事件（`NeedValue` / `NeedValueOneOf` / `ElemKind::Value*`）。
    fn emit_typed_scalar_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
        target: Target_,
    ) -> Result<DecodeAction, TrMessageError> {
        let resolved = node.resolve_();
        let prepared =
            prepare_target_(&resolved, target).map_err(|error| attach_node_(error, resolved))?;
        match prepared {
            Prepared_::Borrowed_ { kind_, value_ } => feed_(
                decoder,
                TokenEvent::Value {
                    kind: kind_,
                    value: value_,
                },
                resolved,
            ),
            Prepared_::TempBytes_(bytes) => feed_(
                decoder,
                TokenEvent::Value {
                    kind: TokenKind::Bytes,
                    value: ValueRef::Bytes(bytes.as_slice()),
                },
                resolved,
            ),
        }
    }

    /// 进入 struct（Map 或 Seq 布局）并压帧。
    fn begin_struct_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
    ) -> Result<DecodeAction, TrMessageError> {
        let resolved = node.resolve_();
        if let Some(entries) = resolved.map_entries_() {
            let action = feed_(
                decoder,
                TokenEvent::StructBegin {
                    count: Some(entries.len_()),
                },
                resolved,
            )?;
            self.frames_.push(Frame_::Struct_ {
                node_: resolved,
                next_: 0,
                awaiting_: false,
                layout_: StructLayout_::Map_,
            });
            return Ok(action);
        }
        if let Some(items) = resolved.seq_items_() {
            let action = feed_(
                decoder,
                TokenEvent::StructBegin {
                    count: Some(items.len_()),
                },
                resolved,
            )?;
            self.frames_.push(Frame_::Struct_ {
                node_: resolved,
                next_: 0,
                awaiting_: false,
                layout_: StructLayout_::Seq_,
            });
            return Ok(action);
        }
        Err(attach_node_(TrMessageError::WrongType, resolved))
    }

    /// 进入序列并压帧。
    fn begin_seq_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
    ) -> Result<DecodeAction, TrMessageError> {
        let resolved = node.resolve_();
        let Some(items) = resolved.seq_items_() else {
            return Err(attach_node_(TrMessageError::WrongType, resolved));
        };
        let action = feed_(
            decoder,
            TokenEvent::SeqBegin {
                count: Some(items.len_()),
            },
            resolved,
        )?;
        self.frames_.push(Frame_::Seq_ {
            node_: resolved,
            next_: 0,
        });
        Ok(action)
    }

    /// 进入自由 map 并压帧。
    fn begin_map_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
    ) -> Result<DecodeAction, TrMessageError> {
        let resolved = node.resolve_();
        let Some(entries) = resolved.map_entries_() else {
            return Err(attach_node_(TrMessageError::WrongType, resolved));
        };
        let action = feed_(
            decoder,
            TokenEvent::MapBegin {
                count: Some(entries.len_()),
            },
            resolved,
        )?;
        self.frames_.push(Frame_::Map_ {
            node_: resolved,
            next_: 0,
            awaiting_: false,
        });
        Ok(action)
    }

    /// 进入 enum：按记录节点形状判断 Array2 / Map1，其它返回 unsupported。
    fn begin_enum_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
    ) -> Result<DecodeAction, TrMessageError> {
        let resolved = node.resolve_();
        let detected = if let Some(items) = resolved.seq_items_() {
            if items.len_() == 2usize
                && items
                    .get_(0)
                    .is_some_and(|variant| is_variant_ident_(variant.resolve_()))
            {
                let Some(variant) = items.get_(0) else {
                    return Err(attach_node_(
                        TrMessageError::unsupported("recording enum bare"),
                        resolved,
                    ));
                };
                let Some(payload) = items.get_(1) else {
                    return Err(attach_node_(
                        TrMessageError::unsupported("recording enum bare"),
                        resolved,
                    ));
                };
                Some((EnumWrap::Array2, variant, payload))
            } else {
                None
            }
        } else if let Some(entries) = resolved.map_entries_()
            && entries.len_() == 1usize
        {
            entries
                .get_(0)
                .map(|(variant, payload)| (EnumWrap::Map1, variant, payload))
        } else {
            None
        };
        let Some((wrap, variant, payload)) = detected else {
            return Err(attach_node_(
                TrMessageError::unsupported("recording enum bare"),
                resolved,
            ));
        };
        let action = feed_(decoder, TokenEvent::EnumBegin { wrap }, resolved)?;
        self.frames_.push(Frame_::Enum_ {
            node_: resolved,
            phase_: EnumPhase_::Variant_,
            variant_: Some(variant),
            payload_: Some(payload),
        });
        Ok(action)
    }

    /// typed 标量事件或容器 begin 的统一分发（`NeedValue*` / `ElemKind`）。
    fn typed_value_(
        &mut self,
        decoder: &mut impl TrMessageDecoder,
        node: NodeRef_<'a, A>,
        target: Target_,
    ) -> Result<DecodeAction, TrMessageError> {
        self.emit_typed_scalar_(decoder, node, target)
    }

    /// 处理一个动作，返回子机的下一个动作。
    fn step_<D>(
        &mut self,
        action: DecodeAction,
        decoder: &mut D,
    ) -> Result<DecodeAction, TrMessageError>
    where
        D: TrMessageDecoder,
    {
        match action {
            DecodeAction::NeedAny => {
                if let Some(node) = self.take_value_() {
                    return self.emit_dynamic_value_(decoder, node);
                }
                // typed Seq 帧 + 动态子机（如 `Vec<Value>`）：typed 父机把子机
                // `start()` 的 `NeedAny` 原样转发；当 Seq 已耗尽时 token 层会合成
                // `SeqEnd`（typed 帧不发 SourceSpan），这里复现同一语义。
                if let Some(Frame_::Seq_ { node_, next_ }) = self.frames_.last().copied() {
                    let exhausted = node_.seq_items_().is_none_or(|items| next_ >= items.len_());
                    if exhausted {
                        self.frames_.pop();
                        return feed_(decoder, TokenEvent::SeqEnd, node_);
                    }
                }
                Err(self.missing_node_error_())
            }
            DecodeAction::NeedAnyElemOrEnd => {
                let Some(Frame_::Seq_ { node_, next_ }) = self.frames_.last().copied() else {
                    return Err(self.missing_node_error_());
                };
                let Some(items) = node_.seq_items_() else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                if next_ >= items.len_() {
                    self.frames_.pop();
                    return self.emit_dynamic_end_(decoder, node_, true);
                }
                let Some(item) = items.get_(next_) else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                if let Some(Frame_::Seq_ { next_, .. }) = self.frames_.last_mut() {
                    *next_ += 1usize;
                }
                self.emit_dynamic_value_(decoder, item.resolve_())
            }
            DecodeAction::NeedAnyEntryOrEnd => {
                let Some(Frame_::Map_ {
                    node_,
                    next_,
                    awaiting_,
                }) = self.frames_.last().copied()
                else {
                    return Err(self.missing_node_error_());
                };
                if awaiting_ {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                }
                let Some(entries) = node_.map_entries_() else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                if next_ >= entries.len_() {
                    self.frames_.pop();
                    return self.emit_dynamic_end_(decoder, node_, false);
                }
                let Some((key, _)) = entries.get_(next_) else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                if let Some(Frame_::Map_ { awaiting_, .. }) = self.frames_.last_mut() {
                    *awaiting_ = true;
                }
                self.emit_dynamic_key_(decoder, key.resolve_())
            }
            DecodeAction::NeedValue { kind } => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                self.typed_value_(decoder, node, Target_::Kind_(kind))
            }
            DecodeAction::NeedValueOneOf { kinds } => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                self.typed_value_(decoder, node, Target_::OneOf_(kinds))
            }
            DecodeAction::NeedStructBegin { .. } => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                self.begin_struct_(decoder, node)
            }
            DecodeAction::NeedStructBeginOrNull { .. } => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                if node.is_null_() {
                    feed_(decoder, TokenEvent::Null, node)
                } else {
                    self.begin_struct_(decoder, node)
                }
            }
            DecodeAction::NeedSeqBegin => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                self.begin_seq_(decoder, node)
            }
            DecodeAction::NeedSeqBeginOrNull => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                if node.is_null_() {
                    feed_(decoder, TokenEvent::Null, node)
                } else {
                    self.begin_seq_(decoder, node)
                }
            }
            DecodeAction::NeedMapBegin => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                self.begin_map_(decoder, node)
            }
            DecodeAction::NeedMapBeginOrNull => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                if node.is_null_() {
                    feed_(decoder, TokenEvent::Null, node)
                } else {
                    self.begin_map_(decoder, node)
                }
            }
            DecodeAction::NeedEnumHead => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                self.begin_enum_(decoder, node)
            }
            DecodeAction::NeedEnumHeadOrNull => {
                let Some(node) = self.take_value_() else {
                    return Err(self.missing_node_error_());
                };
                if node.is_null_() {
                    feed_(decoder, TokenEvent::Null, node)
                } else {
                    self.begin_enum_(decoder, node)
                }
            }
            DecodeAction::NeedVariantTag { .. } => {
                let Some(Frame_::Enum_ {
                    node_,
                    variant_,
                    phase_,
                    ..
                }) = self.frames_.last().copied()
                else {
                    return Err(self.missing_node_error_());
                };
                if !matches!(phase_, EnumPhase_::Variant_) {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                }
                let Some(variant) = variant_ else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                let resolved = variant.resolve_();
                let outcome = if let Some(scalar) = resolved.scalar_() {
                    match scalar {
                        Scalar_::String(text) => {
                            feed_(decoder, TokenEvent::VariantName(text), resolved)
                        }
                        _ if scalar.is_integer_() => {
                            match scalar.uint_().and_then(|value| u32::try_from(value).ok()) {
                                Some(tag) => feed_(decoder, TokenEvent::VariantTag(tag), resolved),
                                None => Err(attach_node_(TrMessageError::WrongType, resolved)),
                            }
                        }
                        _ => Err(attach_node_(TrMessageError::WrongType, resolved)),
                    }
                } else {
                    Err(attach_node_(TrMessageError::WrongType, resolved))
                }?;
                if let Some(Frame_::Enum_ { phase_, .. }) = self.frames_.last_mut() {
                    *phase_ = EnumPhase_::Payload_;
                }
                Ok(outcome)
            }
            DecodeAction::NeedEnumEnd => {
                let Some(Frame_::Enum_ { node_, .. }) = self.frames_.last().copied() else {
                    return Err(self.missing_node_error_());
                };
                self.frames_.pop();
                feed_(decoder, TokenEvent::EnumEnd, node_)
            }
            DecodeAction::NeedFieldOrEnd => {
                let Some(Frame_::Struct_ {
                    node_,
                    next_,
                    awaiting_,
                    layout_,
                }) = self.frames_.last().copied()
                else {
                    return Err(self.missing_node_error_());
                };
                if awaiting_ {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                }
                match layout_ {
                    StructLayout_::Map_ => {
                        let Some(entries) = node_.map_entries_() else {
                            return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                        };
                        if next_ >= entries.len_() {
                            self.frames_.pop();
                            return feed_(decoder, TokenEvent::StructEnd, node_);
                        }
                        let Some((key, _)) = entries.get_(next_) else {
                            return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                        };
                        let resolved = key.resolve_();
                        let field = field_key_from_node_(&resolved)
                            .map_err(|error| attach_node_(error, resolved))?;
                        if let Some(Frame_::Struct_ { awaiting_, .. }) = self.frames_.last_mut() {
                            *awaiting_ = true;
                        }
                        feed_(decoder, TokenEvent::FieldKey(field), resolved)
                    }
                    StructLayout_::Seq_ => {
                        let Some(items) = node_.seq_items_() else {
                            return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                        };
                        if next_ >= items.len_() {
                            self.frames_.pop();
                            return feed_(decoder, TokenEvent::StructEnd, node_);
                        }
                        if let Some(Frame_::Struct_ { awaiting_, .. }) = self.frames_.last_mut() {
                            *awaiting_ = true;
                        }
                        feed_(decoder, TokenEvent::FieldKey(FieldKey::Index(next_)), node_)
                    }
                }
            }
            DecodeAction::NeedEntryOrEnd { key } => {
                let Some(Frame_::Map_ {
                    node_,
                    next_,
                    awaiting_,
                }) = self.frames_.last().copied()
                else {
                    return Err(self.missing_node_error_());
                };
                if awaiting_ {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                }
                let Some(entries) = node_.map_entries_() else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                if next_ >= entries.len_() {
                    self.frames_.pop();
                    return feed_(decoder, TokenEvent::MapEnd, node_);
                }
                let Some((key_node, _)) = entries.get_(next_) else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                let resolved = key_node.resolve_();
                let target = match key {
                    ElemKind::Value(kind) => Target_::Kind_(kind),
                    ElemKind::ValueOneOf(mask) => Target_::OneOf_(mask),
                    ElemKind::Struct { .. } | ElemKind::Seq | ElemKind::Map | ElemKind::Enum => {
                        return Err(attach_node_(TrMessageError::WrongType, resolved));
                    }
                };
                let prepared = prepare_target_(&resolved, target)
                    .map_err(|error| attach_node_(error, resolved))?;
                if let Some(Frame_::Map_ { awaiting_, .. }) = self.frames_.last_mut() {
                    *awaiting_ = true;
                }
                match prepared {
                    Prepared_::Borrowed_ { kind_, value_ } => feed_(
                        decoder,
                        TokenEvent::Value {
                            kind: kind_,
                            value: value_,
                        },
                        resolved,
                    ),
                    Prepared_::TempBytes_(bytes) => feed_(
                        decoder,
                        TokenEvent::Value {
                            kind: TokenKind::Bytes,
                            value: ValueRef::Bytes(bytes.as_slice()),
                        },
                        resolved,
                    ),
                }
            }
            DecodeAction::NeedElemOrEnd { elem, allow_null } => {
                let Some(Frame_::Seq_ { node_, next_ }) = self.frames_.last().copied() else {
                    return Err(self.missing_node_error_());
                };
                let Some(items) = node_.seq_items_() else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                if next_ >= items.len_() {
                    self.frames_.pop();
                    return feed_(decoder, TokenEvent::SeqEnd, node_);
                }
                let Some(item) = items.get_(next_) else {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                };
                let resolved = item.resolve_();
                if let Some(Frame_::Seq_ { next_, .. }) = self.frames_.last_mut() {
                    *next_ += 1usize;
                }
                if resolved.is_null_() {
                    return match elem {
                        ElemKind::Value(kind) => {
                            if allow_null || kind == TokenKind::Unit {
                                feed_(
                                    decoder,
                                    TokenEvent::Value {
                                        kind,
                                        value: ValueRef::Null,
                                    },
                                    resolved,
                                )
                            } else {
                                Err(attach_node_(TrMessageError::WrongType, resolved))
                            }
                        }
                        ElemKind::ValueOneOf(mask) => {
                            if allow_null || mask.contains(TokenKind::Unit) {
                                feed_(
                                    decoder,
                                    TokenEvent::Value {
                                        kind: TokenKind::Unit,
                                        value: ValueRef::Null,
                                    },
                                    resolved,
                                )
                            } else {
                                Err(attach_node_(TrMessageError::WrongType, resolved))
                            }
                        }
                        ElemKind::Struct { .. }
                        | ElemKind::Seq
                        | ElemKind::Map
                        | ElemKind::Enum => {
                            if allow_null {
                                feed_(decoder, TokenEvent::Null, resolved)
                            } else {
                                Err(attach_node_(TrMessageError::WrongType, resolved))
                            }
                        }
                    };
                }
                match elem {
                    ElemKind::Value(kind) => {
                        self.typed_value_(decoder, resolved, Target_::Kind_(kind))
                    }
                    ElemKind::ValueOneOf(mask) => {
                        self.typed_value_(decoder, resolved, Target_::OneOf_(mask))
                    }
                    ElemKind::Struct { .. } => self.begin_struct_(decoder, resolved),
                    ElemKind::Seq => self.begin_seq_(decoder, resolved),
                    ElemKind::Map => self.begin_map_(decoder, resolved),
                    ElemKind::Enum => self.begin_enum_(decoder, resolved),
                }
            }
            DecodeAction::NeedSeqEnd => {
                let Some(Frame_::Seq_ { node_, next_ }) = self.frames_.last().copied() else {
                    return Err(self.missing_node_error_());
                };
                let len = node_.seq_items_().map_or(0usize, |items| items.len_());
                if next_ < len {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                }
                self.frames_.pop();
                feed_(decoder, TokenEvent::SeqEnd, node_)
            }
            DecodeAction::NeedStructEnd => {
                let Some(Frame_::Struct_ {
                    node_,
                    next_,
                    awaiting_,
                    layout_,
                }) = self.frames_.last().copied()
                else {
                    return Err(self.missing_node_error_());
                };
                if awaiting_ {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                }
                let len = match layout_ {
                    StructLayout_::Map_ => node_
                        .map_entries_()
                        .map_or(0usize, |entries| entries.len_()),
                    StructLayout_::Seq_ => node_.seq_items_().map_or(0usize, |items| items.len_()),
                };
                if next_ < len {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                }
                self.frames_.pop();
                feed_(decoder, TokenEvent::StructEnd, node_)
            }
            DecodeAction::SkipValue => {
                let Some(Frame_::Struct_ {
                    node_, awaiting_, ..
                }) = self.frames_.last().copied()
                else {
                    return Err(self.missing_node_error_());
                };
                if !awaiting_ {
                    return Err(attach_node_(TrMessageError::UnexpectedToken, node_));
                }
                self.take_value_()
                    .ok_or_else(|| attach_node_(TrMessageError::UnexpectedToken, node_))?;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            DecodeAction::Done => Ok(DecodeAction::Done),
        }
    }
}

/// 由记录节点生成 struct 的 `FieldKey`。
fn field_key_from_node_<'a, A: Allocator>(
    node: &NodeRef_<'a, A>,
) -> Result<FieldKey<'a>, TrMessageError> {
    let Some(scalar) = node.scalar_() else {
        return Err(TrMessageError::WrongType);
    };
    match scalar {
        Scalar_::String(text) => Ok(FieldKey::Name(text)),
        _ if scalar.is_integer_() => {
            match scalar.uint_().and_then(|value| u32::try_from(value).ok()) {
                Some(tag) => Ok(FieldKey::Tag(tag)),
                None => Err(TrMessageError::WrongType),
            }
        }
        _ => Err(TrMessageError::WrongType),
    }
}

/// 判断节点是否可作 enum variant 标识（String 或整数）。
fn is_variant_ident_<A: Allocator>(node: NodeRef_<'_, A>) -> bool {
    match node.scalar_() {
        Some(Scalar_::String(_)) => true,
        Some(scalar) => scalar.is_integer_(),
        None => false,
    }
}

/// 取字符串的唯一 Unicode 标量。
fn single_char_(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let first = chars.next()?;
    if chars.next().is_some() {
        None
    } else {
        Some(first)
    }
}

/// 把整数 `Seq` 转成字节缓冲（JSON `Bytes` 的 wire 表示）；失败返回 `None`。
fn seq_bytes_items_<A: Allocator>(items: Items_<'_, A>) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(items.len_());
    for index in 0..items.len_() {
        let item = items.get_(index)?.resolve_();
        let scalar = item.scalar_()?;
        let value = scalar.uint_()?;
        bytes.push(u8::try_from(value).ok()?);
    }
    Some(bytes)
}

/// 把整数 `Seq` 节点转成字节缓冲；非序列或含非字节整数返回 `None`。
fn seq_bytes_node_<A: Allocator>(node: &NodeRef_<'_, A>) -> Option<Vec<u8>> {
    seq_bytes_items_(node.seq_items_()?)
}

/// 按目标 kind 收敛标量值（不静默截断）。
fn coerce_to_kind_<'a>(scalar: Scalar_<'a>, kind: TokenKind) -> Option<(TokenKind, ValueRef<'a>)> {
    match kind {
        TokenKind::Bool => match scalar {
            Scalar_::Bool(value) => Some((TokenKind::Bool, ValueRef::Bool(value))),
            _ => None,
        },
        TokenKind::U8 => {
            let value = u8::try_from(scalar.uint_()?).ok()?;
            Some((TokenKind::U8, ValueRef::U8(value)))
        }
        TokenKind::U16 => {
            let value = u16::try_from(scalar.uint_()?).ok()?;
            Some((TokenKind::U16, ValueRef::U16(value)))
        }
        TokenKind::U32 => {
            let value = u32::try_from(scalar.uint_()?).ok()?;
            Some((TokenKind::U32, ValueRef::U32(value)))
        }
        TokenKind::U64 => {
            let value = u64::try_from(scalar.uint_()?).ok()?;
            Some((TokenKind::U64, ValueRef::U64(value)))
        }
        TokenKind::U128 => {
            let value = scalar.uint_()?;
            Some((TokenKind::U128, ValueRef::U128(value)))
        }
        TokenKind::I8 => {
            let value = i8::try_from(scalar.sint_()?).ok()?;
            Some((TokenKind::I8, ValueRef::I8(value)))
        }
        TokenKind::I16 => {
            let value = i16::try_from(scalar.sint_()?).ok()?;
            Some((TokenKind::I16, ValueRef::I16(value)))
        }
        TokenKind::I32 => {
            let value = i32::try_from(scalar.sint_()?).ok()?;
            Some((TokenKind::I32, ValueRef::I32(value)))
        }
        TokenKind::I64 => {
            let value = i64::try_from(scalar.sint_()?).ok()?;
            Some((TokenKind::I64, ValueRef::I64(value)))
        }
        TokenKind::I128 => {
            let value = scalar.sint_()?;
            Some((TokenKind::I128, ValueRef::I128(value)))
        }
        TokenKind::F32 => {
            let value = scalar.to_f32_()?;
            Some((TokenKind::F32, ValueRef::F32(value)))
        }
        TokenKind::F64 => {
            let value = scalar.to_f64_()?;
            Some((TokenKind::F64, ValueRef::F64(value)))
        }
        TokenKind::Char => match scalar {
            Scalar_::Char(value) => Some((TokenKind::Char, ValueRef::Char(value))),
            Scalar_::String(text) => {
                let value = single_char_(text)?;
                Some((TokenKind::Char, ValueRef::Char(value)))
            }
            _ => None,
        },
        TokenKind::String => match scalar {
            Scalar_::String(text) => Some((TokenKind::String, ValueRef::String(text))),
            _ => None,
        },
        TokenKind::Bytes => match scalar {
            Scalar_::Bytes(data) => Some((TokenKind::Bytes, ValueRef::Bytes(data))),
            _ => None,
        },
        TokenKind::Unit => None,
    }
}

/// `NeedValueOneOf`：按 mask 与记录标量收敛。
fn coerce_one_of_<'a>(
    scalar: Scalar_<'a>,
    mask: TokenKindMask,
) -> Option<(TokenKind, ValueRef<'a>)> {
    if scalar.is_integer_() {
        // 整数族按 `TokenKind` 声明顺序 first-fit（与 token 层收敛规则一致）。
        const INTEGER_ORDER_: [TokenKind; 10usize] = [
            TokenKind::U8,
            TokenKind::U16,
            TokenKind::U32,
            TokenKind::U64,
            TokenKind::U128,
            TokenKind::I8,
            TokenKind::I16,
            TokenKind::I32,
            TokenKind::I64,
            TokenKind::I128,
        ];
        for kind in INTEGER_ORDER_ {
            if mask.contains(kind)
                && let Some(pair) = coerce_to_kind_(scalar, kind)
            {
                return Some(pair);
            }
        }
        return None;
    }
    match scalar {
        Scalar_::F32(_) | Scalar_::F64(_) => {
            let kind = scalar.kind_();
            if mask.contains(kind) {
                return Some((kind, scalar.value_ref_()));
            }
            if mask.contains(TokenKind::F32)
                && let Some(value) = scalar.to_f32_()
            {
                return Some((TokenKind::F32, ValueRef::F32(value)));
            }
            if mask.contains(TokenKind::F64)
                && let Some(value) = scalar.to_f64_()
            {
                return Some((TokenKind::F64, ValueRef::F64(value)));
            }
            None
        }
        Scalar_::Bool(_) => {
            if mask.contains(TokenKind::Bool) {
                Some((TokenKind::Bool, scalar.value_ref_()))
            } else {
                None
            }
        }
        Scalar_::Char(_) => {
            if mask.contains(TokenKind::Char) {
                Some((TokenKind::Char, scalar.value_ref_()))
            } else {
                None
            }
        }
        Scalar_::String(text) => {
            if mask.contains(TokenKind::String) {
                Some((TokenKind::String, ValueRef::String(text)))
            } else if mask.contains(TokenKind::Char) {
                let value = single_char_(text)?;
                Some((TokenKind::Char, ValueRef::Char(value)))
            } else {
                None
            }
        }
        Scalar_::Bytes(data) => {
            if mask.contains(TokenKind::Bytes) {
                Some((TokenKind::Bytes, ValueRef::Bytes(data)))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// 按目标请求准备标量事件载荷。
fn prepare_target_<'a, A: Allocator>(
    node: &NodeRef_<'a, A>,
    target: Target_,
) -> Result<Prepared_<'a>, TrMessageError> {
    if node.is_null_() {
        return match target {
            Target_::Kind_(kind) => Ok(Prepared_::Borrowed_ {
                kind_: kind,
                value_: ValueRef::Null,
            }),
            Target_::OneOf_(mask) => {
                if mask.contains(TokenKind::Unit) {
                    Ok(Prepared_::Borrowed_ {
                        kind_: TokenKind::Unit,
                        value_: ValueRef::Null,
                    })
                } else {
                    Err(TrMessageError::WrongType)
                }
            }
        };
    }
    match target {
        Target_::Kind_(kind) => {
            if kind == TokenKind::Bytes && node.seq_items_().is_some() {
                let bytes = seq_bytes_node_(node).ok_or(TrMessageError::WrongType)?;
                return Ok(Prepared_::TempBytes_(bytes));
            }
            let scalar = node.scalar_().ok_or(TrMessageError::WrongType)?;
            let (kind_, value_) = coerce_to_kind_(scalar, kind).ok_or(TrMessageError::WrongType)?;
            Ok(Prepared_::Borrowed_ { kind_, value_ })
        }
        Target_::OneOf_(mask) => {
            if let Some(items) = node.seq_items_() {
                if mask.contains(TokenKind::Bytes)
                    && let Some(bytes) = seq_bytes_items_(items)
                {
                    return Ok(Prepared_::TempBytes_(bytes));
                }
                return Err(TrMessageError::WrongType);
            }
            let scalar = node.scalar_().ok_or(TrMessageError::WrongType)?;
            let (kind_, value_) = coerce_one_of_(scalar, mask).ok_or(TrMessageError::WrongType)?;
            Ok(Prepared_::Borrowed_ { kind_, value_ })
        }
    }
}
