//! 对比探针共用的用户类型图与 schema 常量。
//!
//! 类型图刻意覆盖：struct 字段、字段级 `Vec<u64>`、enum 的三种 variant
//! （leaf / 嵌套 struct / 嵌套 enum）、unit variant，以及 mixed TagWidth。
//!
//! - `Outer`：`TAG_WIDTH = u16`
//! - `Kind` / `Inner` / `InnerKind`：`TAG_WIDTH = u32`

use crate::primitives_::{FieldRef, TagWidth};

/// 外层结构体：四个必填字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Outer {
    pub(crate) id: u64,
    pub(crate) kind: Kind,
    pub(crate) items: Vec<u64>,
    pub(crate) meta: Inner,
}

/// enum：leaf / struct payload / enum payload 三种。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Num(u64),
    Nested(Inner),
    Deep(InnerKind),
}

/// 嵌套 struct。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Inner {
    pub(crate) code: u64,
}

/// 嵌套 enum：unit variant + newtype variant。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InnerKind {
    A,
    B(u64),
}

/// 各类型的 `TAG_WIDTH`。
pub(crate) const OUTER_TAG_WIDTH: TagWidth = TagWidth::U16;
pub(crate) const KIND_TAG_WIDTH: TagWidth = TagWidth::U32;
pub(crate) const INNER_TAG_WIDTH: TagWidth = TagWidth::U32;
pub(crate) const INNER_KIND_TAG_WIDTH: TagWidth = TagWidth::U32;

/// `Outer` 的声明字段数与下标。
pub(crate) const OUTER_FIELD_COUNT: usize = 4usize;
pub(crate) const OUTER_FIELD_ID: usize = 0usize;
pub(crate) const OUTER_FIELD_KIND: usize = 1usize;
pub(crate) const OUTER_FIELD_ITEMS: usize = 2usize;
pub(crate) const OUTER_FIELD_META: usize = 3usize;

/// `Inner` 的声明字段数与下标。
pub(crate) const INNER_FIELD_COUNT: usize = 1usize;
pub(crate) const INNER_FIELD_CODE: usize = 0usize;

/// enum union 的固定 arity：`[variant_tag, payload]`。
pub(crate) const UNION_ARITY: usize = 2usize;

/// `Outer` 字段 tag（u16 值域）。
pub(crate) const OUTER_TAG_ID: u32 = 0x0101;
pub(crate) const OUTER_TAG_KIND: u32 = 0x0102;
pub(crate) const OUTER_TAG_ITEMS: u32 = 0x0103;
pub(crate) const OUTER_TAG_META: u32 = 0x0104;
pub(crate) const OUTER_FIELD_NAMES: [&str; OUTER_FIELD_COUNT] = ["id", "kind", "items", "meta"];
pub(crate) const OUTER_FIELD_TAGS: [u32; OUTER_FIELD_COUNT] = [
    OUTER_TAG_ID,
    OUTER_TAG_KIND,
    OUTER_TAG_ITEMS,
    OUTER_TAG_META,
];

/// `Kind` 的 variant tag（u32 值域）。
pub(crate) const KIND_TAG_NUM: u32 = 0x0011;
pub(crate) const KIND_TAG_NESTED: u32 = 0x0012;
pub(crate) const KIND_TAG_DEEP: u32 = 0x0013;

/// `Inner` 字段 tag。
pub(crate) const INNER_TAG_CODE: u32 = 0x0021;
pub(crate) const INNER_FIELD_NAMES: [&str; INNER_FIELD_COUNT] = ["code"];

/// `InnerKind` 的 variant tag。
pub(crate) const INNER_KIND_TAG_A: u32 = 0x0031;
pub(crate) const INNER_KIND_TAG_B: u32 = 0x0032;

/// 构造 `Outer` 字段的编码侧身份。
pub(crate) fn outer_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index,
        name: OUTER_FIELD_NAMES[index],
        tag: OUTER_FIELD_TAGS[index],
    }
}

/// 构造 `Inner` 字段的编码侧身份。
pub(crate) fn inner_field_ref_(index: usize) -> FieldRef {
    FieldRef {
        index,
        name: INNER_FIELD_NAMES[index],
        tag: INNER_TAG_CODE,
    }
}

/// 三个用于往返的样本值。
pub(crate) fn sample_values_() -> Vec<Outer> {
    vec![
        Outer {
            id: 42u64,
            kind: Kind::Nested(Inner { code: 7u64 }),
            items: vec![8u64, 9u64],
            meta: Inner { code: 11u64 },
        },
        Outer {
            id: 1u64,
            kind: Kind::Deep(InnerKind::A),
            items: Vec::new(),
            meta: Inner { code: 2u64 },
        },
        Outer {
            id: 3u64,
            kind: Kind::Deep(InnerKind::B(5u64)),
            items: vec![6u64],
            meta: Inner { code: 4u64 },
        },
        Outer {
            id: 13u64,
            kind: Kind::Num(14u64),
            items: vec![15u64, 16u64, 17u64],
            meta: Inner { code: 18u64 },
        },
    ]
}
