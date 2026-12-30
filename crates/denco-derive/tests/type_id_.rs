//! `denco_derive` 的 `TrHasTypeId` derive 测试。
//!
//! 只在 `--features type-id`（并同时启用 `abs_denco/type-id` 的 dev-dependency）
//! 下编译。
//!
//! Tests for the explicit `#[derive(TrHasTypeId)]` implementation.

#![cfg(feature = "type-id")]
#![allow(dead_code)]

use core::{alloc::Allocator, marker::PhantomData};
use std::{alloc::Global, collections::BTreeMap};

use abs_denco::type_id::{HASH_ALGORITHM, TrHasTypeId, path_id_32, path_id_64, path_id_128};

/// 测试类型：普通具名 struct。
#[derive(denco_derive::TrHasTypeId)]
struct Plain {
    id: u64,
    name: String,
}

/// 测试类型：带显式 tag 与 tag_width（不应参与指纹）。
#[derive(denco_derive::TrHasTypeId)]
#[denco(tag_width = "u32")]
struct Tagged {
    #[denco(tag = 7)]
    a: u8,
    #[denco(tag = 9)]
    b: u16,
}

/// 测试类型：字段重命名。
#[derive(denco_derive::TrHasTypeId)]
struct Renamed {
    #[denco(rename = "x")]
    original: u8,
}

/// 测试类型：skip / default / alias 组合。
#[derive(denco_derive::TrHasTypeId)]
struct Skipped {
    a: u8,
    #[denco(skip)]
    b: u16,
    #[denco(default)]
    c: u32,
    #[denco(alias = "d_alias")]
    d: u64,
    /// `PhantomData` 自动跳过，不参与指纹。
    _marker: PhantomData<u8>,
}

/// 测试类型：枚举四种变体形状。
#[derive(denco_derive::TrHasTypeId)]
enum Event {
    Ping,
    Text(String),
    Pair(u8, u16),
    Move { x: i32, y: i32 },
}

/// 测试类型：嵌套用户类型 + Option + Bytes。
#[derive(denco_derive::TrHasTypeId)]
struct Nested {
    inner: Plain,
    opt: Option<u16>,
    bytes: Vec<u8>,
}

/// 测试类型：借用字段 + allocator witness。
#[derive(denco_derive::TrHasTypeId)]
struct Borrowed<'a, A: Allocator> {
    text: &'a str,
    _alloc: PhantomData<A>,
}

/// 测试类型：allocator 泛型 + `Vec<T, A>`。
#[derive(denco_derive::TrHasTypeId)]
struct Generic<A: Allocator> {
    items: Vec<u8, A>,
}

/// 测试类型：泛型委托字段（字段类型是类型参数，issue #17 方案 B）。
/// Test type: a delegated generic field (field type is a type parameter, #17 plan B).
#[derive(denco_derive::TrHasTypeId)]
struct Delegated<B>
where
    B: abs_denco::type_id::TrHasTypeId,
{
    id: u64,
    data: B,
}

/// 测试类型：allocator 约束只写在 `where` 子句里（issue #17 方案 A）。
/// Test type: the allocator bound lives only in a `where` clause (#17 plan A).
#[derive(denco_derive::TrHasTypeId)]
struct WhereGeneric<A>
where
    A: Allocator,
{
    id: u64,
    _alloc: PhantomData<A>,
}

/// 手写路径 ID 的递归类型：不派生 `TrHasTypeId`。
///
/// 递归类型直接派生会在 const 求值时无限展开（E0391），因此按 v0.1 的约定
/// 手写 `impl` 并用 `path_id_*` 打断递归。
struct Node {
    next: Option<Box<Node>>,
}

impl TrHasTypeId for Node {
    const TYPE_ID_128: u128 = path_id_128(module_path!(), "Node");
    const TYPE_ID_64: u64 = path_id_64(module_path!(), "Node");
    const TYPE_ID_32: u32 = path_id_32(module_path!(), "Node");
    const TYPE_NAME: &'static str = concat!(module_path!(), "::Node");
}

/// 测试类型：与 codec derive 共存（`denco` 辅助属性不冲突）。
#[derive(denco_derive::Encode, denco_derive::Decode, denco_derive::TrHasTypeId)]
struct Combined {
    id: u64,
    tags: Vec<u16>,
}

/// 测试类型：带显式 tag / tag_width 的枚举（tag 不应参与指纹）。
#[derive(denco_derive::TrHasTypeId)]
#[denco(tag_width = "u32")]
enum TaggedEnum {
    #[denco(tag = 5)]
    A,
    #[denco(tag = 9)]
    B(u8),
}

/// 测试类型：嵌套容器 + 自由 map + 定长数组 + owned/借用切片。
#[derive(denco_derive::TrHasTypeId)]
struct Deep {
    matrix: Vec<Vec<u16>>,
    map: BTreeMap<String, Vec<u16>>,
    array: [Vec<u16>; 2],
    owned: Box<[u16]>,
    borrowed: &'static [u16],
}

/// 测试类型：空具名 struct。
#[derive(denco_derive::TrHasTypeId)]
struct Empty {}

/// 测试类型：tuple struct（位置字段，含跳过字段）。
#[derive(denco_derive::TrHasTypeId)]
struct TuplePair(u8, #[denco(skip)] u16, u32);

/// 测试类型：字段名恰好 rename 为 `"0"`/`"1"` 的具名 struct；用于验证 tuple
/// struct 与具名 struct 的 schema 标签不同。
#[derive(denco_derive::TrHasTypeId)]
struct NamedZeroOne {
    #[denco(rename = "0")]
    first: u8,
    #[denco(rename = "1")]
    second: u32,
}

/// 测试类型：引用手写路径 ID 的递归类型。
#[derive(denco_derive::TrHasTypeId)]
struct Holder {
    node: Node,
}

/// 断言一个派生类型的三个宽度 golden。
fn assert_golden_<T: TrHasTypeId + ?Sized>(fnv1a: (u128, u64, u32), murmur: (u128, u64, u32)) {
    let (id_128, id_64, id_32) = match HASH_ALGORITHM {
        "fnv1a" => fnv1a,
        "murmur" => murmur,
        other => panic!("未知 HASH_ALGORITHM: {other}"),
    };
    assert_eq!(T::TYPE_ID_128, id_128);
    assert_eq!(T::TYPE_ID_64, id_64);
    assert_eq!(T::TYPE_ID_32, id_32);
}

/// 测试派生类型的三个宽度存在、非零且结构不同的类型互不相同。
/// Test that all three derived widths exist, are nonzero and differ across structures.
///
/// - 手段：读取多个派生类型的 128 位 ID，并检查 `TYPE_NAME`。
/// - 判定：全部非零；两两不相等；`TYPE_NAME` 带类型名。
/// - Means: read the 128-bit IDs of several derived types and check `TYPE_NAME`.
/// - Verdict: all nonzero, pairwise distinct, and `TYPE_NAME` carries the type name.
#[test]
fn derived_ids_are_nonzero_and_distinct_() {
    let ids = [
        Plain::TYPE_ID_128,
        Tagged::TYPE_ID_128,
        Renamed::TYPE_ID_128,
        Skipped::TYPE_ID_128,
        Event::TYPE_ID_128,
        Nested::TYPE_ID_128,
        Borrowed::<Global>::TYPE_ID_128,
        Generic::<Global>::TYPE_ID_128,
        WhereGeneric::<Global>::TYPE_ID_128,
        Delegated::<Plain>::TYPE_ID_128,
        Holder::TYPE_ID_128,
        Node::TYPE_ID_128,
        Combined::TYPE_ID_128,
        Empty::TYPE_ID_128,
        Deep::TYPE_ID_128,
        TaggedEnum::TYPE_ID_128,
        TuplePair::TYPE_ID_128,
        NamedZeroOne::TYPE_ID_128,
    ];
    for id in ids {
        assert_ne!(id, 0);
    }
    for (index, left) in ids.iter().enumerate() {
        for right in &ids[index + 1..] {
            assert_ne!(left, right);
        }
    }

    assert_ne!(Plain::TYPE_ID_64, 0);
    assert_ne!(Plain::TYPE_ID_32, 0);
    assert!(Plain::TYPE_NAME.ends_with("::Plain"));
    assert!(Node::TYPE_NAME.ends_with("::Node"));
}

/// 测试 tuple struct 与同位置/同类型的具名 struct 指纹不同。
/// Test that a tuple struct and an equivalent named struct hash differently.
///
/// - 手段：比较 `TuplePair(u8, skip u16, u32)` 与 `NamedZeroOne { "0": u8, "1": u32 }`
///   的 128 位指纹；后者字段类型与前者参与 wire 的字段一致。
/// - 判定：两个指纹不相等（schema 标签分别为 STRUCT_TUPLE 与 STRUCT_NAMED）。
/// - Means: compare the 128-bit ids of `TuplePair(u8, skip u16, u32)` and
///   `NamedZeroOne { "0": u8, "1": u32 }`; their wire-participating field types match.
/// - Verdict: the two ids differ (STRUCT_TUPLE vs STRUCT_NAMED schema tags).
#[test]
fn tuple_struct_id_differs_from_named_() {
    assert_ne!(TuplePair::TYPE_ID_128, NamedZeroOne::TYPE_ID_128);
}

/// 测试三个宽度的 golden：由独立 Python 参考实现按 issue #8 §4 算出。
/// Golden test for all three widths: computed by the independent Python reference
/// for issue #8 §4.
///
/// - 手段：按 `HASH_ALGORITHM` 选择每个类型的硬编码三宽度值。
/// - 判定：普通 struct、rename、skip、tag、enum 四形状、嵌套、借用、泛型与
///   引用手写路径 ID 的类型全部匹配。
/// - Means: pick hard-coded three-width values per type by `HASH_ALGORITHM`.
/// - Verdict: plain struct, rename, skip, tag, all enum shapes, nested, borrowed,
///   generic and manual-path holder all match.
#[test]
fn derived_golden_() {
    assert_golden_::<Plain>(
        (
            0xa963_fbe0_fd1b_bef8_4359_ae99_2330_da9b,
            0xa1c4_3a3f_6aca_0cb6,
            0x6435_7f09,
        ),
        (
            0xc115_f9bb_a30f_08ca_1513_51ce_5a98_db30,
            0x05e1_6ecf_2fc9_488e,
            0x8f19_56c1,
        ),
    );
    assert_golden_::<Tagged>(
        (
            0xb85c_0266_2765_3858_93f6_2ec9_d686_1810,
            0xf653_d9db_b451_c3a3,
            0xda4f_e97b,
        ),
        (
            0x4939_4da0_3328_3c80_2f3b_793e_f3bf_a799,
            0xc1fa_fa0b_9c91_f5ac,
            0x5485_5cbd,
        ),
    );
    assert_golden_::<Renamed>(
        (
            0x8632_cb27_68ba_0bcc_a96d_f21b_788b_8322,
            0xefbd_23e8_2c09_3581,
            0xf06c_4d62,
        ),
        (
            0xc508_133b_5ba8_fe59_d880_e85c_4284_eea4,
            0xde31_28dd_f0d3_5260,
            0x01b8_f975,
        ),
    );
    assert_golden_::<Skipped>(
        (
            0x284c_69fe_0cd0_b0fa_9e4f_5a67_807e_2dee,
            0xa0cf_cd38_d47f_8347,
            0x4829_7cfb,
        ),
        (
            0x9745_c8a3_f13b_cb5e_5372_4cb5_cbf5_403f,
            0xeeaa_49e0_e9e5_02c9,
            0xbf3b_ff6b,
        ),
    );
    assert_golden_::<Event>(
        (
            0x7ac5_a93b_29d1_a271_3655_289a_d8a2_38cb,
            0x35f7_b886_c4f3_2565,
            0x5e9d_f5b3,
        ),
        (
            0xd97e_02fb_a8f1_c766_4ecb_6a05_4b54_2a7c,
            0x8323_6004_0e76_9e6f,
            0x177b_61ca,
        ),
    );
    assert_golden_::<Nested>(
        (
            0xc932_23c0_dc5b_3793_4ab8_a32b_09b2_8b9b,
            0x6d80_f0e4_84ae_74e5,
            0xa140_ec9c,
        ),
        (
            0x7bc0_f94e_1270_a5a1_6836_4f83_bacd_68bf,
            0xe170_09b5_9776_8a35,
            0xc50a_b826,
        ),
    );
    assert_golden_::<Borrowed<'static, Global>>(
        (
            0x46a2_f7d5_cff8_49da_0131_a276_4240_0225,
            0x817e_0722_ed5c_a2eb,
            0xdfdd_1914,
        ),
        (
            0xc55a_1813_fc04_6bd8_44f3_4f2e_29f1_e959,
            0x01dc_3350_9ad5_74bf,
            0x30cb_fbaf,
        ),
    );
    assert_golden_::<Generic<Global>>(
        (
            0x4f59_cbae_2eb1_6763_e654_08e5_ebf9_ae4c,
            0x324f_c882_c742_51c4,
            0x50bb_ddd4,
        ),
        (
            0x3a09_4740_dfda_80e1_326e_4358_f4a9_fed5,
            0xae88_cfcd_7786_bf4a,
            0x45ec_8563,
        ),
    );
    assert_golden_::<Empty>(
        (
            0x3f55_bb07_b680_2362_e4e1_ecfe_f8cf_627a,
            0xa8b8_2e97_7860_076d,
            0x4b89_e048,
        ),
        (
            0xbac7_2f9c_de98_41ee_e867_410b_4f0a_7a21,
            0xe4d8_4d37_b250_bb41,
            0x353a_1f9a,
        ),
    );
    assert_golden_::<Deep>(
        (
            0x2c21_011c_1e13_b75f_e37e_d2e1_cab8_1617,
            0x559e_0c63_1ab9_ca1c,
            0x659a_77dc,
        ),
        (
            0x9a0a_696e_b6e7_9317_15d2_bd46_7755_3df2,
            0x5660_7d00_7b5b_a92e,
            0x060a_4f9a,
        ),
    );
    assert_golden_::<TaggedEnum>(
        (
            0xe3ae_7e59_d6ea_f65d_bfa8_4171_0f15_f26d,
            0x91e7_7de2_dfe8_2d88,
            0x1122_2225,
        ),
        (
            0x36bd_d2f1_6db9_1c5c_3294_dbe9_27d4_a26d,
            0x90ba_6f16_18e1_ae67,
            0x4532_30d9,
        ),
    );
    assert_golden_::<Holder>(
        (
            0xd59e_1c53_c3e0_fd9c_f385_de4b_3cb2_b732,
            0x82e8_2b29_bc64_444c,
            0x75d3_918b,
        ),
        (
            0xec50_3dea_6b48_db47_3b55_adf8_5c2e_9826,
            0x3d6b_c0ea_5aa7_eb7d,
            0x4175_eda7,
        ),
    );
}

/// 测试 allocator / 生命周期参数不参与指纹。
/// Test that allocator and lifetime parameters do not take part in the ID.
///
/// - 手段：比较 `Generic<Global>` 与 `Generic<&bumpalo::Bump>`、
///   `Borrowed<'static, Global>` 与 `Borrowed<'static, &bumpalo::Bump>`。
/// - 判定：同一类型不同实参的三个宽度全部相等。
/// - Means: compare `Generic<Global>` with `Generic<&bumpalo::Bump>` and the
///   borrowed type with both allocators.
/// - Verdict: all three widths match across allocator/lifetime arguments.
#[test]
fn allocator_and_lifetime_do_not_participate_() {
    assert_eq!(
        Generic::<Global>::TYPE_ID_128,
        Generic::<&bumpalo::Bump>::TYPE_ID_128
    );
    assert_eq!(
        Generic::<Global>::TYPE_ID_64,
        Generic::<&bumpalo::Bump>::TYPE_ID_64
    );
    assert_eq!(
        Generic::<Global>::TYPE_ID_32,
        Generic::<&bumpalo::Bump>::TYPE_ID_32
    );
    assert_eq!(
        WhereGeneric::<Global>::TYPE_ID_128,
        WhereGeneric::<&bumpalo::Bump>::TYPE_ID_128
    );

    assert_eq!(
        Borrowed::<'static, Global>::TYPE_ID_128,
        Borrowed::<'static, &'static bumpalo::Bump>::TYPE_ID_128
    );
}

/// 测试 `Encode` / `Decode` / `TrHasTypeId` 可以同时派生。
/// Test that `Encode` / `Decode` / `TrHasTypeId` can be derived together.
///
/// - 手段：对 `Combined` 同时派生三个宏，并读取类型 ID。
/// - 判定：`TYPE_ID_128` 非零且 `TYPE_NAME` 带类型名。
/// - Means: derive all three macros on `Combined` and read the type ID.
/// - Verdict: `TYPE_ID_128` is nonzero and `TYPE_NAME` carries the type name.
#[test]
fn derive_coexists_with_codec_derives_() {
    assert_ne!(Combined::TYPE_ID_128, 0);
    assert_ne!(Combined::TYPE_ID_64, 0);
    assert_ne!(Combined::TYPE_ID_32, 0);
    assert!(Combined::TYPE_NAME.ends_with("::Combined"));
}

/// 测试手写路径 ID、固定 ID 与引用路径 ID 的语义。
/// Test manual path IDs, fixed IDs and the holder of a manual-path type.
///
/// - 手段：读取 `Node` 与 `Holder` 的三个宽度，并和 `path_id_*` 比较。
/// - 判定：`Node` 三宽度等于手写路径 ID；`Holder` 非零且与 `Node` 不同。
/// - Means: read `Node` / `Holder` at all widths and compare with `path_id_*`.
/// - Verdict: `Node` matches the manual path IDs; `Holder` is nonzero and differs.
#[test]
fn manual_path_ids_() {
    assert_eq!(Node::TYPE_ID_128, path_id_128(module_path!(), "Node"));
    assert_eq!(Node::TYPE_ID_64, path_id_64(module_path!(), "Node"));
    assert_eq!(Node::TYPE_ID_32, path_id_32(module_path!(), "Node"));
    assert_ne!(Holder::TYPE_ID_128, 0);
    assert_ne!(Holder::TYPE_ID_128, Node::TYPE_ID_128);
    assert_ne!(Holder::TYPE_ID_64, 0);
    assert_ne!(Holder::TYPE_ID_32, 0);
}

/// 测试注册表能汇总派生类型并检测重复。
/// Test that the registry can collect derived types and detect duplicates.
///
/// - 手段：用 `denco_type_ids!` 汇总 `Plain` / `Nested` / `Event`，并构造重复项。
/// - 判定：无重复时 `Ok`；重复时 `Err` 且错误包含类型名。
/// - Means: collect `Plain` / `Nested` / `Event` with `denco_type_ids!` and build a duplicate.
/// - Verdict: unique list is `Ok`; duplicate errors with the type name.
#[test]
fn registry_over_derived_types_() {
    use abs_denco::denco_type_ids;
    use abs_denco::type_id::check_unique;

    let entries = denco_type_ids![Plain, Nested, Event];
    assert_eq!(entries.len(), 3);
    assert_eq!(check_unique(entries, 128), Ok(()));
    assert_eq!(check_unique(entries, 64), Ok(()));
    assert_eq!(check_unique(entries, 32), Ok(()));

    let duplicates = denco_type_ids![Plain, Plain];
    let error = check_unique(duplicates, 128).expect_err("重复 ID 必须报错");
    assert!(format!("{error}").contains("Plain"));
}
