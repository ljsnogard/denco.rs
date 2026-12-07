//! 叶子值联合（`NeedValueOneOf` / `ElemKind::ValueOneOf`）的 MP 首 tag 分类。
//!
//! 分类只 peek 当前位置的首字节：tag 决定一组 wire 兼容的 [`TokenKind`]，再与
//! 调用方给出的 [`TokenKindMask`] 求交得到唯一 concrete kind。不消费、不回溯、
//! 不缓冲整值，因此 1 字节窗口天然成立。
//!
//! v1 只支持 **wire-disjoint** 候选集：命中零个或多个候选都返回 `None`，由调用方
//! 报 [`TrMessageError::UnexpectedToken`]，不做隐式 canonical 选择（见 issue #10）。
//!
//! [`TrMessageError::UnexpectedToken`]: abs_denco::message::TrMessageError::UnexpectedToken

use abs_denco::message::{TokenKind, TokenKindMask};

/// 无符号整数 tag（fixint / `uint8..64`）能落到的 kind。
///
/// 与 `NeedValue` 的接受面一致：`NarrowUInt`/`U64` codec 只收无符号 tag，而
/// `IntDecoder` 也接受无符号 tag（值在目标范围内即可）。
const UNSIGNED_TAG_KINDS_: &[TokenKind] = &[
    TokenKind::U8,
    TokenKind::U16,
    TokenKind::U32,
    TokenKind::U64,
    TokenKind::I8,
    TokenKind::I16,
    TokenKind::I32,
    TokenKind::I64,
];

/// 有符号整数 tag（`int8..64` / negative fixint）能落到的 kind。
const SIGNED_TAG_KINDS_: &[TokenKind] =
    &[TokenKind::I8, TokenKind::I16, TokenKind::I32, TokenKind::I64];

/// MP `str` tag 能落到的 kind。
const STR_TAG_KINDS_: &[TokenKind] = &[TokenKind::String, TokenKind::Char];

/// MP `bin` tag 能落到的 kind（`U128`/`I128` 只接受长度恰为 16 的 `bin`）。
const BIN_TAG_KINDS_: &[TokenKind] = &[TokenKind::Bytes, TokenKind::U128, TokenKind::I128];

/// 首 tag → 可能的 concrete kind；不是叶子值开头时返回 `None`。
fn candidates_(tag: u8) -> Option<&'static [TokenKind]> {
    match tag {
        0x00..=0x7f | 0xcc..=0xcf => Some(UNSIGNED_TAG_KINDS_),
        0xd0..=0xd3 | 0xe0..=0xff => Some(SIGNED_TAG_KINDS_),
        0xca => Some(&[TokenKind::F32]),
        0xcb => Some(&[TokenKind::F64]),
        0xc2 | 0xc3 => Some(&[TokenKind::Bool]),
        0xc0 => Some(&[TokenKind::Unit]),
        0xa0..=0xbf | 0xd9..=0xdb => Some(STR_TAG_KINDS_),
        0xc4..=0xc6 => Some(BIN_TAG_KINDS_),
        _ => None,
    }
}

/// 在 `kinds` 内按首 tag 选唯一 concrete kind。
///
/// 返回 `None` 的三种情形：tag 不是叶子值开头、候选不在 mask 内、mask 命中多个
/// 候选（wire 重叠）。调用方统一报 `UnexpectedToken`。
pub(super) fn select_kind_(kinds: TokenKindMask, tag: u8) -> Option<TokenKind> {
    let mut chosen = None;
    for &kind in candidates_(tag)? {
        if !kinds.contains(kind) {
            continue;
        }
        if chosen.is_some() {
            return None;
        }
        chosen = Some(kind);
    }
    chosen
}

#[cfg(test)]
mod tests_ {
    use abs_denco::message::{TokenKind, TokenKindMask};

    use super::select_kind_;

    /// `U16 | String`（`U16OrStr` 的候选集）。
    fn u16_or_string_() -> TokenKindMask {
        TokenKindMask::U16.union(TokenKindMask::STRING)
    }

    /// 验证首 tag 分类表与 `U16 | String` 的严格不相交。
    /// Verify the first-tag table and strict disjointness of `U16 | String`.
    ///
    /// - 目标 / Goal：整数 tag 只落到整数 kind、str tag 只落到 `String`/`Char`、
    ///   bin tag 只落到 `Bytes`/`U128`/`I128`；`U16 | String` 在两类 tag 上分别
    ///   唯一选中 `U16`/`String`，其他 tag 不选中。
    ///   / Integer tags only yield integer kinds, str tags only `String`/`Char`,
    ///   bin tags only `Bytes`/`U128`/`I128`; `U16 | String` uniquely selects
    ///   `U16`/`String` on each class and nothing on other tags.
    /// - 手段 / Method：对 `U16` 单 kind mask 检查有符号 tag 被拒；对
    ///   `U16 | String` 逐个列举整数 tag、str tag 与非候选 tag。
    ///   / Check that signed tags are rejected for a `U16`-only mask, then list
    ///   integer tags, str tags and non-candidate tags against `U16 | String`.
    /// - 判定 / Criteria：选择结果与预期完全一致；整数 tag 在 `String` 单 mask
    ///   下无候选，str tag 在 `U16` 单 mask 下无候选。
    ///   / Results match exactly; integer tags have no candidate under a
    ///   `String`-only mask and str tags none under a `U16`-only mask.
    #[test]
    fn selects_disjoint_kinds_() {
        let kinds = u16_or_string_();
        for tag in [0x00u8, 0x7f, 0xcc, 0xcd, 0xce, 0xcf] {
            assert_eq!(
                select_kind_(kinds, tag),
                Some(TokenKind::U16),
                "整数 tag {tag:#04x} 应唯一选中 U16"
            );
        }
        for tag in [0xa0u8, 0xbf, 0xd9, 0xda, 0xdb] {
            assert_eq!(
                select_kind_(kinds, tag),
                Some(TokenKind::String),
                "文本 tag {tag:#04x} 应唯一选中 String"
            );
        }
        for tag in [
            0xc0u8, 0xc1, 0xc2, 0xc3, 0xc4, 0xc7, 0xca, 0xcb, 0xd0, 0xd4, 0xe0, 0x80, 0x90, 0xdc,
            0xde,
        ] {
            assert_eq!(
                select_kind_(kinds, tag),
                None,
                "非候选 tag {tag:#04x} 不应被选中"
            );
        }

        assert_eq!(
            select_kind_(TokenKindMask::U16, 0xd0),
            None,
            "U16 单 mask 不接受 int8 tag"
        );
        assert_eq!(
            select_kind_(TokenKindMask::U16, 0xcd),
            Some(TokenKind::U16)
        );
        assert_eq!(
            select_kind_(TokenKindMask::I32, 0xd0),
            Some(TokenKind::I32),
            "I32 单 mask 接受 int8 tag（范围由 codec 检查）"
        );
        assert_eq!(
            select_kind_(TokenKindMask::STRING, 0xa1),
            Some(TokenKind::String)
        );
        assert_eq!(select_kind_(TokenKindMask::CHAR, 0xa1), Some(TokenKind::Char));
        assert_eq!(
            select_kind_(TokenKindMask::U128, 0xc4),
            Some(TokenKind::U128)
        );
        assert_eq!(
            select_kind_(TokenKindMask::UNIT, 0xc0),
            Some(TokenKind::Unit)
        );
    }

    /// 验证重叠候选与非法首字节都返回 `None`（不做隐式 canonical 选择）。
    /// Verify overlapping candidates and invalid first bytes return `None` with
    /// no implicit canonical choice.
    ///
    /// - 目标 / Goal：`U16 | U32` 这类 wire 重叠集在整数 tag 上无唯一候选；
    ///   `String | Char` 在 str tag 上同样无唯一候选。
    ///   / Wire-overlapping sets like `U16 | U32` have no unique candidate on
    ///   integer tags; `String | Char` likewise on str tags.
    /// - 手段 / Method：用重叠 mask 调 `select_kind_`，并对 never-used tag
    ///   `0xc1` 调用。
    ///   / Call `select_kind_` with the overlapping masks and on the never-used
    ///   tag `0xc1`.
    /// - 判定 / Criteria：全部返回 `None`。
    ///   / Every call returns `None`.
    #[test]
    fn rejects_overlap_and_non_leaf_tags_() {
        let overlapping_int = TokenKindMask::U16.union(TokenKindMask::U32);
        assert_eq!(select_kind_(overlapping_int, 0x05), None);
        assert_eq!(select_kind_(overlapping_int, 0xcd), None);

        let overlapping_text = TokenKindMask::STRING.union(TokenKindMask::CHAR);
        assert_eq!(select_kind_(overlapping_text, 0xa1), None);

        assert_eq!(select_kind_(TokenKindMask::ALL, 0xc1), None);
        assert_eq!(select_kind_(TokenKindMask::ALL, 0x80), None);
        assert_eq!(select_kind_(TokenKindMask::ALL, 0x91), None);
    }
}
