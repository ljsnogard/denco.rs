//! `type-id` feature 的公开语义测试。
//!
//! 只在 `--features type-id` 下编译；默认构建不包含 `type_id` 模块。
//!
//! Public type-id semantics, compiled only with the feature enabled.

#![cfg(feature = "type-id")]

use abs_denco::denco_type_ids;
use abs_denco::type_id::{
    HASH_ALGORITHM, TYPE_ID_VERSION, TrHasTypeId, TrTypeId, TypeIdConflict, TypeIdEntry,
    check_unique, path_id_32, path_id_64, path_id_128,
};

/// 读取 128 位 ID。
fn id_128_<T: TrHasTypeId + ?Sized>() -> u128 {
    T::TYPE_ID_128
}

/// 断言一个类型的三个宽度 golden。
fn assert_golden_<T: TrHasTypeId + ?Sized>(id_128: u128, id_64: u64, id_32: u32) {
    assert_eq!(T::TYPE_ID_128, id_128);
    assert_eq!(T::TYPE_ID_64, id_64);
    assert_eq!(T::TYPE_ID_32, id_32);
}

/// 测试三种宽度 trait 与非零约定。
/// Test the three width traits and the nonzero contract.
///
/// - 手段：读取 `BITS`、`from_u128` / `to_u128`，并检查 `u8` 的三个宽度。
/// - 判定：BITS 为 32/64/128；`u8` 的三个宽度值都非零。
/// - Means: read `BITS` / conversions and inspect the three widths of `u8`.
/// - Verdict: BITS are 32/64/128; all three `u8` IDs are nonzero.
#[test]
fn widths_and_nonzero_() {
    assert_eq!(<u32 as TrTypeId>::BITS, 32);
    assert_eq!(<u64 as TrTypeId>::BITS, 64);
    assert_eq!(<u128 as TrTypeId>::BITS, 128);

    assert_eq!(<u64 as TrTypeId>::from_u128(u128::MAX), u64::MAX);
    assert_eq!(<u32 as TrTypeId>::from_u128(0x1_0000_0001), 1);
    assert_eq!(<u64 as TrTypeId>::to_u128(7), 7);

    assert_ne!(<u8 as TrHasTypeId>::TYPE_ID_128, 0);
    assert_ne!(<u8 as TrHasTypeId>::TYPE_ID_64, 0);
    assert_ne!(<u8 as TrHasTypeId>::TYPE_ID_32, 0);
}

/// 测试算法稳定性 golden：固定类型的三个宽度值（v2 语法）。
/// Golden test: the three width values of fixed types (v2 grammar).
///
/// - 手段：按 `HASH_ALGORITHM` 选择硬编码的期望值（由独立 Python 参考实现按
///   issue #8 §4 算出）。
/// - 判定：`()`、`u8`、`String`、`Vec<u8>`、`Option<u64>`、`[u8; 4]` 的
///   128/64/32 全部相等。
/// - Means: pick hard-coded expectations by `HASH_ALGORITHM` (computed by the
///   independent Python reference for issue #8 §4).
/// - Verdict: all three widths of the six fixed types match exactly.
#[test]
fn golden_ids_() {
    match HASH_ALGORITHM {
        "fnv1a" => {
            assert_golden_::<()>(
                0xfc07_207b_9bbd_1d84_d18d_e784_859d_78d0,
                0x2754_1c1d_63c4_150f,
                0x61f3_0f12,
            );
            assert_golden_::<u8>(
                0xfc07_207b_a2bd_1d84_d18d_e784_859d_816d,
                0x2754_191d_63c4_0ff6,
                0x5cf3_0733,
            );
            assert_golden_::<String>(
                0xfc07_207b_8bbd_1d84_d18d_e784_859d_6520,
                0x2754_0c1d_63c3_f9df,
                0x71f3_2842,
            );
            assert_golden_::<Vec<u8>>(
                0xfc07_207b_91bd_1d84_d18d_e784_859d_6c82,
                0x2754_0a1d_63c3_f679,
                0x6bf3_1ed0,
            );
            assert_golden_::<Option<u64>>(
                0xde1f_36ed_99de_5971_68b7_d8a6_7fbd_7765,
                0xd24a_12fd_376f_35dd,
                0x6a4d_f68c,
            );
            assert_golden_::<[u8; 4]>(
                0x69ea_fdfb_eb10_f7aa_13e8_a381_8400_83b2,
                0xc5ca_4999_1abe_7abb,
                0x4aff_4126,
            );
        }
        "murmur" => {
            assert_golden_::<()>(
                0xc158_a8b8_93f5_dda9_c912_9f3f_3771_1dfa,
                0x5054_a0fb_6301_b1ee,
                0x7d70_8c30,
            );
            assert_golden_::<u8>(
                0xd0fd_f4d2_c170_be1f_f188_156a_d186_cdfe,
                0xf81d_61b5_dd01_1571,
                0x78a9_65c0,
            );
            assert_golden_::<String>(
                0x5e09_7dc1_1f91_3586_512d_11c9_d643_0a51,
                0xe755_cd87_9967_8fe3,
                0x0860_1a01,
            );
            assert_golden_::<Vec<u8>>(
                0x7d1b_b049_8a2d_a4c0_b706_4e6d_f8a0_8a37,
                0x3869_34ef_3871_9832,
                0x65ae_0bee,
            );
            assert_golden_::<Option<u64>>(
                0x42c0_9259_689e_4cf0_13f2_98bc_4588_382d,
                0xb9e5_50a2_f747_6a5d,
                0xb6fa_92c5,
            );
            assert_golden_::<[u8; 4]>(
                0xf09f_47de_7ea7_f29b_73fc_a5e8_c978_cb2c,
                0xc262_b328_f22e_ec9f,
                0x9037_bc16,
            );
        }
        other => panic!("未知 HASH_ALGORITHM: {other}"),
    }
}

/// 测试线上等价类型与 v0.2 Bytes 语义。
/// Test wire-equivalence classes and the v0.2 Bytes semantics.
///
/// - 手段：比较 str/String/&str、Vec<u8>/&[u8]/Box<[u8]>、指针包装、Option、
///   定长数组与序列容器。
/// - 判定：字符串与 Bytes 等价类共享三个宽度；`[u8; 4]` 与 `Vec<u8>` 不同；
///   `VecDeque<u8>` 是 seq 而 `Vec<u8>` 是 bytes；`Option<u8>` 与 `u8` 不同。
/// - Means: compare strings, byte containers, smart pointers, options, arrays and
///   sequence containers.
/// - Verdict: string/Bytes classes match at every width; the array differs from
///   Vec<u8>; VecDeque<u8> is seq while Vec<u8> is bytes; Option differs from u8.
#[test]
fn equivalence_classes_() {
    assert_eq!(id_128_::<str>(), id_128_::<String>());
    assert_eq!(
        <str as TrHasTypeId>::TYPE_ID_64,
        <String as TrHasTypeId>::TYPE_ID_64
    );
    assert_eq!(
        <str as TrHasTypeId>::TYPE_ID_32,
        <String as TrHasTypeId>::TYPE_ID_32
    );
    assert_eq!(id_128_::<&'static str>(), id_128_::<String>());

    // v0.2：Vec<u8> / &[u8] / Box<[u8]> 都是 Bytes 单值。
    assert_eq!(id_128_::<&'static [u8]>(), id_128_::<Vec<u8>>());
    assert_eq!(id_128_::<Box<[u8]>>(), id_128_::<Vec<u8>>());
    assert_eq!(
        <[u8] as TrHasTypeId>::TYPE_ID_64,
        <Vec<u8> as TrHasTypeId>::TYPE_ID_64
    );

    assert_eq!(id_128_::<u8>(), id_128_::<Box<u8>>());
    assert_eq!(id_128_::<u8>(), id_128_::<std::sync::Arc<u8>>());

    assert_ne!(id_128_::<Option<u8>>(), id_128_::<u8>());
    assert_ne!(id_128_::<[u8; 4]>(), id_128_::<Vec<u8>>());
    assert_ne!(id_128_::<[u8; 4]>(), id_128_::<[u8; 5]>());
    assert_ne!(id_128_::<Vec<u16>>(), id_128_::<Vec<u8>>());

    // 只有 u8 自身走 Bytes；Box<u8> / &u8 是透明转发，`Vec<Box<u8>>` 仍是
    // seq<u8>（与 VecDeque<u8> 的 seq 一致），不能误判成 Bytes。
    assert_ne!(id_128_::<Vec<Box<u8>>>(), id_128_::<Vec<u8>>());
    assert_eq!(id_128_::<Vec<Box<u8>>>(), id_128_::<Vec<&'static u8>>());

    {
        use std::collections::VecDeque;

        // VecDeque<u8> 的 wire 是 seq<u8>，不是 Bytes；与 Vec<u8> 必须区分。
        assert_ne!(id_128_::<VecDeque<u8>>(), id_128_::<Vec<u8>>());
        assert_eq!(id_128_::<VecDeque<u16>>(), id_128_::<Vec<u16>>());
    }
}

/// 测试 BTree 容器在无 `std` feature 下也可用（alloc-only）。
/// Test that BTree containers work without the `std` feature (alloc-only).
///
/// - 手段：比较 `BTreeMap<u16, u32>` / `BTreeMap<u32, u16>` 与
///   `BTreeSet<u16>` / `BTreeSet<u32>`。
/// - 判定：各 ID 非零；键/值顺序或元素类型不同则 ID 不同；map 与 set 不同。
/// - Means: compare BTreeMap/BTreeSet with differing key/value or element types.
/// - Verdict: IDs are nonzero; different key/value or element types differ; map differs from set.
#[test]
fn btree_containers_are_canonical_() {
    use std::collections::{BTreeMap, BTreeSet};

    assert_ne!(id_128_::<BTreeMap<u16, u32>>(), 0);
    assert_ne!(id_128_::<BTreeSet<u16>>(), 0);
    assert_ne!(
        id_128_::<BTreeMap<u16, u32>>(),
        id_128_::<BTreeMap<u32, u16>>()
    );
    assert_ne!(id_128_::<BTreeSet<u16>>(), id_128_::<BTreeSet<u32>>());
    assert_ne!(id_128_::<BTreeMap<u16, u32>>(), id_128_::<BTreeSet<u16>>());
}

/// 测试切片 / owned 切片与 `Rc`/`Arc` 的线上归一。
/// Test the wire normalization of slices, owned slices and `Rc`/`Arc`.
///
/// - 手段：比较 `Box<[u16]>` / `&[u16]` / `Rc<[u16]>` / `Arc<[u16]>` 与 `Vec<u16>`；
///   比较 `&mut [u8]` / `&mut [u16]` 与 bytes / seq。
/// - 判定：非 u8 的切片都等于 `seq<u16>`；`&mut [u8]` 等于 Bytes；指针包装转发。
/// - Means: compare owned/borrowed slices and pointer wrappers with Vec<u16>, plus
///   mutable byte/word slices with bytes/seq.
/// - Verdict: non-u8 slices equal seq<u16>; `&mut [u8]` equals Bytes; wrappers forward.
#[test]
fn slice_and_pointer_wrappers_() {
    use std::rc::Rc;
    use std::sync::Arc;

    let sequence = id_128_::<Vec<u16>>();
    assert_eq!(id_128_::<Box<[u16]>>(), sequence);
    assert_eq!(id_128_::<&'static [u16]>(), sequence);
    assert_eq!(id_128_::<Rc<[u16]>>(), sequence);
    assert_eq!(id_128_::<Arc<[u16]>>(), sequence);
    assert_eq!(id_128_::<Rc<u16>>(), id_128_::<u16>());
    assert_eq!(id_128_::<Arc<u16>>(), id_128_::<u16>());

    assert_eq!(id_128_::<&'static mut [u8]>(), id_128_::<Vec<u8>>());
    assert_eq!(id_128_::<&'static mut [u16]>(), sequence);
}

/// 测试嵌套容器按结构递归归一。
/// Test that nested containers normalize recursively by structure.
///
/// - 手段：比较 `Vec<Vec<u8>>` / `VecDeque<Vec<u8>>`、
///   `Option<Vec<Vec<u16>>>` / `Option<VecDeque<VecDeque<u16>>>`、
///   `[Vec<u16>; 2]` / `[VecDeque<u16>; 2]`。
/// - 判定：结构等价的三组 ID 相等；元素类型不同则不同。
/// - Means: compare structurally equivalent nested container combinations.
/// - Verdict: the three pairs match; differing element types differ.
#[test]
fn nested_containers_compose_() {
    use std::collections::VecDeque;

    assert_eq!(id_128_::<Vec<Vec<u8>>>(), id_128_::<VecDeque<Vec<u8>>>());
    assert_eq!(
        id_128_::<Option<Vec<Vec<u16>>>>(),
        id_128_::<Option<VecDeque<VecDeque<u16>>>>()
    );
    assert_eq!(id_128_::<[Vec<u16>; 2]>(), id_128_::<[VecDeque<u16>; 2]>());
    assert_ne!(id_128_::<Vec<Vec<u8>>>(), id_128_::<Vec<Vec<u16>>>());
}

/// 测试 `abs_str::String<A>` 与 `str` 同一个 ID。
/// Test that `abs_str::String<A>` shares the ID of `str`.
///
/// - 手段：比较 `abs_str::String<Global>` 与 `str` 的三个宽度。
/// - 判定：三个宽度全部相等。
/// - Means: compare `abs_str::String<Global>` with `str` at every width.
/// - Verdict: all three widths match.
#[test]
fn abs_str_string_is_str_() {
    use abs_str::String as AbsString;
    use std::alloc::Global;

    assert_eq!(
        <AbsString<Global> as TrHasTypeId>::TYPE_ID_128,
        <str as TrHasTypeId>::TYPE_ID_128
    );
    assert_eq!(
        <AbsString<Global> as TrHasTypeId>::TYPE_ID_64,
        <str as TrHasTypeId>::TYPE_ID_64
    );
    assert_eq!(
        <AbsString<Global> as TrHasTypeId>::TYPE_ID_32,
        <str as TrHasTypeId>::TYPE_ID_32
    );
}

/// 测试手写路径 ID 的稳定性与区分性。
/// Test the stability and distinctness of manual path IDs.
///
/// - 手段：用相同与不同的 (module_path, ident) 调三个 `path_id_*`。
/// - 判定：相同输入相等且非零；不同模块或类型名得到不同值。
/// - Means: call all three `path_id_*` with equal and differing pairs.
/// - Verdict: equal inputs match and are nonzero; different paths/names differ.
#[test]
fn path_ids_are_stable_() {
    let id_128 = path_id_128("crate::module", "Node");
    let id_64 = path_id_64("crate::module", "Node");
    let id_32 = path_id_32("crate::module", "Node");
    assert_eq!(id_128, path_id_128("crate::module", "Node"));
    assert_eq!(id_64, path_id_64("crate::module", "Node"));
    assert_eq!(id_32, path_id_32("crate::module", "Node"));
    assert_ne!(id_128, 0);
    assert_ne!(id_64, 0);
    assert_ne!(id_32, 0);
    assert_ne!(id_128, path_id_128("crate::other", "Node"));
    assert_ne!(id_64, path_id_64("crate::module", "Other"));
    assert_ne!(id_32, path_id_32("crate::other", "Other"));
}

/// 测试注册表按 128/64/32 宽度检测重复 ID。
/// Test that the registry detects duplicate IDs at 128/64/32 widths.
///
/// - 手段：用 `denco_type_ids!` 构造无重复与重复两组条目，分别调用 `check_unique`。
/// - 判定：无重复组返回 `Ok`；重复组返回 `Err`，`width` 与错误文本包含类型名。
/// - Means: build unique/duplicate lists with `denco_type_ids!` and call `check_unique`.
/// - Verdict: the unique list is `Ok`; the duplicate list errors with width and name.
#[test]
fn registry_checks_requested_width_() {
    fn assert_error_<E: std::error::Error>() {}
    assert_error_::<TypeIdConflict>();

    let entries: &[TypeIdEntry] = denco_type_ids![u8, u16, Vec<u8>];
    assert_eq!(entries.len(), 3);
    assert_eq!(check_unique(entries, 128), Ok(()));
    assert_eq!(check_unique(entries, 64), Ok(()));
    assert_eq!(check_unique(entries, 32), Ok(()));

    let duplicates: &[TypeIdEntry] = denco_type_ids![u8, u8];
    for width in [128, 64, 32] {
        let error = check_unique(duplicates, width).expect_err("重复 ID 必须报错");
        assert_eq!(error.width, width);
        assert!(format!("{error}").contains("u8"));
    }
}

/// 测试版本常量可用且取值固定。
/// Test that the version constants exist and are fixed.
///
/// - 手段：直接读取 `TYPE_ID_VERSION` 与 `HASH_ALGORITHM`。
/// - 判定：版本为 2，算法名属于当前支持的两个值。
/// - Means: read `TYPE_ID_VERSION` and `HASH_ALGORITHM`.
/// - Verdict: version is 2 and the algorithm is one of the two supported names.
#[test]
fn version_constants_() {
    assert_eq!(TYPE_ID_VERSION, 2);
    assert!(matches!(HASH_ALGORITHM, "fnv1a" | "murmur"));
}

/// 测试序列容器都归一到同一个 seq schema（Bytes 特例除外）。
/// Test that sequence containers share the seq schema (except the Bytes case).
///
/// - 手段：在 `alloc-collections` feature 下比较 `Vec` / `VecDeque` / `LinkedList`
///   / `BinaryHeap` 的 `u16` 元素。
/// - 判定：四者的 128 位 ID 全部相等；`Vec<u8>` 与 `VecDeque<u8>` 不同。
/// - Means: compare the four containers with u16 elements under the feature.
/// - Verdict: all four 128-bit IDs match; Vec<u8> differs from VecDeque<u8>.
#[test]
fn sequence_containers_are_canonical_() {
    use std::collections::{BinaryHeap, LinkedList, VecDeque};

    let sequence = id_128_::<Vec<u16>>();
    assert_eq!(id_128_::<VecDeque<u16>>(), sequence);
    assert_eq!(id_128_::<LinkedList<u16>>(), sequence);
    assert_eq!(id_128_::<BinaryHeap<u16>>(), sequence);

    assert_ne!(id_128_::<Vec<u8>>(), id_128_::<VecDeque<u8>>());
}

/// 测试映射/集合容器按线上形态归一。
/// Test that map/set containers normalize to their wire shape.
///
/// - 手段：在 `std` feature 下比较 `BTreeMap` / `HashMap` 与 `BTreeSet` / `HashSet`。
/// - 判定：两种映射的 128 位 ID 相等，两种集合的 128 位 ID 相等。
/// - Means: compare BTree/Hash map and set variants under the `std` feature.
/// - Verdict: the two maps share an ID and the two sets share an ID.
#[cfg(feature = "std")]
#[test]
fn map_and_set_containers_are_canonical_() {
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

    assert_eq!(
        id_128_::<BTreeMap<u16, u32>>(),
        id_128_::<HashMap<u16, u32>>()
    );
    assert_eq!(id_128_::<BTreeSet<u16>>(), id_128_::<HashSet<u16>>());
}

/// 测试 `Cow` 转发到内部借用类型的 schema。
/// Test that `Cow` forwards to its borrowed type's schema.
///
/// - 手段：在 `cow` feature 下比较 `Cow<str>` / `Cow<[u8]>` 与 `str` / `Vec<u8>`。
/// - 判定：128 位 ID 分别相等。
/// - Means: compare `Cow<str>` / `Cow<[u8]>` with `str` / `Vec<u8>` under the feature.
/// - Verdict: the 128-bit IDs match respectively.
#[test]
fn cow_forwards_() {
    use std::borrow::Cow;

    assert_eq!(id_128_::<Cow<'static, str>>(), id_128_::<str>());
    assert_eq!(id_128_::<Cow<'static, [u8]>>(), id_128_::<Vec<u8>>());
}
