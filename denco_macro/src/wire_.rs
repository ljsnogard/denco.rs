//! 递归 wire schema（derive 内部表示，**非公开 API**）。
//!
//! S1 起 derive 的类型分析同时保留两套等价表示：
//!
//! - 旧扁平 [`WireShape`]（`schema_` 模块）：生成器（`decode_` / `encode_`）
//!   仍按它生成代码，行为与 S0 基线逐字节一致；
//! - 新递归 [`Wire`] 树（本模块）：`Option` 降为 [`ElemSite::optional_`] 位置
//!   语义，allocator 与借用策略收拢到 [`ElemSite`]，容器元素是 `Box<Node>`，
//!   因此可以表达任意深度嵌套（S2–S4 逐步切换到该表示）。
//!
//! S1 的「双路径等价」保证：
//!
//! - [`node_from_flat_`] 把扁平分析结果（[`WireShape`] + 外层 `Option` + 外层 /
//!   内层 allocator）完整归一化成树；
//! - [`project_flat_`] 把树投影回扁平形态；
//! - `schema_::analyzed_node_` 在 debug 构建下断言
//!   `project_flat_(node_from_flat_(x)) == x`（allocator 按结构比较）；
//! - 本模块单测覆盖全部现有支持形态的 `flat → node → flat` 往返。
//!
//! 树节点只携带**扁平 schema 已知**的语义：元素 leaf 自身的 allocator
//! （`Vec<String<A>>` 的 `A`）与子用户类型的 allocator 实参目前由生成器按声明
//! 类型解析（`AllocContext`），S1 保持该分工，不在树里重复推导。

use zyn::quote::ToTokens;

use crate::schema_::{
    AllocatorKind, BorrowedLeaf, LeafKind, MapContainerKind, MapElemValue, NestedInnerElem,
    OwnedSliceContainer, SeqContainerKind, WireShape, WrapperKind,
};

/// 节点在父结构中的语义位置。
///
/// `Option` 不是独立节点形态，由 [`ElemSite::optional_`] 表达；位置用于区分
/// 「字段位置用 `or_null()`」「元素位置用 `NeedElemOrEnd.allow_null`」这类
/// S2 生成差异（见 issue #1 S0 结论第 4 条）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElemPosition {
    /// 顶层 struct 的字段。
    Field,
    /// 序列 / 集合 / 借用切片 / owned 切片的元素。
    SeqElem,
    /// 定长数组的元素。
    ArrayElem,
    /// 自由 map 的 key。
    MapKey,
    /// 自由 map 的 value（含内联序列 value）。
    MapValue,
    /// 单值包装容器（`Box` / `Rc` / `Arc`）内部。
    WrapperInner,
    /// enum newtype variant 的 payload。
    EnumNewtypePayload,
    /// enum tuple variant 的元素。
    EnumTupleElem,
    /// enum struct variant 的字段。
    EnumStructField,
}

/// 借用的落点（解码侧如何取得 `'l` 借用、编码侧是否只读借出）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BorrowPlan {
    /// 拥有所有权（容器 / owned 叶子 / 用户类型）。
    Owned,
    /// 即时拷贝进 arena（`&'l str` / `&'l [u8]` / `&'l mut [u8]`）。
    CopyIntoArena,
    /// 增量累积后 `Box::leak`（`&'l [T]` / `&'l mut [T]` / `&'l [Inner]`）。
    AccumulateAndLeak,
    /// 仅编码借出、解码侧不产生该位置（S2/S4 预留；当前形态未使用）。
    #[allow(dead_code)]
    EncodeOnly,
}

/// 节点位置语义：位置 × 可选性 × allocator 来源 × 借用策略。
#[derive(Clone, Debug)]
pub(crate) struct ElemSite {
    /// 父结构中的位置。
    pub position_: ElemPosition,
    /// 该位置接受 / 表达显式 null（`Option<T>`）；与字段缺省语义区分。
    pub optional_: bool,
    /// 该节点自身构造用的 allocator（容器 / `String<A>` / owned 切片 / 包装）。
    pub alloc_: AllocatorKind,
    /// 该位置借用值的落点。
    pub borrow_: BorrowPlan,
}

/// 递归 wire 代数：一个值在 wire 上的结构。
///
/// `Option` 见 [`ElemSite::optional_`]，allocator 见 [`ElemSite::alloc_`]；
/// 元素 / 值全部是 `Box<Node>`，因此深度由类型结构递归决定。
#[derive(Clone, Debug)]
pub(crate) enum Wire {
    /// 标量 / `()` / `String<A>` 等叶子值（`String` 的 allocator 在 site）。
    Leaf(LeafKind),
    /// wire 上的 Bytes 值：`Vec<u8, A>`（`borrow_ = Owned`）或
    /// `&'l [u8]` / `&'l mut [u8]`（`borrow_ = CopyIntoArena`）。
    Bytes {
        /// 是否为 `&'l mut [u8]`。
        mutable: bool,
    },
    /// wire 上的 String 值且输出是 `&'l str`（`borrow_ = CopyIntoArena`）。
    Str,
    /// 借用切片 `&'l [T]` / `&'l mut [T]`（`borrow_ = AccumulateAndLeak`）。
    Slice {
        /// 是否为 `&'l mut [T]`。
        mutable: bool,
        /// 元素节点。
        elem: Box<Node>,
    },
    /// 未知长度序列（`Vec` / `VecDeque` / `LinkedList` / `BinaryHeap`）。
    Seq {
        /// 容器种类。
        container: SeqContainerKind,
        /// 元素节点。
        elem: Box<Node>,
    },
    /// 定长数组 `[T; N]`。
    Array {
        /// 数组长度（字面量）。
        len: usize,
        /// 元素节点。
        elem: Box<Node>,
    },
    /// 集合（`BTreeSet` / `HashSet`）。
    Set {
        /// 容器种类（必须是集合）。
        container: SeqContainerKind,
        /// 元素节点。
        elem: Box<Node>,
    },
    /// 自由 map `BTreeMap<K, V>` / `HashMap<K, V>`。
    Map {
        /// 容器种类。
        container: MapContainerKind,
        /// key 节点（`Leaf`，String 或整数）。
        key: Box<Node>,
        /// value 节点。
        value: Box<Node>,
    },
    /// 单值包装容器 `Box<T>` / `Rc<T>` / `Arc<T>`。
    Wrapper {
        /// 容器种类。
        container: WrapperKind,
        /// 内部节点。
        inner: Box<Node>,
    },
    /// owned 切片容器 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`。
    OwnedSlice {
        /// 容器种类。
        container: OwnedSliceContainer,
        /// 元素节点（`u8` 元素按既有约定映射为 [`LeafKind::Bytes`] 单值）。
        elem: Box<Node>,
    },
    /// 已派生用户类型（struct / enum 由用户类型的 derive 入口决定，无需细分）。
    User,
}

/// 递归 wire 树节点：位置语义 + 自身结构。
#[derive(Clone, Debug)]
pub(crate) struct Node {
    /// 节点位置语义。
    pub site_: ElemSite,
    /// 节点自身结构。
    pub wire_: Wire,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S2 双路径开关（宏内部编译期常量，不是公开 API / Cargo feature）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// S2「可组合容器子机」迁移的批次开关。
///
/// 每个批次只翻转一个字段：`true` 表示该批形态改走
/// `dec_machine_` / `enc_machine_` 生成的可组合容器子机；`false` 表示仍走
/// S1 的扁平内联生成路径（旧路径在 S3 前一直保留，随时可整批回退）。
///
/// 这是 **derive 宏内部** 的编译期常量：不进入公开 API、不映射成 Cargo
/// feature，下游无法观测到开关的存在；翻转只影响宏展开产物。
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub(crate) struct GenFlags {
    /// 批次 1：`Vec<leaf>` / `Vec<Option<leaf>>`（全部序列容器种类）。
    pub leaf_seq_: bool,
    /// 批次 2：`Vec<User>` / `Vec<Option<User>>`。
    pub user_seq_: bool,
    /// 批次 3：借用切片 `&'l [T]` / `&'l [Inner]`。
    pub borrowed_slice_: bool,
    /// 批次 4：内联嵌套 `Vec<Vec<..>>` / `Vec<Option<Vec<..>>>` / `BTreeMap<K, Vec<T>>`。
    pub nested_: bool,
    /// 批次 5：`BTreeMap` / `HashMap` 子机与 `Vec<map>`。
    pub map_: bool,
    /// 批次 6：`[T; N]` / owned 切片 / `Box` 等包装。
    pub array_wrapper_: bool,
    /// 批次 7：enum payload 位置的容器。
    pub enum_payload_: bool,
}

/// 当前生效的批次开关：逐批翻转，未翻的批次仍走 S1 的扁平内联路径。
///
/// - 批次 1 `leaf_seq_`：**已翻转（S2a CP2）**，`Vec<leaf>` / `Vec<Option<leaf>>`
///   字段走 `dec_machine_` / `enc_machine_` 生成的容器子机；旧扁平 arm 保留
///   在关闭分支，可整批回退。
/// - 批次 2 `user_seq_`：**已翻转（S2a CP3）**，`Vec<User>` / `Vec<Option<User>>`
///   字段走容器子机（复用父 parser 的用户子机族 `__CV{n}` / `__CVF{n}`）。
/// - 批次 3 `borrowed_slice_`：**已翻转（S2b CP1）**，`&'l [T]` / `&'l mut [T]` /
///   `&'l [Inner]` / `&'l mut [Inner]` 字段走切片容器子机（累积 + `Box::leak`），
///   解码复用父 parser 的 `__BU{n}` / `__BUF{n}` 用户子机族。
/// - 批次 4 `nested_`：**已翻转（S2b CP2）**，内联嵌套序列
///   （`Vec<Vec<..>>` / `Vec<Option<Vec<..>>>`）与 map 内联序列
///   （`BTreeMap<K, Vec<T>>`）走容器子机；外层序列机递归组合内层序列机，
///   解码复用父 parser 的 `__NU{n}` / `__NUF{n}` / `__MNU{n}` / `__MNUF{n}`
///   用户子机族；`Wire::Map` 子机为本批公共前置（batch 5 继续扩展 map 形态）。
/// - 批次 5 `map_`：**已翻转（S2c）**，`BTreeMap` / `HashMap`（`MapLeaf` /
///   `MapUser`）与 `Vec<map>`（`VecMap`）字段走容器子机；map 机 value 分支支持
///   裸 `Wire::User`（复用父 parser 的 `__CM{n}` / `__CMF{n}`（decode）、
///   `__GM{n}` / `__GMF{n}`（encode））与 `Vec<map>` 内层用户 value
///   （`__CVM{n}` / `__CVMF{n}`）。`Vec<map>` 由序列机 child = map 机组合。
/// - 批次 6 `array_wrapper_`：**已翻转（S2d）**，`[T; N]`（`ArrayLeaf` /
///   `ArrayUser` / `ArrayBorrowedLeaf`）、owned 切片（`OwnedSlice` /
///   `OwnedSliceUser`，`Box<[u8]>` 等仍走 Bytes 单值特判）、单值包装
///   （`WrappedLeaf` / `WrappedUser` / `WrappedBorrowedLeaf`）字段走容器子机；
///   解码复用父 parser 的 `__AUC{n}` / `__AUF{n}`（数组用户元素）、
///   `__OUC{n}` / `__OUF{n}`（owned 切片用户元素），包装用户类型复用父 parser
///   既有 `__C{n}` 子机槽（包装机转发其动作）。字段位置 `Option<Box<T>>`
///   （内部是 leaf 形态）暂继续走旧扁平路径（`or_null()` 不覆盖 `NeedValue`
///   的 null 事件）。
/// - 其余批次：仍为 `false`（S2 后续检查点逐个翻转）。
///
/// 每个批次翻转后必须全量回归（`cargo test --workspace --offline`）并写
/// `.tmp/recursive-container/S2-NOTES.md` 记录；S3 删除扁平实现后本开关随之移除。
#[allow(dead_code)]
pub(crate) const GEN_FLAGS: GenFlags = GenFlags {
    leaf_seq_: true,
    user_seq_: true,
    borrowed_slice_: true,
    nested_: true,
    map_: true,
    array_wrapper_: true,
    enum_payload_: false,
};

/// 递归树的扁平投影结果（旧 [`WireShape`] + allocator 语义）。
///
/// 只用于 S1 的等价断言与 debug 保险；生成器仍消费 `schema_` 里的扁平字段。
#[derive(Clone, Debug)]
pub(crate) struct FlatShape {
    /// 该位置是否 `Option<...>`。
    pub optional_: bool,
    /// 旧扁平 wire 形态。
    pub wire_: WireShape,
    /// 外层 allocator（`FieldSchema::allocator` / `PayloadElement::allocator`）。
    pub allocator_: AllocatorKind,
    /// 内层容器 allocator（仅嵌套内联序列 / map 内联序列为 `Some`）。
    pub inner_allocator_: Option<AllocatorKind>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 扁平 → 递归树（S1 归一化映射）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 把 `analyze_type_` 的扁平产物归一化成递归 [`Node`]。
///
/// 入参语义与 `schema_::AnalyzedType` 一一对应：
///
/// - `shape`：扁平 wire 形态（[`WireShape`]，`Copy`）；
/// - `optional`：该位置是否 `Option<...>`（`AnalyzedType::optional`）；
/// - `position`：该节点在父结构里的位置（字段 / enum payload / 根元素）；
/// - `allocator`：该节点自身构造用的 allocator（外层容器 / `String<A>` 等）；
/// - `inner_allocator`：嵌套内联序列 / map 内联序列的内层容器 allocator；
///   非嵌套形态为 `None`，嵌套形态由分析结果给 `Some`（可为 `Some(None)`
///   表示内层用 `Global`）。
///
/// 该函数对全部现有 [`WireShape`] 变体都是全函数；新增扁平变体时编译器会
/// 要求在此补齐映射，避免悄悄丢语义。
pub(crate) fn node_from_flat_(
    shape: WireShape,
    optional: bool,
    position: ElemPosition,
    allocator: &AllocatorKind,
    inner_allocator: Option<&AllocatorKind>,
) -> Node {
    let (wire_, borrow_) = flat_wire_(shape, inner_allocator);
    Node {
        site_: ElemSite {
            position_: position,
            optional_: optional,
            alloc_: allocator.clone(),
            borrow_,
        },
        wire_,
    }
}

/// 扁平 leaf kind → 递归 wire。
///
/// 扁平 schema 用 [`LeafKind::Bytes`] 表达 wire 上的 Bytes 值（`Vec<u8>` 等），
/// 递归表示用 [`Wire::Bytes`]；其余 leaf 一一对应。
fn flat_leaf_wire_(kind: LeafKind) -> Wire {
    match kind {
        LeafKind::Bytes => Wire::Bytes { mutable: false },
        other => Wire::Leaf(other),
    }
}

/// 借用 leaf（`&'l str` / `&'l [u8]` / `&'l mut [u8]`）→ 递归 wire。
fn borrowed_leaf_wire_(elem: BorrowedLeaf) -> Wire {
    match elem {
        BorrowedLeaf::Str => Wire::Str,
        BorrowedLeaf::Bytes { mutable } => Wire::Bytes { mutable },
    }
}

/// 拥有所有权的元素节点（无 allocator、非 Option）。
fn owned_elem_(wire: Wire, position: ElemPosition) -> Node {
    elem_node_(wire, position, false, BorrowPlan::Owned)
}

/// 元素节点：位置 + 可选性 + 借用策略。
fn elem_node_(wire: Wire, position: ElemPosition, optional: bool, borrow: BorrowPlan) -> Node {
    Node {
        site_: ElemSite {
            position_: position,
            optional_: optional,
            alloc_: AllocatorKind::None,
            borrow_: borrow,
        },
        wire_: wire,
    }
}

/// 序列 / 集合容器节点：集合容器用 [`Wire::Set`]，其余用 [`Wire::Seq`]。
fn container_wire_(container: SeqContainerKind, elem: Box<Node>) -> Wire {
    if container.is_set_() {
        Wire::Set { container, elem }
    } else {
        Wire::Seq { container, elem }
    }
}

/// 扁平 map key leaf → map key 节点。
fn map_key_node_(kind: LeafKind) -> Node {
    owned_elem_(Wire::Leaf(kind), ElemPosition::MapKey)
}

/// `Vec<map>` 元素的 map 节点（value 为 leaf / 用户类型）。
fn map_elem_wire_(container: MapContainerKind, key: LeafKind, value: MapElemValue) -> Wire {
    let value_wire = match value {
        MapElemValue::Leaf(kind) => flat_leaf_wire_(kind),
        MapElemValue::User => Wire::User,
    };
    Wire::Map {
        container,
        key: Box::new(map_key_node_(key)),
        value: Box::new(owned_elem_(value_wire, ElemPosition::MapValue)),
    }
}

/// 内联序列元素（`NestedInnerElem`）→ 递归 wire。
fn nested_inner_wire_(inner: NestedInnerElem) -> Wire {
    match inner {
        NestedInnerElem::Leaf(kind) => flat_leaf_wire_(kind),
        NestedInnerElem::User => Wire::User,
    }
}

/// 扁平形态 → 递归 wire + 该节点自身的借用策略。
fn flat_wire_(shape: WireShape, inner_allocator: Option<&AllocatorKind>) -> (Wire, BorrowPlan) {
    match shape {
        WireShape::Leaf(kind) => (flat_leaf_wire_(kind), BorrowPlan::Owned),
        WireShape::BorrowedStr => (Wire::Str, BorrowPlan::CopyIntoArena),
        WireShape::BorrowedBytes { mutable } => {
            (Wire::Bytes { mutable }, BorrowPlan::CopyIntoArena)
        }
        WireShape::BorrowedSliceLeaf { kind, mutable } => (
            Wire::Slice {
                mutable,
                elem: Box::new(owned_elem_(Wire::Leaf(kind), ElemPosition::SeqElem)),
            },
            BorrowPlan::AccumulateAndLeak,
        ),
        WireShape::SliceUser { mutable } => (
            Wire::Slice {
                mutable,
                elem: Box::new(owned_elem_(Wire::User, ElemPosition::SeqElem)),
            },
            BorrowPlan::AccumulateAndLeak,
        ),
        WireShape::VecLeaf {
            container,
            kind,
            elem_optional,
        } => (
            container_wire_(
                container,
                Box::new(elem_node_(
                    flat_leaf_wire_(kind),
                    ElemPosition::SeqElem,
                    elem_optional,
                    BorrowPlan::Owned,
                )),
            ),
            BorrowPlan::Owned,
        ),
        WireShape::VecUser {
            container,
            elem_optional,
        } => (
            container_wire_(
                container,
                Box::new(elem_node_(
                    Wire::User,
                    ElemPosition::SeqElem,
                    elem_optional,
                    BorrowPlan::Owned,
                )),
            ),
            BorrowPlan::Owned,
        ),
        WireShape::VecBorrowedLeaf {
            container,
            elem,
            elem_optional,
        } => (
            container_wire_(
                container,
                Box::new(elem_node_(
                    borrowed_leaf_wire_(elem),
                    ElemPosition::SeqElem,
                    elem_optional,
                    BorrowPlan::CopyIntoArena,
                )),
            ),
            BorrowPlan::Owned,
        ),
        WireShape::NestedSeq {
            container,
            elem_optional,
            inner_container,
            inner_elem_optional,
            inner,
        } => {
            let inner_elem = elem_node_(
                nested_inner_wire_(inner),
                ElemPosition::SeqElem,
                inner_elem_optional,
                BorrowPlan::Owned,
            );
            // 外层序列的元素就是内层序列自身：它的 allocator 是内层容器 allocator。
            let inner_seq = Node {
                site_: ElemSite {
                    position_: ElemPosition::SeqElem,
                    optional_: elem_optional,
                    alloc_: inner_allocator.cloned().unwrap_or(AllocatorKind::None),
                    borrow_: BorrowPlan::Owned,
                },
                wire_: container_wire_(inner_container, Box::new(inner_elem)),
            };
            (
                container_wire_(container, Box::new(inner_seq)),
                BorrowPlan::Owned,
            )
        }
        WireShape::VecMap {
            container,
            elem_optional,
            map,
            key,
            value,
        } => (
            container_wire_(
                container,
                Box::new(Node {
                    site_: ElemSite {
                        position_: ElemPosition::SeqElem,
                        optional_: elem_optional,
                        // map 自身的 allocator 参数当前不支持（`Vec<map>` 显式
                        // allocator 被 schema 拒绝），固定为 `Global`。
                        alloc_: AllocatorKind::None,
                        borrow_: BorrowPlan::Owned,
                    },
                    wire_: map_elem_wire_(map, key, value),
                }),
            ),
            BorrowPlan::Owned,
        ),
        WireShape::MapLeaf {
            container,
            key,
            value,
        } => (
            Wire::Map {
                container,
                key: Box::new(map_key_node_(key)),
                value: Box::new(owned_elem_(flat_leaf_wire_(value), ElemPosition::MapValue)),
            },
            BorrowPlan::Owned,
        ),
        WireShape::MapUser { container, key } => (
            Wire::Map {
                container,
                key: Box::new(map_key_node_(key)),
                value: Box::new(owned_elem_(Wire::User, ElemPosition::MapValue)),
            },
            BorrowPlan::Owned,
        ),
        WireShape::MapNestedSeq {
            container,
            key,
            inner_container,
            inner_elem_optional,
            inner,
        } => {
            let inner_elem = elem_node_(
                nested_inner_wire_(inner),
                ElemPosition::SeqElem,
                inner_elem_optional,
                BorrowPlan::Owned,
            );
            // map value 位置的内联序列：value 节点自身的 allocator 是内层容器
            // allocator（map 自身的 allocator 参数暂不支持）。
            let value_node = Node {
                site_: ElemSite {
                    position_: ElemPosition::MapValue,
                    optional_: false,
                    alloc_: inner_allocator.cloned().unwrap_or(AllocatorKind::None),
                    borrow_: BorrowPlan::Owned,
                },
                wire_: container_wire_(inner_container, Box::new(inner_elem)),
            };
            (
                Wire::Map {
                    container,
                    key: Box::new(map_key_node_(key)),
                    value: Box::new(value_node),
                },
                BorrowPlan::Owned,
            )
        }
        WireShape::ArrayLeaf { kind, len } => (
            Wire::Array {
                len,
                elem: Box::new(owned_elem_(flat_leaf_wire_(kind), ElemPosition::ArrayElem)),
            },
            BorrowPlan::Owned,
        ),
        WireShape::ArrayUser { len } => (
            Wire::Array {
                len,
                elem: Box::new(owned_elem_(Wire::User, ElemPosition::ArrayElem)),
            },
            BorrowPlan::Owned,
        ),
        WireShape::ArrayBorrowedLeaf { elem, len } => (
            Wire::Array {
                len,
                elem: Box::new(elem_node_(
                    borrowed_leaf_wire_(elem),
                    ElemPosition::ArrayElem,
                    false,
                    BorrowPlan::CopyIntoArena,
                )),
            },
            BorrowPlan::Owned,
        ),
        WireShape::OwnedSlice { container, kind } => {
            // `u8` 元素按既有约定映射为 Bytes 单值：树里记录元素类型 `u8`
            // （`OwnedSlice { kind: Bytes }` 的反投影见 `project_owned_slice_`）。
            let elem_kind = match kind {
                LeafKind::Bytes => LeafKind::U8,
                other => other,
            };
            (
                Wire::OwnedSlice {
                    container,
                    elem: Box::new(owned_elem_(Wire::Leaf(elem_kind), ElemPosition::SeqElem)),
                },
                BorrowPlan::Owned,
            )
        }
        WireShape::OwnedSliceUser { container } => (
            Wire::OwnedSlice {
                container,
                elem: Box::new(owned_elem_(Wire::User, ElemPosition::SeqElem)),
            },
            BorrowPlan::Owned,
        ),
        WireShape::WrappedLeaf { container, kind } => (
            Wire::Wrapper {
                container,
                inner: Box::new(owned_elem_(
                    flat_leaf_wire_(kind),
                    ElemPosition::WrapperInner,
                )),
            },
            BorrowPlan::Owned,
        ),
        WireShape::WrappedUser { container } => (
            Wire::Wrapper {
                container,
                inner: Box::new(owned_elem_(Wire::User, ElemPosition::WrapperInner)),
            },
            BorrowPlan::Owned,
        ),
        WireShape::WrappedBorrowedLeaf { container, elem } => (
            Wire::Wrapper {
                container,
                inner: Box::new(elem_node_(
                    borrowed_leaf_wire_(elem),
                    ElemPosition::WrapperInner,
                    false,
                    BorrowPlan::CopyIntoArena,
                )),
            },
            BorrowPlan::Owned,
        ),
        WireShape::UserType => (Wire::User, BorrowPlan::Owned),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 递归树 → 扁平形态（S1 等价断言 / debug 保险）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 把递归 [`Node`] 投影回旧扁平形态；超出扁平表达能力的树返回 `None`。
///
/// S1 的树全部由 [`node_from_flat_`] 生成，因此对真实 schema 总是 `Some`；
/// S2 起出现更深嵌套（如三层 `Vec<Vec<Vec<T>>>`）时投影自然为 `None`，S4 再
/// 扩展扁平能力清单 / 删除投影。
pub(crate) fn project_flat_(node: &Node) -> Option<FlatShape> {
    let (wire_, inner_allocator_) = project_wire_(&node.wire_, &node.site_)?;
    Some(FlatShape {
        optional_: node.site_.optional_,
        wire_,
        allocator_: node.site_.alloc_.clone(),
        inner_allocator_,
    })
}

/// 按节点自身结构 + 位置语义投影（返回扁平 wire 与内层 allocator）。
fn project_wire_(wire: &Wire, site: &ElemSite) -> Option<(WireShape, Option<AllocatorKind>)> {
    match wire {
        Wire::Leaf(kind) => Some((WireShape::Leaf(*kind), None)),
        Wire::Bytes { mutable } => {
            let shape = match site.borrow_ {
                BorrowPlan::Owned => WireShape::Leaf(LeafKind::Bytes),
                BorrowPlan::CopyIntoArena => WireShape::BorrowedBytes { mutable: *mutable },
                _ => return None,
            };
            Some((shape, None))
        }
        Wire::Str => match site.borrow_ {
            BorrowPlan::CopyIntoArena => Some((WireShape::BorrowedStr, None)),
            _ => None,
        },
        Wire::User => Some((WireShape::UserType, None)),
        Wire::Slice { mutable, elem } => {
            if site.borrow_ != BorrowPlan::AccumulateAndLeak {
                return None;
            }
            let shape = match &elem.wire_ {
                Wire::Leaf(kind) => WireShape::BorrowedSliceLeaf {
                    kind: *kind,
                    mutable: *mutable,
                },
                Wire::User => WireShape::SliceUser { mutable: *mutable },
                _ => return None,
            };
            Some((shape, None))
        }
        Wire::Seq { container, elem } | Wire::Set { container, elem } => {
            project_seq_(*container, elem)
        }
        Wire::Array { len, elem } => project_array_(*len, elem),
        Wire::Map {
            container,
            key,
            value,
        } => project_map_(*container, key, value),
        Wire::Wrapper { container, inner } => project_wrapper_(*container, inner),
        Wire::OwnedSlice { container, elem } => project_owned_slice_(*container, elem),
    }
}

/// 序列 / 集合节点投影（`VecLeaf` / `VecUser` / `VecBorrowedLeaf` /
/// `NestedSeq` / `VecMap`）。
fn project_seq_(
    container: SeqContainerKind,
    elem: &Node,
) -> Option<(WireShape, Option<AllocatorKind>)> {
    let elem_optional = elem.site_.optional_;
    let shape = match (&elem.wire_, elem.site_.borrow_) {
        (Wire::Leaf(kind), BorrowPlan::Owned) => WireShape::VecLeaf {
            container,
            kind: *kind,
            elem_optional,
        },
        // `Vec<Vec<u8>>` 等：wire Bytes 元素按扁平约定是 `LeafKind::Bytes` 元素。
        (Wire::Bytes { .. }, BorrowPlan::Owned) => WireShape::VecLeaf {
            container,
            kind: LeafKind::Bytes,
            elem_optional,
        },
        (Wire::Bytes { mutable }, BorrowPlan::CopyIntoArena) => WireShape::VecBorrowedLeaf {
            container,
            elem: BorrowedLeaf::Bytes { mutable: *mutable },
            elem_optional,
        },
        (Wire::Str, BorrowPlan::CopyIntoArena) => WireShape::VecBorrowedLeaf {
            container,
            elem: BorrowedLeaf::Str,
            elem_optional,
        },
        (Wire::User, _) => WireShape::VecUser {
            container,
            elem_optional,
        },
        (
            Wire::Map {
                container: map,
                key,
                value,
            },
            BorrowPlan::Owned,
        ) => WireShape::VecMap {
            container,
            elem_optional,
            map: *map,
            key: project_map_key_(key)?,
            value: project_map_elem_value_(value)?,
        },
        (
            Wire::Seq {
                container: inner_container,
                elem: inner_elem,
            }
            | Wire::Set {
                container: inner_container,
                elem: inner_elem,
            },
            BorrowPlan::Owned,
        ) => WireShape::NestedSeq {
            container,
            elem_optional,
            inner_container: *inner_container,
            inner_elem_optional: inner_elem.site_.optional_,
            inner: project_nested_inner_(inner_elem)?,
        },
        _ => return None,
    };
    // 嵌套内联序列的内层 allocator 记在外层元素节点（即内层序列节点）上。
    let inner_allocator = match &shape {
        WireShape::NestedSeq { .. } => Some(elem.site_.alloc_.clone()),
        _ => None,
    };
    Some((shape, inner_allocator))
}

/// 内联序列元素（`NestedInnerElem`）投影。
fn project_nested_inner_(elem: &Node) -> Option<NestedInnerElem> {
    if elem.site_.borrow_ != BorrowPlan::Owned {
        return None;
    }
    match &elem.wire_ {
        Wire::Leaf(kind) => Some(NestedInnerElem::Leaf(*kind)),
        Wire::Bytes { mutable: false } => Some(NestedInnerElem::Leaf(LeafKind::Bytes)),
        Wire::User => Some(NestedInnerElem::User),
        _ => None,
    }
}

/// map key 位置投影（只允许 String / 整数 leaf）。
fn project_map_key_(key: &Node) -> Option<LeafKind> {
    if key.site_.optional_ || key.site_.borrow_ != BorrowPlan::Owned {
        return None;
    }
    match &key.wire_ {
        Wire::Leaf(kind) => Some(*kind),
        _ => None,
    }
}

/// `Vec<map>` 元素的 value 投影（leaf / Bytes / 用户类型）。
fn project_map_elem_value_(value: &Node) -> Option<MapElemValue> {
    if value.site_.optional_ || value.site_.borrow_ != BorrowPlan::Owned {
        return None;
    }
    match &value.wire_ {
        Wire::Leaf(kind) => Some(MapElemValue::Leaf(*kind)),
        Wire::Bytes { mutable: false } => Some(MapElemValue::Leaf(LeafKind::Bytes)),
        Wire::User => Some(MapElemValue::User),
        _ => None,
    }
}

/// 定长数组节点投影（`ArrayLeaf` / `ArrayUser` / `ArrayBorrowedLeaf`）。
fn project_array_(len: usize, elem: &Node) -> Option<(WireShape, Option<AllocatorKind>)> {
    if elem.site_.optional_ {
        return None;
    }
    let shape = match (&elem.wire_, elem.site_.borrow_) {
        (Wire::Leaf(kind), BorrowPlan::Owned) => WireShape::ArrayLeaf { kind: *kind, len },
        (Wire::Bytes { .. }, BorrowPlan::Owned) => WireShape::ArrayLeaf {
            kind: LeafKind::Bytes,
            len,
        },
        (Wire::User, _) => WireShape::ArrayUser { len },
        (Wire::Str, BorrowPlan::CopyIntoArena) => WireShape::ArrayBorrowedLeaf {
            elem: BorrowedLeaf::Str,
            len,
        },
        (Wire::Bytes { mutable }, BorrowPlan::CopyIntoArena) => WireShape::ArrayBorrowedLeaf {
            elem: BorrowedLeaf::Bytes { mutable: *mutable },
            len,
        },
        _ => return None,
    };
    Some((shape, None))
}

/// 自由 map 节点投影（`MapLeaf` / `MapUser` / `MapNestedSeq`）。
fn project_map_(
    container: MapContainerKind,
    key: &Node,
    value: &Node,
) -> Option<(WireShape, Option<AllocatorKind>)> {
    let key_kind = project_map_key_(key)?;
    if value.site_.optional_ || value.site_.borrow_ != BorrowPlan::Owned {
        return None;
    }
    let shape = match &value.wire_ {
        Wire::Leaf(kind) => WireShape::MapLeaf {
            container,
            key: key_kind,
            value: *kind,
        },
        Wire::Bytes { mutable: false } => WireShape::MapLeaf {
            container,
            key: key_kind,
            value: LeafKind::Bytes,
        },
        Wire::User => WireShape::MapUser {
            container,
            key: key_kind,
        },
        Wire::Seq {
            container: inner_container,
            elem,
        }
        | Wire::Set {
            container: inner_container,
            elem,
        } => WireShape::MapNestedSeq {
            container,
            key: key_kind,
            inner_container: *inner_container,
            inner_elem_optional: elem.site_.optional_,
            inner: project_nested_inner_(elem)?,
        },
        _ => return None,
    };
    let inner_allocator = match &shape {
        WireShape::MapNestedSeq { .. } => Some(value.site_.alloc_.clone()),
        _ => None,
    };
    Some((shape, inner_allocator))
}

/// 单值包装容器节点投影（`WrappedLeaf` / `WrappedUser` / `WrappedBorrowedLeaf`）。
fn project_wrapper_(
    container: WrapperKind,
    inner: &Node,
) -> Option<(WireShape, Option<AllocatorKind>)> {
    if inner.site_.optional_ {
        return None;
    }
    let shape = match (&inner.wire_, inner.site_.borrow_) {
        (Wire::Leaf(kind), BorrowPlan::Owned) => WireShape::WrappedLeaf {
            container,
            kind: *kind,
        },
        (Wire::Bytes { .. }, BorrowPlan::Owned) => WireShape::WrappedLeaf {
            container,
            kind: LeafKind::Bytes,
        },
        (Wire::User, _) => WireShape::WrappedUser { container },
        (Wire::Str, BorrowPlan::CopyIntoArena) => WireShape::WrappedBorrowedLeaf {
            container,
            elem: BorrowedLeaf::Str,
        },
        (Wire::Bytes { mutable }, BorrowPlan::CopyIntoArena) => WireShape::WrappedBorrowedLeaf {
            container,
            elem: BorrowedLeaf::Bytes { mutable: *mutable },
        },
        _ => return None,
    };
    Some((shape, None))
}

/// owned 切片节点投影（`OwnedSlice` / `OwnedSliceUser`）。
fn project_owned_slice_(
    container: OwnedSliceContainer,
    elem: &Node,
) -> Option<(WireShape, Option<AllocatorKind>)> {
    if elem.site_.optional_ {
        return None;
    }
    let shape = match &elem.wire_ {
        // `u8` 切片按既有约定映射为 Bytes 单值。
        Wire::Leaf(LeafKind::U8) | Wire::Leaf(LeafKind::Bytes) => WireShape::OwnedSlice {
            container,
            kind: LeafKind::Bytes,
        },
        Wire::Leaf(kind) => WireShape::OwnedSlice {
            container,
            kind: *kind,
        },
        Wire::User => WireShape::OwnedSliceUser { container },
        _ => return None,
    };
    Some((shape, None))
}

/// 比较两个 [`AllocatorKind`] 的语义是否一致（debug 保险用）。
///
/// `AllocatorKind` 没有实现 `PartialEq`（`Concrete` 含 `syn::Type` 且各自来自
/// 独立分析路径），这里按结构比较：`None` / `Param` 逐字段；`Concrete` 按
/// token 文本比较（同一份分析里同类实参的文本必然一致）。
pub(crate) fn same_allocator_kind_(left: &AllocatorKind, right: &AllocatorKind) -> bool {
    match (left, right) {
        (AllocatorKind::None, AllocatorKind::None) => true,
        (
            AllocatorKind::Param {
                ident: left_ident,
                index: left_index,
            },
            AllocatorKind::Param {
                ident: right_ident,
                index: right_index,
            },
        ) => left_ident == right_ident && left_index == right_index,
        (AllocatorKind::Concrete(left_ty), AllocatorKind::Concrete(right_ty)) => {
            left_ty.to_token_stream().to_string() == right_ty.to_token_stream().to_string()
        }
        _ => false,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 单元测试：flat → node → flat 归一化矩阵（S1 硬验收）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[cfg(test)]
mod tests_ {
    use zyn::{
        proc_macro2::{Ident, Span},
        syn::{Type, parse_str},
    };

    use super::{
        BorrowPlan, ElemPosition, Node, Wire, node_from_flat_, project_flat_, same_allocator_kind_,
    };
    use crate::schema_::{
        AllocatorKind, BorrowedLeaf, LeafKind, MapContainerKind, MapElemValue, NestedInnerElem,
        OwnedSliceContainer, SeqContainerKind, WireShape, WrapperKind,
    };

    /// 构造声明参数 allocator（`Vec<T, A>` 的 `A`，序号 0）。
    fn param_alloc_() -> AllocatorKind {
        AllocatorKind::Param {
            ident: Ident::new("A", Span::call_site()),
            index: 0usize,
        }
    }

    /// 构造具体 allocator（`Vec<T, TestAlloc>` 的 `TestAlloc`）。
    fn concrete_alloc_() -> AllocatorKind {
        AllocatorKind::Concrete(
            parse_str::<Type>("TestAlloc").expect("测试具体 allocator 类型应可解析"),
        )
    }

    /// 断言 allocator 语义一致（`AllocatorKind` 无 `PartialEq`）。
    fn assert_allocator_(projected: &AllocatorKind, expected: &AllocatorKind) {
        assert!(
            same_allocator_kind_(projected, expected),
            "allocator 投影不一致：{:?} vs {:?}",
            projected,
            expected
        );
    }

    /// 执行 `flat → node → flat` 往返并逐项断言一致。
    fn assert_round_trip_(
        shape: WireShape,
        optional: bool,
        allocator: AllocatorKind,
        inner_allocator: Option<AllocatorKind>,
    ) {
        let node = node_from_flat_(
            shape,
            optional,
            ElemPosition::Field,
            &allocator,
            inner_allocator.as_ref(),
        );
        let projected = project_flat_(&node).expect("S1 归一化树必须可投影回扁平形态");
        assert_eq!(projected.optional_, optional, "位置 Option 语义不一致");
        assert_eq!(projected.wire_, shape, "扁平 wire 形态不一致");
        assert_allocator_(&projected.allocator_, &allocator);
        match (&projected.inner_allocator_, &inner_allocator) {
            (None, None) => {}
            (Some(projected_inner), Some(expected_inner)) => {
                assert_allocator_(projected_inner, expected_inner);
            }
            (projected_inner, expected_inner) => {
                panic!(
                    "内层 allocator 不一致：{:?} vs {:?}",
                    projected_inner, expected_inner
                );
            }
        }
    }

    /// 验证叶子与 Bytes leaf 的往返（标量 / `()` / `String<A>` / `Vec<u8>`）。
    /// Verify leaf and Bytes-leaf round trips (scalar / `()` / `String<A>` /
    /// `Vec<u8>`).
    ///
    /// - 目标 / Goal：`Leaf(kind)` 与 Bytes leaf（`Vec<u8>` 约定）在树里分别
    ///   表达为 `Wire::Leaf` 与 `Wire::Bytes`，投影回原 leaf kind。
    ///   / `Leaf(kind)` and the Bytes leaf (`Vec<u8>` convention) become
    ///   `Wire::Leaf` and `Wire::Bytes`, and project back to the same kinds.
    /// - 手段 / Method：对 U64 / Unit / String（带 allocator）/ Bytes（带
    ///   allocator）分别做往返。
    ///   / Round-trip U64 / Unit / String (with allocator) / Bytes (with
    ///   allocator) individually.
    /// - 判定 / Criteria：`project_flat_` 结果与输入逐项一致。
    ///   / The projected shape equals the input item by item.
    #[test]
    fn leaf_round_trip_() {
        assert_round_trip_(
            WireShape::Leaf(LeafKind::U64),
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::Leaf(LeafKind::Unit),
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::Leaf(LeafKind::String),
            false,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::Leaf(LeafKind::Bytes),
            false,
            param_alloc_(),
            None,
        );
    }

    /// 验证序列容器往返（`VecLeaf` / `VecUser` / `VecBorrowedLeaf` 与集合）。
    /// Verify sequence-container round trips (`VecLeaf` / `VecUser` /
    /// `VecBorrowedLeaf` and sets).
    ///
    /// - 目标 / Goal：未知长度序列的容器种类、元素种类、元素 Option、借用元素
    ///   策略与容器 allocator 在往返后完全保持。
    ///   / Container kind, element kind, element `Option`, borrowed-element plan
    ///   and container allocator survive the round trip.
    /// - 手段 / Method：对 `Vec<u64>`、`Vec<Option<u64>>`、`Vec<Inner>`、
    ///   `Vec<Option<Inner>>`、`Vec<&str>`、`Vec<&[u8]>`、`BTreeSet<u64>`
    ///   的代表扁平形态做往返。
    ///   / Round-trip representative flat forms for `Vec<u64>`,
    ///   `Vec<Option<u64>>`, `Vec<Inner>`, `Vec<Option<Inner>>`, `Vec<&str>`,
    ///   `Vec<&[u8]>` and `BTreeSet<u64>`.
    /// - 判定 / Criteria：投影结果与原扁平形态一致。
    ///   / Projected shapes equal the original flat shapes.
    #[test]
    fn seq_container_round_trip_() {
        assert_round_trip_(
            WireShape::VecLeaf {
                container: SeqContainerKind::Vec,
                kind: LeafKind::U64,
                elem_optional: false,
            },
            false,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::VecLeaf {
                container: SeqContainerKind::VecDeque,
                kind: LeafKind::U64,
                elem_optional: true,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::VecUser {
                container: SeqContainerKind::LinkedList,
                elem_optional: false,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::VecUser {
                container: SeqContainerKind::Vec,
                elem_optional: true,
            },
            true,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::VecBorrowedLeaf {
                container: SeqContainerKind::Vec,
                elem: BorrowedLeaf::Str,
                elem_optional: false,
            },
            false,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::VecBorrowedLeaf {
                container: SeqContainerKind::VecDeque,
                elem: BorrowedLeaf::Bytes { mutable: true },
                elem_optional: true,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::VecLeaf {
                container: SeqContainerKind::BTreeSet,
                kind: LeafKind::U32,
                elem_optional: false,
            },
            false,
            AllocatorKind::None,
            None,
        );
    }

    /// 验证一层内联序列往返（`NestedSeq`，含内层 allocator 与 Option 位置）。
    /// Verify one-level inline sequence round trips (`NestedSeq`, including the
    /// inner allocator and `Option` positions).
    ///
    /// - 目标 / Goal：`Vec<Vec<T>>` / `Vec<Option<Vec<T>>>` /
    ///   `Vec<Vec<Option<T>>>` / `Vec<VecDeque<Inner>>` 的「外层容器 × 元素
    ///   Option × 内层容器 × 内层元素 Option × 内层 allocator」在往返后不变。
    ///   / Outer container × element `Option` × inner container × inner element
    ///   `Option` × inner allocator are preserved for `Vec<Vec<T>>`,
    ///   `Vec<Option<Vec<T>>>`, `Vec<Vec<Option<T>>>` and
    ///   `Vec<VecDeque<Inner>>`.
    /// - 手段 / Method：构造上述四类扁平形态（内层 allocator 分别取
    ///   `Some(None)` 与 `Some(Param(A))`）做往返。
    ///   / Round-trip those four flat forms with inner allocator `Some(None)`
    ///   and `Some(Param(A))`.
    /// - 判定 / Criteria：投影结果的 `inner_allocator` 与各容器/元素位置一致。
    ///   / The projected `inner_allocator` and all container/element positions
    ///   match.
    #[test]
    fn nested_seq_round_trip_() {
        assert_round_trip_(
            WireShape::NestedSeq {
                container: SeqContainerKind::Vec,
                elem_optional: false,
                inner_container: SeqContainerKind::Vec,
                inner_elem_optional: false,
                inner: NestedInnerElem::Leaf(LeafKind::U64),
            },
            false,
            param_alloc_(),
            Some(AllocatorKind::None),
        );
        assert_round_trip_(
            WireShape::NestedSeq {
                container: SeqContainerKind::Vec,
                elem_optional: true,
                inner_container: SeqContainerKind::VecDeque,
                inner_elem_optional: false,
                inner: NestedInnerElem::User,
            },
            false,
            param_alloc_(),
            Some(param_alloc_()),
        );
        assert_round_trip_(
            WireShape::NestedSeq {
                container: SeqContainerKind::Vec,
                elem_optional: false,
                inner_container: SeqContainerKind::Vec,
                inner_elem_optional: true,
                inner: NestedInnerElem::Leaf(LeafKind::String),
            },
            true,
            AllocatorKind::None,
            Some(AllocatorKind::None),
        );
        assert_round_trip_(
            WireShape::NestedSeq {
                container: SeqContainerKind::VecDeque,
                elem_optional: true,
                inner_container: SeqContainerKind::BTreeSet,
                inner_elem_optional: false,
                inner: NestedInnerElem::User,
            },
            false,
            AllocatorKind::None,
            Some(concrete_alloc_()),
        );
    }

    /// 验证 `Vec<map>` 往返（`VecMap`，map 作序列元素）。
    /// Verify `Vec<map>` round trips (`VecMap`, maps as sequence elements).
    ///
    /// - 目标 / Goal：`Vec<BTreeMap<K, u64>>` / `Vec<Option<HashMap<K, Inner>>>`
    ///   的 map 容器种类、key kind、value 形态与元素 Option 在往返后不变。
    ///   / Map container kind, key kind, value form and element `Option` survive
    ///   for `Vec<BTreeMap<K, u64>>` / `Vec<Option<HashMap<K, Inner>>>`.
    /// - 手段 / Method：对 leaf value 与 user value 两种 `VecMap` 做往返。
    ///   / Round-trip both leaf-value and user-value `VecMap` forms.
    /// - 判定 / Criteria：投影结果与原扁平形态一致。
    ///   / Projected shapes equal the original flat shapes.
    #[test]
    fn vec_map_round_trip_() {
        assert_round_trip_(
            WireShape::VecMap {
                container: SeqContainerKind::Vec,
                elem_optional: false,
                map: MapContainerKind::BTreeMap,
                key: LeafKind::String,
                value: MapElemValue::Leaf(LeafKind::U64),
            },
            false,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::VecMap {
                container: SeqContainerKind::LinkedList,
                elem_optional: true,
                map: MapContainerKind::HashMap,
                key: LeafKind::U32,
                value: MapElemValue::User,
            },
            false,
            AllocatorKind::None,
            None,
        );
    }

    /// 验证自由 map 往返（`MapLeaf` / `MapUser`，含 Bytes value）。
    /// Verify free-map round trips (`MapLeaf` / `MapUser`, including a Bytes
    /// value).
    ///
    /// - 目标 / Goal：map 容器种类、key kind 与 value（leaf / Bytes / 用户
    ///   类型）在往返后不变。
    ///   / Map container kind, key kind and value (leaf / Bytes / user type)
    ///   survive the round trip.
    /// - 手段 / Method：对 `BTreeMap<String, u64>`、`HashMap<u32, u64>`、
    ///   `BTreeMap<String, Inner>` 与 `BTreeMap<String, Vec<u8>>` 做往返。
    ///   / Round-trip `BTreeMap<String, u64>`, `HashMap<u32, u64>`,
    ///   `BTreeMap<String, Inner>` and `BTreeMap<String, Vec<u8>>`.
    /// - 判定 / Criteria：投影结果与原扁平形态一致。
    ///   / Projected shapes equal the original flat shapes.
    #[test]
    fn map_round_trip_() {
        assert_round_trip_(
            WireShape::MapLeaf {
                container: MapContainerKind::BTreeMap,
                key: LeafKind::String,
                value: LeafKind::U64,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::MapLeaf {
                container: MapContainerKind::HashMap,
                key: LeafKind::U32,
                value: LeafKind::I64,
            },
            true,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::MapUser {
                container: MapContainerKind::BTreeMap,
                key: LeafKind::String,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::MapLeaf {
                container: MapContainerKind::BTreeMap,
                key: LeafKind::String,
                value: LeafKind::Bytes,
            },
            false,
            AllocatorKind::None,
            None,
        );
    }

    /// 验证 map 内联序列往返（`MapNestedSeq`，含内层 allocator）。
    /// Verify map inline-sequence round trips (`MapNestedSeq`, including the
    /// inner allocator).
    ///
    /// - 目标 / Goal：`BTreeMap<K, Vec<T, A>>` 的 map 容器、key kind、内层
    ///   容器、内层元素 Option 与内层 allocator 在往返后不变。
    ///   / Map container, key kind, inner container, inner element `Option` and
    ///   inner allocator survive for `BTreeMap<K, Vec<T, A>>`.
    /// - 手段 / Method：对 leaf 内层元素（内层 `VecDeque`）与用户类型内层元素
    ///   （内层 `Vec`）各做一次往返。
    ///   / Round-trip a leaf inner element (inner `VecDeque`) and a user-type
    ///   inner element (inner `Vec`).
    /// - 判定 / Criteria：投影结果的 `inner_allocator` 与内层容器一致。
    ///   / The projected `inner_allocator` and inner container match.
    #[test]
    fn map_nested_seq_round_trip_() {
        assert_round_trip_(
            WireShape::MapNestedSeq {
                container: MapContainerKind::BTreeMap,
                key: LeafKind::U64,
                inner_container: SeqContainerKind::VecDeque,
                inner_elem_optional: true,
                inner: NestedInnerElem::Leaf(LeafKind::U32),
            },
            false,
            AllocatorKind::None,
            Some(param_alloc_()),
        );
        assert_round_trip_(
            WireShape::MapNestedSeq {
                container: MapContainerKind::HashMap,
                key: LeafKind::String,
                inner_container: SeqContainerKind::Vec,
                inner_elem_optional: false,
                inner: NestedInnerElem::User,
            },
            false,
            AllocatorKind::None,
            Some(AllocatorKind::None),
        );
    }

    /// 验证字段位置 `Option<容器>` 的往返（flatten 在 site.optional_）。
    /// Verify field-position `Option<container>` round trips (flattened into
    /// `site.optional_`).
    ///
    /// - 目标 / Goal：`Option<Vec<u64>>` / `Option<Vec<Inner>>` /
    ///   `Option<Vec<Vec<u64>>>` 的字段 Option 语义不丢失，且不与元素位置
    ///   Option 混淆。
    ///   / Field `Option` semantics for `Option<Vec<u64>>` /
    ///   `Option<Vec<Inner>>` / `Option<Vec<Vec<u64>>>` are preserved and do not
    ///   get confused with element-position `Option`.
    /// - 手段 / Method：用 `optional = true` 的容器扁平形态做往返。
    ///   / Round-trip container flat forms with `optional = true`.
    /// - 判定 / Criteria：投影的 `optional_` 为 `true`，内部元素 Option 保持原值。
    ///   / Projected `optional_` is `true` and inner element `Option`s keep
    ///   their original values.
    #[test]
    fn option_container_round_trip_() {
        assert_round_trip_(
            WireShape::VecLeaf {
                container: SeqContainerKind::Vec,
                kind: LeafKind::U64,
                elem_optional: false,
            },
            true,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::VecUser {
                container: SeqContainerKind::Vec,
                elem_optional: true,
            },
            true,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::NestedSeq {
                container: SeqContainerKind::Vec,
                elem_optional: false,
                inner_container: SeqContainerKind::Vec,
                inner_elem_optional: true,
                inner: NestedInnerElem::Leaf(LeafKind::U64),
            },
            true,
            param_alloc_(),
            Some(param_alloc_()),
        );
    }

    /// 验证借用 leaf 往返（`BorrowedStr` / `BorrowedBytes`）。
    /// Verify borrowed-leaf round trips (`BorrowedStr` / `BorrowedBytes`).
    ///
    /// - 目标 / Goal：`&'a str` / `&'a [u8]` / `&'a mut [u8]` 在树里用
    ///   `Wire::Str` / `Wire::Bytes` + `CopyIntoArena` 表达，往返后回到借用
    ///   扁平形态。
    ///   / `&'a str` / `&'a [u8]` / `&'a mut [u8]` become `Wire::Str` /
    ///   `Wire::Bytes` with `CopyIntoArena`, and project back to borrowed flat
    ///   forms.
    /// - 手段 / Method：对三种借用 leaf 做往返，并断言节点借用策略。
    ///   / Round-trip all three borrowed leaves and assert the node borrow plan.
    /// - 判定 / Criteria：投影形态一致，`borrow_` 为 `CopyIntoArena`。
    ///   / Projected shapes match and `borrow_` is `CopyIntoArena`.
    #[test]
    fn borrowed_leaf_round_trip_() {
        assert_round_trip_(WireShape::BorrowedStr, false, AllocatorKind::None, None);
        assert_round_trip_(
            WireShape::BorrowedBytes { mutable: false },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::BorrowedBytes { mutable: true },
            false,
            AllocatorKind::None,
            None,
        );
        let node = node_from_flat_(
            WireShape::BorrowedStr,
            false,
            ElemPosition::Field,
            &AllocatorKind::None,
            None,
        );
        assert_eq!(node.site_.borrow_, BorrowPlan::CopyIntoArena);
        assert!(matches!(node.wire_, Wire::Str));
        assert_eq!(node.site_.position_, ElemPosition::Field);
    }

    /// 验证借用切片往返（`BorrowedSliceLeaf` / `SliceUser`）。
    /// Verify borrowed-slice round trips (`BorrowedSliceLeaf` / `SliceUser`).
    ///
    /// - 目标 / Goal：`&'a [T]` / `&'a mut [T]` / `&'a [Inner]` 在树里用
    ///   `Wire::Slice` + `AccumulateAndLeak` 表达，往返后形态与可变性不变。
    ///   / `&'a [T]` / `&'a mut [T]` / `&'a [Inner]` become `Wire::Slice` with
    ///   `AccumulateAndLeak`; shape and mutability survive.
    /// - 手段 / Method：对 leaf 元素与用户类型元素、可变与不可变切片做往返。
    ///   / Round-trip leaf/user elements and mutable/immutable slices.
    /// - 判定 / Criteria：投影形态一致，切片节点的 `borrow_` 为
    ///   `AccumulateAndLeak`。
    ///   / Projected shapes match and the slice node's `borrow_` is
    ///   `AccumulateAndLeak`.
    #[test]
    fn borrowed_slice_round_trip_() {
        assert_round_trip_(
            WireShape::BorrowedSliceLeaf {
                kind: LeafKind::U64,
                mutable: false,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::BorrowedSliceLeaf {
                kind: LeafKind::I32,
                mutable: true,
            },
            true,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::SliceUser { mutable: false },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::SliceUser { mutable: true },
            false,
            AllocatorKind::None,
            None,
        );
        let node = node_from_flat_(
            WireShape::BorrowedSliceLeaf {
                kind: LeafKind::U16,
                mutable: true,
            },
            false,
            ElemPosition::Field,
            &AllocatorKind::None,
            None,
        );
        assert_eq!(node.site_.borrow_, BorrowPlan::AccumulateAndLeak);
        match node.wire_ {
            Wire::Slice { mutable, elem } => {
                assert!(mutable);
                assert_eq!(elem.site_.position_, ElemPosition::SeqElem);
                assert!(matches!(elem.wire_, Wire::Leaf(LeafKind::U16)));
            }
            other => panic!("期望 Slice 节点，实际 {:?}", other),
        }
    }

    /// 验证定长数组往返（`ArrayLeaf` / `ArrayUser` / `ArrayBorrowedLeaf`）。
    /// Verify fixed-array round trips (`ArrayLeaf` / `ArrayUser` /
    /// `ArrayBorrowedLeaf`).
    ///
    /// - 目标 / Goal：数组长度、元素种类与借用 leaf 元素在往返后不变。
    ///   / Array length, element kind and borrowed-leaf elements survive.
    /// - 手段 / Method：对 leaf 元素、用户类型元素、`&str` 与 `&mut [u8]`
    ///   元素数组做往返。
    ///   / Round-trip leaf, user-type, `&str` and `&mut [u8]` element arrays.
    /// - 判定 / Criteria：投影形态一致；元素节点位置为 `ArrayElem` 且借用
    ///   元素的策略为 `CopyIntoArena`。
    ///   / Projected shapes match; element position is `ArrayElem` and borrowed
    ///   elements use `CopyIntoArena`.
    #[test]
    fn array_round_trip_() {
        assert_round_trip_(
            WireShape::ArrayLeaf {
                kind: LeafKind::U64,
                len: 4usize,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::ArrayUser { len: 3usize },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::ArrayBorrowedLeaf {
                elem: BorrowedLeaf::Str,
                len: 2usize,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::ArrayBorrowedLeaf {
                elem: BorrowedLeaf::Bytes { mutable: true },
                len: 8usize,
            },
            false,
            AllocatorKind::None,
            None,
        );
        let node = node_from_flat_(
            WireShape::ArrayBorrowedLeaf {
                elem: BorrowedLeaf::Bytes { mutable: false },
                len: 8usize,
            },
            false,
            ElemPosition::Field,
            &AllocatorKind::None,
            None,
        );
        match node.wire_ {
            Wire::Array { len, elem } => {
                assert_eq!(len, 8usize);
                assert_eq!(elem.site_.position_, ElemPosition::ArrayElem);
                assert_eq!(elem.site_.borrow_, BorrowPlan::CopyIntoArena);
            }
            other => panic!("期望 Array 节点，实际 {:?}", other),
        }
    }

    /// 验证 owned 切片往返（`OwnedSlice` / `OwnedSliceUser`）。
    /// Verify owned-slice round trips (`OwnedSlice` / `OwnedSliceUser`).
    ///
    /// - 目标 / Goal：`Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>` 的容器
    ///   种类、元素 kind（含 `u8` 映射 Bytes 的约定）与用户类型元素在往返后
    ///   不变。
    ///   / Container kind, element kind (including the `u8` → Bytes convention)
    ///   and user-type elements survive for `Box<[T], A>` / `Rc<[T], A>` /
    ///   `Arc<[T], A>`.
    /// - 手段 / Method：对 `u64` / `u8`（Bytes）/ 用户类型 / 带 allocator 的
    ///   元素做往返。
    ///   / Round-trip `u64` / `u8` (Bytes) / user-type / allocator-carrying
    ///   elements.
    /// - 判定 / Criteria：投影形态一致，容器 allocator 保留。
    ///   / Projected shapes match and the container allocator is preserved.
    #[test]
    fn owned_slice_round_trip_() {
        assert_round_trip_(
            WireShape::OwnedSlice {
                container: OwnedSliceContainer::Box,
                kind: LeafKind::U64,
            },
            false,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::OwnedSlice {
                container: OwnedSliceContainer::Rc,
                kind: LeafKind::Bytes,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::OwnedSliceUser {
                container: OwnedSliceContainer::Arc,
            },
            false,
            AllocatorKind::None,
            None,
        );
        // `Box<[u8]>` 的树里元素记录为 `u8`（wire Bytes 是既有约定）。
        let node = node_from_flat_(
            WireShape::OwnedSlice {
                container: OwnedSliceContainer::Box,
                kind: LeafKind::Bytes,
            },
            false,
            ElemPosition::Field,
            &AllocatorKind::None,
            None,
        );
        match node.wire_ {
            Wire::OwnedSlice { container, elem } => {
                assert_eq!(container, OwnedSliceContainer::Box);
                assert!(matches!(elem.wire_, Wire::Leaf(LeafKind::U8)));
            }
            other => panic!("期望 OwnedSlice 节点，实际 {:?}", other),
        }
    }

    /// 验证单值包装容器往返（`WrappedLeaf` / `WrappedUser` /
    /// `WrappedBorrowedLeaf`）。
    /// Verify single-value wrapper round trips (`WrappedLeaf` / `WrappedUser` /
    /// `WrappedBorrowedLeaf`).
    ///
    /// - 目标 / Goal：`Box<T>` / `Rc<T>` / `Arc<T>` 的容器种类、内部 leaf /
    ///   user / 借用 leaf 形态与包装 allocator 在往返后不变。
    ///   / Container kind, inner leaf / user / borrowed-leaf form and wrapper
    ///   allocator survive for `Box<T>` / `Rc<T>` / `Arc<T>`.
    /// - 手段 / Method：对四种包装形态做往返。
    ///   / Round-trip the four wrapper forms.
    /// - 判定 / Criteria：投影形态一致；内部节点位置为 `WrapperInner`。
    ///   / Projected shapes match; the inner node position is `WrapperInner`.
    #[test]
    fn wrapper_round_trip_() {
        assert_round_trip_(
            WireShape::WrappedLeaf {
                container: WrapperKind::Box,
                kind: LeafKind::U64,
            },
            false,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::WrappedUser {
                container: WrapperKind::Arc,
            },
            false,
            AllocatorKind::None,
            None,
        );
        assert_round_trip_(
            WireShape::WrappedBorrowedLeaf {
                container: WrapperKind::Box,
                elem: BorrowedLeaf::Str,
            },
            false,
            param_alloc_(),
            None,
        );
        assert_round_trip_(
            WireShape::WrappedBorrowedLeaf {
                container: WrapperKind::Rc,
                elem: BorrowedLeaf::Bytes { mutable: true },
            },
            false,
            AllocatorKind::None,
            None,
        );
        let node = node_from_flat_(
            WireShape::WrappedLeaf {
                container: WrapperKind::Box,
                kind: LeafKind::Bytes,
            },
            false,
            ElemPosition::Field,
            &AllocatorKind::None,
            None,
        );
        match node.wire_ {
            Wire::Wrapper { inner, .. } => {
                assert_eq!(inner.site_.position_, ElemPosition::WrapperInner);
                assert!(matches!(inner.wire_, Wire::Bytes { mutable: false }));
            }
            other => panic!("期望 Wrapper 节点，实际 {:?}", other),
        }
    }

    /// 验证具体 allocator（`Concrete`）与用户类型往返。
    /// Verify concrete-allocator (`Concrete`) and user-type round trips.
    ///
    /// - 目标 / Goal：`Vec<T, TestAlloc>` 的 allocator 来源不丢失；
    ///   用户类型叶子投影为 `UserType`。
    ///   / The allocator origin of `Vec<T, TestAlloc>` is preserved; user types
    ///   project to `UserType`.
    /// - 手段 / Method：用 `Concrete(TestAlloc)` 做一次容器往返，并对
    ///   `WireShape::UserType` 做一次往返。
    ///   / Round-trip a container with `Concrete(TestAlloc)` once, and
    ///   `WireShape::UserType` once.
    /// - 判定 / Criteria：allocator 文本一致、形态一致。
    ///   / Allocator text and shapes match.
    #[test]
    fn concrete_allocator_and_user_round_trip_() {
        assert_round_trip_(
            WireShape::VecLeaf {
                container: SeqContainerKind::Vec,
                kind: LeafKind::U8,
                elem_optional: false,
            },
            false,
            concrete_alloc_(),
            None,
        );
        assert_round_trip_(WireShape::UserType, false, AllocatorKind::None, None);
    }

    /// 验证更深嵌套的树没有扁平投影（S1 投影只覆盖现有扁平形态）。
    /// Verify deeper trees have no flat projection (S1 projection only covers
    /// the existing flat forms).
    ///
    /// - 目标 / Goal：`Vec<Vec<Vec<u64>>>` 代表的递归树超出扁平 `WireShape`
    ///   表达能力，`project_flat_` 返回 `None`（S2/S4 再扩展）。
    ///   / The recursive tree of `Vec<Vec<Vec<u64>>>` exceeds the flat
    ///   `WireShape` capability, so `project_flat_` returns `None` (S2/S4 will
    ///   extend it).
    /// - 手段 / Method：手工构造三层 `Seq` 节点后调用 `project_flat_`。
    ///   / Build a three-level `Seq` node by hand and call `project_flat_`.
    /// - 判定 / Criteria：返回 `None`。
    ///   / It returns `None`.
    #[test]
    fn deeper_tree_has_no_flat_projection_() {
        // 元素位置节点（无 allocator、非 Option）。
        let elem_node = |wire: Wire| Node {
            site_: super::ElemSite {
                position_: ElemPosition::SeqElem,
                optional_: false,
                alloc_: AllocatorKind::None,
                borrow_: BorrowPlan::Owned,
            },
            wire_: wire,
        };
        let leaf = elem_node(Wire::Leaf(LeafKind::U64));
        // `Vec<u64>`：一层容器，可投影为 `VecLeaf`。
        let vec_u64 = elem_node(Wire::Seq {
            container: SeqContainerKind::Vec,
            elem: Box::new(leaf),
        });
        // `Vec<Vec<u64>>`：两层容器，可投影为 `NestedSeq`。
        let vec_vec_u64 = elem_node(Wire::Seq {
            container: SeqContainerKind::Vec,
            elem: Box::new(vec_u64),
        });
        // `Vec<Vec<Vec<u64>>>`：三层容器，超出扁平表达能力。
        let vec_vec_vec_u64 = Node {
            site_: super::ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: AllocatorKind::None,
                borrow_: BorrowPlan::Owned,
            },
            wire_: Wire::Seq {
                container: SeqContainerKind::Vec,
                elem: Box::new(vec_vec_u64),
            },
        };
        assert!(project_flat_(&vec_vec_vec_u64).is_none());
    }
}
