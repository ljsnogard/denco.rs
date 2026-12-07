//! 叶子值联合（`NeedValueOneOf` / `ElemKind::ValueOneOf`）的 JSON 首字符分类。
//!
//! 分类只 peek 当前位置的第一个非空白字节：首字符决定一组 wire 兼容的
//! [`TokenKind`]，再与调用方给出的 [`TokenKindMask`] 求交得到唯一 concrete kind。
//! 不消费、不回溯、不缓冲整值。
//!
//! v1 只支持 **wire-disjoint** 候选集：命中零个或多个候选都返回 `None`，由调用方
//! 报 [`TrMessageError::UnexpectedToken`]，不做隐式 canonical 选择（见 issue #10）。
//!
//! [`TrMessageError::UnexpectedToken`]: abs_denco::message::TrMessageError::UnexpectedToken

use abs_denco::message::{TokenKind, TokenKindMask};

/// JSON 数字首字符能落到的 kind。
///
/// 整数与浮点共用同一套数字语法：整数值可以解成浮点，浮点文本只适合浮点；因此
/// 一个数字首字符对 12 个数字 kind 都可能成立，跨数字 kind 的联合一律视为
/// wire 重叠。
const NUMBER_KINDS_: &[TokenKind] = &[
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
    TokenKind::F32,
    TokenKind::F64,
];

/// 首字符 → 可能的 concrete kind；不是叶子值开头时返回 `None`。
///
/// `-0` 与既有 `NeedValue` 路径一致：负号开头也作为无符号 0 的可能来源，范围
/// 检查仍由数字 codec 完成。
fn candidates_(byte: u8) -> Option<&'static [TokenKind]> {
    match byte {
        b'"' => Some(&[TokenKind::String, TokenKind::Char]),
        b'-' | b'0'..=b'9' => Some(NUMBER_KINDS_),
        b't' | b'f' => Some(&[TokenKind::Bool]),
        b'n' => Some(&[TokenKind::Unit]),
        b'[' => Some(&[TokenKind::Bytes]),
        _ => None,
    }
}

/// 在 `kinds` 内按首字符选唯一 concrete kind。
///
/// 返回 `None` 的三种情形：首字符不是叶子值开头、候选不在 mask 内、mask 命中
/// 多个候选（wire 重叠）。调用方统一报 `UnexpectedToken`。
pub(super) fn select_kind_(kinds: TokenKindMask, byte: u8) -> Option<TokenKind> {
    let mut chosen = None;
    for &kind in candidates_(byte)? {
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

    /// 验证 JSON 首字符分类与 `U16 | String` 的唯一选择。
    /// Verify the JSON first-character table and unique `U16 | String` choice.
    ///
    /// - 目标 / Goal：`"` → `String`/`Char`，数字与 `-` → 12 个数字 kind，
    ///   `t`/`f` → `Bool`，`n` → `Unit`，`[` → `Bytes`；`U16 | String` 在
    ///   `"`/数字/`-` 上唯一选中 `String`/`U16`，非候选字符返回 `None`。
    ///   / `"` → `String`/`Char`, digits and `-` → the 12 numeric kinds,
    ///   `t`/`f` → `Bool`, `n` → `Unit`, `[` → `Bytes`; `U16 | String` uniquely
    ///   selects `String`/`U16` for `"`/digits/`-` and `None` elsewhere.
    /// - 手段 / Method：逐字符调用 `select_kind_`，并检查单 kind mask 的选择。
    ///   / Call `select_kind_` per character and check single-kind masks.
    /// - 判定 / Criteria：选择结果与候选表一致；`-` 按 `-0` 语义选中 `U16`。
    ///   / Results match the table; `-` selects `U16` under the `-0` semantics.
    #[test]
    fn selects_disjoint_kinds_() {
        let kinds = u16_or_string_();
        assert_eq!(
            select_kind_(kinds, b'"'),
            Some(TokenKind::String),
            "字符串应唯一选中 String"
        );
        for digit in b"059".iter().copied() {
            assert_eq!(
                select_kind_(kinds, digit),
                Some(TokenKind::U16),
                "数字应唯一选中 U16"
            );
        }
        assert_eq!(
            select_kind_(kinds, b'-'),
            Some(TokenKind::U16),
            "`-0` 也按无符号 0 接受（与既有 NeedValue 一致）"
        );
        for byte in b"tfn[]{} ,:".iter().copied() {
            assert_eq!(
                select_kind_(kinds, byte),
                None,
                "非候选首字符 {byte:#04x} 不应被选中"
            );
        }

        assert_eq!(
            select_kind_(TokenKindMask::CHAR, b'"'),
            Some(TokenKind::Char)
        );
        assert_eq!(
            select_kind_(TokenKindMask::STRING, b'"'),
            Some(TokenKind::String)
        );
        assert_eq!(
            select_kind_(TokenKindMask::F64, b'1'),
            Some(TokenKind::F64)
        );
        assert_eq!(
            select_kind_(TokenKindMask::BOOL, b't'),
            Some(TokenKind::Bool)
        );
        assert_eq!(
            select_kind_(TokenKindMask::UNIT, b'n'),
            Some(TokenKind::Unit)
        );
        assert_eq!(
            select_kind_(TokenKindMask::BYTES, b'['),
            Some(TokenKind::Bytes)
        );
        assert_eq!(
            select_kind_(TokenKindMask::U16, b'-'),
            Some(TokenKind::U16)
        );
        assert_eq!(
            select_kind_(TokenKindMask::I16, b'-'),
            Some(TokenKind::I16)
        );
    }

    /// 验证重叠候选与非法首字符返回 `None`（不做隐式 canonical 选择）。
    /// Verify overlapping candidates and invalid first characters return `None`
    /// with no implicit canonical choice.
    ///
    /// - 目标 / Goal：`U16 | U32` 在数字上、`String | Char` 在 `"` 上都没有唯一
    ///   候选；数字与文本混在同一个 mask 时也不会被误判成候选。
    ///   / `U16 | U32` on digits and `String | Char` on `"` have no unique
    ///   candidate; a mask mixing numeric and text kinds is not misclassified.
    /// - 手段 / Method：用重叠 mask 调 `select_kind_`。
    ///   / Call `select_kind_` with the overlapping masks.
    /// - 判定 / Criteria：全部返回 `None`。
    ///   / Every call returns `None`.
    #[test]
    fn rejects_overlap_and_non_leaf_characters_() {
        let overlapping_int = TokenKindMask::U16.union(TokenKindMask::U32);
        assert_eq!(select_kind_(overlapping_int, b'1'), None);

        let overlapping_text = TokenKindMask::STRING.union(TokenKindMask::CHAR);
        assert_eq!(select_kind_(overlapping_text, b'"'), None);

        let numeric_and_text = TokenKindMask::U16.union(TokenKindMask::STRING);
        assert_eq!(select_kind_(numeric_and_text, b't'), None);
        assert_eq!(select_kind_(numeric_and_text, b'['), None);
    }
}
