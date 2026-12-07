//! 叶子值联合（`NeedValueOneOf` / `ElemKind::ValueOneOf`）的 JSON 首字符分类。
//!
//! 分类只 peek 当前位置的第一个非空白字节。首字符先归入 wire 族（字符串 / 数字 /
//! bool / `null` / 数字数组），再与调用方给出的 [`TokenKindMask`] 求交：
//!
//! * 恰好一个候选：直接按该 kind 启动既有 leaf codec；
//! * 数字族有多个整数候选：JSON 数字没有 wire 宽度，但整数值是精确的。先用
//!   无符号/有符号最宽 codec 解码一次（`u128` / `i128`），完成时按
//!   [`TokenKind`] 声明顺序选首个能表示该值的候选。这是 serde untagged 的
//!   「按声明顺序 first-fit」在无缓冲/无回溯下的等价形式；
//! * 整数与浮点混合、或多个浮点候选：同一文本可能同时属于多个 kind，v1 不做
//!   隐式选择，返回 `None`；
//! * `String`/`Char`、`Bytes` 等非数字族仍有多个候选时同样返回 `None`。
//!
//! [`TrMessageError::UnexpectedToken`]: abs_denco::message::TrMessageError::UnexpectedToken

use abs_denco::message::{TokenKind, TokenKindMask, ValueRef};

/// JSON 数字首字符能落到的 kind。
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

/// 数字族里属于整数的 kind。
const INTEGER_KINDS_: &[TokenKind] = &[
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
];

/// 非负整数的按值收敛顺序（[`TokenKind`] 声明顺序）。
const NON_NEGATIVE_ORDER_: &[TokenKind] = INTEGER_KINDS_;

/// 负整数的按值收敛顺序（只含有符号 kind）。
const NEGATIVE_ORDER_: &[TokenKind] = &[
    TokenKind::I8,
    TokenKind::I16,
    TokenKind::I32,
    TokenKind::I64,
    TokenKind::I128,
];

/// 整数探测方向：决定使用 `u128` 还是 `i128` 宽 codec。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IntProbeKind {
    /// 非负数字（首位是数字）→ `u128`。
    Unsigned,
    /// 负号开头 → `i128`（`-0` 也走这里，值仍是 0）。
    Signed,
}

/// 单次 OneOf 的分类计划。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OneOfPlan {
    /// 唯一候选：直接启动该 kind 的既有 leaf codec。
    Kind(TokenKind),
    /// 整数族多个候选：先按 `probe` 用宽 codec 解码，完成时按值收敛。
    Integer {
        /// 候选集合（决定收敛结果）。
        mask: TokenKindMask,
        /// 探测方向。
        probe: IntProbeKind,
    },
}

/// 在 `kinds` 内为 `byte` 制定计划。
///
/// 返回 `None` 表示：首字符不是叶子值开头、mask 与该 wire 族没有交集，或数字族
/// 的候选包含浮点 / 多个浮点（v1 不做隐式选择）。
pub(super) fn plan_(kinds: TokenKindMask, byte: u8) -> Option<OneOfPlan> {
    match byte {
        b'"' => unique_(kinds, &[TokenKind::String, TokenKind::Char]),
        b't' | b'f' => unique_(kinds, &[TokenKind::Bool]),
        b'n' => unique_(kinds, &[TokenKind::Unit]),
        b'[' => unique_(kinds, &[TokenKind::Bytes]),
        b'-' | b'0'..=b'9' => {
            let mut count = 0usize;
            let mut chosen = None;
            let mut all_integer = true;
            for &kind in NUMBER_KINDS_ {
                if !kinds.contains(kind) {
                    continue;
                }
                count += 1usize;
                chosen = Some(kind);
                if !INTEGER_KINDS_.contains(&kind) {
                    all_integer = false;
                }
            }
            match count {
                0usize => None,
                1usize => Some(OneOfPlan::Kind(chosen?)),
                _ if all_integer => Some(OneOfPlan::Integer {
                    mask: kinds,
                    probe: if byte == b'-' {
                        IntProbeKind::Signed
                    } else {
                        IntProbeKind::Unsigned
                    },
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// 从固定候选表里取唯一候选；零个或多个返回 `None`。
fn unique_(kinds: TokenKindMask, compatible: &[TokenKind]) -> Option<OneOfPlan> {
    let mut chosen = None;
    for &kind in compatible {
        if !kinds.contains(kind) {
            continue;
        }
        if chosen.is_some() {
            return None;
        }
        chosen = Some(kind);
    }
    chosen.map(OneOfPlan::Kind)
}

/// 整数族宽 codec 的探测输出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IntProbe {
    /// 非负数值。
    Unsigned(u128),
    /// 有符号数值（可能为 0）。
    Signed(i128),
}

/// 整数族按值收敛：取首个能表示探测值的候选。
///
/// 顺序固定为 [`TokenKind`] 声明顺序；负值只看有符号候选。没有候选能表示该
/// 值时返回 `None`，由调用方报 `UnexpectedToken`。
pub(super) fn resolve_int_(
    kinds: TokenKindMask,
    probe: IntProbe,
) -> Option<(TokenKind, ValueRef<'static>)> {
    match probe {
        IntProbe::Unsigned(value) => resolve_non_negative_(kinds, value),
        IntProbe::Signed(value) if value >= 0i128 => resolve_non_negative_(kinds, value as u128),
        IntProbe::Signed(value) => {
            for &kind in NEGATIVE_ORDER_ {
                if !kinds.contains(kind) {
                    continue;
                }
                if let Some(value_ref) = negative_value_(kind, value) {
                    return Some((kind, value_ref));
                }
            }
            None
        }
    }
}

/// 非负值的收敛：按声明顺序取首个装得下的候选。
fn resolve_non_negative_(
    kinds: TokenKindMask,
    value: u128,
) -> Option<(TokenKind, ValueRef<'static>)> {
    for &kind in NON_NEGATIVE_ORDER_ {
        if !kinds.contains(kind) {
            continue;
        }
        let value_ref = match kind {
            TokenKind::U8 => u8::try_from(value).ok().map(ValueRef::U8),
            TokenKind::U16 => u16::try_from(value).ok().map(ValueRef::U16),
            TokenKind::U32 => u32::try_from(value).ok().map(ValueRef::U32),
            TokenKind::U64 => u64::try_from(value).ok().map(ValueRef::U64),
            TokenKind::U128 => Some(ValueRef::U128(value)),
            TokenKind::I8 => i8::try_from(value).ok().map(ValueRef::I8),
            TokenKind::I16 => i16::try_from(value).ok().map(ValueRef::I16),
            TokenKind::I32 => i32::try_from(value).ok().map(ValueRef::I32),
            TokenKind::I64 => i64::try_from(value).ok().map(ValueRef::I64),
            TokenKind::I128 => i128::try_from(value).ok().map(ValueRef::I128),
            _ => None,
        };
        if let Some(value_ref) = value_ref {
            return Some((kind, value_ref));
        }
    }
    None
}

/// 负值的收敛：只含有符号候选。
fn negative_value_(kind: TokenKind, value: i128) -> Option<ValueRef<'static>> {
    match kind {
        TokenKind::I8 => i8::try_from(value).ok().map(ValueRef::I8),
        TokenKind::I16 => i16::try_from(value).ok().map(ValueRef::I16),
        TokenKind::I32 => i32::try_from(value).ok().map(ValueRef::I32),
        TokenKind::I64 => i64::try_from(value).ok().map(ValueRef::I64),
        TokenKind::I128 => Some(ValueRef::I128(value)),
        _ => None,
    }
}

#[cfg(test)]
mod tests_ {
    use abs_denco::message::{TokenKind, TokenKindMask, ValueRef};

    use super::{IntProbe, IntProbeKind, OneOfPlan, plan_, resolve_int_};

    /// 验证 wire-disjoint 集合仍走唯一候选计划。
    /// Verify wire-disjoint sets still produce a single-candidate plan.
    ///
    /// - 目标 / Goal：`U16 | String` 在 `"` 上计划 `String`、在数字上计划 `U16`；
    ///   非候选首字符返回 `None`。
    ///   / `U16 | String` plans `String` on `"` and `U16` on digits;
    ///   non-candidate characters return `None`.
    /// - 手段 / Method：对代表性首字符调 `plan_`。
    ///   / Call `plan_` for representative first characters.
    /// - 判定 / Criteria：计划与预期完全一致。
    ///   / Plans match the expectations.
    #[test]
    fn plans_unique_candidates_() {
        let kinds = TokenKindMask::U16.union(TokenKindMask::STRING);
        assert_eq!(plan_(kinds, b'"'), Some(OneOfPlan::Kind(TokenKind::String)));
        assert_eq!(plan_(kinds, b'7'), Some(OneOfPlan::Kind(TokenKind::U16)));
        assert_eq!(plan_(kinds, b'-'), Some(OneOfPlan::Kind(TokenKind::U16)));
        for byte in b"tn[} ".iter().copied() {
            assert_eq!(plan_(kinds, byte), None, "byte {byte:#04x}");
        }
    }

    /// 验证整数族多候选生成按值收敛计划，浮点混合仍是 `None`。
    /// Verify multi-candidate integer families produce value-resolution plans and
    /// float mixes remain `None`.
    ///
    /// - 目标 / Goal：`U16 | U32` 生成 `Integer { Unsigned }`；`I8 | I32` 在 `-`
    ///   上生成 `Integer { Signed }`；`U16 | F32` 与 `F32 | F64` 返回 `None`。
    ///   / `U16 | U32` yields `Integer { Unsigned }`; `I8 | I32` on `-` yields
    ///   `Integer { Signed }`; `U16 | F32` and `F32 | F64` return `None`.
    /// - 手段 / Method：对代表性 mask 与首字符调 `plan_`。
    ///   / Call `plan_` with representative masks and first characters.
    /// - 判定 / Criteria：计划与预期一致。
    ///   / Plans match.
    #[test]
    fn plans_integer_resolution_() {
        let unsigned = TokenKindMask::U16.union(TokenKindMask::U32);
        assert_eq!(
            plan_(unsigned, b'7'),
            Some(OneOfPlan::Integer {
                mask: unsigned,
                probe: IntProbeKind::Unsigned,
            })
        );
        let signed = TokenKindMask::I8.union(TokenKindMask::I32);
        assert_eq!(
            plan_(signed, b'-'),
            Some(OneOfPlan::Integer {
                mask: signed,
                probe: IntProbeKind::Signed,
            })
        );
        assert_eq!(
            plan_(TokenKindMask::U16.union(TokenKindMask::F32), b'7'),
            None
        );
        assert_eq!(
            plan_(TokenKindMask::F32.union(TokenKindMask::F64), b'7'),
            None
        );
    }

    /// 验证整数按值收敛的顺序与范围检查。
    /// Verify the ordering and range checks of integer value resolution.
    ///
    /// - 目标 / Goal：非负值按 `U8,U16,...,I8..` 顺序取首个装得下的候选；负值
    ///   只看有符号候选；`-0` 可按非负值选中无符号 kind。
    ///   / Non-negative values take the first fitting candidate in
    ///   `U8,U16,...,I8..` order; negative values only consider signed kinds;
    ///   `-0` may select an unsigned kind.
    /// - 手段 / Method：对代表性值调 `resolve_int_`。
    ///   / Call `resolve_int_` for representative values.
    /// - 判定 / Criteria：kind 与 `ValueRef` 载荷都符合预期。
    ///   / Both the kind and `ValueRef` payload match.
    #[test]
    fn resolves_integer_values_() {
        let unsigned = TokenKindMask::U16.union(TokenKindMask::U32);
        assert_eq!(
            resolve_int_(unsigned, IntProbe::Unsigned(300u128)),
            Some((TokenKind::U16, ValueRef::U16(300u16)))
        );
        assert_eq!(
            resolve_int_(unsigned, IntProbe::Unsigned(70_000u128)),
            Some((TokenKind::U32, ValueRef::U32(70_000u32)))
        );

        let signed = TokenKindMask::I16.union(TokenKindMask::I32);
        assert_eq!(
            resolve_int_(signed, IntProbe::Signed(-300i128)),
            Some((TokenKind::I16, ValueRef::I16(-300i16)))
        );
        assert_eq!(
            resolve_int_(signed, IntProbe::Signed(70_000i128)),
            Some((TokenKind::I32, ValueRef::I32(70_000i32)))
        );

        let mixed = TokenKindMask::U16.union(TokenKindMask::I32);
        assert_eq!(
            resolve_int_(mixed, IntProbe::Signed(-300i128)),
            Some((TokenKind::I32, ValueRef::I32(-300i32)))
        );
        assert_eq!(
            resolve_int_(mixed, IntProbe::Signed(0i128)),
            Some((TokenKind::U16, ValueRef::U16(0u16))),
            "`-0` 可按非负值选中无符号 kind"
        );

        assert_eq!(
            resolve_int_(
                TokenKindMask::U8.union(TokenKindMask::U16),
                IntProbe::Unsigned(u128::MAX)
            ),
            None
        );
    }
}
