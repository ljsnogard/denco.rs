//! JSON 消息层错误附件（`attachment()`）透传测试。
//!
//! 验证 [`TrMessageError`] 的路径 / 源位置 / 校验消息 / 候选错误附件在 JSON
//! 解码错误类型上的透传，以及非 `Message` 错误不伪造附件：
//!
//! * parser 在 `on_event` 返回带附件的 `TrMessageError` 时，产品机把它包进
//!   [`JsonMessageDecodeKind::Message`]，`JsonMessageDecodeError::attachment()`
//!   原样返回该附件（包含重放给出的原偏移），同时 `read()`/`sum()` 仍指向
//!   token 层实际出错位置；
//! * token 错误与 `UnsupportedMapKey` 的 `attachment()` 恒为 `None`；
//! * `Display` 保留语义错误文案与附件信息，不破坏既有定位文本。

use abs_denco::{
    de::{TrDecodeError, TrDecodeMachine},
    message::{
        DecodeAction, ErrorAttachment, ErrorPath, TagWidth, TokenEvent, TokenKind,
        TrMessageDecoder, TrMessageError,
    },
};
use json_denco::message::{
    JsonDecodeState, JsonFormatConfig, JsonMessageDecodeError, JsonMessageDecodeKind,
    JsonMessageDecoder,
};

/// JSON 忽略 key 宽度；测试统一用固定占位值。
const JSON_TAG_WIDTH: TagWidth = TagWidth::U16;

/// 在收到 `NeedValue` 的叶子事件时返回带附件错误的 parser。
struct AttachedErrorParser {
    error_: TrMessageError,
}

impl AttachedErrorParser {
    fn new_(error: TrMessageError) -> Self {
        AttachedErrorParser { error_: error }
    }
}

impl TrMessageDecoder for AttachedErrorParser {
    type Output = u64;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U64,
                ..
            } => Err(self.error_),
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<u64, Self> {
        Err(self)
    }
}

/// 构造带路径、偏移与校验消息的附件。
fn sample_attachment_() -> ErrorAttachment {
    let mut path = ErrorPath::new();
    path.push_field("users");
    path.push_index(2usize);
    ErrorAttachment::new()
        .with_path(path)
        .with_offset(42usize)
        .with_violation("must not be zero")
        .with_alternatives(vec![TrMessageError::WrongType])
}

/// 验证 parser 返回的附件错误经产品机透传，且不覆盖 token 层错误位置。
/// Verify a parser's attached error is forwarded by the product machine without
/// overwriting the token-layer error position.
///
/// - 目标 / Goal：输入 `7 ` 解码时 parser 在值事件返回带附件（路径
///   `$.users[2]`、offset 42、校验消息、候选错误）的校验错误；产品机输出
///   `JsonMessageDecodeKind::Message`，`attachment()` 原样返回附件，而
///   `read()`/`sum()` 仍是 token 层报错的绝对位置 1；`Display` 同时包含语义
///   文案、附件与定位字节数。
///   / On input `7 ` the parser returns a validation error carrying a path,
///   offset 42, violation and alternatives; the machine reports
///   `JsonMessageDecodeKind::Message`, `attachment()` returns the attachment
///   unchanged, `read()`/`sum()` remain the token position 1, and `Display`
///   includes the message, attachment and byte counts.
/// - 手段 / Method：用 `AttachedErrorParser` 驱动 `JsonMessageDecoder` 解码
///   `b"7 "`，检查错误种类、附件字段、偏移与渲染文本。
///   / Drive `JsonMessageDecoder` with `AttachedErrorParser` on `b"7 "` and
///   inspect kind, attachment fields, offsets and rendered text.
/// - 判定 / Criteria：语义种类相等（附件不参与 `PartialEq`）；附件与构造值相等；
///   `sum()` 为 1（`7` 之后的位置）；两种定位互不覆盖。
///   / Semantic kinds compare equal ignoring attachment; the attachment equals
///   the original; `sum()` is 1 (after `7`); the two locations do not clash.
#[test]
fn decode_message_error_preserves_attachment_and_location_() {
    let attachment = sample_attachment_();
    let message =
        TrMessageError::validation_failed("must not be zero").with_attachment(attachment.clone());
    let config = JsonFormatConfig::compact_default();
    let mut parser = AttachedErrorParser::new_(message);
    let mut state = JsonDecodeState::new();
    let mut tx = [0u8; 16usize];
    tx[..2usize].copy_from_slice(b"7 ");
    let error = {
        let mut machine = JsonMessageDecoder::new(&mut parser, &mut state, &config);
        match machine.feed(&tx[..2usize]) {
            Ok(status) => panic!("应返回错误，实际得到 {status:?}"),
            Err(error) => error,
        }
    };
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::validation_failed("must not be zero")),
        "错误种类应只有语义种类（附件不参与相等）"
    );
    assert_eq!(error.attachment(), Some(&attachment), "附件必须原样透传");
    let preserved = error.attachment().expect("Message 错误应带附件");
    assert_eq!(preserved.path().to_string(), "$.users[2]");
    assert_eq!(preserved.offset(), Some(42usize));
    assert_eq!(preserved.violation(), Some("must not be zero"));
    assert_eq!(preserved.alternatives(), &[TrMessageError::WrongType]);
    assert_eq!(error.read(), 1usize, "read 应指向 token 层消费的 1 字节");
    assert_eq!(error.sum(), 1usize, "sum 应是 token 层报错的绝对位置 1");

    let rendered = format!("{error}");
    assert!(
        rendered.contains("校验失败：must not be zero"),
        "Display 应包含语义错误与附件：{rendered}"
    );
    assert!(
        rendered.contains("路径 $.users[2]"),
        "Display 应包含附件路径：{rendered}"
    );
    assert!(
        rendered.contains("位置 42"),
        "Display 应包含附件位置：{rendered}"
    );
    assert!(
        rendered.contains("本次读取 1，累计 1 字节"),
        "Display 应保留原定位文本：{rendered}"
    );
}

/// 验证非 `Message` 解码错误与裸 `TrMessageError::MissingField` 的附件访问器。
/// Verify `attachment()` for non-`Message` decode errors and a bare
/// `TrMessageError::MissingField`.
///
/// - 目标 / Goal：token 错误（`JsonDecodeKind::InvalidSyntax`）与
///   `UnsupportedMapKey` 的 `attachment()` 为 `None`；直接构造的
///   `Message(MissingField)` 附件为 `None`；带附件的 `TrMessageError` 可通过
///   `JsonMessageDecodeError::attachment()` 读回。
///   / Token errors and `UnsupportedMapKey` return `None`; a directly built
///   `Message(MissingField)` has no attachment; an attached `TrMessageError` is
///   readable through `JsonMessageDecodeError::attachment()`.
/// - 手段 / Method：分别用 `JsonMessageDecodeError::new` 构造三种错误并查询
///   `attachment()`；另用真实 JSON 语法错误驱动产品机验证 token 错误路径。
///   / Build three errors via `JsonMessageDecodeError::new` and query
///   `attachment()`; also drive a real syntax error through the machine.
/// - 判定 / Criteria：前三种返回 `None`，带附件的一种返回对应附件字段。
///   / The first three return `None`; the attached one returns the matching
///   attachment fields.
#[test]
fn non_message_and_bare_errors_have_no_attachment_() {
    use json_denco::JsonDecodeKind;

    let token_error = JsonMessageDecodeError::new(
        JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax),
        0usize,
        0usize,
    );
    assert_eq!(token_error.attachment(), None);

    let map_key_error =
        JsonMessageDecodeError::new(JsonMessageDecodeKind::UnsupportedMapKey, 0usize, 0usize);
    assert_eq!(map_key_error.attachment(), None);

    let bare = JsonMessageDecodeError::new(
        JsonMessageDecodeKind::Message(TrMessageError::MissingField),
        0usize,
        0usize,
    );
    assert_eq!(bare.attachment(), None);

    let attachment = sample_attachment_();
    let attached = JsonMessageDecodeError::new(
        JsonMessageDecodeKind::Message(
            TrMessageError::limit_exceeded("max_depth").with_attachment(attachment.clone()),
        ),
        3usize,
        9usize,
    );
    assert_eq!(attached.attachment(), Some(&attachment));
    assert_eq!(
        attached.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::limit_exceeded("max_depth"))
    );

    // 真实语法错误也走非 Message 路径：`{` 后缺字段名/`}`。
    let config = JsonFormatConfig::compact_default();
    let mut parser = AttachedErrorParser::new_(TrMessageError::validation_failed("unused"));
    let mut state = JsonDecodeState::new();
    let mut tx = [0u8; 16usize];
    tx[0usize] = b'{';
    let error = {
        let mut machine = JsonMessageDecoder::new(&mut parser, &mut state, &config);
        match machine.feed(&tx[..1usize]) {
            Ok(status) => panic!("应返回错误，实际得到 {status:?}"),
            Err(error) => error,
        }
    };
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax)
    );
    assert_eq!(error.attachment(), None);
}
