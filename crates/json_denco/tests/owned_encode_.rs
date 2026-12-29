//! JSON 编码产品机的 owned 编码动作（`EncodeValue::OwnedString` / `OwnedBytes`）
//! 与 generator 侧错误（`EncodeAction::Fail`）测试。
//!
//! 本文件不依赖 `abs_denco/dynamic` feature：`EncodeValue` 的 owned 变体、
//! `EncodeAction::Fail` 与 `JsonEncodeKind::Message` 都是共享协议的无条件部分。
//! 适配器（`DisplayFromStr` / `FromInto` 等）的端到端 owned 编码测试由
//! `denco-derive` 侧测试覆盖；这里验证产品机层：
//!
//! * owned 字符串 / 字节串在 1 字节窗口（以及交替 0 字节窗口）下跨 `feed` 持有，
//!   写出与借用路径完全一致的 JSON 字节；
//! * owned 数据作为自由 map key（`WriteEntry` / `WriteEntryBegin`）正确转义；
//! * `EncodeAction::Fail` 映射为 `JsonEncodeKind::Message`，保留附件与错误位置；
//! * owned 字符串含非法控制字符时与借用路径一样报 `InvalidString`。

use std::vec::Vec;

use abs_denco::{
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine},
    message::{
        EncodeAck, EncodeAction, EncodeValue, ErrorAttachment, FieldRef, TagWidth, TokenKind,
        TrMessageEncoder, TrMessageError,
    },
};
use json_denco::{
    JsonEncodeError, JsonEncodeKind,
    message::{JsonEncodeState, JsonFormatConfig, JsonMessageEncoder},
};

/// JSON 忽略 key 宽度；测试统一用固定占位值。
const JSON_TAG_WIDTH: TagWidth = TagWidth::U16;

/// 以固定大小窗口把 generator 编成 JSON 字节；错误原样返回（含 `sum()` 偏移）。
fn encode_window_<'v, G: TrMessageEncoder<'v>>(
    generator: &mut G,
    window: usize,
) -> Result<Vec<u8>, JsonEncodeError> {
    assert!(window > 0usize, "窗口必须至少 1 字节");
    let config = JsonFormatConfig::compact_default();
    let mut state = JsonEncodeState::new();
    let mut machine = JsonMessageEncoder::new(generator, &mut state, &config);
    let mut out = Vec::new();
    let mut tx = vec![0u8; window];
    loop {
        match machine.feed(&mut tx) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
                return Ok(out);
            }
            Err(error) => return Err(error),
        }
    }
}

/// 在每 1 字节窗口之间插入一次空窗口 `feed`，验证 owned 数据跨 feed 持有。
fn encode_zero_and_one_<'v, G: TrMessageEncoder<'v>>(
    generator: &mut G,
) -> Result<Vec<u8>, JsonEncodeError> {
    let config = JsonFormatConfig::compact_default();
    let mut state = JsonEncodeState::new();
    let mut machine = JsonMessageEncoder::new(generator, &mut state, &config);
    let mut out = Vec::new();
    let mut tx = [0u8; 1usize];
    loop {
        // 先喂空窗口：产品机必须保持 Progress / 不丢当前 active writer 的 owned 数据。
        let mut empty: [u8; 0usize] = [];
        match machine.feed(&mut empty) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                assert_eq!(written, 0usize, "空窗口不应写出字节");
            }
            Ok(EncodeMachineStatus::Success { .. }) => return Ok(out),
            Err(error) => return Err(error),
        }
        match machine.feed(&mut tx) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
                return Ok(out);
            }
            Err(error) => return Err(error),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试 generator（真实 cursor 状态机，不预生成动作序列）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 写 `{"s":<owned string>,"b":<owned bytes>}` 的 generator 阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnedStructState {
    Start,
    FieldS,
    FieldB,
    End,
    Done,
}

/// `{"s":"owned\n\"x\"","b":[1,2,255]}`：字段值使用 owned 动作。
struct OwnedStructGen {
    state_: OwnedStructState,
}

impl OwnedStructGen {
    fn new_() -> Self {
        OwnedStructGen {
            state_: OwnedStructState::Start,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for OwnedStructGen {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            OwnedStructState::Start => EncodeAction::WriteStructBegin {
                count: 2usize,
                key_width: JSON_TAG_WIDTH,
            },
            OwnedStructState::FieldS => EncodeAction::WriteField {
                field: FieldRef {
                    index: 0usize,
                    name: "s",
                    tag: 0u32,
                },
                key_width: JSON_TAG_WIDTH,
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("owned\n\"x\"")),
            },
            OwnedStructState::FieldB => EncodeAction::WriteField {
                field: FieldRef {
                    index: 1usize,
                    name: "b",
                    tag: 1u32,
                },
                key_width: JSON_TAG_WIDTH,
                kind: TokenKind::Bytes,
                value: EncodeValue::OwnedBytes(vec![1u8, 2u8, 255u8]),
            },
            OwnedStructState::End => EncodeAction::WriteStructEnd,
            OwnedStructState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (OwnedStructState::Start, EncodeAck::StructBegin) => {
                self.state_ = OwnedStructState::FieldS;
            }
            (OwnedStructState::FieldS, EncodeAck::Field) => {
                self.state_ = OwnedStructState::FieldB;
            }
            (OwnedStructState::FieldB, EncodeAck::Field) => {
                self.state_ = OwnedStructState::End;
            }
            (OwnedStructState::End, EncodeAck::StructEnd) => {
                self.state_ = OwnedStructState::Done;
            }
            _ => {}
        }
    }
}

/// 写 `WriteEntry` 的 generator 阶段（owned key + owned bytes value）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnedEntryState {
    Start,
    Entry,
    End,
    Done,
}

/// `{"键\n":[9,8]}`：`WriteEntry` 的 key 与 value 都用 owned 动作。
struct OwnedEntryGen {
    state_: OwnedEntryState,
}

impl OwnedEntryGen {
    fn new_() -> Self {
        OwnedEntryGen {
            state_: OwnedEntryState::Start,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for OwnedEntryGen {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            OwnedEntryState::Start => EncodeAction::WriteMapBegin { count: 1usize },
            OwnedEntryState::Entry => EncodeAction::WriteEntry {
                key_kind: TokenKind::String,
                key: EncodeValue::OwnedString(String::from("键\n")),
                value_kind: TokenKind::Bytes,
                value: EncodeValue::OwnedBytes(vec![9u8, 8u8]),
            },
            OwnedEntryState::End => EncodeAction::WriteMapEnd,
            OwnedEntryState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (OwnedEntryState::Start, EncodeAck::MapBegin) => {
                self.state_ = OwnedEntryState::Entry;
            }
            (OwnedEntryState::Entry, EncodeAck::Entry) => {
                self.state_ = OwnedEntryState::End;
            }
            (OwnedEntryState::End, EncodeAck::MapEnd) => {
                self.state_ = OwnedEntryState::Done;
            }
            _ => {}
        }
    }
}

/// 写 `WriteEntryBegin` 的 generator 阶段（owned key + 容器 value）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnedEntryBeginState {
    Start,
    EntryBegin,
    SeqBegin,
    SeqElem,
    SeqEnd,
    EntryEnd,
    End,
    Done,
}

/// `{"owned-key":[1]}`：`WriteEntryBegin` 的 key 用 `OwnedString`。
struct OwnedEntryBeginGen {
    state_: OwnedEntryBeginState,
}

impl OwnedEntryBeginGen {
    fn new_() -> Self {
        OwnedEntryBeginGen {
            state_: OwnedEntryBeginState::Start,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for OwnedEntryBeginGen {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            OwnedEntryBeginState::Start => EncodeAction::WriteMapBegin { count: 1usize },
            OwnedEntryBeginState::EntryBegin => EncodeAction::WriteEntryBegin {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("owned-key")),
            },
            OwnedEntryBeginState::SeqBegin => EncodeAction::WriteSeqBegin { count: 1usize },
            OwnedEntryBeginState::SeqElem => EncodeAction::WriteValue {
                kind: TokenKind::U64,
                value: EncodeValue::U64(1u64),
            },
            OwnedEntryBeginState::SeqEnd => EncodeAction::WriteSeqEnd,
            OwnedEntryBeginState::EntryEnd => EncodeAction::WriteEntryEnd,
            OwnedEntryBeginState::End => EncodeAction::WriteMapEnd,
            OwnedEntryBeginState::Done => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (OwnedEntryBeginState::Start, EncodeAck::MapBegin) => {
                self.state_ = OwnedEntryBeginState::EntryBegin;
            }
            (OwnedEntryBeginState::EntryBegin, EncodeAck::EntryBegin) => {
                self.state_ = OwnedEntryBeginState::SeqBegin;
            }
            (OwnedEntryBeginState::SeqBegin, EncodeAck::SeqBegin) => {
                self.state_ = OwnedEntryBeginState::SeqElem;
            }
            (OwnedEntryBeginState::SeqElem, EncodeAck::Value) => {
                self.state_ = OwnedEntryBeginState::SeqEnd;
            }
            (OwnedEntryBeginState::SeqEnd, EncodeAck::SeqEnd) => {
                self.state_ = OwnedEntryBeginState::EntryEnd;
            }
            (OwnedEntryBeginState::EntryEnd, EncodeAck::EntryEnd) => {
                self.state_ = OwnedEntryBeginState::End;
            }
            (OwnedEntryBeginState::End, EncodeAck::MapEnd) => {
                self.state_ = OwnedEntryBeginState::Done;
            }
            _ => {}
        }
    }
}

/// 写一个 `WriteSeqBegin` + `WriteValue(1)` 后通过 `Fail` 上报错误的 generator。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailGenState {
    Start,
    Value,
    Fail,
}

struct FailGen {
    state_: FailGenState,
    error_: TrMessageError,
}

impl FailGen {
    fn new_(error: TrMessageError) -> Self {
        FailGen {
            state_: FailGenState::Start,
            error_: error,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for FailGen {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.state_ {
            FailGenState::Start => EncodeAction::WriteSeqBegin { count: 2usize },
            FailGenState::Value => EncodeAction::WriteValue {
                kind: TokenKind::U64,
                value: EncodeValue::U64(1u64),
            },
            FailGenState::Fail => EncodeAction::Fail(self.error_),
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match (self.state_, ack) {
            (FailGenState::Start, EncodeAck::SeqBegin) => self.state_ = FailGenState::Value,
            (FailGenState::Value, EncodeAck::Value) => self.state_ = FailGenState::Fail,
            _ => {}
        }
    }
}

/// 只写一个 `WriteValue` 的 generator（用于非法字符串与 NaN 错误）。
struct SingleValueGen<'v> {
    kind_: TokenKind,
    value_: Option<EncodeValue<'v>>,
    done_: bool,
}

impl<'v> SingleValueGen<'v> {
    fn new_(kind: TokenKind, value: EncodeValue<'v>) -> Self {
        SingleValueGen {
            kind_: kind,
            value_: Some(value),
            done_: false,
        }
    }
}

impl<'v> TrMessageEncoder<'v> for SingleValueGen<'v> {
    type Value = ();
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            return EncodeAction::Done;
        }
        let value = self.value_.take().expect("value 只在首个动作取出一次");
        EncodeAction::WriteValue {
            kind: self.kind_,
            value,
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if matches!(ack, EncodeAck::Value) {
            self.done_ = true;
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：owned 编码跨窗口
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 owned 字符串/字节串在 1 字节与整块窗口下写出与借用路径一致的 JSON。
/// Verify owned strings/bytes produce the same JSON as borrowed data under
/// 1-byte and full windows.
///
/// - 目标 / Goal：`EncodeValue::OwnedString` / `OwnedBytes` 的 JSON 字节与
///   等价借用编码完全一致；owned 数据在 1 字节窗口下跨 `feed` 持有到写完。
///   / `OwnedString`/`OwnedBytes` produce identical JSON bytes to equivalent
///   borrowed values, holding owned data across feeds under a 1-byte window.
/// - 手段 / Method：用 `OwnedStructGen` 分别以 1 字节与整块窗口编码，断言完整
///   JSON 文本与逐字节相等。
///   / Encode with `OwnedStructGen` under 1-byte and full windows and compare
///   all bytes against the expected JSON text.
/// - 判定 / Criteria：输出为 `{"s":"owned\n\"x\"","b":[1,2,255]}`，两种窗口逐
///   字节相同。
///   / Output equals the expected JSON and both windows agree byte-for-byte.
#[test]
fn owned_string_and_bytes_one_byte_window_() {
    let expected = br#"{"s":"owned\n\"x\"","b":[1,2,255]}"#;
    let mut full_gen = OwnedStructGen::new_();
    let full = encode_window_(&mut full_gen, 256usize).expect("owned 编码不应失败");
    assert_eq!(full.as_slice(), expected);

    let mut byte_gen = OwnedStructGen::new_();
    let by_byte = encode_window_(&mut byte_gen, 1usize).expect("1 字节窗口 owned 编码不应失败");
    assert_eq!(by_byte, full, "1 字节窗口与整块窗口输出必须一致");
}

/// 验证交替 0 字节与 1 字节窗口时 owned 数据仍被编码状态持有。
/// Verify owned data stays held by the encoder state across empty and 1-byte
/// feeds.
///
/// - 目标 / Goal：每次 1 字节窗口之间插入空窗口 `feed` 时，active writer 持有的
///   owned 字符串/字节串不丢失，最终字节与整块窗口相同。
///   / When empty `feed`s are interleaved with 1-byte windows, the owned payload
///   held by the active writer is not lost and the final bytes match the full
///   window.
/// - 手段 / Method：用 `encode_zero_and_one_` 驱动 `OwnedStructGen`，与整块窗口
///   输出比较。
///   / Drive `OwnedStructGen` through `encode_zero_and_one_` and compare with
///   the full-window output.
/// - 判定 / Criteria：输出与预期 JSON 完全一致，空窗口不写出字节。
///   / Output equals the expected JSON and empty feeds write no bytes.
#[test]
fn owned_actions_survive_empty_feeds_() {
    let expected = br#"{"s":"owned\n\"x\"","b":[1,2,255]}"#;
    let mut generator = OwnedStructGen::new_();
    let bytes = encode_zero_and_one_(&mut generator).expect("空窗口 + 1 字节窗口编码不应失败");
    assert_eq!(bytes.as_slice(), expected);
}

/// 验证 owned key 在 `WriteEntry` / `WriteEntryBegin` 下正确转义与跨 feed。
/// Verify owned keys are escaped and held across feeds in `WriteEntry` /
/// `WriteEntryBegin`.
///
/// - 目标 / Goal：`WriteEntry` 的 `OwnedString` key 转义为 `"键\n"`，value 的
///   `OwnedBytes` 写成 `[9,8]`；`WriteEntryBegin` 的 `OwnedString` key 写成
///   `"owned-key"` 且容器 value 正常收尾。
///   / A `WriteEntry` owned string key escapes to `"键\n"` and owned bytes write
///   `[9,8]`; a `WriteEntryBegin` owned key writes `"owned-key"` with its
///   container value closed normally.
/// - 手段 / Method：分别用 1 字节与整块窗口编码两个 generator，比较输出文本。
///   / Encode both generators under 1-byte and full windows and compare output.
/// - 判定 / Criteria：输出分别为 `{"键\n":[9,8]}` 与 `{"owned-key":[1]}`，两种窗口
///   逐字节一致。
///   / Outputs equal `{"键\n":[9,8]}` and `{"owned-key":[1]}` for both windows.
#[test]
fn owned_keys_in_write_entry_and_entry_begin_() {
    let expected_entry = r#"{"键\n":[9,8]}"#.as_bytes();
    let mut full_gen = OwnedEntryGen::new_();
    let full = encode_window_(&mut full_gen, 256usize).expect("owned entry 编码不应失败");
    assert_eq!(full.as_slice(), expected_entry);
    let mut byte_gen = OwnedEntryGen::new_();
    let by_byte =
        encode_window_(&mut byte_gen, 1usize).expect("owned entry 1 字节窗口编码不应失败");
    assert_eq!(by_byte, full, "WriteEntry owned key 1 字节窗口输出不符");

    let expected_begin = br#"{"owned-key":[1]}"#;
    let mut full_gen = OwnedEntryBeginGen::new_();
    let full = encode_window_(&mut full_gen, 256usize).expect("owned entry begin 编码不应失败");
    assert_eq!(full.as_slice(), expected_begin);
    let mut byte_gen = OwnedEntryBeginGen::new_();
    let by_byte =
        encode_window_(&mut byte_gen, 1usize).expect("owned entry begin 1 字节窗口编码不应失败");
    assert_eq!(
        by_byte, full,
        "WriteEntryBegin owned key 1 字节窗口输出不符"
    );
}

/// 验证 owned 字符串含非法控制字符时报 `InvalidString`（与借用路径一致）。
/// Verify an owned string with an illegal control character reports
/// `InvalidString` like the borrowed path.
///
/// - 目标 / Goal：`OwnedString("a\u{1}")` 编码失败，错误种类为
///   `JsonEncodeKind::InvalidString`，无错误附件。
///   / `OwnedString("a\u{1}")` fails with `JsonEncodeKind::InvalidString` and
///   no attachment.
/// - 手段 / Method：用 `SingleValueGen` 分别以 1 字节与整块窗口编码并检查错误。
///   / Encode via `SingleValueGen` under 1-byte and full windows and inspect the
///   error.
/// - 判定 / Criteria：两种窗口都返回 `InvalidString`，`attachment()` 为 `None`。
///   / Both windows return `InvalidString` and `attachment()` is `None`.
#[test]
fn owned_string_invalid_control_char_errors_() {
    for window in [1usize, 64usize] {
        let mut generator = SingleValueGen::new_(
            TokenKind::String,
            EncodeValue::OwnedString(String::from("a\u{1}")),
        );
        let error = encode_window_(&mut generator, window).expect_err("控制字符必须被拒绝");
        assert_eq!(error.kind(), JsonEncodeKind::InvalidString);
        assert_eq!(error.attachment(), None);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：EncodeAction::Fail、错误附件与 Display
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `EncodeAction::Fail` 映射为 `JsonEncodeKind::Message` 并保留附件/偏移。
/// Verify `EncodeAction::Fail` maps to `JsonEncodeKind::Message` preserving the
/// attachment and error offset.
///
/// - 目标 / Goal：generator 在写出 `[1` 后返回 `Fail`，
///   产品机报 `JsonEncodeKind::Message(TrMessageError)`；`attachment()` 透传路径
///   与 offset；`sum()` 等于失败前已写出的绝对字节数 2；`written()` 不超过本次
///   窗口；`Display` 含语义文案与附件信息。
///   / After writing `[1` the generator fails; the product machine reports
///   `JsonEncodeKind::Message` with the attachment and offset preserved,
///   `sum() == 2` (absolute bytes before failure), `written()` within the
///   window, and `Display` includes the message and attachment.
/// - 手段 / Method：构造带路径/偏移附件的校验错误，用 1 字节与整块窗口分别驱动
///   `FailGen` 并断言错误字段与渲染文本。
///   / Build a validation error with path/offset attachment, drive `FailGen`
///   under both windows, and assert error fields and rendered text.
/// - 判定 / Criteria：错误种类只按语义种类相等；附件路径为 `$.x`、offset 为 7；
///   `sum()` 恒为 2；1 字节窗口 `written()` 为 1、整块窗口为 2。
///   / The kind compares by semantic kind; attachment path is `$.x` with offset
///   7; `sum()` is always 2; `written()` is 1 under 1-byte and 2 under full.
#[test]
fn encode_action_fail_maps_to_message_error_with_attachment_() {
    let mut path = abs_denco::message::ErrorPath::new();
    path.push_field("x");
    let attachment = ErrorAttachment::new()
        .with_path(path.clone())
        .with_offset(7usize)
        .with_violation("must not be zero");
    let attached =
        TrMessageError::validation_failed("must not be zero").with_attachment(attachment.clone());

    for window in [1usize, 256usize] {
        let mut generator = FailGen::new_(attached);
        let error = encode_window_(&mut generator, window).expect_err("Fail 必须转成编码错误");
        assert_eq!(
            error.kind(),
            JsonEncodeKind::Message(TrMessageError::validation_failed("must not be zero")),
            "窗口 {window} 的错误种类不符"
        );
        assert_eq!(
            error.attachment(),
            Some(&attachment),
            "窗口 {window} 必须原样保留错误附件"
        );
        let preserved = error.attachment().expect("Message 错误应带附件");
        assert_eq!(preserved.path(), &path);
        assert_eq!(preserved.offset(), Some(7usize));
        assert_eq!(preserved.violation(), Some("must not be zero"));
        assert_eq!(error.sum(), 2usize, "失败前已写出 `[1`（2 字节）");
        let expected_written = if window == 1usize { 1usize } else { 2usize };
        assert_eq!(
            error.written(),
            expected_written,
            "窗口 {window} 的 written 不符"
        );

        let rendered = format!("{error}");
        assert!(
            rendered.contains("校验失败：must not be zero"),
            "Display 应包含语义错误文案：{rendered}"
        );
        assert!(
            rendered.contains("位置 7"),
            "Display 应包含附件位置：{rendered}"
        );
        assert!(
            rendered.contains("路径 $.x"),
            "Display 应包含附件路径：{rendered}"
        );
        assert_eq!(
            error.attachment().and_then(|item| item.offset()),
            Some(7usize)
        );
    }
}

/// 验证非 `Message` 编码错误（`UnsupportedFloat` / `InvalidString`）的
/// `attachment()` 恒为 `None`，且 `Display` 仍保留原格式。
/// Verify non-`Message` encode errors return `attachment() == None` and keep
/// the legacy `Display` format.
///
/// - 目标 / Goal：`F64::NAN` 报 `UnsupportedFloat`、`attachment()` 为 `None`；
///   `Display` 含 `UnsupportedFloat` 文案与字节计数。
///   / `F64::NAN` reports `UnsupportedFloat` with no attachment; `Display`
///   contains the `UnsupportedFloat` text and byte counts.
/// - 手段 / Method：用 `SingleValueGen` 编码 NaN 并检查错误字段与 `Display`。
///   / Encode NaN via `SingleValueGen` and inspect error fields and `Display`.
/// - 判定 / Criteria：错误种类为 `UnsupportedFloat`，附件为 `None`，`Display`
///   以「JSON 编码失败」开头并包含 `UnsupportedFloat`。
///   / Kind is `UnsupportedFloat`, attachment is `None`, and `Display` starts
///   with `JSON 编码失败` and mentions `UnsupportedFloat`.
#[test]
fn non_message_encode_errors_have_no_attachment_() {
    let mut generator = SingleValueGen::new_(TokenKind::F64, EncodeValue::F64(f64::NAN));
    let error = encode_window_(&mut generator, 64usize).expect_err("NaN 必须被拒绝");
    assert_eq!(error.kind(), JsonEncodeKind::UnsupportedFloat);
    assert_eq!(error.attachment(), None);
    let rendered = format!("{error}");
    assert!(
        rendered.starts_with("JSON 编码失败"),
        "Display 格式改变：{rendered}"
    );
    assert!(
        rendered.contains("UnsupportedFloat"),
        "Display 缺少错误种类：{rendered}"
    );
}
