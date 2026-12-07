//! JSON 叶子级无 tag 联合（`NeedValueOneOf` / `ElemKind::ValueOneOf`）字节级测试。
//!
//! 覆盖 issue #10 的 JSON 侧验收面：
//!
//! * `U16OrStr` 形状不写变体 tag，字符串与数字只靠首字符区分；
//! * 1 字节输入窗口下只 peek、不预喂、不缓冲；
//! * 非候选首字符（`t` / `[` / `n` / 浮点）与 wire 重叠候选（`U16|U32`）报
//!   `UnexpectedToken`；
//! * 序列元素 `Vec<U16OrStr>` 走同一分类器；`allow_null` 发
//!   `Value { kind: Unit, value: Null }`；
//! * `Unit` 只在 mask 显式包含它时接受 `null`。

use std::vec::Vec;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    message::{
        DecodeAction, ElemKind, TagWidth, TokenEvent, TokenKind, TokenKindMask, TrMessageDecoder,
        TrMessageError, ValueRef,
    },
};
use json_denco::{
    JsonDecodeKind,
    message::{
        JsonDecoder, JsonFormatConfig, JsonMessageDecodeError, JsonMessageDecodeKind,
    },
};

/// 一个无 tag 联合头键的最小样本：`U16OrStr` 的两种形态。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Key {
    /// `u16` 形态。
    Num(u16),
    /// 字符串形态。
    Text(String),
}

/// `U16 | String` 候选集。
fn u16_or_string_() -> TokenKindMask {
    TokenKindMask::U16.union(TokenKindMask::STRING)
}

/// 解码单个 `Key` 的 parser。
struct KeyParser {
    out_: Option<Key>,
}

impl KeyParser {
    fn new_() -> Self {
        KeyParser { out_: None }
    }
}

impl TrMessageDecoder for KeyParser {
    type Output = Key;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValueOneOf {
            kinds: u16_or_string_(),
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(value),
            } => {
                self.out_ = Some(Key::Num(value));
                Ok(DecodeAction::Done)
            }
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => {
                self.out_ = Some(Key::Text(text.to_owned()));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Key, Self> {
        match self.out_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 解码 `Vec<Key>` 的 parser：元素位置用 `ElemKind::ValueOneOf`。
struct KeysParser {
    items_: Vec<Key>,
}

impl KeysParser {
    fn new_() -> Self {
        KeysParser { items_: Vec::new() }
    }

    fn element_action_() -> DecodeAction {
        DecodeAction::NeedElemOrEnd {
            elem: ElemKind::ValueOneOf(u16_or_string_()),
            allow_null: false,
        }
    }
}

impl TrMessageDecoder for KeysParser {
    type Output = Vec<Key>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::SeqBegin { .. } => Ok(Self::element_action_()),
            TokenEvent::SeqEnd => Ok(DecodeAction::Done),
            TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(value),
            } => {
                self.items_.push(Key::Num(value));
                Ok(Self::element_action_())
            }
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } => {
                self.items_.push(Key::Text(text.to_owned()));
                Ok(Self::element_action_())
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Vec<Key>, Self> {
        Ok(self.items_)
    }
}

/// 显式声明 mask / 元素形态的通用 parser（用于 Unit 与错误用例）。
///
/// 值位置：接受一个 U16 或 Unit 值后 `Done`；元素位置：逐元素累积，`SeqEnd` 时
/// 结束。字符串候选不出现在本 parser 的用例里。
struct MaskParser {
    mask_: TokenKindMask,
    elem_: bool,
    events_: Vec<TokenEvent<'static>>,
}

impl MaskParser {
    fn value_(mask: TokenKindMask) -> Self {
        MaskParser {
            mask_: mask,
            elem_: false,
            events_: Vec::new(),
        }
    }

    fn element_(mask: TokenKindMask) -> Self {
        MaskParser {
            mask_: mask,
            elem_: true,
            events_: Vec::new(),
        }
    }

    fn elem_action_(&self) -> DecodeAction {
        DecodeAction::NeedElemOrEnd {
            elem: ElemKind::ValueOneOf(self.mask_),
            allow_null: true,
        }
    }
}

impl TrMessageDecoder for MaskParser {
    type Output = Vec<TokenEvent<'static>>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        if self.elem_ {
            DecodeAction::NeedSeqBegin
        } else {
            DecodeAction::NeedValueOneOf { kinds: self.mask_ }
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::SeqBegin { .. } => Ok(self.elem_action_()),
            TokenEvent::SeqEnd => Ok(DecodeAction::Done),
            TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(value),
            } => {
                self.events_.push(TokenEvent::Value {
                    kind: TokenKind::U16,
                    value: ValueRef::U16(value),
                });
                if self.elem_ {
                    Ok(self.elem_action_())
                } else {
                    Ok(DecodeAction::Done)
                }
            }
            TokenEvent::Value {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            } => {
                self.events_.push(TokenEvent::Value {
                    kind: TokenKind::Unit,
                    value: ValueRef::Null,
                });
                if self.elem_ {
                    Ok(self.elem_action_())
                } else {
                    Ok(DecodeAction::Done)
                }
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        Ok(self.events_)
    }
}

/// 按固定窗口（1 字节或整段）驱动用户入口解码器。
fn decode_windowed_<P>(
    parser_: P,
    bytes: &[u8],
    window: usize,
) -> Result<P::Output, JsonMessageDecodeError>
where
    P: TrMessageDecoder,
{
    let mut decoder = JsonDecoder::new(parser_, JsonFormatConfig::compact_default());
    let mut consumed = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            if consumed == bytes.len() {
                return Err(JsonMessageDecodeError::new(
                    JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
                    0usize,
                    consumed,
                ));
            }
            let end = (consumed + window).min(bytes.len());
            match machine.feed(&bytes[consumed..end]) {
                Ok(DecodeMachineStatus::Progress { read, .. }) => {
                    assert!(read <= end - consumed, "消费量超过窗口");
                    assert!(read > 0usize, "Progress 必须消费窗口内的字节");
                    consumed += read;
                }
                Ok(DecodeMachineStatus::Success { read, .. }) => {
                    assert!(read <= end - consumed, "消费量超过窗口");
                    consumed += read;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }
    decoder.try_into_output().map_err(|_| {
        JsonMessageDecodeError::new(
            JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
            0usize,
            consumed,
        )
    })
}

/// 断言解码失败为消息层 `UnexpectedToken`。
fn assert_unexpected_token_(result_: Result<impl core::fmt::Debug, JsonMessageDecodeError>) {
    match result_ {
        Err(error) => assert_eq!(
            error.kind(),
            JsonMessageDecodeKind::Message(TrMessageError::UnexpectedToken),
            "期望 UnexpectedToken，实际 {error:?}"
        ),
        Ok(value) => panic!("期望 UnexpectedToken，实际解码成功：{value:?}"),
    }
}

/// 验证 JSON 的 `U16OrStr` 形状在整段与 1 字节窗口下解码。
/// Verify JSON `U16OrStr`-shaped decoding with whole-buffer and one-byte
/// windows.
///
/// - 目标 / Goal：字符串与数字都不写变体 tag，仅凭首字符唯一分类；`-0` 与既有
///   `NeedValue{U16}` 一样按 0 接受。
///   / Strings and numbers write no variant tag and are uniquely classified by
///   the first character; `-0` is accepted as 0 like existing `NeedValue{U16}`.
/// - 手段 / Method：对每个样本分别用 1 字节与整段窗口驱动 `KeyParser`；数字尾部
///   带空格作为 token 边界。
///   / Drive `KeyParser` with one-byte and whole-buffer windows; numbers carry a
///   trailing space as the token boundary.
/// - 判定 / Criteria：解码结果等于样本，1 字节窗口不越界。
///   / Decoded values match the samples and one-byte windows never overrun.
#[test]
fn u16_or_str_decodes_without_tag_() {
    let cases: [(&[u8], Key); 5] = [
        (b"\"x\"", Key::Text(String::from("x"))),
        (b"\"header\"", Key::Text(String::from("header"))),
        (b"0 ", Key::Num(0u16)),
        (b"300 ", Key::Num(300u16)),
        (b"65535 ", Key::Num(65535u16)),
    ];
    for (wire, expected) in cases {
        for window in [1usize, wire.len()] {
            assert_eq!(
                decode_windowed_(KeyParser::new_(), wire, window),
                Ok(expected.clone()),
                "wire={:?} window={window}",
                String::from_utf8_lossy(wire)
            );
        }
    }

    assert_eq!(
        decode_windowed_(KeyParser::new_(), b"-0 ", 1usize),
        Ok(Key::Num(0u16)),
        "`-0` 与既有 NeedValue{{U16}} 一样按 0 接受"
    );
}

/// 验证 `Vec<U16OrStr>` 通过 `ElemKind::ValueOneOf` 解码。
/// Verify `Vec<U16OrStr>` decodes through `ElemKind::ValueOneOf`.
///
/// - 目标 / Goal：序列元素复用同一分类器，混合字符串与数字、1 字节窗口可用。
///   / Sequence elements reuse the classifier for mixed strings/numbers under
///   one-byte windows.
/// - 手段 / Method：wire `["x",1,300]` 分别用两种窗口驱动 `KeysParser`。
///   / Drive `KeysParser` on `["x",1,300]` with both window sizes.
/// - 判定 / Criteria：得到 `[Text("x"), Num(1), Num(300)]`。
///   / The result is `[Text("x"), Num(1), Num(300)]`.
#[test]
fn vec_u16_or_str_decodes_() {
    let wire = br#"["x",1,300]"#;
    let expected = vec![Key::Text(String::from("x")), Key::Num(1u16), Key::Num(300u16)];
    for window in [1usize, wire.len()] {
        assert_eq!(
            decode_windowed_(KeysParser::new_(), wire, window),
            Ok(expected.clone()),
            "window={window}"
        );
    }
}

/// 验证非候选首字符与 wire 重叠候选集都报 `UnexpectedToken`。
/// Verify non-candidate first characters and wire-overlapping masks report
/// `UnexpectedToken`.
///
/// - 目标 / Goal：`true`（Bool）、`[]`（Bytes）、`null`（Unit）都不在
///   `U16|String` 内；`U16|U32` 在数字上命中多个候选，v1 不做隐式 canonical
///   选择；`1.5` 首字符按数字类选中 `U16`，随后由数字 codec 报 `InvalidSyntax`
///   （数字语法重叠，分类器不越权改判）。
///   / `true` (Bool), `[]` (Bytes) and `null` (Unit) are outside `U16|String`;
///   `U16|U32` hits multiple numeric candidates and v1 makes no implicit
///   canonical choice; `1.5` selects `U16` by first character and then the
///   number codec reports `InvalidSyntax` (numeric grammar overlap is not
///   re-classified).
/// - 手段 / Method：对每个 wire 用 `KeyParser` 驱动，对 `U16|U32` 用
///   `MaskParser::value_`。
///   / Drive `KeyParser` per wire and `MaskParser::value_` for `U16|U32`.
/// - 判定 / Criteria：全部为消息层 `UnexpectedToken`。
///   / All are message-layer `UnexpectedToken`.
#[test]
fn rejects_non_candidate_and_overlapping_masks_() {
    for wire in [&b"true"[..], &b"[]"[..], &b"null"[..]] {
        assert_unexpected_token_(decode_windowed_(KeyParser::new_(), wire, 1usize));
        assert_unexpected_token_(decode_windowed_(KeyParser::new_(), wire, wire.len()));
    }
    let overlapping = TokenKindMask::U16.union(TokenKindMask::U32);
    assert_unexpected_token_(decode_windowed_(
        MaskParser::value_(overlapping),
        b"1 ",
        1usize,
    ));

    // `1.5` 的首字符属于数字类，mask 命中唯一 `U16`；小数语法由数字 codec 拒绝。
    match decode_windowed_(KeyParser::new_(), b"1.5 ", 1usize) {
        Err(error) => assert_eq!(
            error.kind(),
            JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax),
            "期望数字 codec 报 InvalidSyntax"
        ),
        Ok(key) => panic!("U16 目标不应接受小数，实际 {key:?}"),
    }
}

/// 验证 `Unit` 只由 mask 显式声明时接受 `null`。
/// Verify `Unit` accepts `null` only when the mask declares it explicitly.
///
/// - 目标 / Goal：`UNIT` mask 把 `null` 解成 `Value { Unit, Null }`；
///   `U16|String` 不隐含接受 null。
///   / A `UNIT` mask decodes `null` as `Value { Unit, Null }`; `U16|String` does
///   not implicitly accept null.
/// - 手段 / Method：用 `MaskParser::value_(UNIT)` 与 `KeyParser` 分别解码
///   `null`。
///   / Decode `null` with `MaskParser::value_(UNIT)` and `KeyParser`.
/// - 判定 / Criteria：前者得到 Unit/Null，后者报 `UnexpectedToken`。
///   / The former yields Unit/Null; the latter reports `UnexpectedToken`.
#[test]
fn unit_is_explicit_in_mask_() {
    let decoded = decode_windowed_(MaskParser::value_(TokenKindMask::UNIT), b"null", 1usize)
        .expect("UNIT mask 应接受 null");
    assert_eq!(
        decoded,
        vec![TokenEvent::Value {
            kind: TokenKind::Unit,
            value: ValueRef::Null,
        }]
    );
    assert_unexpected_token_(decode_windowed_(KeyParser::new_(), b"null", 1usize));
}

/// 验证 `ValueOneOf` 元素的 `allow_null` 发 `Value { Unit, Null }`。
/// Verify `allow_null` on `ValueOneOf` elements emits `Value { Unit, Null }`.
///
/// - 目标 / Goal：`allow_null = true` 时元素 null 用 concrete `Unit` 表达，
///   不做候选间的隐式选择。
///   / With `allow_null = true` element null is expressed as concrete `Unit`
///   with no implicit candidate choice.
/// - 手段 / Method：wire `[1,null]` 驱动 `MaskParser::element_`。
///   / Drive `MaskParser::element_` on `[1,null]`.
/// - 判定 / Criteria：事件序列为 U16(1) + Unit/Null。
///   / The event sequence is U16(1) + Unit/Null.
#[test]
fn value_one_of_allow_null_uses_unit_() {
    let decoded = decode_windowed_(
        MaskParser::element_(u16_or_string_()),
        b"[1,null]",
        1usize,
    )
    .expect("allow_null 应接受元素 null");
    assert_eq!(
        decoded,
        vec![
            TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(1u16),
            },
            TokenEvent::Value {
                kind: TokenKind::Unit,
                value: ValueRef::Null,
            },
        ]
    );
}

/// 验证 `NeedValue` 路径不被 OneOf 改变：字符串仍被 `NeedValue{U16}` 拒绝。
/// Verify the `NeedValue` path is unchanged: a string is still rejected by
/// `NeedValue{U16}`.
///
/// - 目标 / Goal：新增原语只影响显式使用 `NeedValueOneOf` 的 parser。
///   / The new primitive only affects parsers that explicitly use
///   `NeedValueOneOf`.
/// - 手段 / Method：用 `NeedValue { kind: U16 }` 的 parser 解码 `"x"`。
///   / Decode `"x"` with a `NeedValue { kind: U16 }` parser.
/// - 判定 / Criteria：报 token 层 `InvalidSyntax`（数字目标拒绝字符串起始）。
///   / It reports token-layer `InvalidSyntax` (a number target rejects a string
///   start).
#[test]
fn need_value_path_is_unchanged_() {
    struct ExactParser;

    impl TrMessageDecoder for ExactParser {
        type Output = ();

        const TAG_WIDTH: TagWidth = TagWidth::U16;

        fn start(&self) -> DecodeAction {
            DecodeAction::NeedValue {
                kind: TokenKind::U16,
            }
        }

        fn on_event(&mut self, _event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
            Ok(DecodeAction::Done)
        }

        fn finish(self) -> Result<(), Self> {
            Ok(())
        }
    }

    match decode_windowed_(ExactParser, b"\"x\"", 1usize) {
        Err(error) => assert_eq!(
            error.kind(),
            JsonMessageDecodeKind::Token(JsonDecodeKind::InvalidSyntax),
            "期望 NeedValue 仍按 token 层 InvalidSyntax 拒绝字符串"
        ),
        Ok(()) => panic!("NeedValue{{U16}} 不应接受字符串"),
    }
}
