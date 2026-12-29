//! MP 复合层解码产品机：把 MP token 层与 `abs_denco::message::TrMessageDecoder`
//! 组装起来。
//!
//! 产品机是唯一知道窗口与累计偏移的层：它把 MP 字节解析成语义 token 喂给
//! parser，把 parser 返回的 [`DecodeAction`] 翻译成下一次 token 读取，并在错误处
//! 附加绝对偏移。parser 只看到 [`TokenEvent`]，事件里的 `ValueRef` 借用本模块
//! 的 scratch 槽，只在本次 `on_event` 内有效。
//!
//! 叶子值由私有模块 `leaf_.rs` 的跨 feed codec 解码（P1 全标量集合 + 目标类型
//! 范围检查），产品机只负责按 `TokenKind` 分派与发射 `Value` 事件。
//!
//! struct 布局由 [`MpFormatConfig`] 选择：`MapTag`/`MapName` 读 map 头并分别按
//! 固定宽度 tag / MP str 读字段 key，`Array` 读 array 头并按位置发
//! `FieldKey::Index`；`OptionRepr::Null` 时 `NeedValue` 位置的 `0xc0` 直接发
//! `ValueRef::Null`。
//!
//! enum 由 [`MpFormatConfig::enum_repr`]（[`MpEnumRepr`](crate::message::MpEnumRepr)）的三维正交配置驱动：
//!
//! * 包裹 [`MpEnumWrap`]：`NeedEnumHead` 按固定形状读对应头并校验 count
//!   （`Array2`=2 / `Map1`=1）；`Auto` 按首字节探测 array/map/str/int。
//! * 标识 [`MpEnumIdentity`]：`Tagged` 读固定宽度整数并发
//!   `TokenEvent::VariantTag`；`Name` 读 MP `str` 并发 `TokenEvent::VariantName`
//!   （与 JSON 同构）；`IndexMin` 读任意宽度整数（u32 范围检查）并发
//!   `TokenEvent::VariantTag`；`Auto` 按标识首字节选择 str/整数。
//! * unit payload [`MpUnitPayload`]：该轴**只影响编码**。解码时 Wrapped 形状
//!   （`Array2` / `Map1`）的 unit payload 只校验「空形状协议」：接受 `nil`
//!   （`0xc0`）、空 array 头（`0x90`）、空 map 头（`0x80`），三者与 pin 的
//!   `unit` 取值无关；非空数组 / 非空 map 报 `Token(InvalidTag)`。`Bare`
//!   包裹的 unit variant 由 token 层直接合成 `Value { Unit, Null }`、不消费
//!   字节；payload 类型为 unit 的 variant 也能从裸标识合成 payload。JSON
//!   产品机与此**不对称**：JSON unit 只接受 `null`。
//!
//! 被 pin 排除的表示（例如 `wrap=Array2` 却读到 map 头、`identity=Name` 却读到
//! 整数标识）报 `Token(InvalidTag)`；`Auto` 是宽容超集，unit 形状不做严格排除。
//! `NeedEnumEnd` 按包裹形状结账（array/map 计数校验；裸标识无长度校验）。
//!
//! [`DecodeAction::SkipValue`]（未知字段 / 重复字段策略）由本模块的跨 feed
//! `SkipState` 实现：跳过恰好一个完整 MP 值（含嵌套数组/map/ext），完成后把动作
//! 回到 `NeedFieldOrEnd`。注意 `wrap = Bare` 的 payload variant 在 wire 上是
//! 「标识 + payload」两个 MP 值：父 struct 用 `unknown = Skip` 或
//! `duplicate = First/Last` 跳过这类字段值时只会跳掉标识，随后错位报
//! `Token(InvalidTag)`；`unit = Bare`（只写标识一个值）不受影响。
//!
//! # 动态动作（`NeedAny*`）与 `SourceSpan`
//!
//! 手写动态状态机（`Value` / `Recording` / 回溯适配器）使用以下动作；typed
//! parser 不会构造它们（协议支持无条件存在，不依赖 `dynamic` feature）：
//!
//! * [`DecodeAction::NeedAny`]：按首字节读取任意标量 / 显式 null / array / map；
//!   标量发 concrete [`TokenKind`]（整数按 wire tag 宽度），nil 发
//!   [`TokenEvent::Null`]，array/map 发 [`TokenEvent::SeqBegin`] /
//!   [`TokenEvent::MapBegin`]（不是 `StructBegin`，与 `MpStructLayout` 无关）；
//! * [`DecodeAction::NeedAnyElemOrEnd`]：动态序列的元素或结束，复用 `Seq` 帧计数；
//! * [`DecodeAction::NeedAnyEntryOrEnd`]：动态 map 的 entry 或结束；key 接受任意
//!   标量（String / 整数 / bool / float / bin / nil），复合 key 报
//!   [`MpMessageDecodeKind::UnsupportedMapKey`]；
//! * 只有动态动作路径发 [`TokenEvent::SourceSpan`]（绝对累计输入字节偏移）：
//!   标量 / nil 在值事件前发 `[start, end)`；容器 begin 前发 `{start, start}`；
//!   容器结束事件（`SeqEnd` / `MapEnd`）前发 `{end_offset, end_offset}`。MP
//!   没有容器结束字节，`end_offset` 是最后一个元素 / entry 之后的累计偏移（空
//!   容器是头之后偏移）；跨 feed 与 1 字节窗口下偏移保持正确。
//!
//! 动态帧（`NeedAny` 创建的 `Seq` / `Map`）与 typed 帧共用容器栈，以 `dynamic_`
//! 区分：只有动态帧在结束前发 `SourceSpan`，typed 帧的 `SeqEnd` / `StructEnd` /
//! `MapEnd` / `EnumEnd` 不发。`Vec<Value>` 这类「typed Seq 帧 + 动态元素子机」
//! 混用时，外层 typed Seq 帧按既有约定在「叶完成或容器开始」时计入元素；元素
//! 子机在最后一个元素后再次返回 `NeedAny`（下一个元素子机的 `start()`）时，
//! 产品机按 typed Seq 帧 `entries == count` 合成 `SeqEnd`。

use alloc::{alloc::Global, vec::Vec};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    message::{
        DecodeAction, ElemKind, EnumWrap, FieldKey, OptionRepr, TagWidth, TokenEvent, TokenKind,
        TokenKindMask, TrMessageDecoder, TrMessageError, ValueRef,
    },
};
use abs_str::String;

use crate::{MpDecodeError, MpDecodeKind, de::StrDecoder};

use super::{
    config_::{MpEnumIdentity, MpEnumWrap, MpFormatConfig, MpStructLayout, MpUnitPayload},
    error_::{MpMessageDecodeError, MpMessageDecodeKind},
    leaf_::{LeafDecoder, LeafOutput},
    one_of_::{IntFamily, IntProbe, OneOfPlan, plan_, resolve_int_},
};

/// 容器头解码结果。
enum HeaderStatus {
    Progress { read_: usize, needed_: usize },
    Done { read_: usize, count_: usize },
}

/// 容器头种类：struct 用 map 头，seq/array 用 array 头。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerKind {
    Array,
    Map,
}

/// 跨 feed 的容器头解码器。
///
/// MP 的 `map16/32`、`array16/32` 头是多字节的；1 字节窗口下必须把「已读 tag、
/// 已读长度前缀」保存在状态里，不能每次 `feed` 重新开始。
struct ContainerHeaderDec {
    kind_: ContainerKind,
    /// 0 = 等 tag；2/4 = 等对应宽度的长度字节。
    stage_: u8,
    pos_: usize,
    buf_: [u8; 4usize],
}

impl ContainerHeaderDec {
    fn new_(kind: ContainerKind) -> Self {
        ContainerHeaderDec {
            kind_: kind,
            stage_: 0u8,
            pos_: 0usize,
            buf_: [0u8; 4usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<HeaderStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            if self.stage_ == 0u8 {
                let Some(&tag) = rx.get(read) else {
                    return Ok(HeaderStatus::Progress {
                        read_: read,
                        needed_: 1usize,
                    });
                };
                read += 1usize;
                match (self.kind_, tag) {
                    (ContainerKind::Array, 0x90u8..=0x9fu8) => {
                        return Ok(HeaderStatus::Done {
                            read_: read,
                            count_: (tag & 0x0fu8) as usize,
                        });
                    }
                    (ContainerKind::Map, 0x80u8..=0x8fu8) => {
                        return Ok(HeaderStatus::Done {
                            read_: read,
                            count_: (tag & 0x0fu8) as usize,
                        });
                    }
                    (ContainerKind::Array, 0xdcu8) | (ContainerKind::Map, 0xdeu8) => {
                        self.stage_ = 2u8;
                    }
                    (ContainerKind::Array, 0xddu8) | (ContainerKind::Map, 0xdfu8) => {
                        self.stage_ = 4u8;
                    }
                    _ => {
                        return Err(MpDecodeError::new_(
                            MpDecodeKind::InvalidTag,
                            read - 1usize,
                            0usize,
                        ));
                    }
                }
            } else {
                let width = self.stage_ as usize;
                while read < rx.len() && self.pos_ < width {
                    self.buf_[self.pos_] = rx[read];
                    self.pos_ += 1usize;
                    read += 1usize;
                }
                if self.pos_ < width {
                    return Ok(HeaderStatus::Progress {
                        read_: read,
                        needed_: width - self.pos_,
                    });
                }
                let count = if width == 2usize {
                    u16::from_be_bytes([self.buf_[0], self.buf_[1]]) as usize
                } else {
                    u32::from_be_bytes(self.buf_) as usize
                };
                return Ok(HeaderStatus::Done {
                    read_: read,
                    count_: count,
                });
            }
        }
    }
}

/// tag 解码结果。
enum TagStatus {
    Progress { read_: usize, needed_: usize },
    Done { read_: usize, tag_: u32 },
}

/// 跨 feed 的固定宽度 tag 解码器（u16 `0xcd`+2B / u32 `0xce`+4B）。
struct TagDec {
    width_: TagWidth,
    marker_done_: bool,
    pos_: usize,
    buf_: [u8; 4usize],
}

impl TagDec {
    fn new_(width: TagWidth) -> Self {
        TagDec {
            width_: width,
            marker_done_: false,
            pos_: 0usize,
            buf_: [0u8; 4usize],
        }
    }

    fn feed_(&mut self, rx: &[u8]) -> Result<TagStatus, MpDecodeError> {
        let mut read = 0usize;
        let expected = match self.width_ {
            TagWidth::U16 => 0xcdu8,
            TagWidth::U32 => 0xceu8,
        };
        if !self.marker_done_ {
            let Some(&marker) = rx.first() else {
                return Ok(TagStatus::Progress {
                    read_: 0usize,
                    needed_: 1usize,
                });
            };
            if marker != expected {
                return Err(MpDecodeError::new_(
                    MpDecodeKind::InvalidTag,
                    0usize,
                    0usize,
                ));
            }
            self.marker_done_ = true;
            read = 1usize;
        }
        let width = self.width_.bytes();
        while read < rx.len() && self.pos_ < width {
            self.buf_[self.pos_] = rx[read];
            self.pos_ += 1usize;
            read += 1usize;
        }
        if self.pos_ < width {
            return Ok(TagStatus::Progress {
                read_: read,
                needed_: width - self.pos_,
            });
        }
        let tag = if width == 2usize {
            u16::from_be_bytes([self.buf_[0], self.buf_[1]]) as u32
        } else {
            u32::from_be_bytes(self.buf_)
        };
        Ok(TagStatus::Done {
            read_: read,
            tag_: tag,
        })
    }
}

/// 容器帧：记录声明的数量与已收条目数。
enum ContainerFrame {
    Seq {
        count_: usize,
        entries_: usize,
        /// 是否由动态动作（`NeedAny`）创建；只有动态帧在结束前发 `SourceSpan`。
        dynamic_: bool,
    },
    Struct {
        count_: usize,
        entries_: usize,
        layout_: MpStructLayout,
        key_width_: TagWidth,
    },
    /// 自由 map：`entries_` 在 entry 的 value 完成后才 +1（`pending_` 标记
    /// 「key 已发、value 正在读」），因此 MapEnd 判定不会提前。
    Map {
        count_: usize,
        entries_: usize,
        pending_: bool,
        /// 是否由动态动作（`NeedAny`）创建；只有动态帧在结束前发 `SourceSpan`。
        dynamic_: bool,
    },
    /// enum union 帧：吸收 variant 标识与 payload 的元素计数，`NeedEnumEnd`
    /// 时按 `expected_` 结账。
    ///
    /// `expected_ = None` 表示裸标识（[`EnumWrap::Bare`]）形状：payload 是否
    /// 存在由 parser 的 payload 动作决定，没有可校验的长度头。
    Enum {
        wrap_: EnumWrap,
        expected_: Option<usize>,
        entries_: usize,
    },
}

/// 首字节是否是 MP array 头（fixarray / array16 / array32）。
fn is_array_marker_(tag: u8) -> bool {
    matches!(tag, 0x90u8..=0x9fu8 | 0xdcu8 | 0xddu8)
}

/// 首字节是否是 MP map 头（fixmap / map16 / map32）。
fn is_map_marker_(tag: u8) -> bool {
    matches!(tag, 0x80u8..=0x8fu8 | 0xdeu8 | 0xdfu8)
}

/// 首字节是否是 MP str 头（fixstr / str8 / str16 / str32）。
fn is_str_marker_(tag: u8) -> bool {
    matches!(tag, 0xa0u8..=0xbfu8 | 0xd9u8 | 0xdau8 | 0xdbu8)
}

/// 首字节是否是 MP 非负整数头（fixint / uint8/16/32/64；不含负整数）。
fn is_uint_marker_(tag: u8) -> bool {
    matches!(tag, 0x00u8..=0x7fu8 | 0xccu8..=0xcfu8)
}

/// 动态动作下 MP 标量 tag → concrete [`TokenKind`]。
///
/// nil（`0xc0`）不在本表内：`NeedAny` 对它发 [`TokenEvent::Null`]，
/// `NeedAnyEntryOrEnd` 的 key 位置发 `Value { kind: Unit, value: Null }`。整数按
/// wire tag 的宽度给出 concrete kind（fixint/uint8 → `U8`、uint16 → `U16` …，
/// negative fixint/int8 → `I8` …）；float32/64 → `F32`/`F64`；str → `String`；
/// bin → `Bytes`；bool → `Bool`。
///
/// ext（`0xd4`..`0xd8`、`0xc7`..`0xc9`）与永不合法的 `0xc1` 返回 `None`：v0.3
/// 的 JSON/MP wire 没有原生扩展，动态产品机按非法 tag 报 `Token(InvalidTag)`。
fn any_scalar_kind_(tag: u8) -> Option<TokenKind> {
    let kind = match tag {
        0x00u8..=0x7fu8 | 0xccu8 => TokenKind::U8,
        0xcdu8 => TokenKind::U16,
        0xceu8 => TokenKind::U32,
        0xcfu8 => TokenKind::U64,
        0xe0u8..=0xffu8 | 0xd0u8 => TokenKind::I8,
        0xd1u8 => TokenKind::I16,
        0xd2u8 => TokenKind::I32,
        0xd3u8 => TokenKind::I64,
        0xcau8 => TokenKind::F32,
        0xcbu8 => TokenKind::F64,
        0xc2u8 | 0xc3u8 => TokenKind::Bool,
        0xa0u8..=0xbfu8 | 0xd9u8 | 0xdau8 | 0xdbu8 => TokenKind::String,
        0xc4u8..=0xc6u8 => TokenKind::Bytes,
        _ => return None,
    };
    Some(kind)
}

/// 当前 enum 帧（栈顶）的包裹形状。
fn enum_wrap_top_(state_: &MpDecodeState) -> Option<EnumWrap> {
    match state_.stack_.last() {
        Some(ContainerFrame::Enum { wrap_, .. }) => Some(*wrap_),
        _ => None,
    }
}

/// 叶子值落槽位置：让 `ValueRef::String/Bytes` 借用产品机自有的 scratch。
enum ScratchValue {
    Empty,
    Str(String<Global>),
    Bytes(Vec<u8>),
}

/// 活跃 MP str 名的语义目标。
///
/// 名字解码器（[`StrDecoder`]）同时服务 `MapName` 字段名与 `NameArray` variant
/// 名：两者完成后的 wire 位置不同（字段 key 计入 struct 帧、variant 名计入
/// union 序列元素），`TokenEvent` 也不同（`FieldKey::Name` vs `VariantName`），
/// 因此必须用显式目标区分，不能串用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameTarget {
    /// `MapName` 布局的字段名：完成时计入 struct 帧并 `consume_key_`。
    Field,
    /// `NameArray` variant 表示的名字：完成时计入 union 序列元素并
    /// `consume_element_`。
    Variant,
}

/// `SkipValue` 的推进结果（`read_` 相对本次 `feed`）。
enum SkipStatus {
    Progress { read_: usize, needed_: usize },
    Done { read_: usize },
}

/// 长度前缀的语义（决定读完长度后进入 payload 还是子值计数）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipLengthKind {
    Str,
    Bin,
    Array,
    Map,
    Ext,
}

/// `SkipValue` 状态机阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipStage {
    /// 读下一个值的 tag。
    Tag,
    /// 读长度前缀（`width_` ∈ {1,2,4} 字节大端）。
    Length {
        width_: u8,
        pos_: usize,
        buf_: [u8; 4usize],
        kind_: SkipLengthKind,
    },
    /// ext：先读 1 字节类型，再读 `remaining_` 字节数据。
    ExtType { remaining_: usize },
    /// 读 `remaining_` 字节 payload。
    Payload { remaining_: usize },
}

/// `SkipValue` 的跨 feed 跳过状态机。
///
/// 嵌套用「展平后的剩余值计数」表达：读到容器头时，把自己的 1 个计数换成其
/// 子值计数（array 为 `count`、map 为 `2*count`），因此不需要递归、也不需要
/// 额外栈；`pending_` 归零即被跳过的值结束。长度前缀、payload 剩余字节与嵌套
/// 计数都在状态里，所以 1 字节窗口下可以安全跨 `feed`。
struct SkipState {
    stage_: SkipStage,
    pending_: usize,
}

impl SkipState {
    fn new_() -> Self {
        SkipState {
            stage_: SkipStage::Tag,
            pending_: 1usize,
        }
    }

    /// 跳过恰好一个完整 MP 值。
    fn feed_(&mut self, rx: &[u8]) -> Result<SkipStatus, MpDecodeError> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                SkipStage::Tag => {
                    let Some(&tag) = rx.get(read) else {
                        return Ok(SkipStatus::Progress {
                            read_: read,
                            needed_: 1usize,
                        });
                    };
                    read += 1usize;
                    match tag {
                        // positive/negative fixint、nil、bool：无 payload。
                        0x00u8..=0x7fu8 | 0xe0u8..=0xffu8 | 0xc0u8 | 0xc2u8 | 0xc3u8 => {
                            if self.complete_value_() {
                                return Ok(SkipStatus::Done { read_: read });
                            }
                        }
                        // uint8/16/32/64、int8/16/32/64、float32/64。
                        0xccu8 => self.stage_ = SkipStage::Payload { remaining_: 1usize },
                        0xcdu8 => self.stage_ = SkipStage::Payload { remaining_: 2usize },
                        0xceu8 => self.stage_ = SkipStage::Payload { remaining_: 4usize },
                        0xcfu8 => self.stage_ = SkipStage::Payload { remaining_: 8usize },
                        0xd0u8 => self.stage_ = SkipStage::Payload { remaining_: 1usize },
                        0xd1u8 => self.stage_ = SkipStage::Payload { remaining_: 2usize },
                        0xd2u8 => self.stage_ = SkipStage::Payload { remaining_: 4usize },
                        0xd3u8 => self.stage_ = SkipStage::Payload { remaining_: 8usize },
                        0xcau8 => self.stage_ = SkipStage::Payload { remaining_: 4usize },
                        0xcbu8 => self.stage_ = SkipStage::Payload { remaining_: 8usize },
                        // fixstr / str8/16/32 / bin8/16/32。
                        0xa0u8..=0xbfu8 => {
                            self.stage_ = SkipStage::Payload {
                                remaining_: (tag & 0x1fu8) as usize,
                            };
                        }
                        0xd9u8 => self.stage_ = SkipStage::length_(1u8, SkipLengthKind::Str),
                        0xdau8 => self.stage_ = SkipStage::length_(2u8, SkipLengthKind::Str),
                        0xdbu8 => self.stage_ = SkipStage::length_(4u8, SkipLengthKind::Str),
                        0xc4u8 => self.stage_ = SkipStage::length_(1u8, SkipLengthKind::Bin),
                        0xc5u8 => self.stage_ = SkipStage::length_(2u8, SkipLengthKind::Bin),
                        0xc6u8 => self.stage_ = SkipStage::length_(4u8, SkipLengthKind::Bin),
                        // fixarray / array16/32。
                        0x90u8..=0x9fu8 => {
                            let count = (tag & 0x0fu8) as usize;
                            if self.enter_container_(count, read)? {
                                return Ok(SkipStatus::Done { read_: read });
                            }
                        }
                        0xdcu8 => self.stage_ = SkipStage::length_(2u8, SkipLengthKind::Array),
                        0xddu8 => self.stage_ = SkipStage::length_(4u8, SkipLengthKind::Array),
                        // fixmap / map16/32（每个 entry 是 key+value 两个值）。
                        0x80u8..=0x8fu8 => {
                            let child_values = ((tag & 0x0fu8) as usize) * 2usize;
                            if self.enter_container_(child_values, read)? {
                                return Ok(SkipStatus::Done { read_: read });
                            }
                        }
                        0xdeu8 => self.stage_ = SkipStage::length_(2u8, SkipLengthKind::Map),
                        0xdfu8 => self.stage_ = SkipStage::length_(4u8, SkipLengthKind::Map),
                        // fixext1/2/4/8/16（类型字节 + 固定 payload）。
                        0xd4u8 => self.stage_ = SkipStage::ExtType { remaining_: 1usize },
                        0xd5u8 => self.stage_ = SkipStage::ExtType { remaining_: 2usize },
                        0xd6u8 => self.stage_ = SkipStage::ExtType { remaining_: 4usize },
                        0xd7u8 => self.stage_ = SkipStage::ExtType { remaining_: 8usize },
                        0xd8u8 => {
                            self.stage_ = SkipStage::ExtType {
                                remaining_: 16usize,
                            }
                        }
                        // ext8/16/32（长度前缀 + 类型字节 + payload）。
                        0xc7u8 => self.stage_ = SkipStage::length_(1u8, SkipLengthKind::Ext),
                        0xc8u8 => self.stage_ = SkipStage::length_(2u8, SkipLengthKind::Ext),
                        0xc9u8 => self.stage_ = SkipStage::length_(4u8, SkipLengthKind::Ext),
                        // 0xc1 与其余未识别 tag：明确报错，不静默跳过。
                        // 偏移按「消费该非法 tag 之前」计算，与容器头/tag 解码器
                        // 的 InvalidTag 定位保持一致（指向非法字节本身）。
                        _ => {
                            return Err(MpDecodeError::new_(
                                MpDecodeKind::InvalidTag,
                                read - 1usize,
                                0usize,
                            ));
                        }
                    }
                }
                SkipStage::Length {
                    width_,
                    pos_,
                    buf_,
                    kind_,
                } => {
                    let width = width_ as usize;
                    let mut pos = pos_;
                    let mut buf = buf_;
                    while pos < width && read < rx.len() {
                        buf[pos] = rx[read];
                        pos += 1usize;
                        read += 1usize;
                    }
                    if pos < width {
                        self.stage_ = SkipStage::Length {
                            width_,
                            pos_,
                            buf_,
                            kind_,
                        };
                        return Ok(SkipStatus::Progress {
                            read_: read,
                            needed_: width - pos,
                        });
                    }
                    let len = match width {
                        1usize => buf[0] as usize,
                        2usize => u16::from_be_bytes([buf[0], buf[1]]) as usize,
                        _ => u32::from_be_bytes(buf) as usize,
                    };
                    match kind_ {
                        SkipLengthKind::Str | SkipLengthKind::Bin => {
                            self.stage_ = SkipStage::Payload { remaining_: len };
                        }
                        SkipLengthKind::Ext => {
                            self.stage_ = SkipStage::ExtType { remaining_: len };
                        }
                        SkipLengthKind::Array => {
                            if self.enter_container_(len, read)? {
                                return Ok(SkipStatus::Done { read_: read });
                            }
                        }
                        SkipLengthKind::Map => {
                            let Some(child_values) = len.checked_mul(2usize) else {
                                return Err(MpDecodeError::new_(
                                    MpDecodeKind::LengthOverflow,
                                    read,
                                    0usize,
                                ));
                            };
                            if self.enter_container_(child_values, read)? {
                                return Ok(SkipStatus::Done { read_: read });
                            }
                        }
                    }
                }
                SkipStage::ExtType { remaining_ } => {
                    if rx.get(read).is_none() {
                        return Ok(SkipStatus::Progress {
                            read_: read,
                            needed_: 1usize,
                        });
                    }
                    read += 1usize;
                    self.stage_ = SkipStage::Payload { remaining_ };
                }
                SkipStage::Payload { remaining_ } => {
                    if remaining_ == 0usize {
                        self.stage_ = SkipStage::Tag;
                        if self.complete_value_() {
                            return Ok(SkipStatus::Done { read_: read });
                        }
                        continue;
                    }
                    let available = rx.len() - read;
                    let take = remaining_.min(available);
                    read += take;
                    let remaining = remaining_ - take;
                    if remaining == 0usize {
                        self.stage_ = SkipStage::Tag;
                        if self.complete_value_() {
                            return Ok(SkipStatus::Done { read_: read });
                        }
                    } else {
                        self.stage_ = SkipStage::Payload {
                            remaining_: remaining,
                        };
                        return Ok(SkipStatus::Progress {
                            read_: read,
                            needed_: remaining,
                        });
                    }
                }
            }
        }
    }

    /// 完成一个叶子/字符串值；返回被跳过值是否整体结束。
    fn complete_value_(&mut self) -> bool {
        if self.pending_ > 0usize {
            self.pending_ -= 1usize;
        }
        self.pending_ == 0usize
    }

    /// 进入容器：把容器自身计数换成子值计数；返回被跳过值是否整体结束。
    fn enter_container_(
        &mut self,
        child_values: usize,
        read: usize,
    ) -> Result<bool, MpDecodeError> {
        if self.pending_ > 0usize {
            self.pending_ -= 1usize;
        }
        let Some(next) = self.pending_.checked_add(child_values) else {
            return Err(MpDecodeError::new_(
                MpDecodeKind::LengthOverflow,
                read,
                0usize,
            ));
        };
        self.pending_ = next;
        self.stage_ = SkipStage::Tag;
        Ok(self.pending_ == 0usize)
    }
}

impl SkipStage {
    /// 构造长度前缀阶段。
    fn length_(width: u8, kind: SkipLengthKind) -> Self {
        SkipStage::Length {
            width_: width,
            pos_: 0usize,
            buf_: [0u8; 4usize],
            kind_: kind,
        }
    }
}

/// MP 消息层解码状态：容器栈、跨 feed 的 token 解码器、scratch 与累计偏移。
///
/// 该类型只保存 token 层状态，不感知用户类型；一个状态实例可配合一个 parser
/// 使用（`MpMessageDecoder::new`）。
///
/// # Examples
///
/// ```
/// use mp_denco::message::MpDecodeState;
///
/// let state = MpDecodeState::new();
/// let default_state = MpDecodeState::default();
/// // 两者都是空状态，可直接交给 `MpMessageDecoder::new` 使用。
/// let _ = (state, default_state);
/// ```
pub struct MpDecodeState {
    stack_: Vec<ContainerFrame>,
    /// 未读完的多字节容器头（map16/32、array16/32）。
    active_header_: Option<ContainerHeaderDec>,
    /// 未读完的固定宽度 tag。
    active_tag_: Option<TagDec>,
    /// 当前 tag 是字段 key（true）还是 variant tag（false）。
    tag_is_field_: bool,
    /// 活跃叶子解码器。
    active_value_: Option<LeafDecoder>,
    /// 活跃叶子是 OneOf 整数族的宽探测：完成时按该 mask 做值收敛。
    active_one_of_: Option<TokenKindMask>,
    /// 活跃叶子是否是自由 map 的 key（完成时记 pending，而不是计入父序列）。
    active_value_is_key_: bool,
    /// 动态动作（`NeedAny` / `NeedAnyEntryOrEnd`）正在启动/解码的值的起始累计
    /// 输入偏移；在值事件（`Value` / `Null`）前借此发 `SourceSpan`。
    ///
    /// 容器头跨 feed 时也用它保存容器起始偏移（`end == start`）。typed 路径
    /// 始终为 `None`，因此 typed 动作不会发 `SourceSpan`。
    dynamic_span_start_: Option<usize>,
    /// 活跃叶子是否是 `IndexMin` variant 索引（完成时发 `VariantTag`，而不是
    /// `Value`）。
    active_value_is_variant_: bool,
    /// 活跃 MP str 名解码器（`MapName` 字段名或 `NameArray` variant 名，跨 feed）。
    active_key_: Option<StrDecoder<Global>>,
    /// 活跃 MP str 名的语义目标（字段 key 还是 variant 名）。
    name_target_: NameTarget,
    /// `ValueRef` 借用的临时槽（owned 输出；只在本次 `on_event` 内借出）。
    scratch_: ScratchValue,
    /// 活跃 `SkipValue` 状态机（未知/重复字段跳过，可能跨 feed）。
    skip_: Option<SkipState>,
    /// 自解码开始累计消费的字节数。
    total_: usize,
    /// 当前动作；`None` 表示尚未取首个动作。
    action_: Option<DecodeAction>,
    /// `NeedEnumHead` 探测中：已按首字节确定包裹形状，正在等容器头（array/map
    /// 头可能跨 feed）。
    pending_enum_wrap_: Option<EnumWrap>,
}

impl MpDecodeState {
    /// 创建一个空的解码状态。
    pub fn new() -> Self {
        MpDecodeState {
            stack_: Vec::new(),
            active_header_: None,
            active_tag_: None,
            tag_is_field_: false,
            active_value_: None,
            active_one_of_: None,
            active_value_is_key_: false,
            active_value_is_variant_: false,
            dynamic_span_start_: None,
            active_key_: None,
            name_target_: NameTarget::Field,
            scratch_: ScratchValue::Empty,
            skip_: None,
            total_: 0usize,
            action_: None,
            pending_enum_wrap_: None,
        }
    }
}

impl Default for MpDecodeState {
    fn default() -> Self {
        Self::new()
    }
}

/// 泛型化的 MP 解码产品机：token 层状态 + parser 引用 + 格式配置引用。
///
/// 产品机是唯一知道窗口与累计偏移的层；`P` 只看到语义 token 与动作。成功时
/// 产品机不直接产出用户类型：调用方需在机器释放后调用 `parser.finish()` 取回
/// 输出。
pub struct MpMessageDecoder<'a, P: TrMessageDecoder> {
    parser_: &'a mut P,
    state_: &'a mut MpDecodeState,
    config_: &'a MpFormatConfig,
}

impl<'a, P: TrMessageDecoder> MpMessageDecoder<'a, P> {
    /// 用 parser、解码状态与 MP 格式配置构造产品机。
    ///
    /// 构造时会把 `parser.start()` 记入状态作为首个动作；`config.layout` 决定
    /// struct 的 wire 布局，`config.enum_repr`（[`MpEnumRepr`](crate::message::MpEnumRepr)）决定 enum 的
    /// 包裹/标识/unit 三维读法，`config.message.option_repr` 决定 `Option` 的 nil
    /// 表示。
    pub fn new(
        parser: &'a mut P,
        state: &'a mut MpDecodeState,
        config: &'a MpFormatConfig,
    ) -> Self {
        if state.action_.is_none() {
            state.action_ = Some(parser.start());
        }
        MpMessageDecoder {
            parser_: parser,
            state_: state,
            config_: config,
        }
    }
}

impl<P: TrMessageDecoder> TrDecodeMachine for MpMessageDecoder<'_, P> {
    type Error = MpMessageDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let parser_ = &mut *self.parser_;
        let state_ = &mut *self.state_;
        feed_impl_(parser_, state_, self.config_, rx)
    }
}

/// 解析器语义错误 → 消息层错误（绝对偏移 = 累计 + 本次已消费）。
fn message_error_(
    state_: &MpDecodeState,
    error: TrMessageError,
    read: usize,
) -> MpMessageDecodeError {
    MpMessageDecodeError::new(
        MpMessageDecodeKind::Message(error),
        read,
        state_.total_ + read,
    )
}

/// token 层错误 → 消息层错误（token 内 `read` 相对本次 feed 末尾做 rebase）。
fn token_error_(state_: &MpDecodeState, error: MpDecodeError, read: usize) -> MpMessageDecodeError {
    MpMessageDecodeError::new(
        MpMessageDecodeKind::Token(error.kind()),
        error.read(),
        0usize,
    )
    .rebase_(read, state_.total_ + read)
}

/// 合成一个 token 层错误（用于 nil payload 字节不合法等语法位置）。
fn synthetic_token_error_(
    state_: &MpDecodeState,
    kind: MpDecodeKind,
    read: usize,
) -> MpMessageDecodeError {
    MpMessageDecodeError::new(MpMessageDecodeKind::Token(kind), read, state_.total_ + read)
}

fn progress_(state_: &mut MpDecodeState, read: usize, needed: usize) -> DecodeMachineStatus {
    state_.total_ += read;
    DecodeMachineStatus::Progress { read, needed }
}

/// 当前位置的父容器是否按「元素」计数（序列或 enum union）。
///
/// enum 包裹内读 identifier / payload 容器头时也要计入 union 帧，因此与普通
/// 序列同样处理。
fn parent_is_seq_(state_: &MpDecodeState) -> bool {
    matches!(
        state_.stack_.last(),
        Some(ContainerFrame::Seq { .. }) | Some(ContainerFrame::Enum { .. })
    )
}

fn consume_element_(state_: &mut MpDecodeState) {
    match state_.stack_.last_mut() {
        Some(ContainerFrame::Seq { entries_, .. }) => *entries_ += 1usize,
        Some(ContainerFrame::Enum { entries_, .. }) => *entries_ += 1usize,
        _ => {}
    }
}

fn consume_key_(state_: &mut MpDecodeState) {
    if let Some(ContainerFrame::Struct { entries_, .. }) = state_.stack_.last_mut() {
        *entries_ += 1usize;
    }
}

/// 自由 map 的 key kind 是否受协议支持：只有 `String` 与整数 kind。
///
/// bool / char / float / unit / `Bytes` 作为 map key 由 token 层报
/// [`MpMessageDecodeKind::UnsupportedMapKey`]（JSON 与 MP 一致）。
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

/// key 位置允许的元素形状：单叶子，或候选全部受支持的叶子级无 tag 联合。
///
/// 容器形状（`Struct` / `Seq` / `Map` / `Enum`）在 key 位置不实现；`Unit` 位
/// 表示显式 null，map key 没有 null 表示，一并拒绝。
fn map_key_elem_supported_(key: ElemKind) -> bool {
    match key {
        ElemKind::Value(kind) => map_key_supported_(kind),
        ElemKind::ValueOneOf(kinds) => {
            !kinds.contains(TokenKind::F32)
                && !kinds.contains(TokenKind::F64)
                && !kinds.contains(TokenKind::Bool)
                && !kinds.contains(TokenKind::Char)
                && !kinds.contains(TokenKind::Unit)
                && !kinds.contains(TokenKind::Bytes)
        }
        ElemKind::Struct { .. } | ElemKind::Seq | ElemKind::Map | ElemKind::Enum => false,
    }
}

/// 自由 map key 不支持时的 token 层格式错误。
fn unsupported_map_key_error_(state_: &MpDecodeState, read: usize) -> MpMessageDecodeError {
    MpMessageDecodeError::new(
        MpMessageDecodeKind::UnsupportedMapKey,
        read,
        state_.total_ + read,
    )
}

/// 完成一个已解码的叶子值：自由 map 的 key 只记 pending（entry 计数等 value
/// 完成后再 +1），其它位置计入父序列元素。
fn consume_value_(state_: &mut MpDecodeState) {
    if state_.active_value_is_key_ {
        state_.active_value_is_key_ = false;
        if let Some(ContainerFrame::Map { pending_, .. }) = state_.stack_.last_mut() {
            *pending_ = true;
        }
    } else {
        consume_element_(state_);
    }
}

/// 按语义种类启动叶子解码；`Unit` 由调用方直接读 nil。
fn start_leaf_(
    state_: &mut MpDecodeState,
    kind: TokenKind,
    read: usize,
) -> Result<(), MpMessageDecodeError> {
    let Some(decoder) = LeafDecoder::new_for_(kind) else {
        return Err(message_error_(
            state_,
            TrMessageError::UnexpectedToken,
            read,
        ));
    };
    state_.active_value_ = Some(decoder);
    Ok(())
}

/// 启动 OneOf 整数族的宽探测：无符号 tag 用 `u64`、有符号 tag 用 `i64`。
///
/// 探测完成后由 `resolve_int_` 按 mask 收敛到具体 kind；`active_one_of_` 只在
/// 解码成功后设置，避免错误路径留下残留状态。
fn start_int_probe_(
    state_: &mut MpDecodeState,
    mask: TokenKindMask,
    family: IntFamily,
    read: usize,
) -> Result<(), MpMessageDecodeError> {
    let kind = match family {
        IntFamily::UnsignedTag => TokenKind::U64,
        IntFamily::SignedTag => TokenKind::I64,
    };
    start_leaf_(state_, kind, read)?;
    state_.active_one_of_ = Some(mask);
    Ok(())
}

/// 把 scratch 借出为 `ValueRef`；`Empty` 只作为防御回退（正常路径不会命中）。
fn scratch_ref_(state_: &MpDecodeState) -> ValueRef<'_> {
    match &state_.scratch_ {
        ScratchValue::Str(text) => ValueRef::String(text),
        ScratchValue::Bytes(bytes) => ValueRef::Bytes(bytes),
        ScratchValue::Empty => ValueRef::Null,
    }
}

/// 把不借用状态的事件发给 parser，并记录返回动作。
fn emit_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut MpDecodeState,
    event: TokenEvent<'_>,
    read: usize,
) -> Result<(), MpMessageDecodeError> {
    let total_before = state_.total_;
    let outcome = parser_.on_event(event);
    let action = match outcome {
        Ok(action) => action,
        Err(error) => {
            return Err(MpMessageDecodeError::new(
                MpMessageDecodeKind::Message(error),
                read,
                total_before + read,
            ));
        }
    };
    state_.action_ = Some(action);
    Ok(())
}

/// 读（或合成）一个 `Unit` 值；`NeedValue { Unit }` 与 OneOf 选中 `Unit` 共用。
///
/// MP 的三条 unit 策略在这里统一：
///
/// * `EnumWrap::Bare`：unit payload 没有字节，直接合成 `Value { Unit, Null }`，
///   不消费、不计数；
/// * `EnumWrap::Array2` / `EnumWrap::Map1`：payload 位置接受 `nil` / 空 array /
///   空 map（与 pin 的 unit 策略无关），消费 1 字节；
/// * 非 enum 位置：只接受 `nil`。
///
/// 返回 `Ok(Some(needed))` 表示当前窗口没有首字节、需要更多输入（调用方把
/// `read` 原样交给 `progress_`）；`Ok(None)` 表示已消费并发出事件。
fn feed_unit_value_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut MpDecodeState,
    rx: &[u8],
    read: &mut usize,
) -> Result<Option<usize>, MpMessageDecodeError> {
    if let Some(wrap) = enum_wrap_top_(state_) {
        match wrap {
            EnumWrap::Bare => {
                emit_(
                    parser_,
                    state_,
                    TokenEvent::Value {
                        kind: TokenKind::Unit,
                        value: ValueRef::Null,
                    },
                    *read,
                )?;
                return Ok(None);
            }
            EnumWrap::Array2 | EnumWrap::Map1 => {
                let Some(&tag) = rx.get(*read) else {
                    return Ok(Some(1usize));
                };
                let accepted = tag == 0xc0u8 || tag == 0x90u8 || tag == 0x80u8;
                if !accepted {
                    return Err(synthetic_token_error_(
                        state_,
                        MpDecodeKind::InvalidTag,
                        *read,
                    ));
                }
                *read += 1usize;
                consume_element_(state_);
                emit_(
                    parser_,
                    state_,
                    TokenEvent::Value {
                        kind: TokenKind::Unit,
                        value: ValueRef::Null,
                    },
                    *read,
                )?;
                return Ok(None);
            }
        }
    }

    let Some(&tag) = rx.get(*read) else {
        return Ok(Some(1usize));
    };
    if tag != 0xc0u8 {
        return Err(synthetic_token_error_(
            state_,
            MpDecodeKind::InvalidTag,
            *read,
        ));
    }
    *read += 1usize;
    consume_element_(state_);
    emit_(
        parser_,
        state_,
        TokenEvent::Value {
            kind: TokenKind::Unit,
            value: ValueRef::Null,
        },
        *read,
    )?;
    Ok(None)
}

fn feed_impl_<P: TrMessageDecoder>(
    parser_: &mut P,
    state_: &mut MpDecodeState,
    config_: &MpFormatConfig,
    rx: &[u8],
) -> Result<DecodeMachineStatus, MpMessageDecodeError> {
    let mut read = 0usize;
    loop {
        let action = match state_.action_ {
            Some(action) => action,
            None => {
                let action = parser_.start();
                state_.action_ = Some(action);
                action
            }
        };
        // 0) SkipValue：跳过恰好一个完整 MP 值（可能嵌套、跨 feed），完成后
        //    回到 `NeedFieldOrEnd`（未知/重复字段只可能出现在 struct 字段位置）。
        if state_.skip_.is_some() {
            let status = match state_.skip_.as_mut() {
                Some(skip_) => skip_.feed_(&rx[read..]),
                None => continue,
            };
            match status {
                Ok(SkipStatus::Progress {
                    read_: skip_read,
                    needed_: needed,
                }) => {
                    read += skip_read;
                    return Ok(progress_(state_, read, needed));
                }
                Ok(SkipStatus::Done { read_: skip_read }) => {
                    read += skip_read;
                    state_.skip_ = None;
                    state_.action_ = Some(DecodeAction::NeedFieldOrEnd);
                    continue;
                }
                Err(error) => {
                    return Err(token_error_(state_, error, read));
                }
            }
        }
        // 1) 活跃叶子：先把它跨 feed 推进到完成，再发 Value 事件。
        if state_.active_value_.is_some() {
            let status = match state_.active_value_.as_mut() {
                Some(decoder) => decoder.feed_(&rx[read..]),
                None => continue,
            };
            match status {
                Ok(DecodeMachineStatus::Progress {
                    read: value_read,
                    needed,
                }) => {
                    read += value_read;
                    return Ok(progress_(state_, read, needed));
                }
                Ok(DecodeMachineStatus::Success {
                    read: value_read, ..
                }) => {
                    read += value_read;
                    let Some(decoder) = state_.active_value_.take() else {
                        continue;
                    };
                    let output = match decoder.take_output_() {
                        Ok(output) => output,
                        Err(kind) => return Err(synthetic_token_error_(state_, kind, read)),
                    };
                    let one_of_mask = state_.active_one_of_.take();
                    let is_variant = state_.active_value_is_variant_;
                    state_.active_value_is_variant_ = false;
                    let dynamic_span = state_.dynamic_span_start_.take();
                    consume_value_(state_);
                    let total_before = state_.total_;
                    if is_variant {
                        // `IndexMin`：叶子整数是 variant 索引，完成时改发
                        // `VariantTag`（不再发 `Value`，否则 parser 会当成普通值）。
                        let LeafOutput::U32(tag) = output else {
                            return Err(synthetic_token_error_(
                                state_,
                                MpDecodeKind::InvalidTag,
                                read,
                            ));
                        };
                        emit_(parser_, state_, TokenEvent::VariantTag(tag), read)?;
                        continue;
                    }
                    if let Some(start) = dynamic_span {
                        // 动态动作：值事件前发 `SourceSpan [start, end)`（绝对累计偏移）。
                        let end_ = total_before + read;
                        emit_(
                            parser_,
                            state_,
                            TokenEvent::SourceSpan { start, end: end_ },
                            read,
                        )?;
                    }
                    let event = if let Some(mask) = one_of_mask {
                        let probe = match output {
                            LeafOutput::U64(value) => IntProbe::Unsigned(value),
                            LeafOutput::I64(value) => IntProbe::Signed(value),
                            _ => {
                                return Err(synthetic_token_error_(
                                    state_,
                                    MpDecodeKind::InvalidTag,
                                    read,
                                ));
                            }
                        };
                        match resolve_int_(mask, probe) {
                            Some((kind, value)) => TokenEvent::Value { kind, value },
                            None => {
                                return Err(message_error_(
                                    state_,
                                    TrMessageError::UnexpectedToken,
                                    read,
                                ));
                            }
                        }
                    } else {
                        match output {
                            LeafOutput::U8(value) => TokenEvent::Value {
                                kind: TokenKind::U8,
                                value: ValueRef::U8(value),
                            },
                            LeafOutput::U16(value) => TokenEvent::Value {
                                kind: TokenKind::U16,
                                value: ValueRef::U16(value),
                            },
                            LeafOutput::U32(value) => TokenEvent::Value {
                                kind: TokenKind::U32,
                                value: ValueRef::U32(value),
                            },
                            LeafOutput::U64(value) => TokenEvent::Value {
                                kind: TokenKind::U64,
                                value: ValueRef::U64(value),
                            },
                            LeafOutput::U128(value) => TokenEvent::Value {
                                kind: TokenKind::U128,
                                value: ValueRef::U128(value),
                            },
                            LeafOutput::I8(value) => TokenEvent::Value {
                                kind: TokenKind::I8,
                                value: ValueRef::I8(value),
                            },
                            LeafOutput::I16(value) => TokenEvent::Value {
                                kind: TokenKind::I16,
                                value: ValueRef::I16(value),
                            },
                            LeafOutput::I32(value) => TokenEvent::Value {
                                kind: TokenKind::I32,
                                value: ValueRef::I32(value),
                            },
                            LeafOutput::I64(value) => TokenEvent::Value {
                                kind: TokenKind::I64,
                                value: ValueRef::I64(value),
                            },
                            LeafOutput::I128(value) => TokenEvent::Value {
                                kind: TokenKind::I128,
                                value: ValueRef::I128(value),
                            },
                            LeafOutput::F32(value) => TokenEvent::Value {
                                kind: TokenKind::F32,
                                value: ValueRef::F32(value),
                            },
                            LeafOutput::F64(value) => TokenEvent::Value {
                                kind: TokenKind::F64,
                                value: ValueRef::F64(value),
                            },
                            LeafOutput::Bool(value) => TokenEvent::Value {
                                kind: TokenKind::Bool,
                                value: ValueRef::Bool(value),
                            },
                            LeafOutput::Char(value) => TokenEvent::Value {
                                kind: TokenKind::Char,
                                value: ValueRef::Char(value),
                            },
                            LeafOutput::Str(value) => {
                                state_.scratch_ = ScratchValue::Str(value);
                                TokenEvent::Value {
                                    kind: TokenKind::String,
                                    value: scratch_ref_(state_),
                                }
                            }
                            LeafOutput::Bytes(value) => {
                                state_.scratch_ = ScratchValue::Bytes(value);
                                TokenEvent::Value {
                                    kind: TokenKind::Bytes,
                                    value: scratch_ref_(state_),
                                }
                            }
                        }
                    };
                    let outcome = parser_.on_event(event);
                    let action = match outcome {
                        Ok(action) => action,
                        Err(error) => {
                            return Err(MpMessageDecodeError::new(
                                MpMessageDecodeKind::Message(error),
                                read,
                                total_before + read,
                            ));
                        }
                    };
                    state_.action_ = Some(action);
                    continue;
                }
                Err(error) => {
                    return Err(token_error_(state_, error, read));
                }
            }
        }
        // 2) 活跃 MP str 名：`MapName` 字段 key 或 `NameArray` variant 名，跨 feed
        //    解码，完成时按 `name_target_` 发 `FieldKey::Name` / `VariantName`。
        if state_.active_key_.is_some() {
            let status = match state_.active_key_.as_mut() {
                Some(decoder) => decoder.machine().feed(&rx[read..]),
                None => continue,
            };
            match status {
                Ok(DecodeMachineStatus::Progress {
                    read: key_read,
                    needed,
                }) => {
                    read += key_read;
                    return Ok(progress_(state_, read, needed));
                }
                Ok(DecodeMachineStatus::Success { read: key_read, .. }) => {
                    read += key_read;
                    let Some(decoder) = state_.active_key_.take() else {
                        continue;
                    };
                    let Some(text) = decoder.try_into_output().ok() else {
                        return Err(synthetic_token_error_(
                            state_,
                            MpDecodeKind::InvalidUtf8,
                            read,
                        ));
                    };
                    let target = state_.name_target_;
                    match target {
                        NameTarget::Field => consume_key_(state_),
                        NameTarget::Variant => consume_element_(state_),
                    }
                    state_.scratch_ = ScratchValue::Str(text);
                    let total_before = state_.total_;
                    let outcome = match (&state_.scratch_, target) {
                        (ScratchValue::Str(text), NameTarget::Field) => {
                            parser_.on_event(TokenEvent::FieldKey(FieldKey::Name(text)))
                        }
                        (ScratchValue::Str(text), NameTarget::Variant) => {
                            parser_.on_event(TokenEvent::VariantName(text))
                        }
                        (ScratchValue::Bytes(_) | ScratchValue::Empty, _) => {
                            return Err(synthetic_token_error_(
                                state_,
                                MpDecodeKind::InvalidTag,
                                read,
                            ));
                        }
                    };
                    let action = match outcome {
                        Ok(action) => action,
                        Err(error) => {
                            return Err(MpMessageDecodeError::new(
                                MpMessageDecodeKind::Message(error),
                                read,
                                total_before + read,
                            ));
                        }
                    };
                    state_.action_ = Some(action);
                    continue;
                }
                Err(error) => {
                    return Err(token_error_(state_, error, read));
                }
            }
        }
        // 3) 活跃固定宽度 tag：完成时发 FieldKey 或 VariantTag。
        if state_.active_tag_.is_some() {
            let status = match state_.active_tag_.as_mut() {
                Some(decoder) => decoder.feed_(&rx[read..]),
                None => continue,
            };
            match status {
                Ok(TagStatus::Progress {
                    read_: tag_read,
                    needed_: needed,
                }) => {
                    read += tag_read;
                    return Ok(progress_(state_, read, needed));
                }
                Ok(TagStatus::Done {
                    read_: tag_read,
                    tag_: tag,
                }) => {
                    read += tag_read;
                    state_.active_tag_ = None;
                    let is_field = state_.tag_is_field_;
                    if is_field {
                        consume_key_(state_);
                    } else {
                        consume_element_(state_);
                    }
                    let event = if is_field {
                        TokenEvent::FieldKey(FieldKey::Tag(tag))
                    } else {
                        TokenEvent::VariantTag(tag)
                    };
                    emit_(parser_, state_, event, read)?;
                    continue;
                }
                Err(error) => {
                    return Err(token_error_(state_, error, read));
                }
            }
        }
        // 4) 动作派发。
        match action {
            DecodeAction::NeedStructBeginOrNull { key_width } => {
                // 容器型 Option：先探测显式 null（MP nil 0xc0）。
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                if tag == 0xc0u8 {
                    read += 1usize;
                    if parent_is_seq_(state_) {
                        consume_element_(state_);
                    }
                    emit_(parser_, state_, TokenEvent::Null, read)?;
                    continue;
                }
                state_.action_ = Some(DecodeAction::NeedStructBegin { key_width });
                continue;
            }
            DecodeAction::NeedSeqBeginOrNull => {
                // 容器型 Option：先探测显式 null（MP nil 0xc0）。
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                if tag == 0xc0u8 {
                    read += 1usize;
                    if parent_is_seq_(state_) {
                        consume_element_(state_);
                    }
                    emit_(parser_, state_, TokenEvent::Null, read)?;
                    continue;
                }
                state_.action_ = Some(DecodeAction::NeedSeqBegin);
                continue;
            }
            DecodeAction::NeedStructBegin { key_width } => {
                let layout = config_.layout;
                let kind = match layout {
                    MpStructLayout::MapTag | MpStructLayout::MapName => ContainerKind::Map,
                    MpStructLayout::Array => ContainerKind::Array,
                };
                let mut decoder = match state_.active_header_.take() {
                    Some(decoder) => decoder,
                    None => ContainerHeaderDec::new_(kind),
                };
                match decoder.feed_(&rx[read..]) {
                    Ok(HeaderStatus::Progress {
                        read_: header_read,
                        needed_: needed,
                    }) => {
                        state_.active_header_ = Some(decoder);
                        read += header_read;
                        return Ok(progress_(state_, read, needed));
                    }
                    Ok(HeaderStatus::Done {
                        read_: header_read,
                        count_: count,
                    }) => {
                        read += header_read;
                        if parent_is_seq_(state_) {
                            consume_element_(state_);
                        }
                        state_.stack_.push(ContainerFrame::Struct {
                            count_: count,
                            entries_: 0usize,
                            layout_: layout,
                            key_width_: key_width,
                        });
                        emit_(
                            parser_,
                            state_,
                            TokenEvent::StructBegin { count: Some(count) },
                            read,
                        )?;
                    }
                    Err(error) => {
                        return Err(token_error_(state_, error, read));
                    }
                }
            }
            DecodeAction::NeedSeqBegin => {
                let mut decoder = match state_.active_header_.take() {
                    Some(decoder) => decoder,
                    None => ContainerHeaderDec::new_(ContainerKind::Array),
                };
                match decoder.feed_(&rx[read..]) {
                    Ok(HeaderStatus::Progress {
                        read_: header_read,
                        needed_: needed,
                    }) => {
                        state_.active_header_ = Some(decoder);
                        read += header_read;
                        return Ok(progress_(state_, read, needed));
                    }
                    Ok(HeaderStatus::Done {
                        read_: header_read,
                        count_: count,
                    }) => {
                        read += header_read;
                        if parent_is_seq_(state_) {
                            consume_element_(state_);
                        }
                        state_.stack_.push(ContainerFrame::Seq {
                            count_: count,
                            entries_: 0usize,
                            dynamic_: false,
                        });
                        emit_(
                            parser_,
                            state_,
                            TokenEvent::SeqBegin { count: Some(count) },
                            read,
                        )?;
                    }
                    Err(error) => {
                        return Err(token_error_(state_, error, read));
                    }
                }
            }
            DecodeAction::NeedEnumHeadOrNull => {
                // 容器型 `Option<enum>`：先探测显式 null（MP nil 0xc0）。
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                if tag == 0xc0u8 {
                    read += 1usize;
                    if parent_is_seq_(state_) {
                        consume_element_(state_);
                    }
                    emit_(parser_, state_, TokenEvent::Null, read)?;
                    continue;
                }
                state_.action_ = Some(DecodeAction::NeedEnumHead);
                continue;
            }
            DecodeAction::NeedEnumHead => {
                // 阶段二：已由首字节确定包裹形状，等容器头跨 feed 完成。
                if let Some(wrap) = state_.pending_enum_wrap_ {
                    let kind = match wrap {
                        EnumWrap::Array2 => ContainerKind::Array,
                        EnumWrap::Map1 => ContainerKind::Map,
                        EnumWrap::Bare => {
                            // 裸标识不需要先读容器头。
                            state_.pending_enum_wrap_ = None;
                            if parent_is_seq_(state_) {
                                consume_element_(state_);
                            }
                            state_.stack_.push(ContainerFrame::Enum {
                                wrap_: EnumWrap::Bare,
                                expected_: None,
                                entries_: 0usize,
                            });
                            emit_(
                                parser_,
                                state_,
                                TokenEvent::EnumBegin {
                                    wrap: EnumWrap::Bare,
                                },
                                read,
                            )?;
                            continue;
                        }
                    };
                    let mut decoder = match state_.active_header_.take() {
                        Some(decoder) => decoder,
                        None => ContainerHeaderDec::new_(kind),
                    };
                    match decoder.feed_(&rx[read..]) {
                        Ok(HeaderStatus::Progress {
                            read_: header_read,
                            needed_: needed,
                        }) => {
                            state_.active_header_ = Some(decoder);
                            read += header_read;
                            return Ok(progress_(state_, read, needed));
                        }
                        Ok(HeaderStatus::Done {
                            read_: header_read,
                            count_: count,
                        }) => {
                            read += header_read;
                            state_.pending_enum_wrap_ = None;
                            // array2 必须恰好 2 个元素；map1 必须恰好 1 个 entry
                            // （identifier + payload 两个「元素」）。
                            let expected = match wrap {
                                EnumWrap::Array2 if count == 2usize => 2usize,
                                EnumWrap::Map1 if count == 1usize => 2usize,
                                _ => {
                                    return Err(message_error_(
                                        state_,
                                        TrMessageError::CountMismatch,
                                        read,
                                    ));
                                }
                            };
                            if parent_is_seq_(state_) {
                                consume_element_(state_);
                            }
                            state_.stack_.push(ContainerFrame::Enum {
                                wrap_: wrap,
                                expected_: Some(expected),
                                entries_: 0usize,
                            });
                            emit_(parser_, state_, TokenEvent::EnumBegin { wrap }, read)?;
                            continue;
                        }
                        Err(error) => {
                            return Err(token_error_(state_, error, read));
                        }
                    }
                }
                // 阶段一：按首字节探测/校验包裹形状。
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                let repr = config_.enum_repr;
                let wrap_allowed = |wrap: MpEnumWrap| match repr.wrap {
                    MpEnumWrap::Auto => true,
                    MpEnumWrap::Array2 => wrap == MpEnumWrap::Array2,
                    MpEnumWrap::Map1 => wrap == MpEnumWrap::Map1,
                    MpEnumWrap::Bare => wrap == MpEnumWrap::Bare,
                };
                // unit 维度为 `Bare` 时允许「裸标识」头（rmp-serde 的 unit 形状）。
                let bare_allowed =
                    wrap_allowed(MpEnumWrap::Bare) || repr.unit == MpUnitPayload::Bare;
                let identity_allows_str =
                    matches!(repr.identity, MpEnumIdentity::Name | MpEnumIdentity::Auto);
                let identity_allows_uint = matches!(
                    repr.identity,
                    MpEnumIdentity::Tagged | MpEnumIdentity::IndexMin | MpEnumIdentity::Auto
                );
                let detected = if is_array_marker_(tag) && wrap_allowed(MpEnumWrap::Array2) {
                    Some(EnumWrap::Array2)
                } else if is_map_marker_(tag) && wrap_allowed(MpEnumWrap::Map1) {
                    Some(EnumWrap::Map1)
                } else if bare_allowed
                    && ((is_str_marker_(tag) && identity_allows_str)
                        || (is_uint_marker_(tag) && identity_allows_uint))
                {
                    // 裸标识头：str 名或整数（Tagged/IndexMin 共用整数路径）。
                    Some(EnumWrap::Bare)
                } else {
                    None
                };
                let Some(wrap) = detected else {
                    // 被排除/不支持的 enum 头：明确报首字节不合法。
                    return Err(synthetic_token_error_(
                        state_,
                        MpDecodeKind::InvalidTag,
                        read,
                    ));
                };
                state_.pending_enum_wrap_ = Some(wrap);
                continue;
            }
            DecodeAction::NeedMapBeginOrNull => {
                // 容器型 Option<map>：先探测显式 null（MP nil 0xc0）。
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                if tag == 0xc0u8 {
                    read += 1usize;
                    if parent_is_seq_(state_) {
                        consume_element_(state_);
                    }
                    emit_(parser_, state_, TokenEvent::Null, read)?;
                    continue;
                }
                state_.action_ = Some(DecodeAction::NeedMapBegin);
                continue;
            }
            DecodeAction::NeedMapBegin => {
                // 自由 map 永远是普通 MP map 头（fixmap/map16/map32），与
                // `MpStructLayout` 无关。
                let mut decoder = match state_.active_header_.take() {
                    Some(decoder) => decoder,
                    None => ContainerHeaderDec::new_(ContainerKind::Map),
                };
                match decoder.feed_(&rx[read..]) {
                    Ok(HeaderStatus::Progress {
                        read_: header_read,
                        needed_: needed,
                    }) => {
                        state_.active_header_ = Some(decoder);
                        read += header_read;
                        return Ok(progress_(state_, read, needed));
                    }
                    Ok(HeaderStatus::Done {
                        read_: header_read,
                        count_: count,
                    }) => {
                        read += header_read;
                        if parent_is_seq_(state_) {
                            consume_element_(state_);
                        }
                        state_.stack_.push(ContainerFrame::Map {
                            count_: count,
                            entries_: 0usize,
                            pending_: false,
                            dynamic_: false,
                        });
                        emit_(
                            parser_,
                            state_,
                            TokenEvent::MapBegin { count: Some(count) },
                            read,
                        )?;
                    }
                    Err(error) => {
                        return Err(token_error_(state_, error, read));
                    }
                }
            }
            DecodeAction::NeedEntryOrEnd { key } => {
                // 先推进 pending：上一个 entry 的 value 已经完成。
                let (count_, entries_) = match state_.stack_.last_mut() {
                    Some(ContainerFrame::Map {
                        count_,
                        entries_,
                        pending_,
                        ..
                    }) => {
                        if *pending_ {
                            *pending_ = false;
                            *entries_ += 1usize;
                        }
                        (*count_, *entries_)
                    }
                    _ => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                };
                if entries_ >= count_ {
                    // MP 无 end tag：entry 计数用尽即合成 MapEnd。
                    let Some(ContainerFrame::Map { .. }) = state_.stack_.pop() else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    emit_(parser_, state_, TokenEvent::MapEnd, read)?;
                    continue;
                }
                if !map_key_elem_supported_(key) {
                    return Err(unsupported_map_key_error_(state_, read));
                }
                match key {
                    ElemKind::Value(kind) => {
                        state_.active_value_is_key_ = true;
                        start_leaf_(state_, kind, read)?;
                    }
                    ElemKind::ValueOneOf(kinds) => {
                        // 与 `NeedValueOneOf` 同一条收敛路径：只 peek 首 tag，
                        // 整数族先宽探测再按 mask 收敛，其余族要求 wire-disjoint。
                        let Some(&tag) = rx.get(read) else {
                            return Ok(progress_(state_, read, 1usize));
                        };
                        let plan = match plan_(kinds, tag) {
                            Some(plan) => plan,
                            None => {
                                return Err(message_error_(
                                    state_,
                                    TrMessageError::UnexpectedToken,
                                    read,
                                ));
                            }
                        };
                        state_.active_value_is_key_ = true;
                        match plan {
                            OneOfPlan::Kind(kind) => start_leaf_(state_, kind, read)?,
                            OneOfPlan::Integer { mask, family } => {
                                start_int_probe_(state_, mask, family, read)?;
                            }
                        }
                    }
                    // `map_key_elem_supported_` 已挡掉容器形状与 Unit。
                    ElemKind::Struct { .. } | ElemKind::Seq | ElemKind::Map | ElemKind::Enum => {
                        return Err(unsupported_map_key_error_(state_, read));
                    }
                }
            }
            DecodeAction::NeedVariantTag { tag_width } => {
                // 标识维度：固定宽度 tag / MP str 名 / 最小宽度整数索引；`Auto`
                // 按标识 token 首字节选择 str 或整数。
                let identity = config_.enum_repr.identity;
                let identity = match identity {
                    MpEnumIdentity::Auto => {
                        let Some(&tag) = rx.get(read) else {
                            return Ok(progress_(state_, read, 1usize));
                        };
                        if is_str_marker_(tag) {
                            MpEnumIdentity::Name
                        } else if is_uint_marker_(tag) {
                            // 任意宽度整数路径同时覆盖固定宽度 tag 与最小索引。
                            MpEnumIdentity::IndexMin
                        } else {
                            return Err(synthetic_token_error_(
                                state_,
                                MpDecodeKind::InvalidTag,
                                read,
                            ));
                        }
                    }
                    concrete => concrete,
                };
                match identity {
                    // 固定宽度整数 tag（0xcd/0xce + 2/4 字节大端）。
                    MpEnumIdentity::Tagged => {
                        if state_.active_tag_.is_none() {
                            state_.tag_is_field_ = false;
                            state_.active_tag_ = Some(TagDec::new_(tag_width));
                        }
                    }
                    // MP str variant 名，完成时发 `VariantName`。
                    MpEnumIdentity::Name => {
                        if state_.active_key_.is_none() {
                            state_.name_target_ = NameTarget::Variant;
                            state_.active_key_ = Some(StrDecoder::new());
                        }
                    }
                    // 任意宽度整数（u32 范围检查），完成时发 `VariantTag`。
                    MpEnumIdentity::IndexMin => {
                        if state_.active_value_.is_none() {
                            start_leaf_(state_, TokenKind::U32, read)?;
                            state_.active_value_is_variant_ = true;
                        }
                    }
                    MpEnumIdentity::Auto => {
                        // 上一段已把 Auto 解析成具体值。
                        return Err(synthetic_token_error_(
                            state_,
                            MpDecodeKind::InvalidTag,
                            read,
                        ));
                    }
                }
            }
            DecodeAction::NeedFieldOrEnd => {
                if state_.active_tag_.is_none() && state_.active_key_.is_none() {
                    // MP 无 end tag：当前 struct 的 count 已用尽时合成 StructEnd。
                    let exhausted = matches!(
                        state_.stack_.last(),
                        Some(ContainerFrame::Struct { count_, entries_, .. }) if entries_ >= count_
                    );
                    if exhausted {
                        let Some(frame) = state_.stack_.pop() else {
                            return Err(message_error_(
                                state_,
                                TrMessageError::UnexpectedToken,
                                read,
                            ));
                        };
                        let ContainerFrame::Struct { .. } = frame else {
                            return Err(message_error_(
                                state_,
                                TrMessageError::UnexpectedToken,
                                read,
                            ));
                        };
                        emit_(parser_, state_, TokenEvent::StructEnd, read)?;
                        continue;
                    }
                    let (layout, key_width) = match state_.stack_.last() {
                        Some(ContainerFrame::Struct {
                            layout_,
                            key_width_,
                            ..
                        }) => (*layout_, *key_width_),
                        _ => {
                            return Err(message_error_(
                                state_,
                                TrMessageError::UnexpectedToken,
                                read,
                            ));
                        }
                    };
                    match layout {
                        MpStructLayout::MapTag => {
                            state_.tag_is_field_ = true;
                            state_.active_tag_ = Some(TagDec::new_(key_width));
                        }
                        MpStructLayout::MapName => {
                            state_.name_target_ = NameTarget::Field;
                            state_.active_key_ = Some(StrDecoder::new());
                        }
                        MpStructLayout::Array => {
                            // 位置布局：wire 上没有 key 字节，直接发 Index。
                            let index = match state_.stack_.last() {
                                Some(ContainerFrame::Struct { entries_, .. }) => *entries_,
                                _ => {
                                    return Err(message_error_(
                                        state_,
                                        TrMessageError::UnexpectedToken,
                                        read,
                                    ));
                                }
                            };
                            consume_key_(state_);
                            emit_(
                                parser_,
                                state_,
                                TokenEvent::FieldKey(FieldKey::Index(index)),
                                read,
                            )?;
                        }
                    }
                }
            }
            DecodeAction::NeedElemOrEnd { elem, allow_null } => {
                // MP 有 count 头：Seq 帧 entries < count 时读元素，用尽时合成 SeqEnd。
                let (count, entries) = match state_.stack_.last() {
                    Some(ContainerFrame::Seq {
                        count_, entries_, ..
                    }) => (*count_, *entries_),
                    _ => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                };
                if entries >= count {
                    let Some(frame) = state_.stack_.pop() else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    let ContainerFrame::Seq {
                        count_, entries_, ..
                    } = frame
                    else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    if count_ != entries_ {
                        return Err(message_error_(state_, TrMessageError::CountMismatch, read));
                    }
                    emit_(parser_, state_, TokenEvent::SeqEnd, read)?;
                    continue;
                }
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                if allow_null && tag == 0xc0u8 {
                    // 元素位置显式 null：leaf 发 `Value{kind,Null}`，容器发
                    // `TokenEvent::Null`（与字段位置容器 Option 一致）。
                    read += 1usize;
                    consume_element_(state_);
                    match elem {
                        ElemKind::Value(kind) => emit_(
                            parser_,
                            state_,
                            TokenEvent::Value {
                                kind,
                                value: ValueRef::Null,
                            },
                            read,
                        )?,
                        // OneOf 没有唯一内层 kind：nil 用 concrete `Unit`，
                        // 不做候选间的隐式选择。
                        ElemKind::ValueOneOf(_) => emit_(
                            parser_,
                            state_,
                            TokenEvent::Value {
                                kind: TokenKind::Unit,
                                value: ValueRef::Null,
                            },
                            read,
                        )?,
                        ElemKind::Struct { .. }
                        | ElemKind::Seq
                        | ElemKind::Map
                        | ElemKind::Enum => {
                            emit_(parser_, state_, TokenEvent::Null, read)?;
                        }
                    }
                    continue;
                }
                match elem {
                    // enum 元素：转入统一的 enum 头探测（`NeedEnumHead` 会消费
                    // 父序列元素计数并压入 union 帧），避免在元素分支重复实现探测。
                    ElemKind::Enum => {
                        state_.action_ = Some(DecodeAction::NeedEnumHead);
                        continue;
                    }
                    ElemKind::Value(TokenKind::Unit) => {
                        // `Vec<Unit>` 不在当前子集；防御路径与 `NeedValue{Unit}`
                        // 相同。
                        if tag != 0xc0u8 {
                            return Err(synthetic_token_error_(
                                state_,
                                MpDecodeKind::InvalidTag,
                                read,
                            ));
                        }
                        read += 1usize;
                        consume_element_(state_);
                        emit_(
                            parser_,
                            state_,
                            TokenEvent::Value {
                                kind: TokenKind::Unit,
                                value: ValueRef::Null,
                            },
                            read,
                        )?;
                    }
                    ElemKind::Value(kind) => start_leaf_(state_, kind, read)?,
                    ElemKind::ValueOneOf(kinds) => match plan_(kinds, tag) {
                        None => {
                            return Err(message_error_(
                                state_,
                                TrMessageError::UnexpectedToken,
                                read,
                            ));
                        }
                        Some(OneOfPlan::Kind(TokenKind::Unit)) => {
                            read += 1usize;
                            consume_element_(state_);
                            emit_(
                                parser_,
                                state_,
                                TokenEvent::Value {
                                    kind: TokenKind::Unit,
                                    value: ValueRef::Null,
                                },
                                read,
                            )?;
                        }
                        Some(OneOfPlan::Kind(kind)) => start_leaf_(state_, kind, read)?,
                        Some(OneOfPlan::Integer { mask, family }) => {
                            start_int_probe_(state_, mask, family, read)?;
                        }
                    },
                    ElemKind::Struct { key_width } => {
                        let container_kind = match config_.layout {
                            MpStructLayout::MapTag | MpStructLayout::MapName => ContainerKind::Map,
                            MpStructLayout::Array => ContainerKind::Array,
                        };
                        let mut decoder = match state_.active_header_.take() {
                            Some(decoder) => decoder,
                            None => ContainerHeaderDec::new_(container_kind),
                        };
                        match decoder.feed_(&rx[read..]) {
                            Ok(HeaderStatus::Progress {
                                read_: header_read,
                                needed_: needed,
                            }) => {
                                state_.active_header_ = Some(decoder);
                                read += header_read;
                                return Ok(progress_(state_, read, needed));
                            }
                            Ok(HeaderStatus::Done {
                                read_: header_read,
                                count_: inner_count,
                            }) => {
                                read += header_read;
                                consume_element_(state_);
                                state_.stack_.push(ContainerFrame::Struct {
                                    count_: inner_count,
                                    entries_: 0usize,
                                    layout_: config_.layout,
                                    key_width_: key_width,
                                });
                                emit_(
                                    parser_,
                                    state_,
                                    TokenEvent::StructBegin {
                                        count: Some(inner_count),
                                    },
                                    read,
                                )?;
                            }
                            Err(error) => {
                                return Err(token_error_(state_, error, read));
                            }
                        }
                    }
                    ElemKind::Seq => {
                        let mut decoder = match state_.active_header_.take() {
                            Some(decoder) => decoder,
                            None => ContainerHeaderDec::new_(ContainerKind::Array),
                        };
                        match decoder.feed_(&rx[read..]) {
                            Ok(HeaderStatus::Progress {
                                read_: header_read,
                                needed_: needed,
                            }) => {
                                state_.active_header_ = Some(decoder);
                                read += header_read;
                                return Ok(progress_(state_, read, needed));
                            }
                            Ok(HeaderStatus::Done {
                                read_: header_read,
                                count_: inner_count,
                            }) => {
                                read += header_read;
                                consume_element_(state_);
                                state_.stack_.push(ContainerFrame::Seq {
                                    count_: inner_count,
                                    entries_: 0usize,
                                    dynamic_: false,
                                });
                                emit_(
                                    parser_,
                                    state_,
                                    TokenEvent::SeqBegin {
                                        count: Some(inner_count),
                                    },
                                    read,
                                )?;
                            }
                            Err(error) => {
                                return Err(token_error_(state_, error, read));
                            }
                        }
                    }
                    ElemKind::Map => {
                        // 自由 map 元素：头与 `NeedMapBegin` 相同（普通 MP map），
                        // 与 `MpStructLayout` 无关；entry 与 MapEnd 由
                        // `NeedEntryOrEnd` 按 Map 帧计数推进，外层 Seq 帧在
                        // 读头时已计入本元素。
                        let mut decoder = match state_.active_header_.take() {
                            Some(decoder) => decoder,
                            None => ContainerHeaderDec::new_(ContainerKind::Map),
                        };
                        match decoder.feed_(&rx[read..]) {
                            Ok(HeaderStatus::Progress {
                                read_: header_read,
                                needed_: needed,
                            }) => {
                                state_.active_header_ = Some(decoder);
                                read += header_read;
                                return Ok(progress_(state_, read, needed));
                            }
                            Ok(HeaderStatus::Done {
                                read_: header_read,
                                count_: inner_count,
                            }) => {
                                read += header_read;
                                consume_element_(state_);
                                state_.stack_.push(ContainerFrame::Map {
                                    count_: inner_count,
                                    entries_: 0usize,
                                    pending_: false,
                                    dynamic_: false,
                                });
                                emit_(
                                    parser_,
                                    state_,
                                    TokenEvent::MapBegin {
                                        count: Some(inner_count),
                                    },
                                    read,
                                )?;
                            }
                            Err(error) => {
                                return Err(token_error_(state_, error, read));
                            }
                        }
                    }
                }
            }
            DecodeAction::NeedValue { kind } => {
                if kind == TokenKind::Unit {
                    // enum unit payload 的合成 / 校验见 `feed_unit_value_`。
                    if let Some(needed) = feed_unit_value_(parser_, state_, rx, &mut read)? {
                        return Ok(progress_(state_, read, needed));
                    }
                    continue;
                }
                if config_.message.option_repr == OptionRepr::Null {
                    // `Option<T>` 的 nil 表示：0xc0 直接发 Null，否则按 kind 解叶子。
                    let Some(&tag) = rx.get(read) else {
                        return Ok(progress_(state_, read, 1usize));
                    };
                    if tag == 0xc0u8 {
                        read += 1usize;
                        consume_element_(state_);
                        emit_(
                            parser_,
                            state_,
                            TokenEvent::Value {
                                kind,
                                value: ValueRef::Null,
                            },
                            read,
                        )?;
                    } else {
                        start_leaf_(state_, kind, read)?;
                    }
                } else {
                    start_leaf_(state_, kind, read)?;
                }
            }
            DecodeAction::NeedValueOneOf { kinds } => {
                // `Bare` enum 的 unit payload 没有 payload 字节：mask 含 `Unit`
                // 时与 `NeedValue { Unit }` 一样直接合成，不能 peek 父容器的
                // 下一个字节。
                if enum_wrap_top_(state_) == Some(EnumWrap::Bare) && kinds.contains(TokenKind::Unit)
                {
                    if let Some(needed) = feed_unit_value_(parser_, state_, rx, &mut read)? {
                        return Ok(progress_(state_, read, needed));
                    }
                    continue;
                }
                // 只 peek 首 tag，不消费；真正解码仍由既有 leaf codec 从 tag
                // 字节开始读，1 字节窗口不需要预喂。
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                match plan_(kinds, tag) {
                    // 首 tag 不是叶子 / 不在 mask 内 / 非整数族有多个 wire 重叠
                    // 候选：统一报 `UnexpectedToken`。
                    None => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                    Some(OneOfPlan::Kind(TokenKind::Unit)) => {
                        if let Some(needed) = feed_unit_value_(parser_, state_, rx, &mut read)? {
                            return Ok(progress_(state_, read, needed));
                        }
                        continue;
                    }
                    Some(OneOfPlan::Kind(kind)) => start_leaf_(state_, kind, read)?,
                    Some(OneOfPlan::Integer { mask, family }) => {
                        start_int_probe_(state_, mask, family, read)?;
                    }
                }
            }
            DecodeAction::NeedStructEnd => {
                let Some(frame) = state_.stack_.pop() else {
                    return Err(message_error_(
                        state_,
                        TrMessageError::UnexpectedToken,
                        read,
                    ));
                };
                let ContainerFrame::Struct {
                    count_, entries_, ..
                } = frame
                else {
                    return Err(message_error_(
                        state_,
                        TrMessageError::UnexpectedToken,
                        read,
                    ));
                };
                if count_ != entries_ {
                    return Err(message_error_(state_, TrMessageError::CountMismatch, read));
                }
                emit_(parser_, state_, TokenEvent::StructEnd, read)?;
            }
            DecodeAction::NeedEnumEnd => {
                let Some(frame) = state_.stack_.pop() else {
                    return Err(message_error_(
                        state_,
                        TrMessageError::UnexpectedToken,
                        read,
                    ));
                };
                let ContainerFrame::Enum {
                    expected_,
                    entries_,
                    ..
                } = frame
                else {
                    return Err(message_error_(
                        state_,
                        TrMessageError::UnexpectedToken,
                        read,
                    ));
                };
                if let Some(expected) = expected_
                    && entries_ != expected
                {
                    return Err(message_error_(state_, TrMessageError::CountMismatch, read));
                }
                emit_(parser_, state_, TokenEvent::EnumEnd, read)?;
            }
            DecodeAction::NeedSeqEnd => {
                let Some(frame) = state_.stack_.pop() else {
                    return Err(message_error_(
                        state_,
                        TrMessageError::UnexpectedToken,
                        read,
                    ));
                };
                let ContainerFrame::Seq {
                    count_, entries_, ..
                } = frame
                else {
                    return Err(message_error_(
                        state_,
                        TrMessageError::UnexpectedToken,
                        read,
                    ));
                };
                if count_ != entries_ {
                    return Err(message_error_(state_, TrMessageError::CountMismatch, read));
                }
                emit_(parser_, state_, TokenEvent::SeqEnd, read)?;
            }
            DecodeAction::SkipValue => {
                // 未知字段 / 重复字段：跳过恰好一个完整 MP 值，完成后由 skip
                // 完成分支把动作设为 `NeedFieldOrEnd`。
                if state_.skip_.is_none() {
                    state_.skip_ = Some(SkipState::new_());
                }
            }
            DecodeAction::NeedAny => {
                // typed Seq 帧的「完整」判定：`Vec<Value>` / `Vec<Recording>` 等
                // 派生子机在最后一个动态元素完成后会再次返回 `NeedAny`（下一个
                // 元素子机的 `start()`），此时由产品机按 typed Seq 帧计数合成
                // `SeqEnd`（typed 帧不发 `SourceSpan`）。空 `Vec<Value>` 同样走这里。
                //
                // 动态 Seq 帧不会走到这里：`NeedAnyElemOrEnd` 在满额时自己发结束
                // Span 与 `SeqEnd`，只在未满时把动作换成 `NeedAny`。
                if let Some(ContainerFrame::Seq {
                    count_,
                    entries_,
                    dynamic_: false,
                }) = state_.stack_.last()
                    && *entries_ >= *count_
                {
                    let (count_, entries_) = (*count_, *entries_);
                    let Some(frame) = state_.stack_.pop() else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    let ContainerFrame::Seq { .. } = frame else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    if count_ != entries_ {
                        return Err(message_error_(state_, TrMessageError::CountMismatch, read));
                    }
                    emit_(parser_, state_, TokenEvent::SeqEnd, read)?;
                    continue;
                }
                // 容器头跨 feed 续读：起始累计偏移已记在 `dynamic_span_start_`。
                if let Some(header) = state_.active_header_.take() {
                    let kind_ = header.kind_;
                    let start = state_.dynamic_span_start_.unwrap_or(state_.total_ + read);
                    let mut decoder = header;
                    match decoder.feed_(&rx[read..]) {
                        Ok(HeaderStatus::Progress {
                            read_: header_read,
                            needed_: needed,
                        }) => {
                            state_.active_header_ = Some(decoder);
                            read += header_read;
                            return Ok(progress_(state_, read, needed));
                        }
                        Ok(HeaderStatus::Done {
                            read_: header_read,
                            count_: count,
                        }) => {
                            read += header_read;
                            state_.dynamic_span_start_ = None;
                            if parent_is_seq_(state_) {
                                consume_element_(state_);
                            }
                            match kind_ {
                                ContainerKind::Array => {
                                    state_.stack_.push(ContainerFrame::Seq {
                                        count_: count,
                                        entries_: 0usize,
                                        dynamic_: true,
                                    });
                                    // 容器 begin：`end == start`。
                                    emit_(
                                        parser_,
                                        state_,
                                        TokenEvent::SourceSpan { start, end: start },
                                        read,
                                    )?;
                                    emit_(
                                        parser_,
                                        state_,
                                        TokenEvent::SeqBegin { count: Some(count) },
                                        read,
                                    )?;
                                }
                                ContainerKind::Map => {
                                    state_.stack_.push(ContainerFrame::Map {
                                        count_: count,
                                        entries_: 0usize,
                                        pending_: false,
                                        dynamic_: true,
                                    });
                                    // 容器 begin：`end == start`。
                                    emit_(
                                        parser_,
                                        state_,
                                        TokenEvent::SourceSpan { start, end: start },
                                        read,
                                    )?;
                                    emit_(
                                        parser_,
                                        state_,
                                        TokenEvent::MapBegin { count: Some(count) },
                                        read,
                                    )?;
                                }
                            }
                        }
                        Err(error) => return Err(token_error_(state_, error, read)),
                    }
                    continue;
                }
                // 新值：按首字节探测标量 / nil / array / map。
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                let start = state_.total_ + read;
                if let Some(kind) = any_scalar_kind_(tag) {
                    state_.dynamic_span_start_ = Some(start);
                    start_leaf_(state_, kind, read)?;
                    continue;
                }
                if tag == 0xc0u8 {
                    // 显式 null：动态机发 `TokenEvent::Null`（不是 Value Unit）。
                    read += 1usize;
                    consume_value_(state_);
                    emit_(
                        parser_,
                        state_,
                        TokenEvent::SourceSpan {
                            start,
                            end: state_.total_ + read,
                        },
                        read,
                    )?;
                    emit_(parser_, state_, TokenEvent::Null, read)?;
                    continue;
                }
                let container_kind = if is_array_marker_(tag) {
                    ContainerKind::Array
                } else if is_map_marker_(tag) {
                    ContainerKind::Map
                } else {
                    // ext 与 0xc1：动态值模型没有原生扩展，按非法 tag 报错。
                    return Err(synthetic_token_error_(
                        state_,
                        MpDecodeKind::InvalidTag,
                        read,
                    ));
                };
                state_.dynamic_span_start_ = Some(start);
                state_.active_header_ = Some(ContainerHeaderDec::new_(container_kind));
                // 下一轮循环进入上面的续读分支。
                continue;
            }
            DecodeAction::NeedAnyElemOrEnd => {
                // 动态序列：复用 Seq 帧的 count/entries，只有 `dynamic_` 帧会发结束
                // 前的 `SourceSpan`。
                let (count_, entries_) = match state_.stack_.last() {
                    Some(ContainerFrame::Seq {
                        count_,
                        entries_,
                        dynamic_,
                    }) if *dynamic_ => (*count_, *entries_),
                    _ => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                };
                if entries_ >= count_ {
                    let Some(frame) = state_.stack_.pop() else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    let ContainerFrame::Seq {
                        count_,
                        entries_,
                        dynamic_,
                    } = frame
                    else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    if count_ != entries_ {
                        return Err(message_error_(state_, TrMessageError::CountMismatch, read));
                    }
                    if dynamic_ {
                        // 动态容器结束：MP 无结束字节，结束偏移 = 当前累计偏移。
                        let end_ = state_.total_ + read;
                        emit_(
                            parser_,
                            state_,
                            TokenEvent::SourceSpan {
                                start: end_,
                                end: end_,
                            },
                            read,
                        )?;
                    }
                    emit_(parser_, state_, TokenEvent::SeqEnd, read)?;
                    continue;
                }
                // 元素位置：下一个 token 是任意值，交给 `NeedAny` 读取（含 Span）。
                state_.action_ = Some(DecodeAction::NeedAny);
                continue;
            }
            DecodeAction::NeedAnyEntryOrEnd => {
                // 动态 map：复用 Map 帧；value 完成后在这里把 entry 计入。
                let (count_, entries_) = match state_.stack_.last_mut() {
                    Some(ContainerFrame::Map {
                        count_,
                        entries_,
                        pending_,
                        dynamic_,
                    }) if *dynamic_ => {
                        if *pending_ {
                            *pending_ = false;
                            *entries_ += 1usize;
                        }
                        (*count_, *entries_)
                    }
                    _ => {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    }
                };
                if entries_ >= count_ {
                    let Some(frame) = state_.stack_.pop() else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    let ContainerFrame::Map {
                        count_,
                        entries_,
                        dynamic_,
                        ..
                    } = frame
                    else {
                        return Err(message_error_(
                            state_,
                            TrMessageError::UnexpectedToken,
                            read,
                        ));
                    };
                    if count_ != entries_ {
                        return Err(message_error_(state_, TrMessageError::CountMismatch, read));
                    }
                    if dynamic_ {
                        let end_ = state_.total_ + read;
                        emit_(
                            parser_,
                            state_,
                            TokenEvent::SourceSpan {
                                start: end_,
                                end: end_,
                            },
                            read,
                        )?;
                    }
                    emit_(parser_, state_, TokenEvent::MapEnd, read)?;
                    continue;
                }
                // entry 的 key：动态 map 接受任意标量（String / 整数 / bool / float /
                // bin / nil）；复合 key（array / map）不受动态值模型支持。
                let Some(&tag) = rx.get(read) else {
                    return Ok(progress_(state_, read, 1usize));
                };
                let key_start = state_.total_ + read;
                if tag == 0xc0u8 {
                    // nil key：按 `Value { kind: Unit, value: Null }` 发（带 key span）。
                    read += 1usize;
                    if let Some(ContainerFrame::Map { pending_, .. }) = state_.stack_.last_mut() {
                        *pending_ = true;
                    }
                    emit_(
                        parser_,
                        state_,
                        TokenEvent::SourceSpan {
                            start: key_start,
                            end: state_.total_ + read,
                        },
                        read,
                    )?;
                    emit_(
                        parser_,
                        state_,
                        TokenEvent::Value {
                            kind: TokenKind::Unit,
                            value: ValueRef::Null,
                        },
                        read,
                    )?;
                    continue;
                }
                let Some(kind) = any_scalar_kind_(tag) else {
                    if is_array_marker_(tag) || is_map_marker_(tag) {
                        // 复合 key：动态值模型不保存复合 key。
                        return Err(unsupported_map_key_error_(state_, read));
                    }
                    return Err(synthetic_token_error_(
                        state_,
                        MpDecodeKind::InvalidTag,
                        read,
                    ));
                };
                state_.active_value_is_key_ = true;
                state_.dynamic_span_start_ = Some(key_start);
                start_leaf_(state_, kind, read)?;
                continue;
            }
            DecodeAction::Done => {
                state_.total_ += read;
                return Ok(DecodeMachineStatus::Success {
                    read,
                    sum: state_.total_,
                });
            }
        }
    }
}
