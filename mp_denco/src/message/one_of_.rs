//! 叶子值联合（`NeedValueOneOf` / `ElemKind::ValueOneOf`）的 MP 首 tag 分类。
//!
//! 分类只 peek 当前位置的首字节，不消费。tag 先归入一个 wire 族（无符号整数 /
//! 有符号整数 / f32 / f64 / bool / str / bin / nil），再与调用方给出的
//! [`TokenKindMask`] 求交：
//!
//! * 恰好一个候选：直接按该 kind 启动既有 leaf codec；
//! * 整数族有多个候选：MP tag 编码了宽度与符号，但**同一数值可能被多个整数
//!   kind 表示**（`u16` 的 300 与 `u32` 的 300 是同一段 wire），因此先用族内
//!   最宽 codec 解码一次（无符号 tag → `u64`，有符号 tag → `i64`），完成时按
//!   [`TokenKind`] 声明顺序选首个能表示该值的候选。这是 serde untagged 的
//!   「按声明顺序 first-fit」在 sans-io / 无缓冲 / 无回溯下的等价形式：
//!   `Content` 缓冲 + 逐个 variant 重试被替换成「一次宽解码 + 一次范围选择」；
//! * str / bin 等非整数族仍有多个候选时不做隐式选择，返回 `None`（v1 仍要求
//!   wire-disjoint）。
//!
//! [`TrMessageError::UnexpectedToken`]: abs_denco::message::TrMessageError::UnexpectedToken

use abs_denco::message::{TokenKind, TokenKindMask, ValueRef};

/// 无符号整数 tag（positive fixint / `uint8..64`）能落到的 kind。
///
/// 与 `NeedValue` 的接受面一致：无符号 codec 只收无符号 tag，而 `IntDecoder`
/// 也接受无符号 tag（值在目标范围内即可）。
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

/// 有符号整数 tag（negative fixint / `int8..64`）能落到的 kind。
const SIGNED_TAG_KINDS_: &[TokenKind] = &[
    TokenKind::I8,
    TokenKind::I16,
    TokenKind::I32,
    TokenKind::I64,
];

/// 无符号整数 tag 的按值收敛顺序（[`TokenKind`] 声明顺序）。
const UNSIGNED_PROBE_ORDER_: &[TokenKind] = &[
    TokenKind::U8,
    TokenKind::U16,
    TokenKind::U32,
    TokenKind::U64,
    TokenKind::I8,
    TokenKind::I16,
    TokenKind::I32,
    TokenKind::I64,
];

/// 有符号整数 tag 的按值收敛顺序（只含有符号 kind，与 codec 接受面一致）。
const SIGNED_PROBE_ORDER_: &[TokenKind] = &[
    TokenKind::I8,
    TokenKind::I16,
    TokenKind::I32,
    TokenKind::I64,
];

/// 首 tag 的 wire 族。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagClass {
    /// positive fixint / `uint8..64`：无符号 codec 与 `IntDecoder` 都能读。
    UnsignedInt,
    /// negative fixint / `int8..64`：只有有符号 codec 能读。
    SignedInt,
    /// `f32`。
    Float32,
    /// `f64`。
    Float64,
    /// `bool`。
    Bool,
    /// `nil`。
    Unit,
    /// `str`（`String` / `Char` 共用同一 wire 族）。
    Str,
    /// `bin`（`Bytes` / `U128` / `I128` 共用同一 wire 族）。
    Bin,
}

impl TagClass {
    /// 该族 wire 兼容的 kind 列表。
    fn compatible_(self) -> &'static [TokenKind] {
        match self {
            TagClass::UnsignedInt => UNSIGNED_TAG_KINDS_,
            TagClass::SignedInt => SIGNED_TAG_KINDS_,
            TagClass::Float32 => &[TokenKind::F32],
            TagClass::Float64 => &[TokenKind::F64],
            TagClass::Bool => &[TokenKind::Bool],
            TagClass::Unit => &[TokenKind::Unit],
            TagClass::Str => &[TokenKind::String, TokenKind::Char],
            TagClass::Bin => &[TokenKind::Bytes, TokenKind::U128, TokenKind::I128],
        }
    }
}

/// 首 tag → wire 族；不是叶子值开头时返回 `None`。
fn class_of_(tag: u8) -> Option<TagClass> {
    match tag {
        0x00..=0x7f | 0xcc..=0xcf => Some(TagClass::UnsignedInt),
        0xd0..=0xd3 | 0xe0..=0xff => Some(TagClass::SignedInt),
        0xca => Some(TagClass::Float32),
        0xcb => Some(TagClass::Float64),
        0xc2 | 0xc3 => Some(TagClass::Bool),
        0xc0 => Some(TagClass::Unit),
        0xa0..=0xbf | 0xd9..=0xdb => Some(TagClass::Str),
        0xc4..=0xc6 => Some(TagClass::Bin),
        _ => None,
    }
}

/// 整数 tag 的符号族：决定探测 codec 与候选接受面。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IntFamily {
    /// positive fixint / `uint8..64`。
    UnsignedTag,
    /// negative fixint / `int8..64`。
    SignedTag,
}

/// 单次 OneOf 的分类计划。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OneOfPlan {
    /// 唯一候选：直接启动该 kind 的既有 leaf codec。
    Kind(TokenKind),
    /// 整数族多个候选：先按 `family` 用宽 codec 解码，完成时按值收敛。
    Integer {
        /// 候选集合（决定收敛结果）。
        mask: TokenKindMask,
        /// tag 的符号族（决定探测 codec 与候选顺序）。
        family: IntFamily,
    },
}

/// 在 `kinds` 内为 `tag` 制定计划。
///
/// 返回 `None` 表示：tag 不是叶子值开头、mask 与该 wire 族没有交集，或非整数族
/// 出现多个候选（v1 仍要求 wire-disjoint，不做隐式选择）。
pub(super) fn plan_(kinds: TokenKindMask, tag: u8) -> Option<OneOfPlan> {
    let class = class_of_(tag)?;
    let mut chosen = None;
    let mut count = 0usize;
    for &kind in class.compatible_() {
        if kinds.contains(kind) {
            count += 1usize;
            chosen = Some(kind);
        }
    }
    match (count, class) {
        (0usize, _) => None,
        (1usize, _) => Some(OneOfPlan::Kind(chosen?)),
        (_, TagClass::UnsignedInt) => Some(OneOfPlan::Integer {
            mask: kinds,
            family: IntFamily::UnsignedTag,
        }),
        (_, TagClass::SignedInt) => Some(OneOfPlan::Integer {
            mask: kinds,
            family: IntFamily::SignedTag,
        }),
        _ => None,
    }
}

/// 整数族宽 codec 的探测输出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IntProbe {
    /// 无符号 tag 的 `u64` 值。
    Unsigned(u64),
    /// 有符号 tag 的 `i64` 值。
    Signed(i64),
}

/// 整数族按值收敛：取首个能表示探测值的候选。
///
/// 顺序固定为 [`TokenKind`] 声明顺序（无符号族先按宽度递增，再有符号族；有符号
/// tag 只看有符号候选，与 codec 接受面一致）。没有候选能表示该值时返回 `None`，
/// 由调用方报 `UnexpectedToken`。
pub(super) fn resolve_int_(
    kinds: TokenKindMask,
    probe: IntProbe,
) -> Option<(TokenKind, ValueRef<'static>)> {
    match probe {
        IntProbe::Unsigned(value) => {
            for &kind in UNSIGNED_PROBE_ORDER_ {
                if !kinds.contains(kind) {
                    continue;
                }
                if let Some(value_ref) = unsigned_value_(kind, value) {
                    return Some((kind, value_ref));
                }
            }
            None
        }
        IntProbe::Signed(value) => {
            for &kind in SIGNED_PROBE_ORDER_ {
                if !kinds.contains(kind) {
                    continue;
                }
                if let Some(value_ref) = signed_value_(kind, value) {
                    return Some((kind, value_ref));
                }
            }
            None
        }
    }
}

/// 无符号值 → 候选 kind 的 `ValueRef`；装不下返回 `None`。
fn unsigned_value_(kind: TokenKind, value: u64) -> Option<ValueRef<'static>> {
    match kind {
        TokenKind::U8 => u8::try_from(value).ok().map(ValueRef::U8),
        TokenKind::U16 => u16::try_from(value).ok().map(ValueRef::U16),
        TokenKind::U32 => u32::try_from(value).ok().map(ValueRef::U32),
        TokenKind::U64 => Some(ValueRef::U64(value)),
        TokenKind::I8 => i8::try_from(value).ok().map(ValueRef::I8),
        TokenKind::I16 => i16::try_from(value).ok().map(ValueRef::I16),
        TokenKind::I32 => i32::try_from(value).ok().map(ValueRef::I32),
        TokenKind::I64 => i64::try_from(value).ok().map(ValueRef::I64),
        _ => None,
    }
}

/// 有符号值 → 有符号候选 kind 的 `ValueRef`；装不下返回 `None`。
fn signed_value_(kind: TokenKind, value: i64) -> Option<ValueRef<'static>> {
    match kind {
        TokenKind::I8 => i8::try_from(value).ok().map(ValueRef::I8),
        TokenKind::I16 => i16::try_from(value).ok().map(ValueRef::I16),
        TokenKind::I32 => i32::try_from(value).ok().map(ValueRef::I32),
        TokenKind::I64 => Some(ValueRef::I64(value)),
        _ => None,
    }
}

#[cfg(test)]
mod tests_ {
    use abs_denco::message::{TokenKind, TokenKindMask, ValueRef};

    use super::{IntFamily, IntProbe, OneOfPlan, plan_, resolve_int_};

    /// `U16 | String`（`U16OrStr` 的候选集）。
    fn u16_or_string_() -> TokenKindMask {
        TokenKindMask::U16.union(TokenKindMask::STRING)
    }

    /// 验证 wire-disjoint 集合仍走唯一候选计划。
    /// Verify wire-disjoint sets still produce a single-candidate plan.
    ///
    /// - 目标 / Goal：`U16 | String` 在整数 tag 上计划为 `U16`、在 str tag 上计划
    ///   为 `String`；非候选 tag 返回 `None`。
    ///   / `U16 | String` plans `U16` on integer tags and `String` on str tags;
    ///   non-candidate tags return `None`.
    /// - 手段 / Method：对两类 tag 调 `plan_`。
    ///   / Call `plan_` for both tag classes.
    /// - 判定 / Criteria：计划与预期完全一致。
    ///   / Plans match the expectations.
    #[test]
    fn plans_unique_candidates_() {
        assert_eq!(
            plan_(u16_or_string_(), 0xcd),
            Some(OneOfPlan::Kind(TokenKind::U16))
        );
        assert_eq!(
            plan_(u16_or_string_(), 0x05),
            Some(OneOfPlan::Kind(TokenKind::U16))
        );
        assert_eq!(
            plan_(u16_or_string_(), 0xa1),
            Some(OneOfPlan::Kind(TokenKind::String))
        );
        for tag in [0xc0u8, 0xc1, 0xc2, 0xca, 0xc4, 0xd0, 0xe0, 0x80, 0x90] {
            assert_eq!(plan_(u16_or_string_(), tag), None, "tag {tag:#04x}");
        }
        assert_eq!(
            plan_(TokenKindMask::UNIT, 0xc0),
            Some(OneOfPlan::Kind(TokenKind::Unit))
        );
        assert_eq!(
            plan_(TokenKindMask::CHAR, 0xa1),
            Some(OneOfPlan::Kind(TokenKind::Char))
        );
    }

    /// 验证整数族多候选生成按值收敛计划。
    /// Verify multi-candidate integer families produce the value-resolution plan.
    ///
    /// - 目标 / Goal：`U16 | U32` 在无符号 tag 上、`I8 | I16` 在有符号 tag 上生成
    ///   `Integer` 计划；`String | Char`、`Bytes | U128` 这类非整数多候选仍返回
    ///   `None`（v1 不做隐式选择）。
    ///   / `U16 | U32` on unsigned tags and `I8 | I16` on signed tags produce
    ///   `Integer` plans; non-integer overlaps like `String | Char` and
    ///   `Bytes | U128` still return `None` (no implicit choice in v1).
    /// - 手段 / Method：对代表性 tag 调 `plan_`。
    ///   / Call `plan_` for representative tags.
    /// - 判定 / Criteria：计划为对应的 `Integer { family }`；非整数重叠为 `None`。
    ///   / Plans are the matching `Integer { family }`; non-integer overlaps are
    ///   `None`.
    #[test]
    fn plans_integer_resolution_() {
        let unsigned = TokenKindMask::U16.union(TokenKindMask::U32);
        assert_eq!(
            plan_(unsigned, 0xcd),
            Some(OneOfPlan::Integer {
                mask: unsigned,
                family: IntFamily::UnsignedTag,
            })
        );
        assert_eq!(
            plan_(unsigned, 0x05),
            Some(OneOfPlan::Integer {
                mask: unsigned,
                family: IntFamily::UnsignedTag,
            })
        );

        let signed = TokenKindMask::I8.union(TokenKindMask::I16);
        assert_eq!(
            plan_(signed, 0xd1),
            Some(OneOfPlan::Integer {
                mask: signed,
                family: IntFamily::SignedTag,
            })
        );

        assert_eq!(
            plan_(TokenKindMask::STRING.union(TokenKindMask::CHAR), 0xa1),
            None
        );
        assert_eq!(
            plan_(TokenKindMask::BYTES.union(TokenKindMask::U128), 0xc4),
            None
        );
    }

    /// 验证整数按值收敛的顺序与范围检查。
    /// Verify the ordering and range checks of integer value resolution.
    ///
    /// - 目标 / Goal：无符号族按 `U8,U16,U32,U64,I8..` 顺序取首个装得下的候选；
    ///   有符号族只看有符号候选；装不下时返回 `None`。
    ///   / The unsigned family takes the first fitting candidate in
    ///   `U8,U16,U32,U64,I8..` order; the signed family only considers signed
    ///   candidates; `None` when nothing fits.
    /// - 手段 / Method：对代表性值调 `resolve_int_`。
    ///   / Call `resolve_int_` for representative values.
    /// - 判定 / Criteria：kind 与 `ValueRef` 载荷都符合预期。
    ///   / Both the kind and `ValueRef` payload match.
    #[test]
    fn resolves_integer_values_() {
        let unsigned = TokenKindMask::U16.union(TokenKindMask::U32);
        assert_eq!(
            resolve_int_(unsigned, IntProbe::Unsigned(300u64)),
            Some((TokenKind::U16, ValueRef::U16(300u16)))
        );
        assert_eq!(
            resolve_int_(unsigned, IntProbe::Unsigned(70_000u64)),
            Some((TokenKind::U32, ValueRef::U32(70_000u32)))
        );
        assert_eq!(resolve_int_(unsigned, IntProbe::Unsigned(u64::MAX)), None);

        let narrow = TokenKindMask::U8.union(TokenKindMask::U16);
        assert_eq!(
            resolve_int_(narrow, IntProbe::Unsigned(5u64)),
            Some((TokenKind::U8, ValueRef::U8(5u8)))
        );
        assert_eq!(
            resolve_int_(narrow, IntProbe::Unsigned(200u64)),
            Some((TokenKind::U8, ValueRef::U8(200u8)))
        );
        assert_eq!(
            resolve_int_(narrow, IntProbe::Unsigned(300u64)),
            Some((TokenKind::U16, ValueRef::U16(300u16)))
        );

        let signed = TokenKindMask::I8.union(TokenKindMask::I16);
        assert_eq!(
            resolve_int_(signed, IntProbe::Signed(-5i64)),
            Some((TokenKind::I8, ValueRef::I8(-5i8)))
        );
        assert_eq!(
            resolve_int_(signed, IntProbe::Signed(300i64)),
            Some((TokenKind::I16, ValueRef::I16(300i16)))
        );

        // 有符号 tag 只看有符号候选：`U16` 不能读 int tag。
        let mixed = TokenKindMask::U16.union(TokenKindMask::I32);
        assert_eq!(
            resolve_int_(mixed, IntProbe::Signed(300i64)),
            Some((TokenKind::I32, ValueRef::I32(300i32)))
        );
        // 无符号 tag 的候选面包含有符号 kind，按声明顺序先命中无符号。
        assert_eq!(
            resolve_int_(mixed, IntProbe::Unsigned(300u64)),
            Some((TokenKind::U16, ValueRef::U16(300u16)))
        );
    }
}
