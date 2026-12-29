//! JSON 动态协议（`NeedAny*` + `SourceSpan`）产品机级测试。
//!
//! 本文件用自包含的手写 parser 驱动 [`JsonMessageDecoder`]，无条件（不依赖
//! `abs_denco/dynamic` feature）验证共享协议里的动态动作与源位置事件：
//!
//! * [`DecodeAction::NeedAny`] / [`DecodeAction::NeedAnyElemOrEnd`] /
//!   [`DecodeAction::NeedAnyEntryOrEnd`] 读取任意 JSON 值（标量、显式 null、
//!   数组、对象、嵌套容器、空容器、保序且保留重复 key 的对象）；
//! * 动态动作下 `TokenEvent::SourceSpan` 的累计字节偏移：标量 `[start, end)`、
//!   容器 begin `{start, end: start}`、容器 end 前 `{end_offset, end_offset}`
//!   （`end_offset` 为消费 `]`/`}` 之后的累计偏移）、动态 map key 的
//!   `[key_start, key_end)`；1 字节窗口与整块窗口结果完全一致；
//! * typed 帧（struct 字段 / seq 元素 / map value）内嵌动态子机，以及 typed
//!   key 路径不产生 `SourceSpan`；
//! * 动态 map 的复合 / 非字符串 key、尾逗号、缺失冒号等格式错误定位；
//! * 动态数值的 canonical kind（`U64`/`I64`/`U128`/`I128`/`F64`）与超出 128 位
//!   整数 / 非有限浮点的错误种类。
//!
//! `Value` / `Recording` 等动态层 API 的 JSON 往返与 typed 重放见
//! `tests/dynamic_.rs`（`required-features = ["dynamic"]`）。

use std::vec::Vec;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine},
    message::{
        DecodeAction, ElemKind, FieldKey, TagWidth, TokenEvent, TokenKind, TrMessageDecoder,
        TrMessageError, ValueRef,
    },
};
use json_denco::{
    JsonDecodeKind,
    message::{
        JsonDecodeState, JsonFormatConfig, JsonMessageDecodeError, JsonMessageDecodeKind,
        JsonMessageDecoder,
    },
};

/// JSON 忽略 key 宽度；测试统一用固定占位值。
const JSON_TAG_WIDTH: TagWidth = TagWidth::U16;

/// 紧凑 JSON 的默认配置（本文件统一使用）。
fn config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 记录用事件 / 值快照
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 语义事件的 owned 快照（`ValueRef` 借用只在 `on_event` 内有效，记录时拷贝）。
#[derive(Clone, Debug, PartialEq)]
enum OwnedValue {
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
    Bool(bool),
    Char(char),
    String(String),
    Bytes(Vec<u8>),
    Null,
}

impl From<ValueRef<'_>> for OwnedValue {
    fn from(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::U8(value) => OwnedValue::U8(value),
            ValueRef::U16(value) => OwnedValue::U16(value),
            ValueRef::U32(value) => OwnedValue::U32(value),
            ValueRef::U64(value) => OwnedValue::U64(value),
            ValueRef::U128(value) => OwnedValue::U128(value),
            ValueRef::I8(value) => OwnedValue::I8(value),
            ValueRef::I16(value) => OwnedValue::I16(value),
            ValueRef::I32(value) => OwnedValue::I32(value),
            ValueRef::I64(value) => OwnedValue::I64(value),
            ValueRef::I128(value) => OwnedValue::I128(value),
            ValueRef::F32(value) => OwnedValue::F32(value),
            ValueRef::F64(value) => OwnedValue::F64(value),
            ValueRef::Bool(value) => OwnedValue::Bool(value),
            ValueRef::Char(value) => OwnedValue::Char(value),
            ValueRef::String(value) => OwnedValue::String(value.to_owned()),
            ValueRef::Bytes(value) => OwnedValue::Bytes(value.to_vec()),
            ValueRef::Null => OwnedValue::Null,
        }
    }
}

/// 记录下来的语义事件（含 `SourceSpan`），用于断言事件顺序与偏移。
#[derive(Clone, Debug, PartialEq)]
enum LoggedEvent {
    SourceSpan {
        start_: usize,
        end_: usize,
    },
    Value {
        kind_: TokenKind,
        value_: OwnedValue,
    },
    Null,
    SeqBegin {
        count_: Option<usize>,
    },
    SeqEnd,
    MapBegin {
        count_: Option<usize>,
    },
    MapEnd,
    StructBegin {
        count_: Option<usize>,
    },
    StructEnd,
    FieldKey(String),
}

/// 把 `TokenEvent` 拷贝成可比较的快照；本文件不处理的 typed 事件返回 `None`。
fn snapshot_(event: TokenEvent<'_>) -> Option<LoggedEvent> {
    match event {
        TokenEvent::SourceSpan { start, end } => Some(LoggedEvent::SourceSpan {
            start_: start,
            end_: end,
        }),
        TokenEvent::Value { kind, value } => Some(LoggedEvent::Value {
            kind_: kind,
            value_: OwnedValue::from(value),
        }),
        TokenEvent::Null => Some(LoggedEvent::Null),
        TokenEvent::SeqBegin { count } => Some(LoggedEvent::SeqBegin { count_: count }),
        TokenEvent::SeqEnd => Some(LoggedEvent::SeqEnd),
        TokenEvent::MapBegin { count } => Some(LoggedEvent::MapBegin { count_: count }),
        TokenEvent::MapEnd => Some(LoggedEvent::MapEnd),
        TokenEvent::StructBegin { count } => Some(LoggedEvent::StructBegin { count_: count }),
        TokenEvent::StructEnd => Some(LoggedEvent::StructEnd),
        TokenEvent::FieldKey(FieldKey::Name(name)) => Some(LoggedEvent::FieldKey(name.to_owned())),
        _ => None,
    }
}

/// 动态值的中立树（仅测试断言用；保序且保留重复 key）。
#[derive(Clone, Debug, PartialEq)]
enum Tree {
    Null,
    Bool(bool),
    U64(u64),
    I64(i64),
    U128(u128),
    I128(i128),
    F64(f64),
    String(String),
    Seq(Vec<Tree>),
    Map(Vec<(String, Tree)>),
}

/// 把动态值事件载荷映射成树节点；只接受 canonical kind，其余视为协议违例。
fn tree_from_value_(value: ValueRef<'_>) -> Result<Tree, TrMessageError> {
    match value {
        ValueRef::U64(value) => Ok(Tree::U64(value)),
        ValueRef::I64(value) => Ok(Tree::I64(value)),
        ValueRef::U128(value) => Ok(Tree::U128(value)),
        ValueRef::I128(value) => Ok(Tree::I128(value)),
        ValueRef::F64(value) => Ok(Tree::F64(value)),
        ValueRef::Bool(value) => Ok(Tree::Bool(value)),
        ValueRef::String(value) => Ok(Tree::String(value.to_owned())),
        ValueRef::Null => Ok(Tree::Null),
        _ => Err(TrMessageError::WrongType),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// EOF 视为 token 层截断的合成错误。
fn eof_error_(consumed: usize) -> JsonMessageDecodeError {
    JsonMessageDecodeError::new(
        JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
        0usize,
        consumed,
    )
}

/// 用给定窗口驱动 `JsonMessageDecoder` 到成功或错误（不调用 `parser.finish()`）。
fn drive_<P: TrMessageDecoder>(
    parser: &mut P,
    bytes: &[u8],
    window: usize,
    config: &JsonFormatConfig,
) -> Result<(), JsonMessageDecodeError> {
    assert!(window > 0usize, "窗口必须至少 1 字节");
    let mut state = JsonDecodeState::new();
    let mut offset = 0usize;
    let mut machine = JsonMessageDecoder::new(parser, &mut state, config);
    loop {
        if offset >= bytes.len() {
            return Err(eof_error_(offset));
        }
        let end = (offset + window).min(bytes.len());
        match machine.feed(&bytes[offset..end]) {
            Ok(DecodeMachineStatus::Progress { read, .. }) => {
                assert!(read > 0usize, "输入未耗尽时必须推进");
                assert!(read <= end - offset, "read 不应超过当前窗口");
                offset += read;
            }
            Ok(DecodeMachineStatus::Success { .. }) => return Ok(()),
            Err(error) => {
                let read = error.read();
                assert!(read <= end - offset, "错误 read 不应超过当前窗口");
                return Err(error);
            }
        }
    }
}

fn span_(start: usize, end: usize) -> LoggedEvent {
    LoggedEvent::SourceSpan {
        start_: start,
        end_: end,
    }
}

fn value_u64_(value: u64) -> LoggedEvent {
    LoggedEvent::Value {
        kind_: TokenKind::U64,
        value_: OwnedValue::U64(value),
    }
}

fn value_bool_(value: bool) -> LoggedEvent {
    LoggedEvent::Value {
        kind_: TokenKind::Bool,
        value_: OwnedValue::Bool(value),
    }
}

fn value_str_(text: &str) -> LoggedEvent {
    LoggedEvent::Value {
        kind_: TokenKind::String,
        value_: OwnedValue::String(text.to_owned()),
    }
}

fn seq_begin_() -> LoggedEvent {
    LoggedEvent::SeqBegin { count_: None }
}

fn map_begin_() -> LoggedEvent {
    LoggedEvent::MapBegin { count_: None }
}

fn seq_end_() -> LoggedEvent {
    LoggedEvent::SeqEnd
}

fn map_end_() -> LoggedEvent {
    LoggedEvent::MapEnd
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 根动态 parser：完整动态协议状态机（含显式栈）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 动态容器帧。
enum DynFrame {
    Seq {
        items_: Vec<Tree>,
    },
    Map {
        entries_: Vec<(String, Tree)>,
        key_: Option<String>,
    },
}

/// 手写动态 parser：把 `NeedAny*` 事件组装成 [`Tree`] 并记录全部事件。
struct DynamicParser {
    events_: Vec<LoggedEvent>,
    frames_: Vec<DynFrame>,
    root_: Option<Tree>,
    last_action_: DecodeAction,
    done_: bool,
}

impl DynamicParser {
    fn new_() -> Self {
        DynamicParser {
            events_: Vec::new(),
            frames_: Vec::new(),
            root_: None,
            last_action_: DecodeAction::NeedAny,
            done_: false,
        }
    }

    /// 当前是否位于动态 map 的 key 位置。
    fn expecting_key_(&self) -> bool {
        matches!(self.frames_.last(), Some(DynFrame::Map { key_: None, .. }))
    }

    /// 把一个完成的值放入当前容器槽并返回下一动作。
    fn insert_value_(&mut self, tree: Tree) -> DecodeAction {
        match self.frames_.last_mut() {
            Some(DynFrame::Seq { items_ }) => {
                items_.push(tree);
                DecodeAction::NeedAnyElemOrEnd
            }
            Some(DynFrame::Map { entries_, key_ }) => {
                let key = key_.take().expect("动态 map 的 value 前必须已有 key");
                entries_.push((key, tree));
                DecodeAction::NeedAnyEntryOrEnd
            }
            None => {
                assert!(self.root_.is_none(), "根值只应写入一次");
                self.root_ = Some(tree);
                self.done_ = true;
                DecodeAction::Done
            }
        }
    }

    fn handle_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if let Some(logged) = snapshot_(event) {
            self.events_.push(logged);
        }
        // `SourceSpan` 只记录并返回当前动作（不改变状态机）。
        if matches!(event, TokenEvent::SourceSpan { .. }) {
            return Ok(self.last_action_);
        }
        let action = match event {
            TokenEvent::Value { kind: _, value } => {
                if self.expecting_key_() {
                    match OwnedValue::from(value) {
                        OwnedValue::String(text) => {
                            if let Some(DynFrame::Map { key_, .. }) = self.frames_.last_mut() {
                                *key_ = Some(text);
                            }
                            DecodeAction::NeedAny
                        }
                        _ => return Err(TrMessageError::WrongType),
                    }
                } else {
                    self.insert_value_(tree_from_value_(value)?)
                }
            }
            TokenEvent::Null => {
                if self.expecting_key_() {
                    return Err(TrMessageError::WrongType);
                }
                self.insert_value_(Tree::Null)
            }
            TokenEvent::SeqBegin { .. } => {
                if self.expecting_key_() {
                    return Err(TrMessageError::WrongType);
                }
                self.frames_.push(DynFrame::Seq { items_: Vec::new() });
                DecodeAction::NeedAnyElemOrEnd
            }
            TokenEvent::MapBegin { .. } => {
                if self.expecting_key_() {
                    return Err(TrMessageError::WrongType);
                }
                self.frames_.push(DynFrame::Map {
                    entries_: Vec::new(),
                    key_: None,
                });
                DecodeAction::NeedAnyEntryOrEnd
            }
            TokenEvent::SeqEnd => {
                let Some(DynFrame::Seq { items_ }) = self.frames_.pop() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                self.insert_value_(Tree::Seq(items_))
            }
            TokenEvent::MapEnd => {
                let Some(DynFrame::Map { entries_, key_ }) = self.frames_.pop() else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                if key_.is_some() {
                    return Err(TrMessageError::UnexpectedToken);
                }
                self.insert_value_(Tree::Map(entries_))
            }
            _ => return Err(TrMessageError::UnexpectedToken),
        };
        self.last_action_ = action;
        Ok(action)
    }
}

impl TrMessageDecoder for DynamicParser {
    type Output = Tree;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        self.last_action_
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        self.handle_(event)
    }

    fn finish(self) -> Result<Tree, Self> {
        if self.done_ && self.frames_.is_empty() {
            match self.root_ {
                Some(tree) => Ok(tree),
                None => Err(self),
            }
        } else {
            Err(self)
        }
    }
}

/// 用给定窗口解码一个动态值，返回结果与事件日志。
fn decode_dynamic_(
    input: &[u8],
    window: usize,
) -> (Result<Tree, JsonMessageDecodeError>, Vec<LoggedEvent>) {
    let config = config_();
    let mut parser = DynamicParser::new_();
    let outcome = drive_(&mut parser, input, window, &config);
    let events = parser.events_.clone();
    let result = match outcome {
        Ok(()) => parser.finish().map_err(|_| eof_error_(input.len())),
        Err(error) => Err(error),
    };
    (result, events)
}

/// 同时用整块窗口与 1 字节窗口解码，断言两者树与事件日志完全一致。
fn decode_both_windows_(input: &[u8]) -> (Tree, Vec<LoggedEvent>) {
    let (full, full_events) = decode_dynamic_(input, input.len().max(1usize));
    let (single, single_events) = decode_dynamic_(input, 1usize);
    assert_eq!(single, full, "1 字节窗口与整块窗口的树必须一致");
    assert_eq!(
        single_events, full_events,
        "1 字节窗口与整块窗口的事件必须一致"
    );
    (full.expect("动态解码应当成功"), full_events)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：动态值、canonical kind 与 SourceSpan
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 动态标量的 canonical kind 与逐元素 `SourceSpan`。
/// Verify canonical kinds of JSON dynamic scalars and per-element `SourceSpan`s.
///
/// - 目标 / Goal：`"..."`→`String`、`true/false`→`Bool`；非负整数优先 `U64`
///   （装不下再 `U128`）、负整数优先 `I64`（装不下再 `I128`）、小数/指数为
///   `F64`；每个标量（或 null）前都有 `[start, end)` span，根数组 begin/end 前
///   分别有 `{start, start}` 与 `{end_offset, end_offset}` span。
///   / Strings map to `String`, booleans to `Bool`, non-negative integers prefer
///   `U64` (else `U128`), negative integers prefer `I64` (else `I128`), and
///   fractions/exponents map to `F64`; every scalar/null is preceded by its
///   `[start, end)` span, with container begin/end marker spans.
/// - 手段 / Method：1 字节窗口与整块窗口分别解码一个含全部标量种类的数组，
///   按 token 文本逐个核对事件顺序与 span 偏移。
///   / Decode an array covering every scalar family with a 1-byte and a full
///   window, and check event order and spans against the token texts.
/// - 判定 / Criteria：树与 canonical kind 完全匹配；每个 `SourceSpan` 的
///   `(start, end)` 恰为该 token 在输入中的字节区间；两种窗口结果一致。
///   / The tree/kinds match; every span is exactly the token's byte range; both
///   windows produce identical results.
#[test]
fn dynamic_scalar_canonical_kinds_and_spans_() {
    let tokens: [&str; 15usize] = [
        "null",
        "true",
        "false",
        "0",
        "-0",
        "42",
        "-7",
        "18446744073709551615",
        "18446744073709551616",
        "-9223372036854775808",
        "-9223372036854775809",
        "1.5",
        "1e3",
        "\"hi\"",
        "\"a\\\"b\"",
    ];
    let input = format!("[{}]", tokens.join(","));
    let input = input.as_bytes();
    let (tree, events) = decode_both_windows_(input);

    let expected_tree = Tree::Seq(vec![
        Tree::Null,
        Tree::Bool(true),
        Tree::Bool(false),
        Tree::U64(0u64),
        Tree::I64(0i64),
        Tree::U64(42u64),
        Tree::I64(-7i64),
        Tree::U64(u64::MAX),
        Tree::U128(u128::from(u64::MAX) + 1u128),
        Tree::I64(i64::MIN),
        Tree::I128(i128::from(i64::MIN) - 1i128),
        Tree::F64(1.5f64),
        Tree::F64(1000.0f64),
        Tree::String("hi".to_owned()),
        Tree::String("a\"b".to_owned()),
    ]);
    assert_eq!(tree, expected_tree, "动态标量树的 canonical kind 不符");

    assert_eq!(
        events.first(),
        Some(&span_(0usize, 0usize)),
        "根数组 begin span 应为 (0,0)"
    );
    assert_eq!(
        events.get(1usize),
        Some(&seq_begin_()),
        "根数组应发 SeqBegin"
    );
    let end_offset = input.len();
    assert_eq!(
        events.get(events.len() - 2usize),
        Some(&span_(end_offset, end_offset)),
        "根数组 end span 应为 (结束偏移, 结束偏移)"
    );
    assert_eq!(events.last(), Some(&seq_end_()), "根数组应发 SeqEnd");

    // 按 token 文本逐个核对 span：输入为紧凑数组 `[t0,t1,...]`。
    let mut pos = 1usize;
    for (index, token) in tokens.iter().enumerate() {
        let event_index = 2usize + index * 2usize;
        let expected_span = span_(pos, pos + token.len());
        assert_eq!(
            events.get(event_index),
            Some(&expected_span),
            "第 {index} 个 token {token:?} 的 span 不符"
        );
        let logged = events
            .get(event_index + 1usize)
            .expect("每个标量都有值事件");
        match (index, logged) {
            (0usize, LoggedEvent::Null) => {}
            (1usize, event) => assert_eq!(event, &value_bool_(true)),
            (2usize, event) => assert_eq!(event, &value_bool_(false)),
            (3usize, event) => assert_eq!(event, &value_u64_(0u64)),
            (4usize, event) => assert_eq!(
                event,
                &LoggedEvent::Value {
                    kind_: TokenKind::I64,
                    value_: OwnedValue::I64(0i64),
                }
            ),
            (5usize, event) => assert_eq!(event, &value_u64_(42u64)),
            (6usize, event) => assert_eq!(
                event,
                &LoggedEvent::Value {
                    kind_: TokenKind::I64,
                    value_: OwnedValue::I64(-7i64),
                }
            ),
            (7usize, event) => assert_eq!(event, &value_u64_(u64::MAX)),
            (8usize, event) => assert_eq!(
                event,
                &LoggedEvent::Value {
                    kind_: TokenKind::U128,
                    value_: OwnedValue::U128(u128::from(u64::MAX) + 1u128),
                }
            ),
            (9usize, event) => assert_eq!(
                event,
                &LoggedEvent::Value {
                    kind_: TokenKind::I64,
                    value_: OwnedValue::I64(i64::MIN),
                }
            ),
            (10usize, event) => assert_eq!(
                event,
                &LoggedEvent::Value {
                    kind_: TokenKind::I128,
                    value_: OwnedValue::I128(i128::from(i64::MIN) - 1i128),
                }
            ),
            (11usize, event) => assert_eq!(
                event,
                &LoggedEvent::Value {
                    kind_: TokenKind::F64,
                    value_: OwnedValue::F64(1.5f64),
                }
            ),
            (12usize, event) => assert_eq!(
                event,
                &LoggedEvent::Value {
                    kind_: TokenKind::F64,
                    value_: OwnedValue::F64(1000.0f64),
                }
            ),
            (13usize, event) => assert_eq!(event, &value_str_("hi")),
            (14usize, event) => assert_eq!(event, &value_str_("a\"b")),
            _ => unreachable!("case 已穷尽"),
        }
        pos += token.len() + 1usize;
    }
}

/// 验证动态对象 / 嵌套容器的事件顺序、key span 与重复 key 保留。
/// Verify event order, key spans and duplicate-key preservation for dynamic
/// objects and nested containers.
///
/// - 目标 / Goal：容器 begin 前 span 为 `{start, start}`、结束前为
///   `{end_offset, end_offset}`；动态 map 的字符串 key 也带 `[start, end)` span
///   且先于 key 的 `Value` 事件；对象保序并保留重复 key。
///   / Container begin spans are `{start, start}`, end markers are
///   `{end_offset, end_offset}`, dynamic string keys carry `[start, end)` spans
///   before their `Value` events, and objects keep order and duplicate keys.
/// - 手段 / Method：1 字节窗口与整块窗口解码两种对象字面量，逐事件断言完整日志。
///   / Decode two object literals with 1-byte and full windows and assert the
///   complete event log.
/// - 判定 / Criteria：事件日志与人工计算的 span/事件序列逐项相等；重复 key
///   按出现顺序保留。
///   / The event log equals the manually computed sequence and duplicate keys are
///   kept in order.
#[test]
fn dynamic_nested_containers_spans_and_duplicate_keys_() {
    let input = br#"{"a":[1,true,null],"b":{}}"#;
    let (tree, events) = decode_both_windows_(input);
    assert_eq!(
        tree,
        Tree::Map(vec![
            (
                "a".to_owned(),
                Tree::Seq(vec![Tree::U64(1u64), Tree::Bool(true), Tree::Null]),
            ),
            ("b".to_owned(), Tree::Map(Vec::new())),
        ])
    );
    let expected = vec![
        span_(0usize, 0usize),
        map_begin_(),
        span_(1usize, 4usize),
        value_str_("a"),
        span_(5usize, 5usize),
        seq_begin_(),
        span_(6usize, 7usize),
        value_u64_(1u64),
        span_(8usize, 12usize),
        value_bool_(true),
        span_(13usize, 17usize),
        LoggedEvent::Null,
        span_(18usize, 18usize),
        seq_end_(),
        span_(19usize, 22usize),
        value_str_("b"),
        span_(23usize, 23usize),
        map_begin_(),
        span_(25usize, 25usize),
        map_end_(),
        span_(26usize, 26usize),
        map_end_(),
    ];
    assert_eq!(events, expected, "嵌套对象的事件与 span 不符");

    let duplicate = br#"{"a":1,"a":2}"#;
    let (dup_tree, dup_events) = decode_both_windows_(duplicate);
    assert_eq!(
        dup_tree,
        Tree::Map(vec![
            ("a".to_owned(), Tree::U64(1u64)),
            ("a".to_owned(), Tree::U64(2u64)),
        ]),
        "重复 key 必须按出现顺序保留"
    );
    assert_eq!(
        dup_events,
        vec![
            span_(0usize, 0usize),
            map_begin_(),
            span_(1usize, 4usize),
            value_str_("a"),
            span_(5usize, 6usize),
            value_u64_(1u64),
            span_(7usize, 10usize),
            value_str_("a"),
            span_(11usize, 12usize),
            value_u64_(2u64),
            span_(13usize, 13usize),
            map_end_(),
        ],
        "重复 key 对象的 span 序列不符"
    );
}

/// 验证空数组 / 空对象也发出成对的 begin/end `SourceSpan`。
/// Verify empty arrays/objects still emit paired begin/end `SourceSpan`s.
///
/// - 目标 / Goal：`[]` 的 begin span 是 `(0,0)`、end span 是 `(2,2)`；`{}` 同理；
///   空容器不产生元素事件。
///   / `[]` has begin span `(0,0)` and end span `(2,2)`; `{}` likewise; neither
///   emits element events.
/// - 手段 / Method：1 字节窗口与整块窗口分别解码 `[]` 与 `{}` 并比较完整日志。
///   / Decode `[]` and `{}` with both windows and compare the complete logs.
/// - 判定 / Criteria：事件日志恰为 4 个事件，树为空容器。
///   / Each log has exactly four events and the tree is the empty container.
#[test]
fn dynamic_empty_containers_emit_paired_spans_() {
    let (empty_seq, seq_events) = decode_both_windows_(b"[]");
    assert_eq!(empty_seq, Tree::Seq(Vec::new()));
    assert_eq!(
        seq_events,
        vec![
            span_(0usize, 0usize),
            seq_begin_(),
            span_(2usize, 2usize),
            seq_end_(),
        ]
    );

    let (empty_map, map_events) = decode_both_windows_(b"{}");
    assert_eq!(empty_map, Tree::Map(Vec::new()));
    assert_eq!(
        map_events,
        vec![
            span_(0usize, 0usize),
            map_begin_(),
            span_(2usize, 2usize),
            map_end_(),
        ]
    );
}

/// 验证根位置动态标量 / 显式 null 的 `SourceSpan`（无父容器帧）。
/// Verify `SourceSpan`s for root-level dynamic scalars and explicit null (no
/// parent container frame).
///
/// - 目标 / Goal：根位置 `null` / `true` / `"hi"` / `42 ` 只产生一次 `[start, end)`
///   span 与对应值事件，不产生容器事件；顶层数字用尾部空白作为结束边界。
///   / Root `null` / `true` / `"hi"` / `42 ` emit exactly one `[start, end)`
///   span and the value event with no container events; a trailing space bounds
///   the top-level number.
/// - 手段 / Method：以 1 字节窗口与整块窗口解码每个输入并比较完整日志。
///   / Decode each input with 1-byte and full windows and compare complete logs.
/// - 判定 / Criteria：事件日志与树精确匹配，1 字节窗口与整块窗口一致。
///   / Event logs and trees match exactly and both windows agree.
#[test]
fn dynamic_root_scalar_spans_() {
    let cases: [(&[u8], Tree, Vec<LoggedEvent>); 4usize] = [
        (
            b"null",
            Tree::Null,
            vec![span_(0usize, 4usize), LoggedEvent::Null],
        ),
        (
            b"true",
            Tree::Bool(true),
            vec![span_(0usize, 4usize), value_bool_(true)],
        ),
        (
            b"\"hi\"",
            Tree::String("hi".to_owned()),
            vec![span_(0usize, 4usize), value_str_("hi")],
        ),
        (
            b"42 ",
            Tree::U64(42u64),
            vec![span_(0usize, 2usize), value_u64_(42u64)],
        ),
    ];
    for (input, expected_tree, expected_events) in cases {
        let (tree, events) = decode_both_windows_(input);
        assert_eq!(
            tree,
            expected_tree,
            "根标量 {:?} 的树不符",
            String::from_utf8_lossy(input)
        );
        assert_eq!(
            events,
            expected_events,
            "根标量 {:?} 的事件/span 不符",
            String::from_utf8_lossy(input)
        );
    }
}

/// 验证 1 字节窗口下转义字符串与嵌套 null 的 span 覆盖完整 token 字节。
/// Verify escaped strings and nested nulls keep full-token spans under a 1-byte
/// window.
///
/// - 目标 / Goal：`"x\n"` 与 `"\u4e2d"` 的 span 覆盖含反斜杠转义的完整源字节；
///   嵌套数组/对象/`null` 的组合在 1 字节窗口下与整块窗口一致。
///   / Escaped strings' spans cover the full escaped source bytes; a nested
///   mix of arrays/objects/`null` matches between 1-byte and full windows.
/// - 手段 / Method：以 1 字节窗口与整块窗口分别解码并断言树与完整日志。
///   / Decode with both windows and assert tree and full log.
/// - 判定 / Criteria：树与日志逐项相等，字符串 span 起点/终点与源文本位置一致。
///   / Tree and log are identical and string spans match source positions.
#[test]
fn dynamic_escaped_strings_spans_under_one_byte_window_() {
    let input = br#"{"s":"x\n","u":"\u4e2d","n":[null,{"z":false}]}"#;
    let (tree, events) = decode_both_windows_(input);
    assert_eq!(
        tree,
        Tree::Map(vec![
            ("s".to_owned(), Tree::String("x\n".to_owned())),
            ("u".to_owned(), Tree::String("中".to_owned())),
            (
                "n".to_owned(),
                Tree::Seq(vec![
                    Tree::Null,
                    Tree::Map(vec![("z".to_owned(), Tree::Bool(false))]),
                ]),
            ),
        ])
    );
    // `"x\n"` 在输入中的起始位置是 `{"s":` 之后；span 必须覆盖含 `\n` 转义的 5 字节。
    let s_start = input
        .windows(5usize)
        .position(|window| window == b"\"x\\n\"")
        .expect("输入必须包含转义字符串");
    let s_event = events
        .iter()
        .position(|event| *event == span_(s_start, s_start + 5usize))
        .expect("转义字符串必须带覆盖完整源字节的 span");
    assert_eq!(events[s_event + 1usize], value_str_("x\n"));
    // `"\u4e2d"` 共 8 字节（含两侧引号与 `\u` 转义）。
    let u_start = input
        .windows(8usize)
        .position(|window| window == b"\"\\u4e2d\"")
        .expect("输入必须包含 \\u 转义字符串");
    let u_event = events
        .iter()
        .position(|event| *event == span_(u_start, u_start + 8usize))
        .expect("\\u 转义字符串必须带覆盖完整源字节的 span");
    assert_eq!(events[u_event + 1usize], value_str_("中"));
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：动态格式错误与数值边界
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证动态路径上的非法 JSON 语法错误种类与绝对偏移。
/// Verify token-layer syntax error kinds and absolute offsets on dynamic paths.
///
/// - 目标 / Goal：尾逗号、动态 map 的复合/非字符串/null key、缺失冒号、缺失
///   逗号、value 位置出现 `}` 都报 `Token(InvalidSyntax)`，且 `sum()` 指向出错
///   字节的累计偏移；1 字节窗口与整块窗口一致。
///   / Trailing commas, composite/non-string/null dynamic map keys, a missing
///   colon/comma, and `}` at a value position all report
///   `Token(InvalidSyntax)` with `sum()` at the offending byte, identically for
///   1-byte and full windows.
/// - 手段 / Method：对每组 `(输入, 出错字节偏移)` 分别以两种窗口解码并断言错误。
///   / Decode each `(input, offending offset)` case with both windows.
/// - 判定 / Criteria：错误种类与 `sum()` 精确匹配；两种窗口结果相同。
///   / Kind and `sum()` match exactly and both windows agree.
#[test]
fn dynamic_invalid_syntax_offsets_() {
    let cases: [(&[u8], usize); 8usize] = [
        (b"[1,]", 3usize),
        (b"{\"a\":1,}", 7usize),
        (b"{[1]:2}", 1usize),
        (b"{null:1}", 1usize),
        (b"{1:2}", 1usize),
        (b"{\"a\" 1}", 5usize),
        (b"{\"a\":}", 5usize),
        (b"[1 2]", 3usize),
    ];
    for (input, expected_offset) in cases {
        for window in [1usize, input.len()] {
            let (result, _) = decode_dynamic_(input, window);
            let error = result.expect_err("非法 JSON 必须被拒绝");
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax),
                "输入 {:?}（窗口 {}）的错误种类不符",
                String::from_utf8_lossy(input),
                window
            );
            assert_eq!(
                error.sum(),
                expected_offset,
                "输入 {:?}（窗口 {}）的错误绝对偏移不符",
                String::from_utf8_lossy(input),
                window
            );
        }
    }
}

/// 验证动态数值超出 128 位整数或非有限浮点时的错误种类。
/// Verify dynamic number error kinds for >128-bit integers and non-finite
/// floats.
///
/// - 目标 / Goal：超出 `u128` 的整数报 `Token(NumberOverflow)`，`1e400` 报
///   `Token(OutOfRange)`；1 字节窗口与整块窗口一致。
///   / Integers beyond `u128` report `Token(NumberOverflow)` and `1e400`
///   reports `Token(OutOfRange)`, identically for both windows.
/// - 手段 / Method：分别以两种窗口解码两个边界输入并断言错误。
///   / Decode the two boundary inputs with both windows and assert errors.
/// - 判定 / Criteria：错误种类精确匹配且不存在成功结果。
///   / Error kinds match exactly and no success is returned.
#[test]
fn dynamic_number_boundary_errors_() {
    let overflow = b"[340282366920938463463374607431768211456]";
    let non_finite = b"[1e400]";
    for (input, expected) in [
        (overflow.as_slice(), JsonDecodeKind::NumberOverflow),
        (non_finite.as_slice(), JsonDecodeKind::OutOfRange),
    ] {
        for window in [1usize, input.len()] {
            let (result, _) = decode_dynamic_(input, window);
            let error = result.expect_err("越界数值必须被拒绝");
            assert_eq!(
                error.kind(),
                JsonMessageDecodeKind::Token(expected),
                "输入 {:?}（窗口 {}）的错误种类不符",
                String::from_utf8_lossy(input),
                window
            );
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：typed 帧与动态子机混用
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// typed struct 字段内嵌动态值的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MixedStructState {
    Start,
    Fields,
    IdValue,
    DataValue,
    Done,
}

/// typed struct parser：`id` 是 typed `u64`，`data` 委托动态子机（`NeedAny`）。
struct MixedStructParser {
    events_: Vec<LoggedEvent>,
    state_: MixedStructState,
    id_: Option<u64>,
    data_: Option<Tree>,
    child_: Option<DynamicParser>,
    done_: bool,
}

impl MixedStructParser {
    fn new_() -> Self {
        MixedStructParser {
            events_: Vec::new(),
            state_: MixedStructState::Start,
            id_: None,
            data_: None,
            child_: None,
            done_: false,
        }
    }
}

impl TrMessageDecoder for MixedStructParser {
    type Output = (u64, Tree);
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: JSON_TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if let Some(logged) = snapshot_(event) {
            self.events_.push(logged);
        }
        match self.state_ {
            MixedStructState::Start => match event {
                TokenEvent::StructBegin { .. } => {
                    self.state_ = MixedStructState::Fields;
                    Ok(DecodeAction::NeedFieldOrEnd)
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            MixedStructState::Fields => match event {
                TokenEvent::FieldKey(FieldKey::Name("id")) => {
                    self.state_ = MixedStructState::IdValue;
                    Ok(DecodeAction::NeedValue {
                        kind: TokenKind::U64,
                    })
                }
                TokenEvent::FieldKey(FieldKey::Name("data")) => {
                    self.state_ = MixedStructState::DataValue;
                    self.child_ = Some(DynamicParser::new_());
                    Ok(DecodeAction::NeedAny)
                }
                TokenEvent::StructEnd => {
                    self.state_ = MixedStructState::Done;
                    self.done_ = true;
                    Ok(DecodeAction::Done)
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            MixedStructState::IdValue => match event {
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                } => {
                    self.id_ = Some(value);
                    self.state_ = MixedStructState::Fields;
                    Ok(DecodeAction::NeedFieldOrEnd)
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            MixedStructState::DataValue => {
                let action = {
                    let Some(child) = self.child_.as_mut() else {
                        return Err(TrMessageError::UnexpectedToken);
                    };
                    TrMessageDecoder::on_event(child, event)?
                };
                if self.child_.as_ref().is_some_and(|child| child.done_) {
                    let child = self.child_.take().ok_or(TrMessageError::UnexpectedToken)?;
                    let tree = child
                        .finish()
                        .map_err(|_| TrMessageError::UnexpectedToken)?;
                    self.data_ = Some(tree);
                    self.state_ = MixedStructState::Fields;
                    Ok(DecodeAction::NeedFieldOrEnd)
                } else {
                    Ok(action)
                }
            }
            MixedStructState::Done => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<(u64, Tree), Self> {
        match (self.done_, self.id_, self.data_) {
            (true, Some(id_), Some(data_)) => Ok((id_, data_)),
            (done_, id_, data_) => Err(MixedStructParser {
                events_: self.events_,
                state_: self.state_,
                id_,
                data_,
                child_: self.child_,
                done_,
            }),
        }
    }
}

/// typed map value 内嵌动态子机的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MixedMapState {
    Start,
    Key,
    Value,
    Done,
}

/// typed map parser：key 是 typed `u64`（`NeedEntryOrEnd`），value 委托动态子机。
struct MixedMapParser {
    events_: Vec<LoggedEvent>,
    state_: MixedMapState,
    current_key_: Option<u64>,
    child_: Option<DynamicParser>,
    entries_: Vec<(u64, Tree)>,
    done_: bool,
}

impl MixedMapParser {
    fn new_() -> Self {
        MixedMapParser {
            events_: Vec::new(),
            state_: MixedMapState::Start,
            current_key_: None,
            child_: None,
            entries_: Vec::new(),
            done_: false,
        }
    }

    fn entry_action_() -> DecodeAction {
        DecodeAction::NeedEntryOrEnd {
            key: ElemKind::Value(TokenKind::U64),
        }
    }

    /// 结束当前 value：取出子机结果、登记 entry 并回到 key 位置。
    fn finish_value_(&mut self) -> Result<DecodeAction, TrMessageError> {
        let child = self.child_.take().ok_or(TrMessageError::UnexpectedToken)?;
        let tree = child
            .finish()
            .map_err(|_| TrMessageError::UnexpectedToken)?;
        let key = self
            .current_key_
            .take()
            .ok_or(TrMessageError::UnexpectedToken)?;
        self.entries_.push((key, tree));
        self.state_ = MixedMapState::Key;
        Ok(Self::entry_action_())
    }
}

impl TrMessageDecoder for MixedMapParser {
    type Output = Vec<(u64, Tree)>;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if let Some(logged) = snapshot_(event) {
            self.events_.push(logged);
        }
        match self.state_ {
            MixedMapState::Start => match event {
                TokenEvent::MapBegin { .. } => {
                    self.state_ = MixedMapState::Key;
                    Ok(Self::entry_action_())
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            MixedMapState::Key => match event {
                TokenEvent::MapEnd => {
                    self.state_ = MixedMapState::Done;
                    self.done_ = true;
                    Ok(DecodeAction::Done)
                }
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(key),
                } => {
                    self.current_key_ = Some(key);
                    self.state_ = MixedMapState::Value;
                    self.child_ = Some(DynamicParser::new_());
                    Ok(DecodeAction::NeedAny)
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            MixedMapState::Value => {
                // 子元素容器尚未结束（或首个事件是 begin span）时转发给动态子机。
                if self.child_.is_some() {
                    let action = {
                        let Some(child) = self.child_.as_mut() else {
                            return Err(TrMessageError::UnexpectedToken);
                        };
                        TrMessageDecoder::on_event(child, event)?
                    };
                    if self.child_.as_ref().is_some_and(|child| child.done_) {
                        self.finish_value_()
                    } else {
                        Ok(action)
                    }
                } else {
                    match event {
                        // 标量 / null 的 begin span：子机尚未建立，返回当前动作。
                        TokenEvent::SourceSpan { .. } => Ok(DecodeAction::NeedAny),
                        _ => {
                            self.child_ = Some(DynamicParser::new_());
                            let action = {
                                let Some(child) = self.child_.as_mut() else {
                                    return Err(TrMessageError::UnexpectedToken);
                                };
                                TrMessageDecoder::on_event(child, event)?
                            };
                            if self.child_.as_ref().is_some_and(|child| child.done_) {
                                self.finish_value_()
                            } else {
                                Ok(action)
                            }
                        }
                    }
                }
            }
            MixedMapState::Done => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Vec<(u64, Tree)>, Self> {
        if self.done_ && self.child_.is_none() {
            Ok(self.entries_)
        } else {
            Err(self)
        }
    }
}

/// 驱动任意 typed 测试 parser 并回收事件日志。
fn drive_parser_<P: TrMessageDecoder + EventsAccessor>(
    mut parser: P,
    input: &[u8],
    window: usize,
) -> (Result<P::Output, JsonMessageDecodeError>, Vec<LoggedEvent>) {
    let config = config_();
    let outcome = drive_(&mut parser, input, window, &config);
    let events = parser.take_events_();
    let result = match outcome {
        Ok(()) => parser.finish().map_err(|_| eof_error_(input.len())),
        Err(error) => Err(error),
    };
    (result, events)
}

/// 测试 parser 的事件日志访问辅助。
trait EventsAccessor {
    fn take_events_(&mut self) -> Vec<LoggedEvent>;
}

impl EventsAccessor for MixedStructParser {
    fn take_events_(&mut self) -> Vec<LoggedEvent> {
        self.events_.clone()
    }
}

impl EventsAccessor for MixedMapParser {
    fn take_events_(&mut self) -> Vec<LoggedEvent> {
        self.events_.clone()
    }
}

/// 验证 typed struct 字段内嵌动态子机：typed 路径不发 span，动态子树带 span。
/// Verify a typed struct field hosting a dynamic sub-machine: typed paths emit
/// no spans while the dynamic subtree carries spans.
///
/// - 目标 / Goal：`id` 字段（typed `u64`）与 struct 头/字段 key 不产生
///   `SourceSpan`；`data` 字段的动态对象/数组/标量/`null` 带正确 span 与顺序；
///   1 字节窗口与整块窗口一致。
///   / The typed `id` field and struct/key events emit no spans; the dynamic
///   `data` object/array/scalars/null carry correct spans and order, identical
///   for both windows.
/// - 手段 / Method：混合 parser 解码 `{"id":7,"data":{"k":[true,null],"k2":"v"}}`，
///   比较完整事件日志与动态子树片段。
///   / Decode the mixed input with the hand-written parser and compare the full
///   log and the dynamic subtree slice.
/// - 判定 / Criteria：输出为 `(7, 预期树)`；`data` 之前无 span；`data` 之后
///   的事件/span 逐项相符。
///   / Output is `(7, expected tree)`; no span precedes `data`; events/spans
///   from `data` onward match exactly.
#[test]
fn typed_struct_with_dynamic_field_() {
    let input = br#"{"id":7,"data":{"k":[true,null],"k2":"v"}}"#;
    let expected_tree = Tree::Map(vec![
        (
            "k".to_owned(),
            Tree::Seq(vec![Tree::Bool(true), Tree::Null]),
        ),
        ("k2".to_owned(), Tree::String("v".to_owned())),
    ]);
    let mut outputs = Vec::new();
    for window in [1usize, input.len()] {
        let (result, events) = drive_parser_(MixedStructParser::new_(), input, window);
        let output = result.expect("混合 struct 解码应当成功");
        assert_eq!(
            output,
            (7u64, expected_tree.clone()),
            "窗口 {window} 输出不符"
        );
        outputs.push(events);
    }
    assert_eq!(
        outputs[0usize], outputs[1usize],
        "1 字节窗口与整块窗口事件不一致"
    );
    let events = &outputs[0usize];

    let data_index = events
        .iter()
        .position(|event| *event == LoggedEvent::FieldKey("data".to_owned()))
        .expect("事件日志必须包含 data 字段 key");
    assert!(
        !events[..data_index]
            .iter()
            .any(|event| matches!(event, LoggedEvent::SourceSpan { .. })),
        "typed 字段与 struct 头/字段 key 不得产生 SourceSpan"
    );
    let dynamic_events = &events[data_index + 1usize..];
    assert_eq!(
        dynamic_events,
        &[
            span_(15usize, 15usize),
            map_begin_(),
            span_(16usize, 19usize),
            value_str_("k"),
            span_(20usize, 20usize),
            seq_begin_(),
            span_(21usize, 25usize),
            value_bool_(true),
            span_(26usize, 30usize),
            LoggedEvent::Null,
            span_(31usize, 31usize),
            seq_end_(),
            span_(32usize, 36usize),
            value_str_("k2"),
            span_(37usize, 40usize),
            value_str_("v"),
            span_(41usize, 41usize),
            map_end_(),
            LoggedEvent::StructEnd,
        ],
        "动态字段子树的事件与 span 不符"
    );
}

/// typed 序列元素委托动态协议（`NeedAnyElemOrEnd`）的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MixedSeqState {
    Start,
    Elem,
    Done,
}

/// typed seq parser：先 `NeedSeqBegin`，元素位置返回 `NeedAnyElemOrEnd` 并转发
/// 给每个元素的动态子机；验证 typed 帧承载动态元素循环。
struct MixedSeqParser {
    events_: Vec<LoggedEvent>,
    state_: MixedSeqState,
    child_: Option<DynamicParser>,
    elems_: Vec<Tree>,
    done_: bool,
}

impl MixedSeqParser {
    fn new_() -> Self {
        MixedSeqParser {
            events_: Vec::new(),
            state_: MixedSeqState::Start,
            child_: None,
            elems_: Vec::new(),
            done_: false,
        }
    }
}

impl TrMessageDecoder for MixedSeqParser {
    type Output = Vec<Tree>;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if let Some(logged) = snapshot_(event) {
            self.events_.push(logged);
        }
        match self.state_ {
            MixedSeqState::Start => match event {
                TokenEvent::SeqBegin { .. } => {
                    self.state_ = MixedSeqState::Elem;
                    Ok(DecodeAction::NeedAnyElemOrEnd)
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            MixedSeqState::Elem => {
                // 元素容器未结束时，所有事件（含嵌套容器结束与 span）转发给子机。
                if self.child_.is_some() {
                    let action = {
                        let Some(child) = self.child_.as_mut() else {
                            return Err(TrMessageError::UnexpectedToken);
                        };
                        TrMessageDecoder::on_event(child, event)?
                    };
                    if !self.child_.as_ref().is_some_and(|child| child.done_) {
                        return Ok(action);
                    }
                    let child = self.child_.take().ok_or(TrMessageError::UnexpectedToken)?;
                    let tree = child
                        .finish()
                        .map_err(|_| TrMessageError::UnexpectedToken)?;
                    self.elems_.push(tree);
                    return Ok(DecodeAction::NeedAnyElemOrEnd);
                }
                match event {
                    TokenEvent::SeqEnd => {
                        self.state_ = MixedSeqState::Done;
                        self.done_ = true;
                        Ok(DecodeAction::Done)
                    }
                    // 元素 begin span：子机尚未建立，返回当前动作（token 层会忽略
                    // 此返回值并继续发真实事件）。
                    TokenEvent::SourceSpan { .. } => Ok(DecodeAction::NeedAnyElemOrEnd),
                    _ => {
                        self.child_ = Some(DynamicParser::new_());
                        let action = {
                            let Some(child) = self.child_.as_mut() else {
                                return Err(TrMessageError::UnexpectedToken);
                            };
                            TrMessageDecoder::on_event(child, event)?
                        };
                        if self.child_.as_ref().is_some_and(|child| child.done_) {
                            let child =
                                self.child_.take().ok_or(TrMessageError::UnexpectedToken)?;
                            let tree = child
                                .finish()
                                .map_err(|_| TrMessageError::UnexpectedToken)?;
                            self.elems_.push(tree);
                            Ok(DecodeAction::NeedAnyElemOrEnd)
                        } else {
                            Ok(action)
                        }
                    }
                }
            }
            MixedSeqState::Done => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Vec<Tree>, Self> {
        if self.done_ && self.child_.is_none() {
            Ok(self.elems_)
        } else {
            Err(self)
        }
    }
}

impl EventsAccessor for MixedSeqParser {
    fn take_events_(&mut self) -> Vec<LoggedEvent> {
        self.events_.clone()
    }
}

/// typed seq 帧 + `NeedAny` 元素循环的状态（模拟 derive 对 `Vec<Value>` 的投影）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnySeqState {
    Start,
    Elem,
    Done,
}

/// typed seq parser：元素位置直接返回 `NeedAny`（derive 对动态子机 `start()` 的
/// 投影），元素耗尽时依赖 token 层合成无 span 的 `SeqEnd`。
struct AnySeqParser {
    events_: Vec<LoggedEvent>,
    state_: AnySeqState,
    child_: Option<DynamicParser>,
    elems_: Vec<Tree>,
    done_: bool,
}

impl AnySeqParser {
    fn new_() -> Self {
        AnySeqParser {
            events_: Vec::new(),
            state_: AnySeqState::Start,
            child_: None,
            elems_: Vec::new(),
            done_: false,
        }
    }

    /// 转发事件给子机；子机完成时取回树并压入元素表。
    fn forward_(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        let action = {
            let Some(child) = self.child_.as_mut() else {
                return Err(TrMessageError::UnexpectedToken);
            };
            TrMessageDecoder::on_event(child, event)?
        };
        if self.child_.as_ref().is_some_and(|child| child.done_) {
            let child = self.child_.take().ok_or(TrMessageError::UnexpectedToken)?;
            let tree = child
                .finish()
                .map_err(|_| TrMessageError::UnexpectedToken)?;
            self.elems_.push(tree);
            // 请求下一个元素；耗尽时由 token 层根据 `]` 合成 `SeqEnd`。
            return Ok(DecodeAction::NeedAny);
        }
        Ok(action)
    }
}

impl TrMessageDecoder for AnySeqParser {
    type Output = Vec<Tree>;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if let Some(logged) = snapshot_(event) {
            self.events_.push(logged);
        }
        match self.state_ {
            AnySeqState::Start => match event {
                TokenEvent::SeqBegin { .. } => {
                    self.state_ = AnySeqState::Elem;
                    Ok(DecodeAction::NeedAny)
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            AnySeqState::Elem => {
                if self.child_.is_some() {
                    return self.forward_(event);
                }
                if matches!(event, TokenEvent::SeqEnd) {
                    self.state_ = AnySeqState::Done;
                    self.done_ = true;
                    return Ok(DecodeAction::Done);
                }
                self.child_ = Some(DynamicParser::new_());
                self.forward_(event)
            }
            AnySeqState::Done => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Vec<Tree>, Self> {
        if self.done_ && self.child_.is_none() {
            Ok(self.elems_)
        } else {
            Err(self)
        }
    }
}

impl EventsAccessor for AnySeqParser {
    fn take_events_(&mut self) -> Vec<LoggedEvent> {
        self.events_.clone()
    }
}

/// 验证 typed seq 帧内的动态元素循环（`NeedAnyElemOrEnd`）与嵌套 span。
/// Verify the dynamic element loop (`NeedAnyElemOrEnd`) inside a typed seq frame
/// and its nested spans.
///
/// - 目标 / Goal：typed `NeedSeqBegin` 建立的 seq 帧能承载 `NeedAnyElemOrEnd`；
///   元素可为标量 / 对象 / 空数组 / 字符串；元素与嵌套容器带正确 span，父
///   `SeqEnd` 前也发 `{end_offset, end_offset}`。
///   / A seq frame opened by typed `NeedSeqBegin` hosts `NeedAnyElemOrEnd`;
///   elements may be scalars/objects/empty arrays/strings with correct spans,
///   including the end marker before the parent `SeqEnd`.
/// - 手段 / Method：以 1 字节窗口与整块窗口解码混合序列并比较完整日志。
///   / Decode the mixed sequence with both windows and compare full logs.
/// - 判定 / Criteria：树与完整事件日志逐项相符。
///   / Tree and complete event log match item by item.
#[test]
fn typed_seq_with_dynamic_elements_() {
    let input = br#"[1,{"a":[true,null]},[],"x"]"#;
    let expected_tree = vec![
        Tree::U64(1u64),
        Tree::Map(vec![(
            "a".to_owned(),
            Tree::Seq(vec![Tree::Bool(true), Tree::Null]),
        )]),
        Tree::Seq(Vec::new()),
        Tree::String("x".to_owned()),
    ];
    let mut outputs = Vec::new();
    for window in [1usize, input.len()] {
        let (result, events) = drive_parser_(MixedSeqParser::new_(), input, window);
        let output = result.expect("混合 seq 解码应当成功");
        assert_eq!(output, expected_tree, "窗口 {window} 输出不符");
        outputs.push(events);
    }
    assert_eq!(
        outputs[0usize], outputs[1usize],
        "1 字节窗口与整块窗口事件不一致"
    );
    assert_eq!(
        outputs[0usize],
        vec![
            seq_begin_(),
            span_(1usize, 2usize),
            value_u64_(1u64),
            span_(3usize, 3usize),
            map_begin_(),
            span_(4usize, 7usize),
            value_str_("a"),
            span_(8usize, 8usize),
            seq_begin_(),
            span_(9usize, 13usize),
            value_bool_(true),
            span_(14usize, 18usize),
            LoggedEvent::Null,
            span_(19usize, 19usize),
            seq_end_(),
            span_(20usize, 20usize),
            map_end_(),
            span_(21usize, 21usize),
            seq_begin_(),
            span_(23usize, 23usize),
            seq_end_(),
            span_(24usize, 27usize),
            value_str_("x"),
            span_(28usize, 28usize),
            seq_end_(),
        ],
        "typed 帧 + 动态元素的事件与 span 不符"
    );
}

/// 验证 typed seq 帧的 `NeedAny` 元素循环：耗尽时合成无 span 的 `SeqEnd`。
/// Verify the `NeedAny` element loop on a typed seq frame: exhaustion
/// synthesizes a `SeqEnd` without a span.
///
/// - 目标 / Goal：`Vec<Value>` 形状的 typed `Seq` 帧在元素位置返回 `NeedAny`；
///   空序列 `[]` 只产生 `SeqBegin` + `SeqEnd`（无任何 span）；非空序列的元素带
///   动态 span，最后一个元素后的 `]` 由 token 层直接合成 `SeqEnd` 且不发结束
///   span；逗号仍由 token 层消费。
///   / A typed seq frame shaped like `Vec<Value>` returns `NeedAny` per element;
///   `[]` yields only `SeqBegin` + `SeqEnd` with no spans; non-empty elements
///   carry dynamic spans and the final `]` synthesizes `SeqEnd` without an end
///   span, while commas are still consumed by the token layer.
/// - 手段 / Method：用 `AnySeqParser` 以 1 字节窗口与整块窗口解码 `[]` 与
///   `[1,{"a":[true]}]`，比较完整事件日志。
///   / Decode `[]` and `[1,{"a":[true]}]` with `AnySeqParser` under both
///   windows and compare complete logs.
/// - 判定 / Criteria：空序列日志恰为 `[SeqBegin, SeqEnd]`；非空序列在
///   `MapEnd` 之后仅有一个无前置 span 的 `SeqEnd`。
///   / The empty log is exactly `[SeqBegin, SeqEnd]`; the non-empty log ends
///   with a bare `SeqEnd` after `MapEnd`.
#[test]
fn typed_seq_need_any_synthesizes_seq_end_without_span_() {
    let mut outputs = Vec::new();
    for window in [1usize, 2usize] {
        let (result, events) = drive_parser_(AnySeqParser::new_(), b"[]", window);
        assert_eq!(result.expect("空序列解码应当成功"), Vec::<Tree>::new());
        outputs.push(events);
    }
    assert_eq!(outputs[0usize], outputs[1usize], "空序列两种窗口事件不一致");
    assert_eq!(
        outputs[0usize],
        vec![seq_begin_(), seq_end_()],
        "空序列不应产生任何 SourceSpan"
    );

    let input = br#"[1,{"a":[true]}]"#;
    let expected_tree = vec![
        Tree::U64(1u64),
        Tree::Map(vec![("a".to_owned(), Tree::Seq(vec![Tree::Bool(true)]))]),
    ];
    let mut outputs = Vec::new();
    for window in [1usize, input.len()] {
        let (result, events) = drive_parser_(AnySeqParser::new_(), input, window);
        assert_eq!(
            result.expect("typed seq + NeedAny 解码应当成功"),
            expected_tree
        );
        outputs.push(events);
    }
    assert_eq!(
        outputs[0usize], outputs[1usize],
        "1 字节窗口与整块窗口事件不一致"
    );
    assert_eq!(
        outputs[0usize],
        vec![
            seq_begin_(),
            span_(1usize, 2usize),
            value_u64_(1u64),
            span_(3usize, 3usize),
            map_begin_(),
            span_(4usize, 7usize),
            value_str_("a"),
            span_(8usize, 8usize),
            seq_begin_(),
            span_(9usize, 13usize),
            value_bool_(true),
            span_(14usize, 14usize),
            seq_end_(),
            span_(15usize, 15usize),
            map_end_(),
            seq_end_(),
        ],
        "typed seq + NeedAny 的事件与 span 不符（结束 SeqEnd 前不应有 span）"
    );
}

/// 验证 typed map 的 key 路径不发 span、value 委托动态子机时带 span。
/// Verify typed map keys emit no spans while dynamic values carry spans.
///
/// - 目标 / Goal：`NeedEntryOrEnd` 的 typed `u64` key 事件不带 `SourceSpan`；
///   value 为数组 / null / 字符串 / 嵌套对象时由 `NeedAny` 动态读取并带 span；
///   1 字节窗口与整块窗口一致。
///   / Typed `u64` key events carry no span; array/null/string/nested-object
///   values are read dynamically and carry spans, identically for both windows.
/// - 手段 / Method：以 1 字节窗口与整块窗口解码混合 map，比较完整事件日志。
///   / Decode the mixed map with both windows and compare complete logs.
/// - 判定 / Criteria：entries 与完整事件日志逐项相符。
///   / Entries and complete event log match item by item.
#[test]
fn typed_map_with_dynamic_values_() {
    let input = br#"{"1":[true],"2":null,"3":"x","4":{"n":1}}"#;
    let expected_entries = vec![
        (1u64, Tree::Seq(vec![Tree::Bool(true)])),
        (2u64, Tree::Null),
        (3u64, Tree::String("x".to_owned())),
        (4u64, Tree::Map(vec![("n".to_owned(), Tree::U64(1u64))])),
    ];
    let mut outputs = Vec::new();
    for window in [1usize, input.len()] {
        let (result, events) = drive_parser_(MixedMapParser::new_(), input, window);
        let output = result.expect("混合 map 解码应当成功");
        assert_eq!(output, expected_entries, "窗口 {window} 输出不符");
        outputs.push(events);
    }
    assert_eq!(
        outputs[0usize], outputs[1usize],
        "1 字节窗口与整块窗口事件不一致"
    );
    assert_eq!(
        outputs[0usize],
        vec![
            map_begin_(),
            value_u64_(1u64),
            span_(5usize, 5usize),
            seq_begin_(),
            span_(6usize, 10usize),
            value_bool_(true),
            span_(11usize, 11usize),
            seq_end_(),
            value_u64_(2u64),
            span_(16usize, 20usize),
            LoggedEvent::Null,
            value_u64_(3u64),
            span_(25usize, 28usize),
            value_str_("x"),
            value_u64_(4u64),
            span_(33usize, 33usize),
            map_begin_(),
            span_(34usize, 37usize),
            value_str_("n"),
            span_(38usize, 39usize),
            value_u64_(1u64),
            span_(40usize, 40usize),
            map_end_(),
            map_end_(),
        ],
        "typed map + 动态 value 的事件与 span 不符"
    );
}
