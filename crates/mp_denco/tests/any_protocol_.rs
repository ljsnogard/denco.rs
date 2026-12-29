//! MP 动态动作（`NeedAny*`）与 `TokenEvent::SourceSpan` 的产品机级协议测试。
//!
//! 这些测试**不依赖 `dynamic` feature**：动态动作与 `SourceSpan` 的协议支持
//! 无条件存在（issue #29 定稿），这里用最小手写动态 parser 直接验证：
//!
//! * `NeedAny` 对全部标量 tag、显式 null、array、map 的 concrete kind 与事件；
//! * 标量/值事件前的 `SourceSpan [start, end)`、容器 begin 前 `{start, start}`、
//!   容器结束前 `{end_offset, end_offset}` 的累计字节偏移（1 字节窗口与跨 feed
//!   下保持绝对偏移）；
//! * `NeedAnyElemOrEnd` / `NeedAnyEntryOrEnd` 的计数与结束合成；
//! * 动态 map 接受任意标量 key（含 nil / bool / float / bin）并拒绝复合 key；
//! * typed Seq 帧与动态子机混用（模拟 `Vec<Value>` / `Vec<Recording>` 的 derive
//!   形态）：typed 帧不发 `SourceSpan`，动态元素照常发。
//! * typed Struct / Map 帧内嵌动态字段值（模拟 `Value` 字段）：typed 帧不发
//!   `SourceSpan`，动态字段值照常发，且字段 / entry 计数正确。
//! * 解码错误从 `TrMessageError` 透传错误附件（`MpMessageDecodeError::attachment`）。
//!
//! Product-machine protocol tests for `NeedAny*` and `SourceSpan`, independent of
//! the `dynamic` feature.

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    message::{
        DecodeAction, ElemKind, ErrorAttachment, FieldKey, TagWidth, TokenEvent, TokenKind,
        TrMessageDecoder, TrMessageError, ValueRef,
    },
};
use mp_denco::{
    MpDecodeKind,
    message::{MpDecoder, MpFormatConfig, MpMessageDecodeError, MpMessageDecodeKind},
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 手写动态 parser：把输入读成 owned 树并记录全部 SourceSpan
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 手写动态 parser 产出的 owned 树（覆盖动态值全部标量 kind 与容器）。
#[derive(Clone, Debug, PartialEq)]
enum AnyVal {
    Null,
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    Bool(bool),
    String(String),
    Bytes(Vec<u8>),
    Seq(Vec<AnyVal>),
    Map(Vec<(AnyVal, AnyVal)>),
}

/// 动态 parser 的最终输出：根值 + 按发出顺序记录的 `SourceSpan` 列表。
#[derive(Debug, PartialEq)]
struct AnyOutput {
    value_: AnyVal,
    spans_: Vec<(usize, usize)>,
}

/// 动态协议用例三元组简写：`(wire 字节, 期望值, 期望 span 序列)`。
type AnyCase = (Vec<u8>, AnyVal, Vec<(usize, usize)>);

/// 动态 parser 的显式栈帧。
enum AnyFrame {
    Seq {
        items_: Vec<AnyVal>,
    },
    Map {
        entries_: Vec<(AnyVal, AnyVal)>,
        key_: Option<AnyVal>,
    },
}

/// 手写动态状态机：`NeedAny` / `NeedAnyElemOrEnd` / `NeedAnyEntryOrEnd`。
struct AnyParser {
    stack_: Vec<AnyFrame>,
    root_: Option<AnyVal>,
    spans_: Vec<(usize, usize)>,
    action_: DecodeAction,
    done_: bool,
}

impl AnyParser {
    fn new_() -> Self {
        AnyParser {
            stack_: Vec::new(),
            root_: None,
            spans_: Vec::new(),
            action_: DecodeAction::NeedAny,
            done_: false,
        }
    }

    /// 把完成的值交付给父帧（或根），返回下一步动作。
    fn deliver_(&mut self, value: AnyVal) -> DecodeAction {
        match self.stack_.last_mut() {
            None => {
                self.root_ = Some(value);
                DecodeAction::Done
            }
            Some(AnyFrame::Seq { items_ }) => {
                items_.push(value);
                DecodeAction::NeedAnyElemOrEnd
            }
            Some(AnyFrame::Map { entries_, key_ }) => match key_.take() {
                None => {
                    *key_ = Some(value);
                    DecodeAction::NeedAny
                }
                Some(key) => {
                    entries_.push((key, value));
                    DecodeAction::NeedAnyEntryOrEnd
                }
            },
        }
    }

    /// 记录当前动作与完成标记。
    fn settle_(&mut self, action: DecodeAction) -> Result<DecodeAction, TrMessageError> {
        self.action_ = action;
        self.done_ = action == DecodeAction::Done;
        Ok(action)
    }
}

impl TrMessageDecoder for AnyParser {
    type Output = AnyOutput;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedAny
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.done_ {
            return Err(TrMessageError::UnexpectedToken);
        }
        match event {
            // 动态机遇到 Span 只记录，并返回当前动作（产品机随后发真正值事件）。
            TokenEvent::SourceSpan { start, end } => {
                self.spans_.push((start, end));
                Ok(self.action_)
            }
            TokenEvent::Null => {
                let action = self.deliver_(AnyVal::Null);
                self.settle_(action)
            }
            TokenEvent::Value { kind, value } => {
                let value = any_from_event_(kind, value).ok_or(TrMessageError::WrongType)?;
                let action = self.deliver_(value);
                self.settle_(action)
            }
            TokenEvent::SeqBegin { .. } => {
                self.stack_.push(AnyFrame::Seq { items_: Vec::new() });
                self.settle_(DecodeAction::NeedAnyElemOrEnd)
            }
            TokenEvent::MapBegin { .. } => {
                self.stack_.push(AnyFrame::Map {
                    entries_: Vec::new(),
                    key_: None,
                });
                self.settle_(DecodeAction::NeedAnyEntryOrEnd)
            }
            TokenEvent::SeqEnd => {
                let Some(AnyFrame::Seq { items_ }) = self.stack_.pop() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                let action = self.deliver_(AnyVal::Seq(items_));
                self.settle_(action)
            }
            TokenEvent::MapEnd => {
                let Some(AnyFrame::Map { entries_, key_ }) = self.stack_.pop() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                if key_.is_some() {
                    return Err(TrMessageError::UnexpectedToken);
                }
                let action = self.deliver_(AnyVal::Map(entries_));
                self.settle_(action)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.root_ {
            Some(value_) if self.done_ => Ok(AnyOutput {
                value_,
                spans_: self.spans_,
            }),
            _ => Err(self),
        }
    }
}

/// 把 `TokenEvent::Value` 的借用值转成 owned [`AnyVal`]。
fn any_from_event_(kind: TokenKind, value: ValueRef<'_>) -> Option<AnyVal> {
    Some(match (kind, value) {
        (TokenKind::Unit, ValueRef::Null) => AnyVal::Null,
        (TokenKind::U8, ValueRef::U8(value)) => AnyVal::U8(value),
        (TokenKind::U16, ValueRef::U16(value)) => AnyVal::U16(value),
        (TokenKind::U32, ValueRef::U32(value)) => AnyVal::U32(value),
        (TokenKind::U64, ValueRef::U64(value)) => AnyVal::U64(value),
        (TokenKind::I8, ValueRef::I8(value)) => AnyVal::I8(value),
        (TokenKind::I16, ValueRef::I16(value)) => AnyVal::I16(value),
        (TokenKind::I32, ValueRef::I32(value)) => AnyVal::I32(value),
        (TokenKind::I64, ValueRef::I64(value)) => AnyVal::I64(value),
        (TokenKind::F32, ValueRef::F32(value)) => AnyVal::F32(value),
        (TokenKind::F64, ValueRef::F64(value)) => AnyVal::F64(value),
        (TokenKind::Bool, ValueRef::Bool(value)) => AnyVal::Bool(value),
        (TokenKind::String, ValueRef::String(value)) => AnyVal::String(value.to_owned()),
        (TokenKind::Bytes, ValueRef::Bytes(value)) => AnyVal::Bytes(value.to_vec()),
        _ => return None,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动与断言辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 用 `window` 字节输入窗口驱动任意 parser，读到 `Success` 后取输出。
fn decode_parser_<P>(
    parser: P,
    input: &[u8],
    window: usize,
) -> Result<P::Output, MpMessageDecodeError>
where
    P: TrMessageDecoder,
{
    let mut decoder = MpDecoder::new(parser, MpFormatConfig::map_tag_default());
    let mut offset = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            let end = (offset + window).min(input.len());
            let chunk = &input[offset..end];
            match machine.feed(chunk) {
                Ok(DecodeMachineStatus::Progress { read, .. }) => {
                    offset += read;
                    assert!(
                        read > 0 || offset < input.len(),
                        "输入耗尽但仍需要更多字节（window={window}）"
                    );
                }
                Ok(DecodeMachineStatus::Success { read, .. }) => {
                    offset += read;
                    assert_eq!(offset, input.len(), "应当恰好消费全部输入字节");
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }
    decoder.try_into_output().map_err(|_| {
        MpMessageDecodeError::new(
            MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
            0usize,
            0usize,
        )
    })
}

/// 在 1 字节与整块窗口下分别解码动态值，并断言两者结果一致。
fn decode_any_both_windows_(input: &[u8]) -> (AnyOutput, AnyOutput) {
    let mut outputs = Vec::new();
    for window in [1usize, 64usize] {
        let output = decode_parser_(AnyParser::new_(), input, window)
            .unwrap_or_else(|error| panic!("window={window} 动态解码失败：{error}"));
        outputs.push(output);
    }
    let bulk = outputs.pop().expect("应有整块窗口结果");
    let one = outputs.pop().expect("应有 1 字节窗口结果");
    assert_eq!(one, bulk, "1 字节窗口与整块窗口结果必须一致");
    (one, bulk)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `NeedAny` 对全部标量 kind 与 nil 的 concrete kind 和 span。
/// Verify `NeedAny` concrete kinds and spans for every scalar kind and nil.
///
/// - 目标 / Goal：MP 各标量 tag 发出对应的 concrete `TokenKind`（整数按 tag 宽度、
///   float32/64、bool、str、bin），nil 发 `TokenEvent::Null`；每个值事件前发完整
///   `SourceSpan [0, len)`。
///   / Each MP scalar tag emits its concrete `TokenKind` (integers by tag width,
///   float32/64, bool, str, bin) and nil emits `TokenEvent::Null`; each value event
///   is preceded by a complete `SourceSpan [0, len)`.
/// - 手段 / Method：枚举 17 种 wire 样本，分别以 1 字节与整块窗口解码并比较。
///   / Enumerate 17 wire samples and decode each with 1-byte and bulk windows.
/// - 判定 / Criteria：解析出的 owned 值与期望相等；span 恰为 `[(0, len)]`；
///   两种窗口结果一致。
///   / Parsed owned values match; spans equal `[(0, len)]`; both windows agree.
#[test]
fn need_any_scalar_kinds_and_spans_() {
    let cases: Vec<(Vec<u8>, AnyVal)> = vec![
        (vec![0x07u8], AnyVal::U8(7u8)),
        (vec![0xccu8, 0x80u8], AnyVal::U8(128u8)),
        (vec![0xcdu8, 0x01u8, 0x2cu8], AnyVal::U16(300u16)),
        (
            vec![0xceu8, 0x00u8, 0x01u8, 0x00u8, 0x00u8],
            AnyVal::U32(65_536u32),
        ),
        (
            vec![
                0xcfu8, 0xffu8, 0xffu8, 0xffu8, 0xffu8, 0xffu8, 0xffu8, 0xffu8, 0xffu8,
            ],
            AnyVal::U64(u64::MAX),
        ),
        (vec![0xffu8], AnyVal::I8(-1i8)),
        (vec![0xd0u8, 0xdfu8], AnyVal::I8(-33i8)),
        (vec![0xd1u8, 0xffu8, 0x7fu8], AnyVal::I16(-129i16)),
        (
            vec![0xd2u8, 0x80u8, 0x00u8, 0x00u8, 0x00u8],
            AnyVal::I32(i32::MIN),
        ),
        (
            vec![
                0xd3u8, 0x00u8, 0x00u8, 0x00u8, 0x01u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8,
            ],
            AnyVal::I64(4_294_967_296i64),
        ),
        (
            vec![0xcau8, 0x3fu8, 0xc0u8, 0x00u8, 0x00u8],
            AnyVal::F32(1.5f32),
        ),
        (
            vec![
                0xcbu8, 0x3fu8, 0xf8u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8, 0x00u8,
            ],
            AnyVal::F64(1.5f64),
        ),
        (vec![0xc3u8], AnyVal::Bool(true)),
        (vec![0xc2u8], AnyVal::Bool(false)),
        (vec![0xa3u8, b'a', b'b', b'c'], AnyVal::String("abc".into())),
        (
            vec![0xc4u8, 0x02u8, 0x01u8, 0x02u8],
            AnyVal::Bytes(vec![1u8, 2u8]),
        ),
        (vec![0xc0u8], AnyVal::Null),
    ];
    for (input, expected) in cases {
        let (one, bulk) = decode_any_both_windows_(&input);
        assert_eq!(one.value_, expected, "input={input:02x?}");
        assert_eq!(bulk.value_, expected, "input={input:02x?}");
        let expected_span = vec![(0usize, input.len())];
        assert_eq!(one.spans_, expected_span, "input={input:02x?} 的 span 不符");
        assert_eq!(
            bulk.spans_, expected_span,
            "input={input:02x?} 的 span 不符"
        );
    }
}

/// 验证嵌套 map/array 的 `NeedAnyElemOrEnd` / `NeedAnyEntryOrEnd` 与 span 顺序。
/// Verify nested map/array element/entry actions and the span sequence.
///
/// - 目标 / Goal：解析 `{"a": [1, 2], "b": null}`；容器 begin 前 span 为
///   `{start, start}`，标量/key 前为完整 `[start, end)`，容器结束前为
///   `{end_offset, end_offset}`（MP 无结束字节）。
///   / Parse `{"a": [1, 2], "b": null}`; container begins carry `{start, start}`,
///   scalars/keys carry `[start, end)`, and container ends carry
///   `{end_offset, end_offset}` (MP has no end bytes).
/// - 手段 / Method：用 1 字节与整块窗口解码固定 wire，记录所有 span 并比较。
///   / Decode fixed wire under 1-byte and bulk windows, recording all spans.
/// - 判定 / Criteria：owned 树等于期望；span 序列精确等于手算的累计偏移序列。
///   / The owned tree matches and the span sequence equals the hand-computed
///   cumulative offsets.
#[test]
fn need_any_nested_map_seq_spans_() {
    // 0x82 | 0xa1 'a' | 0x92 0x01 0x02 | 0xa1 'b' | 0xc0
    let input = vec![
        0x82u8, 0xa1u8, b'a', 0x92u8, 0x01u8, 0x02u8, 0xa1u8, b'b', 0xc0u8,
    ];
    let expected_value = AnyVal::Map(vec![
        (
            AnyVal::String("a".into()),
            AnyVal::Seq(vec![AnyVal::U8(1u8), AnyVal::U8(2u8)]),
        ),
        (AnyVal::String("b".into()), AnyVal::Null),
    ]);
    // 偏移：0 map头；1..3 key "a"；3..4 array 头；4..5 元素1；5..6 元素2；
    // 6..8 key "b"；8..9 nil。
    let expected_spans = vec![
        (0usize, 0usize),
        (1usize, 3usize),
        (3usize, 3usize),
        (4usize, 5usize),
        (5usize, 6usize),
        (6usize, 6usize),
        (6usize, 8usize),
        (8usize, 9usize),
        (9usize, 9usize),
    ];
    let (one, bulk) = decode_any_both_windows_(&input);
    assert_eq!(one.value_, expected_value);
    assert_eq!(bulk.value_, expected_value);
    assert_eq!(one.spans_, expected_spans);
    assert_eq!(bulk.spans_, expected_spans);
}

/// 验证空容器与多字节容器头（array16/map16）的 span 与跨 feed 偏移。
/// Verify spans for empty containers and multi-byte container headers
/// (array16/map16) across feeds.
///
/// - 目标 / Goal：空 array/map 仍发 begin `{s, s}` 与 end `{e, e}` 两个 span；
///   `array16`/`map16` 头的多字节长度在 1 字节窗口下正确累计，begin 的 `start`
///   指向容器头首字节、元素 span 跳过整个头。
///   / Empty array/map still emit begin `{s, s}` and end `{e, e}` spans; the
///   multi-byte length of `array16`/`map16` headers accumulates correctly under a
///   1-byte window, the begin `start` points at the header's first byte, and
///   element spans skip the whole header.
/// - 手段 / Method：对四段固定 wire 以 1 字节与整块窗口解码，比较值与 span。
///   / Decode four fixed wires under 1-byte/bulk windows and compare values and
///   spans.
/// - 判定 / Criteria：值树与 span 序列等于手算期望；两种窗口一致。
///   / Value trees and span sequences equal the hand-computed expectations and
///   both windows agree.
#[test]
fn need_any_empty_and_multibyte_header_spans_() {
    let cases: Vec<AnyCase> = vec![
        (
            vec![0x90u8],
            AnyVal::Seq(Vec::new()),
            vec![(0usize, 0usize), (1usize, 1usize)],
        ),
        (
            vec![0x80u8],
            AnyVal::Map(Vec::new()),
            vec![(0usize, 0usize), (1usize, 1usize)],
        ),
        (
            vec![0xdcu8, 0x00u8, 0x02u8, 0x01u8, 0x02u8],
            AnyVal::Seq(vec![AnyVal::U8(1u8), AnyVal::U8(2u8)]),
            vec![
                (0usize, 0usize),
                (3usize, 4usize),
                (4usize, 5usize),
                (5usize, 5usize),
            ],
        ),
        (
            vec![0xdeu8, 0x00u8, 0x01u8, 0xa1u8, b'k', 0x01u8],
            AnyVal::Map(vec![(AnyVal::String("k".into()), AnyVal::U8(1u8))]),
            vec![
                (0usize, 0usize),
                (3usize, 5usize),
                (5usize, 6usize),
                (6usize, 6usize),
            ],
        ),
    ];
    for (input, expected_value, expected_spans) in cases {
        let (one, bulk) = decode_any_both_windows_(&input);
        assert_eq!(one.value_, expected_value, "input={input:02x?}");
        assert_eq!(bulk.value_, expected_value, "input={input:02x?}");
        assert_eq!(
            one.spans_, expected_spans,
            "input={input:02x?} 的 span 不符"
        );
        assert_eq!(
            bulk.spans_, expected_spans,
            "input={input:02x?} 的 span 不符"
        );
    }
}

/// 验证动态 map 接受任意标量 key（含 nil）并保留 entry 顺序。
/// Verify dynamic maps accept arbitrary scalar keys (including nil) and preserve
/// entry order.
///
/// - 目标 / Goal：String / 整数 / bool / float / bin / nil 都能作为动态 map key，
///   解析结果按 wire 顺序保留；key 与 value 各自在事件前发完整 span。
///   / String/integer/bool/float/bin/nil all work as dynamic map keys, entries
///   keep wire order, and key/value each emit a full span before their event.
/// - 手段 / Method：手拼 fixmap(6) wire，1 字节与整块窗口解码，记录 span。
///   / Build a fixmap(6) wire by hand, decode with 1-byte/bulk windows, record
///   spans.
/// - 判定 / Criteria：entry 列表与 span 序列都等于手算期望。
///   / Entry list and span sequence equal the hand-computed expectations.
#[test]
fn need_any_map_keys_accept_all_scalars_() {
    let mut input = vec![0x86u8];
    let mut expected_spans = vec![(0usize, 0usize)];
    let mut offset = 1usize;
    let push_key_value = |input: &mut Vec<u8>,
                          expected_spans: &mut Vec<(usize, usize)>,
                          offset: &mut usize,
                          key: &[u8],
                          value: u8| {
        let key_start = *offset;
        input.extend_from_slice(key);
        *offset += key.len();
        expected_spans.push((key_start, *offset));
        let value_start = *offset;
        input.push(value);
        *offset += 1usize;
        expected_spans.push((value_start, *offset));
    };
    push_key_value(
        &mut input,
        &mut expected_spans,
        &mut offset,
        &[0x07u8],
        0x01u8,
    );
    push_key_value(
        &mut input,
        &mut expected_spans,
        &mut offset,
        &[0xc3u8],
        0x02u8,
    );
    push_key_value(
        &mut input,
        &mut expected_spans,
        &mut offset,
        &[0xcau8, 0x3fu8, 0xc0u8, 0x00u8, 0x00u8],
        0x03u8,
    );
    push_key_value(
        &mut input,
        &mut expected_spans,
        &mut offset,
        &[0xc4u8, 0x01u8, 0xaau8],
        0x04u8,
    );
    push_key_value(
        &mut input,
        &mut expected_spans,
        &mut offset,
        &[0xc0u8],
        0x05u8,
    );
    push_key_value(
        &mut input,
        &mut expected_spans,
        &mut offset,
        &[0xa1u8, b'k'],
        0x06u8,
    );
    expected_spans.push((offset, offset));

    let expected_value = AnyVal::Map(vec![
        (AnyVal::U8(7u8), AnyVal::U8(1u8)),
        (AnyVal::Bool(true), AnyVal::U8(2u8)),
        (AnyVal::F32(1.5f32), AnyVal::U8(3u8)),
        (AnyVal::Bytes(vec![0xaau8]), AnyVal::U8(4u8)),
        (AnyVal::Null, AnyVal::U8(5u8)),
        (AnyVal::String("k".into()), AnyVal::U8(6u8)),
    ]);
    let (one, bulk) = decode_any_both_windows_(&input);
    assert_eq!(one.value_, expected_value);
    assert_eq!(bulk.value_, expected_value);
    assert_eq!(one.spans_, expected_spans);
    assert_eq!(bulk.spans_, expected_spans);
}

/// 验证动态 map 的复合 key（array / map）报 `UnsupportedMapKey`。
/// Verify composite dynamic-map keys (array/map) report `UnsupportedMapKey`.
///
/// - 目标 / Goal：key 位置出现 array 头时报 `MpMessageDecodeKind::UnsupportedMapKey`
///   （动态值模型不保存复合 key），错误 `sum` 指向 key 起始累计偏移。
///   / An array header at key position reports
///   `MpMessageDecodeKind::UnsupportedMapKey` (the dynamic value model has no
///   composite keys) with `sum` at the key's cumulative offset.
/// - 手段 / Method：构造 `fixmap(1)` + array key `[1]` + value `2`，1 字节与整块
///   窗口解码并断言错误。
///   / Build `fixmap(1)` + array key `[1]` + value `2`, decode with 1-byte/bulk
///   windows and assert the error.
/// - 判定 / Criteria：错误种类为 `UnsupportedMapKey`，`sum` 均为 1（key 起点）。
///   / The kind is `UnsupportedMapKey` and `sum` is 1 (key start) for both.
#[test]
fn dynamic_composite_key_reports_unsupported_map_key_() {
    let input = vec![0x81u8, 0x91u8, 0x01u8, 0x02u8];
    for window in [1usize, 64usize] {
        let error =
            decode_parser_(AnyParser::new_(), &input, window).expect_err("复合 key 必须报错");
        assert_eq!(
            error.kind(),
            MpMessageDecodeKind::UnsupportedMapKey,
            "window={window}"
        );
        assert_eq!(error.sum(), 1usize, "window={window} key 起点累计偏移");
        assert_eq!(error.attachment(), None, "格式错误没有错误附件");
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// typed Seq 帧 + 动态子机混用
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 模拟 `Vec<Value>` 的 derive 生成机：typed `NeedSeqBegin` 帧内嵌动态元素子机。
///
/// 元素子机用 [`AnyParser`] 实现（其 `start()` 是 `NeedAny`）；父机把子机 start
/// 动作原样转发，并在子机 `Done` 后创建下一个子机、再次返回 `NeedAny`——与
/// `denco-derive` 对动态用户元素的 `__other => __other` 转发一致。`SeqEnd` 由
/// MP 产品机按 typed Seq 帧的 `entries == count` 合成，且 typed 帧不发
/// `SourceSpan`。
struct VecAnyParser {
    items_: Vec<AnyVal>,
    spans_: Vec<(usize, usize)>,
    child_: Option<AnyParser>,
    child_started_: bool,
    started_: bool,
    done_: bool,
}

/// `VecAnyParser` 的最终输出：元素值 + 动态元素子机记录的全部 span。
#[derive(Debug, PartialEq)]
struct VecAnyOutput {
    items_: Vec<AnyVal>,
    spans_: Vec<(usize, usize)>,
}

impl VecAnyParser {
    fn new_() -> Self {
        VecAnyParser {
            items_: Vec::new(),
            spans_: Vec::new(),
            child_: None,
            child_started_: false,
            started_: false,
            done_: false,
        }
    }

    /// 创建下一个动态元素子机并返回其 `start()`（`NeedAny`）动作。
    fn begin_next_(&mut self) -> DecodeAction {
        let child = AnyParser::new_();
        let action = child.start();
        self.child_ = Some(child);
        self.child_started_ = false;
        action
    }
}

impl TrMessageDecoder for VecAnyParser {
    type Output = VecAnyOutput;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.done_ {
            return Err(TrMessageError::UnexpectedToken);
        }
        if !self.started_ {
            let TokenEvent::SeqBegin { .. } = event else {
                return Err(TrMessageError::UnexpectedToken);
            };
            self.started_ = true;
            return Ok(self.begin_next_());
        }
        // 与 derive 一致：子机尚未收到事件时先看是否是 typed Seq 的结束。
        if !self.child_started_ && matches!(event, TokenEvent::SeqEnd) {
            self.child_ = None;
            self.done_ = true;
            return Ok(DecodeAction::Done);
        }
        let action = match self.child_.as_mut() {
            Some(child) => child.on_event(event)?,
            None => return Err(TrMessageError::UnexpectedToken),
        };
        self.child_started_ = true;
        if action != DecodeAction::Done {
            return Ok(action);
        }
        let Some(child) = self.child_.take() else {
            return Err(TrMessageError::UnexpectedToken);
        };
        let output = child
            .finish()
            .map_err(|_| TrMessageError::UnexpectedToken)?;
        self.items_.push(output.value_);
        self.spans_.extend(output.spans_);
        Ok(self.begin_next_())
    }

    fn finish(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(VecAnyOutput {
                items_: self.items_,
                spans_: self.spans_,
            })
        } else {
            Err(self)
        }
    }
}

/// 验证 typed Seq 帧与动态元素子机混用时只对动态值发 `SourceSpan`。
/// Verify typed Seq frames mixed with dynamic element children only emit
/// `SourceSpan` for the dynamic values.
///
/// - 目标 / Goal：`[1, [2, 3], null]` 在 typed `NeedSeqBegin` 帧下解析为三个动态
///   元素；元素 span 完整，typed Seq 自身 begin/end 不发 span；空序列也不发 span。
///   / `[1, [2, 3], null]` parses as three dynamic elements under the typed
///   `NeedSeqBegin` frame; element spans are complete, the typed Seq itself emits
///   no begin/end span, and an empty sequence emits no spans either.
/// - 手段 / Method：用模拟 `Vec<Value>` 的 [`VecAnyParser`] 分别以 1 字节与整块
///   窗口解码 `[1, [2, 3], null]` 与空数组。
///   / Decode `[1, [2, 3], null]` and an empty array with [`VecAnyParser`] under
///   1-byte and bulk windows.
/// - 判定 / Criteria：解析结果与 span 序列等于手算期望；空数组结果为空且无 span；
///   两种窗口一致。
///   / Parsed results and span sequences equal the hand-computed expectations;
///   the empty array yields an empty result with no spans; both windows agree.
#[test]
fn typed_seq_frame_mixes_with_dynamic_elements_() {
    // 0x93 | 0x01 | 0x92 0x02 0x03 | 0xc0
    let input = vec![0x93u8, 0x01u8, 0x92u8, 0x02u8, 0x03u8, 0xc0u8];
    let expected = vec![
        AnyVal::U8(1u8),
        AnyVal::Seq(vec![AnyVal::U8(2u8), AnyVal::U8(3u8)]),
        AnyVal::Null,
    ];
    // 动态元素：1 在 1..2；内层 array 头在 2，元素 3..4 / 4..5，end=5；
    // nil 在 5..6。typed Seq 帧本身不产生 span。
    let expected_spans = vec![
        (1usize, 2usize),
        (2usize, 2usize),
        (3usize, 4usize),
        (4usize, 5usize),
        (5usize, 5usize),
        (5usize, 6usize),
    ];
    for window in [1usize, 64usize] {
        let output = decode_parser_(VecAnyParser::new_(), &input, window)
            .unwrap_or_else(|error| panic!("window={window} VecAny 解码失败：{error}"));
        assert_eq!(output.items_, expected, "window={window} 结果不符");
        assert_eq!(output.spans_, expected_spans, "window={window} span 不符");
    }

    // 空数组：typed Seq 帧的 begin/end 都不发 span。
    let empty = decode_parser_(VecAnyParser::new_(), &[0x90u8], 1usize).expect("空数组应解码成功");
    assert!(empty.items_.is_empty(), "空数组应得到空结果");
    assert!(empty.spans_.is_empty(), "typed Seq 帧不应发 span");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// typed Struct / Map 帧 + 动态字段值
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 模拟「typed struct + 动态 `Value` 字段」的混用解析器。
///
/// 父机 `start()` 为 `NeedStructBegin`，收到 `FieldKey` 后返回动态子机
/// [`AnyParser`] 的 `start()`（`NeedAny`），在子机 `Done` 后回到
/// `NeedFieldOrEnd`。与 derive 生成物对字段子机动作的转发一致。
struct StructAnyParser {
    child_: Option<AnyParser>,
    value_: Option<AnyVal>,
    spans_: Vec<(usize, usize)>,
    started_: bool,
    done_: bool,
}

impl StructAnyParser {
    fn new_() -> Self {
        StructAnyParser {
            child_: None,
            value_: None,
            spans_: Vec::new(),
            started_: false,
            done_: false,
        }
    }
}

impl TrMessageDecoder for StructAnyParser {
    type Output = AnyOutput;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: TagWidth::U16,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.done_ {
            return Err(TrMessageError::UnexpectedToken);
        }
        if !self.started_ {
            let TokenEvent::StructBegin { .. } = event else {
                return Err(TrMessageError::UnexpectedToken);
            };
            self.started_ = true;
            return Ok(DecodeAction::NeedFieldOrEnd);
        }
        if self.child_.is_none() && self.value_.is_none() {
            return match event {
                TokenEvent::FieldKey(FieldKey::Tag(_) | FieldKey::Name(_)) => {
                    let child = AnyParser::new_();
                    let action = child.start();
                    self.child_ = Some(child);
                    Ok(action)
                }
                TokenEvent::StructEnd => Err(TrMessageError::MissingField),
                _ => Err(TrMessageError::UnexpectedToken),
            };
        }
        if let Some(child) = self.child_.as_mut() {
            let action = child.on_event(event)?;
            if action != DecodeAction::Done {
                return Ok(action);
            }
            let Some(child) = self.child_.take() else {
                return Err(TrMessageError::UnexpectedToken);
            };
            let output = child
                .finish()
                .map_err(|_| TrMessageError::UnexpectedToken)?;
            self.value_ = Some(output.value_);
            self.spans_.extend(output.spans_);
            return Ok(DecodeAction::NeedFieldOrEnd);
        }
        match event {
            TokenEvent::StructEnd => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.value_ {
            Some(value_) if self.done_ => Ok(AnyOutput {
                value_,
                spans_: self.spans_,
            }),
            _ => Err(self),
        }
    }
}

/// 模拟「typed free map + 动态 `Value` value」的混用解析器（单 entry）。
///
/// key 走 typed `NeedEntryOrEnd { key: Value(String) }`（不发 span），value 返回
/// 动态子机 [`AnyParser`] 的 `start()`（`NeedAny`，发 span）。
struct MapAnyParser {
    child_: Option<AnyParser>,
    key_: Option<String>,
    value_: Option<AnyVal>,
    spans_: Vec<(usize, usize)>,
    started_: bool,
    done_: bool,
}

impl MapAnyParser {
    fn new_() -> Self {
        MapAnyParser {
            child_: None,
            key_: None,
            value_: None,
            spans_: Vec::new(),
            started_: false,
            done_: false,
        }
    }

    fn entry_action_() -> DecodeAction {
        DecodeAction::NeedEntryOrEnd {
            key: ElemKind::Value(TokenKind::String),
        }
    }
}

impl TrMessageDecoder for MapAnyParser {
    type Output = AnyOutput;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.done_ {
            return Err(TrMessageError::UnexpectedToken);
        }
        if !self.started_ {
            let TokenEvent::MapBegin { .. } = event else {
                return Err(TrMessageError::UnexpectedToken);
            };
            self.started_ = true;
            return Ok(Self::entry_action_());
        }
        if self.child_.is_none() && self.key_.is_none() {
            let TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } = event
            else {
                return Err(TrMessageError::UnexpectedToken);
            };
            self.key_ = Some(text.to_owned());
            let child = AnyParser::new_();
            let action = child.start();
            self.child_ = Some(child);
            return Ok(action);
        }
        if let Some(child) = self.child_.as_mut() {
            let action = child.on_event(event)?;
            if action != DecodeAction::Done {
                return Ok(action);
            }
            let Some(child) = self.child_.take() else {
                return Err(TrMessageError::UnexpectedToken);
            };
            let output = child
                .finish()
                .map_err(|_| TrMessageError::UnexpectedToken)?;
            self.value_ = Some(output.value_);
            self.spans_.extend(output.spans_);
            return Ok(Self::entry_action_());
        }
        match event {
            TokenEvent::MapEnd => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        if !self.done_ {
            return Err(self);
        }
        let Some(key) = self.key_.clone() else {
            return Err(self);
        };
        let Some(value_) = self.value_.clone() else {
            return Err(self);
        };
        Ok(AnyOutput {
            value_: AnyVal::Map(vec![(AnyVal::String(key), value_)]),
            spans_: self.spans_,
        })
    }
}

/// 验证 typed Struct 帧内嵌动态字段值时只对字段值发 `SourceSpan`。
/// Verify a typed Struct frame with a dynamic field value emits `SourceSpan` only
/// for the field value.
///
/// - 目标 / Goal：`{tag: <payload>}` 的 struct 头 / 字段 key / `StructEnd` 属于
///   typed 帧不发 span；字段值（标量 / 数组 / map / nil）由动态子机发完整 span，
///   字段计数与 struct 结束判定正确。
///   / The struct header/field key/`StructEnd` belong to the typed frame and emit
///   no spans; the field value (scalar/array/map/nil) emits complete spans through
///   the dynamic child, and field counting/struct termination work.
/// - 手段 / Method：分别用四种 payload 拼出 MapTag struct wire，以 1 字节与整块
///   窗口驱动 [`StructAnyParser`]。
///   / Build MapTag struct wires with four payloads and drive
///   [`StructAnyParser`] under 1-byte/bulk windows.
/// - 判定 / Criteria：解析出的值与 span 序列等于手算期望；两种窗口一致。
///   / Parsed values and span sequences equal the hand-computed expectations and
///   both windows agree.
#[test]
fn typed_struct_frame_mixes_with_dynamic_field_() {
    // struct wire: fixmap(1) + u16 tag(1) + payload
    let payloads: Vec<AnyCase> = vec![
        (vec![0x07u8], AnyVal::U8(7u8), vec![(4usize, 5usize)]),
        (
            vec![0x92u8, 0x01u8, 0x02u8],
            AnyVal::Seq(vec![AnyVal::U8(1u8), AnyVal::U8(2u8)]),
            vec![
                (4usize, 4usize),
                (5usize, 6usize),
                (6usize, 7usize),
                (7usize, 7usize),
            ],
        ),
        (
            vec![0x81u8, 0xa1u8, b'k', 0x01u8],
            AnyVal::Map(vec![(AnyVal::String("k".into()), AnyVal::U8(1u8))]),
            vec![
                (4usize, 4usize),
                (5usize, 7usize),
                (7usize, 8usize),
                (8usize, 8usize),
            ],
        ),
        (vec![0xc0u8], AnyVal::Null, vec![(4usize, 5usize)]),
    ];
    for (payload, expected_value, expected_spans) in payloads {
        let mut wire = vec![0x81u8, 0xcdu8, 0x00u8, 0x01u8];
        wire.extend_from_slice(&payload);
        for window in [1usize, 64usize] {
            let output = decode_parser_(StructAnyParser::new_(), &wire, window)
                .unwrap_or_else(|error| panic!("window={window} StructAny 解码失败：{error}"));
            assert_eq!(output.value_, expected_value, "window={window} 字段值不符");
            assert_eq!(output.spans_, expected_spans, "window={window} span 不符");
        }
    }
}

/// 验证 typed Map 帧内嵌动态 value 时只对 value 发 `SourceSpan`。
/// Verify a typed Map frame with a dynamic value emits `SourceSpan` only for the
/// value.
///
/// - 目标 / Goal：`{"k": [1, 2]}` 的 map 头与 key 属于 typed 帧不发 span；value
///   由动态子机发完整 span；entry 计数正确并在 value 完成后合成 `MapEnd`。
///   / The map header and key belong to the typed frame and emit no spans; the
///   value emits complete spans through the dynamic child, entry counting is
///   correct, and `MapEnd` is synthesized after the value completes.
/// - 手段 / Method：用 [`MapAnyParser`] 以 1 字节与整块窗口解码固定 wire。
///   / Decode fixed wire with [`MapAnyParser`] under 1-byte/bulk windows.
/// - 判定 / Criteria：值树与 span 序列等于手算期望；两种窗口一致。
///   / The value tree and span sequence equal the hand-computed expectations and
///   both windows agree.
#[test]
fn typed_map_frame_mixes_with_dynamic_value_() {
    let wire = vec![0x81u8, 0xa1u8, b'k', 0x92u8, 0x01u8, 0x02u8];
    let expected_value = AnyVal::Map(vec![(
        AnyVal::String("k".into()),
        AnyVal::Seq(vec![AnyVal::U8(1u8), AnyVal::U8(2u8)]),
    )]);
    // value array 头在 3..4，元素 4..5 / 5..6，结束标记在 6。
    let expected_spans = vec![
        (3usize, 3usize),
        (4usize, 5usize),
        (5usize, 6usize),
        (6usize, 6usize),
    ];
    for window in [1usize, 64usize] {
        let output = decode_parser_(MapAnyParser::new_(), &wire, window)
            .unwrap_or_else(|error| panic!("window={window} MapAny 解码失败：{error}"));
        assert_eq!(output.value_, expected_value, "window={window} 值不符");
        assert_eq!(output.spans_, expected_spans, "window={window} span 不符");
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码错误附件透传
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 在收到值事件时返回带附件语义错误的最小 parser。
struct AttachedErrorParser;

impl TrMessageDecoder for AttachedErrorParser {
    type Output = ();

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U8,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value { .. } => {
                let failure = TrMessageError::validation_failed("bad value").with_attachment(
                    ErrorAttachment::new()
                        .with_offset(5usize)
                        .with_violation("bad value"),
                );
                Err(failure)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        Ok(())
    }
}

/// 验证 `MpMessageDecodeError::attachment()` 透传 `Message` 变体的附件。
/// Verify `MpMessageDecodeError::attachment()` passes through the attachment of
/// the `Message` variant.
///
/// - 目标 / Goal：parser 在 `on_event` 返回带路径/偏移/校验消息的
///   `TrMessageError` 时，产品机包装成 `MpMessageDecodeKind::Message`，且
///   `attachment()` 返回同一附件；`Display` 保留消息层前缀并包含附件文本。
///   / When a parser returns a `TrMessageError` with path/offset/violation from
///   `on_event`, the product machine wraps it as `MpMessageDecodeKind::Message`,
///   `attachment()` returns the same attachment, and Display keeps the message
///   prefix while including the attachment text.
/// - 手段 / Method：用 [`AttachedErrorParser`] 解码 `[0x07]`，分别以 1 字节与
///   整块窗口读取错误并检查附件字段与 Display。
///   / Decode `[0x07]` with [`AttachedErrorParser`] under 1-byte/bulk windows,
///   then inspect attachment fields and Display.
/// - 判定 / Criteria：附件 `offset == Some(5)`、`violation == Some("bad value")`；
///   `Display` 包含语义错误与附件文本。
///   / Attachment offset is `Some(5)`, violation is `Some("bad value")`, and
///   Display contains the semantic error and attachment text.
#[test]
fn decode_error_attachment_passthrough_() {
    for window in [1usize, 64usize] {
        let error = decode_parser_(AttachedErrorParser, &[0x07u8], window)
            .expect_err("parser 返回 Err 时解码必须失败");
        assert_eq!(
            error.kind(),
            MpMessageDecodeKind::Message(TrMessageError::validation_failed("bad value")),
            "window={window}"
        );
        let attachment = error.attachment().expect("Message 错误应透传附件");
        assert_eq!(attachment.offset(), Some(5usize));
        assert_eq!(attachment.violation(), Some("bad value"));
        let rendered = error.to_string();
        assert!(
            rendered.contains("MessagePack 消息层语义错误"),
            "window={window}: {rendered}"
        );
        assert!(rendered.contains("校验失败：bad value"), "{rendered}");
        assert!(rendered.contains("位置 5"), "{rendered}");
    }
}
