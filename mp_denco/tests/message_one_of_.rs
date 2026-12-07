//! MP 叶子级无 tag 联合（`NeedValueOneOf` / `ElemKind::ValueOneOf`）的字节级测试。
//!
//! 覆盖 issue #10 的验收面：
//!
//! * `U16OrStr` 形状不写变体 tag，整数与字符串都只靠首 tag 区分；
//! * 1 字节输入窗口下只 peek、不预喂、不缓冲；
//! * 非候选 kind（bool / nil / f32）与 wire 重叠候选（`U16|U32`）报
//!   `UnexpectedToken`；
//! * 序列元素 `Vec<U16OrStr>` 走同一分类器；`allow_null` 发
//!   `Value { kind: Unit, value: Null }`；
//! * `Unit` 只在 mask 显式包含它时接受 nil。
//!
//! 测试文件只使用公开 API；手写 parser 模拟调用方（derive 的 `one_of` 语法不在
//! 本 issue 范围内）。

use std::vec::Vec;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    message::{
        DecodeAction, ElemKind, TagWidth, TokenEvent, TokenKind, TokenKindMask, TrMessageDecoder,
        TrMessageError, ValueRef,
    },
};
use mp_denco::{
    MpDecodeKind,
    message::{MpDecoder, MpFormatConfig, MpMessageDecodeError, MpMessageDecodeKind},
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

/// 显式声明 mask / 元素形态的通用 parser（用于错误与 Unit 用例）。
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
) -> Result<P::Output, MpMessageDecodeError>
where
    P: TrMessageDecoder,
{
    let mut decoder = MpDecoder::new(parser_, MpFormatConfig::map_tag_default());
    let mut consumed = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            if consumed == bytes.len() {
                return Err(MpMessageDecodeError::new(
                    MpMessageDecodeKind::Token(MpDecodeKind::UnexpectedEof),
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
        MpMessageDecodeError::new(
            MpMessageDecodeKind::Token(MpDecodeKind::UnexpectedEof),
            0usize,
            consumed,
        )
    })
}

/// 断言解码失败为消息层 `UnexpectedToken`。
fn assert_unexpected_token_(result_: Result<impl core::fmt::Debug, MpMessageDecodeError>) {
    match result_ {
        Err(error) => assert_eq!(
            error.kind(),
            MpMessageDecodeKind::Message(TrMessageError::UnexpectedToken),
            "期望 UnexpectedToken，实际 {error:?}"
        ),
        Ok(value) => panic!("期望 UnexpectedToken，实际解码成功：{value:?}"),
    }
}

/// 验证 `U16OrStr` 形状在整段与 1 字节窗口下的解码。
/// Verify `U16OrStr`-shaped decoding with whole-buffer and one-byte windows.
///
/// - 目标 / Goal：u16 的 fixint / uint8 / uint16 表示与 MP str 都不写变体 tag，
///   仅凭首 tag 被唯一分类；两种窗口得到同一结果。
///   / u16 fixint/uint8/uint16 and MP str write no variant tag, are uniquely
///   classified by the first tag, and both window sizes agree.
/// - 手段 / Method：对每个样本分别用 `window = 1` 与 `window = 整段` 驱动
///   `KeyParser`。
///   / Drive `KeyParser` per sample with `window = 1` and `window = len`.
/// - 判定 / Criteria：解码结果等于样本；1 字节窗口下每步都不越界。
///   / Decoded values match the samples and one-byte windows never overrun.
#[test]
fn u16_or_str_decodes_without_tag_() {
    let cases: [(&[u8], Key); 6] = [
        (&[0x00u8], Key::Num(0u16)),
        (&[0x7fu8], Key::Num(127u16)),
        (&[0xccu8, 0x80u8], Key::Num(128u16)),
        (&[0xcdu8, 0x01u8, 0x2cu8], Key::Num(300u16)),
        (&[0xcdu8, 0xffu8, 0xffu8], Key::Num(65535u16)),
        (&[0xa1u8, b'x'], Key::Text(String::from("x"))),
    ];
    for (wire, expected) in cases {
        for window in [1usize, wire.len()] {
            assert_eq!(
                decode_windowed_(KeyParser::new_(), wire, window),
                Ok(expected.clone()),
                "wire={wire:02x?} window={window}"
            );
        }
    }

    let text_wire = [0xa6u8, b'h', b'e', b'a', b'd', b'e', b'r'];
    assert_eq!(
        decode_windowed_(KeyParser::new_(), &text_wire, 1usize),
        Ok(Key::Text(String::from("header")))
    );
    assert_eq!(
        decode_windowed_(KeyParser::new_(), &[0xa0u8], 1usize),
        Ok(Key::Text(String::new()))
    );
}

/// 验证 `Vec<U16OrStr>` 通过 `ElemKind::ValueOneOf` 解码。
/// Verify `Vec<U16OrStr>` decodes through `ElemKind::ValueOneOf`.
///
/// - 目标 / Goal：序列元素复用同一分类器，混合整数与字符串、1 字节窗口可用。
///   / Sequence elements reuse the classifier for mixed integers/strings under
///   one-byte windows.
/// - 手段 / Method：编码 `fixarray(3)` + u16(7) + "x" + u16(300)，分别用两种
///   窗口驱动 `KeysParser`。
///   / Encode `fixarray(3)` + u16(7) + "x" + u16(300) and drive `KeysParser`
///   with both window sizes.
/// - 判定 / Criteria：得到 `[Num(7), Text("x"), Num(300)]`。
///   / The result is `[Num(7), Text("x"), Num(300)]`.
#[test]
fn vec_u16_or_str_decodes_() {
    let wire = [0x93u8, 0x07, 0xa1, b'x', 0xcd, 0x01, 0x2c];
    let expected = vec![Key::Num(7u16), Key::Text(String::from("x")), Key::Num(300u16)];
    for window in [1usize, wire.len()] {
        assert_eq!(
            decode_windowed_(KeysParser::new_(), &wire, window),
            Ok(expected.clone()),
            "window={window}"
        );
    }
}

/// 验证非候选 kind 与 wire 重叠候选集都报 `UnexpectedToken`。
/// Verify non-candidate kinds and wire-overlapping masks report
/// `UnexpectedToken`.
///
/// - 目标 / Goal：bool / nil / f32 不在 `U16|String` 内；`U16|U32` 在整数 tag 上
///   命中多个候选，v1 不做隐式 canonical 选择。
///   / bool/nil/f32 are outside `U16|String`; `U16|U32` hits multiple candidates
///   on integer tags and v1 makes no implicit canonical choice.
/// - 手段 / Method：对 `[0xc3]` / `[0xc0]` / `[0xca,0,0,0,0]` 用 `U16|String`，
///   对 `[0xcd,0,1]` 用 `U16|U32` 驱动 `KeyParser`/`MaskParser`。
///   / Use `U16|String` on `[0xc3]`/`[0xc0]`/`[0xca,0,0,0,0]` and `U16|U32` on
///   `[0xcd,0,1]`.
/// - 判定 / Criteria：全部为消息层 `UnexpectedToken`。
///   / All are message-layer `UnexpectedToken`.
#[test]
fn rejects_non_candidate_and_overlapping_masks_() {
    for wire in [&[0xc3u8][..], &[0xc0u8][..], &[0xcau8, 0, 0, 0, 0][..]] {
        assert_unexpected_token_(decode_windowed_(KeyParser::new_(), wire, 1usize));
        assert_unexpected_token_(decode_windowed_(KeyParser::new_(), wire, wire.len()));
    }
    let overlapping = TokenKindMask::U16.union(TokenKindMask::U32);
    assert_unexpected_token_(decode_windowed_(
        MaskParser::value_(overlapping),
        &[0xcd, 0x00, 0x01],
        1usize,
    ));
}

/// 验证 `Unit` 只由 mask 显式声明时接受 nil。
/// Verify `Unit` accepts nil only when the mask declares it explicitly.
///
/// - 目标 / Goal：`UNIT` mask 把 `0xc0` 解成 `Value { Unit, Null }`；
///   `U16|String` 不隐含接受 nil。
///   / A `UNIT` mask decodes `0xc0` as `Value { Unit, Null }`; `U16|String` does
///   not implicitly accept nil.
/// - 手段 / Method：用 `MaskParser::value_(UNIT)` 与 `KeyParser` 分别解码
///   `[0xc0]`。
///   / Decode `[0xc0]` with `MaskParser::value_(UNIT)` and `KeyParser`.
/// - 判定 / Criteria：前者得到 Unit/Null，后者报 `UnexpectedToken`。
///   / The former yields Unit/Null; the latter reports `UnexpectedToken`.
#[test]
fn unit_is_explicit_in_mask_() {
    let decoded = decode_windowed_(MaskParser::value_(TokenKindMask::UNIT), &[0xc0], 1usize)
        .expect("UNIT mask 应接受 nil");
    assert_eq!(
        decoded,
        vec![TokenEvent::Value {
            kind: TokenKind::Unit,
            value: ValueRef::Null,
        }]
    );
    assert_unexpected_token_(decode_windowed_(KeyParser::new_(), &[0xc0], 1usize));
}

/// 验证 `ValueOneOf` 元素的 `allow_null` 发 `Value { Unit, Null }`。
/// Verify `allow_null` on `ValueOneOf` elements emits `Value { Unit, Null }`.
///
/// - 目标 / Goal：`allow_null = true` 时元素 nil 用 concrete `Unit` 表达，
///   不做候选间的隐式选择。
///   / With `allow_null = true` element nil is expressed as concrete `Unit`
///   with no implicit candidate choice.
/// - 手段 / Method：wire 为 `fixarray(2)` + u16(1) + nil，驱动 `MaskParser::element_`。
///   / Wire is `fixarray(2)` + u16(1) + nil, driven by `MaskParser::element_`.
/// - 判定 / Criteria：解码成功（Unit/Null 被 parser 接收）。
///   / Decoding succeeds (the parser receives Unit/Null).
#[test]
fn value_one_of_allow_null_uses_unit_() {
    let decoded =
        decode_windowed_(MaskParser::element_(u16_or_string_()), &[0x92, 0x01, 0xc0], 1usize)
            .expect("allow_null 应接受元素 nil");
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
/// - 判定 / Criteria：报 token 层 `InvalidTag`（既有 NeedValue 的类型校验不变）。
///   / It reports token-layer `InvalidTag` (existing NeedValue type checking
///   stays unchanged).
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

    match decode_windowed_(ExactParser, &[0xa1, b'x'], 1usize) {
        Err(error) => assert_eq!(
            error.kind(),
            MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
            "期望 NeedValue 仍按 token 层 InvalidTag 拒绝字符串"
        ),
        Ok(()) => panic!("NeedValue{{U16}} 不应接受字符串"),
    }
}
