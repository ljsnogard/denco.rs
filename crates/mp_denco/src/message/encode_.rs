//! MP 复合层编码产品机：把 `abs_denco::message::TrMessageEncoder` 的动作写成
//! MP 字节。
//!
//! generator 逐条产生 [`EncodeAction`]（真实 cursor/状态机，不预生成计划）；
//! 产品机把动作翻译成 MP 字节写入调用方窗口，并在动作完成后用 [`EncodeAck`]
//! 回报，驱动 generator 推进。
//!
//! MP token 层按 [`EncodeValue`] 变体选择叶子编码（P1 全标量集合：`u8`..`u128`、
//! `i8`..`i128`、`f32`/`f64`、`bool`、`char`、`()`，以及 `String`/`Bytes`），
//! 因此 `EncodeAction` 里的 `kind` 仅作为协议声明，不影响 MP wire。标量编码统一
//! 采用最小表示，具体 codec 在私有模块 `leaf_.rs`。`OwnedString` / `OwnedBytes`
//! 由活跃 writer 自持有数据，跨 `feed` 写完；`EncodeAction::Fail` 转换成
//! [`MpEncodeKind::Message`](crate::MpEncodeKind::Message)。
//!
//! struct 布局由 [`MpFormatConfig`] 选择：`MapTag`/`MapName` 写 map 头并分别写
//! 固定宽度 tag / MP str 字段名 key，`Array` 写 array 头且不写 key 字节。
//!
//! enum 由 [`MpFormatConfig::enum_repr`]
//! （[`MpEnumRepr`](crate::message::MpEnumRepr)）的三维正交配置决定：
//!
//! * 包裹 [`MpEnumWrap`]：`Array2` 写 `fixarray(2)`、`Map1` 写 `fixmap(1)`、
//!   `Bare` 不写头；unit variant 在 `unit = Bare` 时脱出包裹只写标识。
//! * 标识 [`MpEnumIdentity`]：`Tagged` 写固定宽度整数 tag（既有 wire）；
//!   `Name` 写 MP `str` variant 名；`IndexMin` 写最小宽度整数索引。
//! * unit payload [`MpUnitPayload`]：包裹内写 `nil` / `[]` / `{}`，或 `Bare`
//!   时吞掉随后的 `WriteValue { Unit, Null }` 动作（不写字节）。
//!
//! `Auto` **只允许解码**：编码侧遇到 `Auto` 报
//! [`MpEncodeKind::UnsupportedEnumAuto`](crate::MpEncodeKind::UnsupportedEnumAuto)，
//! 不静默退化。

use abs_denco::{
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
    message::{
        EncodeAck, EncodeAction, EncodeValue, FieldRef, TagWidth, TokenKind, TrMessageEncoder,
    },
};

use crate::{MpEncodeError, en::StrEncoder};

use super::{
    config_::{MpEnumIdentity, MpEnumWrap, MpFormatConfig, MpStructLayout, MpUnitPayload},
    leaf_::LeafEncoder,
};

/// 单个 token writer 的推进结果（`written_` 相对本次写入切片）。
enum EncodeTokenStatus {
    Progress { written_: usize, needed_: usize },
    Done { written_: usize },
}

fn array_header_(count: usize) -> ([u8; 5usize], usize) {
    if count <= 0x0fusize {
        ([0x90u8 | count as u8, 0u8, 0u8, 0u8, 0u8], 1usize)
    } else if count <= u16::MAX as usize {
        let bytes = (count as u16).to_be_bytes();
        ([0xdcu8, bytes[0], bytes[1], 0u8, 0u8], 3usize)
    } else {
        let bytes = (count as u32).to_be_bytes();
        ([0xddu8, bytes[0], bytes[1], bytes[2], bytes[3]], 5usize)
    }
}

fn map_header_(count: usize) -> ([u8; 5usize], usize) {
    if count <= 0x0fusize {
        ([0x80u8 | count as u8, 0u8, 0u8, 0u8, 0u8], 1usize)
    } else if count <= u16::MAX as usize {
        let bytes = (count as u16).to_be_bytes();
        ([0xdeu8, bytes[0], bytes[1], 0u8, 0u8], 3usize)
    } else {
        let bytes = (count as u32).to_be_bytes();
        ([0xdfu8, bytes[0], bytes[1], bytes[2], bytes[3]], 5usize)
    }
}

fn tag_bytes_(tag: u32, width: TagWidth) -> ([u8; 5usize], usize) {
    match width {
        TagWidth::U16 => {
            let bytes = (tag as u16).to_be_bytes();
            ([0xcdu8, bytes[0], bytes[1], 0u8, 0u8], 3usize)
        }
        TagWidth::U32 => {
            let bytes = tag.to_be_bytes();
            ([0xceu8, bytes[0], bytes[1], bytes[2], bytes[3]], 5usize)
        }
    }
}

/// 固定字节 token 的跨 feed 写入器（容器头 / key / variant tag）。
struct BytesWriter {
    bytes_: [u8; 5usize],
    len_: usize,
    pos_: usize,
}

impl BytesWriter {
    fn new_(bytes: [u8; 5usize], len: usize) -> Self {
        BytesWriter {
            bytes_: bytes,
            len_: len,
            pos_: 0usize,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> EncodeTokenStatus {
        if self.pos_ == self.len_ {
            return EncodeTokenStatus::Done { written_: 0usize };
        }
        if tx.is_empty() {
            return EncodeTokenStatus::Progress {
                written_: 0usize,
                needed_: self.len_ - self.pos_,
            };
        }
        let take = (self.len_ - self.pos_).min(tx.len());
        tx[..take].copy_from_slice(&self.bytes_[self.pos_..self.pos_ + take]);
        self.pos_ += take;
        if self.pos_ == self.len_ {
            EncodeTokenStatus::Done { written_: take }
        } else {
            EncodeTokenStatus::Progress {
                written_: take,
                needed_: self.len_ - self.pos_,
            }
        }
    }
}

/// entry/字段 key 的 writer：MapTag=固定宽度 tag，MapName=MP str 字段名，
/// Array=无字节，自由 map=按 [`ValueRef`] 写出的普通 MP 值。
enum FieldHead<'v> {
    Tag(BytesWriter),
    Name(StrEncoder<'v>),
    None,
    /// 自由 map 的 key：普通 MP 叶子值（`String` / 整数）。
    Leaf(LeafEncoder<'v>),
}

impl<'v> FieldHead<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, MpEncodeError> {
        match self {
            FieldHead::Tag(writer) => Ok(writer.feed_(tx)),
            FieldHead::Name(encoder) => match encoder.machine().feed(tx) {
                Ok(EncodeMachineStatus::Progress { written, needed }) => {
                    Ok(EncodeTokenStatus::Progress {
                        written_: written,
                        needed_: needed,
                    })
                }
                Ok(EncodeMachineStatus::Success { written, .. }) => {
                    Ok(EncodeTokenStatus::Done { written_: written })
                }
                Err(error) => Err(error),
            },
            FieldHead::None => Ok(EncodeTokenStatus::Done { written_: 0usize }),
            FieldHead::Leaf(encoder) => match encoder.feed_(tx) {
                Ok(EncodeMachineStatus::Progress { written, needed }) => {
                    Ok(EncodeTokenStatus::Progress {
                        written_: written,
                        needed_: needed,
                    })
                }
                Ok(EncodeMachineStatus::Success { written, .. }) => {
                    Ok(EncodeTokenStatus::Done { written_: written })
                }
                Err(error) => Err(error),
            },
        }
    }
}

/// 自由 map 的 key kind 是否受协议支持：只有 `String` 与整数 kind。
///
/// bool / char / float / unit / `Bytes` 作为 key 在写出前报
/// [`MpEncodeKind::UnsupportedMapKey`](crate::MpEncodeKind::UnsupportedMapKey)。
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

/// 构造「不支持 map key kind」错误（尚未写出字节）。
fn unsupported_map_key_() -> MpEncodeError {
    MpEncodeError::new_(crate::MpEncodeKind::UnsupportedMapKey, 0usize, 0usize)
}

/// 按布局构造字段 key writer。
fn make_field_head_<'v>(
    layout: MpStructLayout,
    field: FieldRef,
    key_width: TagWidth,
) -> FieldHead<'v> {
    match layout {
        MpStructLayout::MapTag => {
            let (bytes, len) = tag_bytes_(field.tag, key_width);
            FieldHead::Tag(BytesWriter::new_(bytes, len))
        }
        MpStructLayout::MapName => FieldHead::Name(StrEncoder::new(field.name)),
        MpStructLayout::Array => FieldHead::None,
    }
}

/// `WriteField` 的 writer：先写字段 key，再写叶子值。
struct FieldWriter<'v> {
    head_: FieldHead<'v>,
    tail_: LeafEncoder<'v>,
    head_done_: bool,
}

impl<'v> FieldWriter<'v> {
    fn new_(head: FieldHead<'v>, value: EncodeValue<'v>) -> Self {
        FieldWriter {
            head_: head,
            tail_: LeafEncoder::new_(value),
            head_done_: false,
        }
    }

    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, MpEncodeError> {
        let mut written = 0usize;
        if !self.head_done_ {
            match self.head_.feed_(&mut tx[written..]) {
                Ok(EncodeTokenStatus::Progress {
                    written_: head_written,
                    needed_: needed,
                }) => {
                    return Ok(EncodeTokenStatus::Progress {
                        written_: head_written,
                        needed_: needed,
                    });
                }
                Ok(EncodeTokenStatus::Done {
                    written_: head_written,
                }) => {
                    written += head_written;
                    self.head_done_ = true;
                }
                Err(error) => {
                    let err_written = written + error.written();
                    return Err(MpEncodeError::new_(error.kind(), err_written, err_written));
                }
            }
        }
        match self.tail_.feed_(&mut tx[written..]) {
            Ok(EncodeMachineStatus::Progress {
                written: tail_written,
                needed,
            }) => Ok(EncodeTokenStatus::Progress {
                written_: written + tail_written,
                needed_: needed,
            }),
            Ok(EncodeMachineStatus::Success {
                written: tail_written,
                ..
            }) => Ok(EncodeTokenStatus::Done {
                written_: written + tail_written,
            }),
            Err(error) => {
                let err_written = written + error.written();
                Err(MpEncodeError::new_(error.kind(), err_written, err_written))
            }
        }
    }
}

/// 单个编码动作对应的 writer。
enum ActionWriter<'v> {
    Bytes(BytesWriter),
    Leaf(LeafEncoder<'v>),
    Head(FieldHead<'v>),
    Field(FieldWriter<'v>),
    Noop,
}

impl<'v> ActionWriter<'v> {
    fn feed_(&mut self, tx: &mut [u8]) -> Result<EncodeTokenStatus, MpEncodeError> {
        match self {
            ActionWriter::Bytes(writer) => Ok(writer.feed_(tx)),
            ActionWriter::Leaf(encoder) => match encoder.feed_(tx) {
                Ok(EncodeMachineStatus::Progress { written, needed }) => {
                    Ok(EncodeTokenStatus::Progress {
                        written_: written,
                        needed_: needed,
                    })
                }
                Ok(EncodeMachineStatus::Success { written, .. }) => {
                    Ok(EncodeTokenStatus::Done { written_: written })
                }
                Err(error) => Err(error),
            },
            ActionWriter::Head(head) => head.feed_(tx),
            ActionWriter::Field(writer) => writer.feed_(tx),
            ActionWriter::Noop => Ok(EncodeTokenStatus::Done { written_: 0usize }),
        }
    }
}

/// 把一个动作映射为 writer 与完成后应回报的 ack；`Done` 没有 writer，返回 `None`。
///
/// 自由 map 的 key kind 不受协议支持时返回
/// [`MpEncodeKind::UnsupportedMapKey`](crate::MpEncodeKind::UnsupportedMapKey)；
/// 错误偏移由产品机按当前 feed 已写出量补齐。
fn make_writer_<'v>(
    state_: &mut MpEncodeState<'_>,
    config_: &MpFormatConfig,
    action: EncodeAction<'v>,
) -> Result<Option<(ActionWriter<'v>, EncodeAck)>, MpEncodeError> {
    let mapped = match action {
        EncodeAction::WriteStructBegin { count, .. } => {
            let (bytes, len) = match config_.layout {
                MpStructLayout::MapTag | MpStructLayout::MapName => map_header_(count),
                MpStructLayout::Array => array_header_(count),
            };
            Some((
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::StructBegin,
            ))
        }
        EncodeAction::WriteStructEnd => Some((ActionWriter::Noop, EncodeAck::StructEnd)),
        EncodeAction::WriteSeqBegin { count } => {
            let (bytes, len) = array_header_(count);
            Some((
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::SeqBegin,
            ))
        }
        EncodeAction::WriteSeqEnd => Some((ActionWriter::Noop, EncodeAck::SeqEnd)),
        EncodeAction::WriteMapBegin { count } => {
            // 自由 map 永远是普通 MP map 头，不受 struct layout 影响。
            let (bytes, len) = map_header_(count);
            Some((
                ActionWriter::Bytes(BytesWriter::new_(bytes, len)),
                EncodeAck::MapBegin,
            ))
        }
        // MP 无 map end 标记：只有 ack 推进。
        EncodeAction::WriteMapEnd => Some((ActionWriter::Noop, EncodeAck::MapEnd)),
        EncodeAction::WriteEntryBegin { kind, value } => {
            if !map_key_supported_(kind) {
                return Err(unsupported_map_key_());
            }
            Some((
                ActionWriter::Leaf(LeafEncoder::new_(value)),
                EncodeAck::EntryBegin,
            ))
        }
        EncodeAction::WriteEntryBeginOneOf { keys, kind, value } => {
            // `kind` 必须是声明集合里的候选；越界说明 generator 语义错误，
            // 与「kind 本身不能作 key」一样在写出前报错。
            if !keys.contains(kind) || !map_key_supported_(kind) {
                return Err(unsupported_map_key_());
            }
            Some((
                ActionWriter::Leaf(LeafEncoder::new_(value)),
                EncodeAck::EntryBegin,
            ))
        }
        EncodeAction::WriteEntryEnd => Some((ActionWriter::Noop, EncodeAck::EntryEnd)),
        EncodeAction::WriteEntry {
            key_kind,
            key,
            value,
            ..
        } => {
            if !map_key_supported_(key_kind) {
                return Err(unsupported_map_key_());
            }
            let head = FieldHead::Leaf(LeafEncoder::new_(key));
            Some((
                ActionWriter::Field(FieldWriter::new_(head, value)),
                EncodeAck::Entry,
            ))
        }
        EncodeAction::WriteVariantTag { tag, width, name } => {
            // 「标识」维度由生效表示决定：固定宽度 tag / MP str 名 / 最小编码
            // 整数索引。`Auto` 已在 `WriteEnumHead` 处报错，不会到达这里。
            let writer = match config_.enum_repr.identity {
                MpEnumIdentity::Tagged | MpEnumIdentity::Auto => {
                    let (bytes, len) = tag_bytes_(tag, width);
                    ActionWriter::Bytes(BytesWriter::new_(bytes, len))
                }
                // 复用 MapName 字段名的 MP str writer；名字来自动作的
                // `name: &'static str`（可 coerce 到窗口借用的 `'v`）。
                MpEnumIdentity::Name => ActionWriter::Head(FieldHead::Name(StrEncoder::new(name))),
                // 复用叶子整数编码的最小表示（fixint/uint8/16/32/64 选择）。
                MpEnumIdentity::IndexMin => {
                    ActionWriter::Leaf(LeafEncoder::new_(EncodeValue::U32(tag)))
                }
            };
            Some((writer, EncodeAck::VariantTag))
        }
        EncodeAction::WriteEnumHead { has_payload } => {
            // `Auto` 只允许解码：编码侧必须显式选择具体维度，禁止静默退化。
            let repr = config_.enum_repr;
            if matches!(repr.wrap, MpEnumWrap::Auto)
                || matches!(repr.identity, MpEnumIdentity::Auto)
            {
                return Err(MpEncodeError::new_(
                    crate::MpEncodeKind::UnsupportedEnumAuto,
                    0usize,
                    0usize,
                ));
            }
            // 包裹维度：unit variant 允许用 `unit = Bare` 脱出包裹（rmp-serde
            // 的 `"V"` 形状）；其余情况按配置的 wrap 写头。
            let wrap = if !has_payload && repr.unit == MpUnitPayload::Bare {
                MpEnumWrap::Bare
            } else {
                match repr.wrap {
                    MpEnumWrap::Map1 => MpEnumWrap::Map1,
                    MpEnumWrap::Bare => MpEnumWrap::Bare,
                    MpEnumWrap::Array2 | MpEnumWrap::Auto => MpEnumWrap::Array2,
                }
            };
            // unit variant：随后 derive 会发 `WriteValue { Unit, Null }`，
            // 该动作按 unit 维度改写（nil / [] / {} / 无字节）。
            state_.enum_unit_ = if has_payload { None } else { Some(repr.unit) };
            let writer = match wrap {
                MpEnumWrap::Array2 => {
                    let (bytes, len) = array_header_(2usize);
                    ActionWriter::Bytes(BytesWriter::new_(bytes, len))
                }
                MpEnumWrap::Map1 => {
                    let (bytes, len) = map_header_(1usize);
                    ActionWriter::Bytes(BytesWriter::new_(bytes, len))
                }
                MpEnumWrap::Bare | MpEnumWrap::Auto => ActionWriter::Noop,
            };
            Some((writer, EncodeAck::EnumHead))
        }
        EncodeAction::WriteEnumEnd => {
            state_.enum_unit_ = None;
            Some((ActionWriter::Noop, EncodeAck::EnumEnd))
        }
        EncodeAction::WriteFieldBegin { field, key_width } => {
            let head = make_field_head_(config_.layout, field, key_width);
            Some((ActionWriter::Head(head), EncodeAck::FieldBegin))
        }
        EncodeAction::WriteFieldEnd => Some((ActionWriter::Noop, EncodeAck::FieldEnd)),
        EncodeAction::WriteField {
            field,
            key_width,
            value,
            ..
        } => {
            let head = make_field_head_(config_.layout, field, key_width);
            Some((
                ActionWriter::Field(FieldWriter::new_(head, value)),
                EncodeAck::Field,
            ))
        }
        EncodeAction::WriteValue { value, .. } => {
            // enum unit variant 的 payload：按 unit 维度写 nil / [] / {} / 无字节。
            if let Some(unit) = state_.enum_unit_.take() {
                let writer = match unit {
                    MpUnitPayload::Null => ActionWriter::Leaf(LeafEncoder::new_(value)),
                    MpUnitPayload::EmptyArray => {
                        let (bytes, len) = array_header_(0usize);
                        ActionWriter::Bytes(BytesWriter::new_(bytes, len))
                    }
                    MpUnitPayload::EmptyMap => {
                        let (bytes, len) = map_header_(0usize);
                        ActionWriter::Bytes(BytesWriter::new_(bytes, len))
                    }
                    MpUnitPayload::Bare => ActionWriter::Noop,
                };
                return Ok(Some((writer, EncodeAck::Value)));
            }
            Some((
                ActionWriter::Leaf(LeafEncoder::new_(value)),
                EncodeAck::Value,
            ))
        }
        EncodeAction::Fail(error) => {
            // generator 侧错误（适配器转换/校验/不支持）：转换成消息层编码错误，
            // 由产品机按当前已写出量补齐偏移并透传 `TrMessageError` 附件。
            return Err(MpEncodeError::new_(
                crate::MpEncodeKind::Message(error),
                0usize,
                0usize,
            ));
        }
        EncodeAction::Done => None,
    };
    Ok(mapped)
}

/// MP 消息层编码状态：活跃 writer 与累计写出量。
///
/// # Examples
///
/// ```
/// use mp_denco::message::MpEncodeState;
///
/// let state = MpEncodeState::new();
/// let default_state = MpEncodeState::default();
/// // 两者都是空状态，可直接交给 `MpMessageEncoder::new` 使用。
/// let _ = (state, default_state);
/// ```
pub struct MpEncodeState<'v> {
    active_: Option<(ActionWriter<'v>, EncodeAck)>,
    total_: usize,
    /// 当前 enum variant 的 unit payload 策略（`Some` 表示下一个
    /// `WriteValue { Unit, .. }` 是该 variant 的 payload）。
    enum_unit_: Option<MpUnitPayload>,
}

impl<'v> MpEncodeState<'v> {
    /// 创建一个空的编码状态。
    pub fn new() -> Self {
        MpEncodeState {
            active_: None,
            total_: 0usize,
            enum_unit_: None,
        }
    }
}

impl Default for MpEncodeState<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// 泛型化的 MP 编码产品机：generator 引用 + token 层状态 + 格式配置引用。
///
/// 产品机是唯一知道窗口与累计写出量的层；`G` 只产生语义动作并接收 ack。
pub struct MpMessageEncoder<'a, 'v, G: TrMessageEncoder<'v>> {
    generator_: &'a mut G,
    state_: &'a mut MpEncodeState<'v>,
    config_: &'a MpFormatConfig,
}

impl<'a, 'v, G: TrMessageEncoder<'v>> MpMessageEncoder<'a, 'v, G> {
    /// 用 generator、编码状态与 MP 格式配置构造产品机。
    ///
    /// `config.layout` 决定 struct 头与字段 key 的写法，`config.enum_repr`
    /// （[`MpEnumRepr`](crate::message::MpEnumRepr)）决定 enum 的包裹/标识/unit 三维写法。
    pub fn new(
        generator: &'a mut G,
        state: &'a mut MpEncodeState<'v>,
        config: &'a MpFormatConfig,
    ) -> Self {
        MpMessageEncoder {
            generator_: generator,
            state_: state,
            config_: config,
        }
    }
}

impl<'v, G: TrMessageEncoder<'v>> TrEncodeMachine for MpMessageEncoder<'_, 'v, G> {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let generator_ = &mut *self.generator_;
        let state_ = &mut *self.state_;
        let config_ = self.config_;
        let mut written = 0usize;
        loop {
            if state_.active_.is_some() {
                let status = match state_.active_.as_mut() {
                    Some((writer, _)) => writer.feed_(&mut tx[written..]),
                    None => continue,
                };
                match status {
                    Ok(EncodeTokenStatus::Progress {
                        written_: token_written,
                        needed_: needed,
                    }) => {
                        written += token_written;
                        state_.total_ += written;
                        return Ok(EncodeMachineStatus::Progress { written, needed });
                    }
                    Ok(EncodeTokenStatus::Done {
                        written_: token_written,
                    }) => {
                        written += token_written;
                        let Some((_, ack)) = state_.active_.take() else {
                            continue;
                        };
                        generator_.ack(ack);
                        continue;
                    }
                    Err(error) => {
                        let absolute_written = written + error.written();
                        return Err(MpEncodeError::new_(
                            error.kind(),
                            absolute_written,
                            state_.total_ + absolute_written,
                        ));
                    }
                }
            }
            let mapped = match make_writer_(state_, config_, generator_.next()) {
                Ok(mapped) => mapped,
                Err(error) => return Err(error.rebase_(written, state_.total_ + written)),
            };
            let Some((writer, ack)) = mapped else {
                state_.total_ += written;
                return Ok(EncodeMachineStatus::Success {
                    written,
                    sum: state_.total_,
                });
            };
            state_.active_ = Some((writer, ack));
        }
    }
}
