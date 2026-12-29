//! 递归 wire schema（derive 内部唯一表示，**非公开 API**）。
//!
//! 每个待派生字段 / enum payload 位置在类型分析后得到一个 [`Node`]：
//!
//! - [`Wire`] 是值的 wire 结构（leaf / Bytes / String / 借用切片 / 序列 / 集合 /
//!   定长数组 / 自由 map / 单值包装 / owned 切片 / 用户类型）；
//! - [`ElemSite`] 记录该节点在父结构中的**位置语义**（字段 / 元素 / key /
//!   value / 包装内部 / payload）、是否 `Option`、自身 allocator 与借用落点
//!   （[`BorrowPlan`]）。
//!
//! 节点可以任意深度递归（元素是 `Box<Node>`），因此 `Vec<Vec<Vec<T>>>` 这类
//! 嵌套不需要任何「扁平形态」投影；生成器（`decode_` / `encode_` / 子机模块）
//! 统一从本模块的树读取语义。本模块同时提供一组**只读视图 helper**
//! （如 [`Node::seq_parts_`] / [`Node::borrowed_leaf_`]），把树按位置 / 元素种类
//! 归类，供生成器做分发判断；这些 helper 不保存任何额外状态，树仍是唯一表示。
//!
//! # 不变量
//!
//! - `Wire::Bytes` 在 `borrow_ = Owned` 时表示 wire 上的 Bytes 单值
//!   （`Vec<u8>` / `Box<[u8]>` 的元素），在 `borrow_ = CopyIntoArena` 时表示
//!   `&'l [u8]` / `&'l mut [u8]`；
//! - `Wire::Str` 只以 `borrow_ = CopyIntoArena` 出现（`&'l str`）；
//! - `Wire::Slice` 的 `borrow_ = AccumulateAndLeak`（`&'l [T]` / `&'l mut [T]`）；
//! - 容器节点自身的 `borrow_ = Owned`，借用策略只落在 leaf / slice 节点上；
//! - `Wire::User` 表示「已派生用户类型」，子机由用户类型的 derive 入口提供；
//! - `Wire::Delegate` 表示「泛型委托」：字段类型是普通类型参数 `B`，父机不展开
//!   其 wire，而是通过 `TrEncode` / `TrDecode` 构造子机并转发动作 / 事件。

use zyn::syn::Type;

use crate::schema_::{
    AllocatorKind, BorrowedLeaf, LeafKind, MapContainerKind, OwnedSliceContainer, SeqContainerKind,
    WrapperKind,
};

/// 节点在父结构中的语义位置。
///
/// `Option` 不是独立节点形态，由 [`ElemSite::optional_`] 表达；位置用于区分
/// 「字段位置用 `or_null()`」「元素位置用 `NeedElemOrEnd.allow_null`」这类生成
/// 差异（见 issue #1 S0 结论第 4 条）。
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

impl ElemPosition {
    /// 该位置的中文描述（错误定位与树单测使用）。
    ///
    /// S4 收口时把 `ElemPosition` 从「只写不读」改为实际参与宏期错误消息：
    /// 未支持的用户类型元素组合会报出该元素所在位置，便于定位类型。
    pub(crate) fn description_(self) -> &'static str {
        match self {
            ElemPosition::Field => "struct 字段",
            ElemPosition::SeqElem => "序列/集合元素",
            ElemPosition::ArrayElem => "定长数组元素",
            ElemPosition::MapKey => "map key",
            ElemPosition::MapValue => "map value",
            ElemPosition::WrapperInner => "包装容器内部",
            ElemPosition::EnumNewtypePayload => "enum newtype payload",
            ElemPosition::EnumTupleElem => "enum tuple 元素",
            ElemPosition::EnumStructField => "enum struct variant 字段",
        }
    }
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
    /// 父结构中的位置（递归门禁 / 宏期错误定位与树单测使用）。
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
        /// 自定义 hasher（`HashSet<T, S, A>` 的 `S`）；`None` 表示默认 hasher。
        hasher: Option<Type>,
    },
    /// 自由 map `BTreeMap<K, V>` / `HashMap<K, V>`。
    Map {
        /// 容器种类。
        container: MapContainerKind,
        /// key 节点（`Leaf`，或叶子形状的 `User`）。
        key: Box<Node>,
        /// value 节点。
        value: Box<Node>,
        /// 自定义 hasher（`HashMap<K, V, S, A>` 的 `S`）；`None` 表示默认 hasher。
        hasher: Option<Type>,
    },
    /// 单值包装容器 `Box<T>` / `Rc<T>` / `Arc<T>`。
    Wrapper {
        /// 容器种类。
        container: WrapperKind,
        /// 内部节点。
        inner: Box<Node>,
    },
    /// owned 切片容器 `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`。
    ///
    /// `u8` 元素（`Box<[u8]>` 等）在树里记录为 [`Wire::Leaf`] +
    /// [`LeafKind::U8`]，生成器按既有约定映射成 Bytes 单值（见
    /// [`Node::owned_slice_leaf_parts_`]）。
    OwnedSlice {
        /// 容器种类。
        container: OwnedSliceContainer,
        /// 元素节点。
        elem: Box<Node>,
    },
    /// 已派生用户类型（struct / enum 由用户类型的 derive 入口决定，无需细分）。
    User,
    /// 泛型委托：字段类型是非 allocator 类型参数（`data: B`）。
    ///
    /// wire 结构在派生期不可知，父机不展开该节点，而是通过 `TrEncode` /
    /// `TrDecode` 构造子机并转发动作 / 事件（issue #17 方案 B）。
    Delegate,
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
// 树构造 helper（类型分析器使用；S1 起是唯一构造入口）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// leaf kind → 递归 wire（`Vec<u8>` 等 owned Bytes 用 [`Wire::Bytes`]）。
pub(crate) fn leaf_wire_(kind: LeafKind) -> Wire {
    match kind {
        LeafKind::Bytes => Wire::Bytes { mutable: false },
        other => Wire::Leaf(other),
    }
}

/// 拥有所有权的元素节点（无 allocator、非 Option）。
pub(crate) fn owned_elem_(wire: Wire, position: ElemPosition) -> Node {
    elem_node_(wire, position, false, BorrowPlan::Owned)
}

/// 元素节点：位置 + 可选性 + 借用策略。
pub(crate) fn elem_node_(
    wire: Wire,
    position: ElemPosition,
    optional: bool,
    borrow: BorrowPlan,
) -> Node {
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
pub(crate) fn container_wire_(
    container: SeqContainerKind,
    elem: Box<Node>,
    hasher: Option<Type>,
) -> Wire {
    if container.is_set_() {
        Wire::Set {
            container,
            elem,
            hasher,
        }
    } else {
        Wire::Seq { container, elem }
    }
}

/// 自由 map 的 key 节点。
///
/// key 允许内置叶子（String / 整数标量）或叶子形状的用户类型（`Wire::User`，
/// 由 `TrMapKey` 声明候选 kind 集合与编码投影）。
pub(crate) fn map_key_node_(wire: Wire) -> Node {
    owned_elem_(wire, ElemPosition::MapKey)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 只读视图 helper（生成器分发判断用；树仍是唯一表示）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

impl Node {
    /// 该节点是否是已派生用户类型（`Wire::User`）。
    pub(crate) fn is_user_(&self) -> bool {
        matches!(self.wire_, Wire::User)
    }

    /// 该节点是否是泛型委托（`Wire::Delegate`）。
    pub(crate) fn is_delegate_(&self) -> bool {
        matches!(self.wire_, Wire::Delegate)
    }

    /// `Wire::Leaf` 的 leaf kind；`Bytes` / `Str` 等其它形态返回 `None`。
    pub(crate) fn leaf_kind_(&self) -> Option<LeafKind> {
        match self.wire_ {
            Wire::Leaf(kind) => Some(kind),
            _ => None,
        }
    }

    /// 是否是 owned Bytes 单值（`Vec<u8>` / 特判映射的 `Box<[u8]>`）。
    pub(crate) fn owned_bytes_(&self) -> bool {
        matches!(self.wire_, Wire::Bytes { mutable: false })
            && self.site_.borrow_ == BorrowPlan::Owned
    }

    /// 借用 leaf（`&'l str` / `&'l [u8]` / `&'l mut [u8]`）的形态；
    /// 非借用 leaf 返回 `None`。
    pub(crate) fn borrowed_leaf_(&self) -> Option<BorrowedLeaf> {
        match self.wire_ {
            Wire::Str if self.site_.borrow_ == BorrowPlan::CopyIntoArena => Some(BorrowedLeaf::Str),
            Wire::Bytes { mutable } if self.site_.borrow_ == BorrowPlan::CopyIntoArena => {
                Some(BorrowedLeaf::Bytes { mutable })
            }
            _ => None,
        }
    }

    /// 序列 / 集合的结构：(容器种类, 元素节点)。
    pub(crate) fn seq_parts_(&self) -> Option<(SeqContainerKind, &Node)> {
        match &self.wire_ {
            Wire::Seq { container, elem }
            | Wire::Set {
                container, elem, ..
            } => Some((*container, elem)),
            _ => None,
        }
    }

    /// 定长数组的结构：(长度, 元素节点)。
    pub(crate) fn array_parts_(&self) -> Option<(usize, &Node)> {
        match &self.wire_ {
            Wire::Array { len, elem } => Some((*len, elem)),
            _ => None,
        }
    }

    /// 自由 map 的结构：(容器种类, key 节点, value 节点)。
    pub(crate) fn map_parts_(&self) -> Option<(MapContainerKind, &Node, &Node)> {
        match &self.wire_ {
            Wire::Map {
                container,
                key,
                value,
                ..
            } => Some((*container, key, value)),
            _ => None,
        }
    }

    /// 单值包装容器的结构：(容器种类, 内部节点)。
    pub(crate) fn wrapper_parts_(&self) -> Option<(WrapperKind, &Node)> {
        match &self.wire_ {
            Wire::Wrapper { container, inner } => Some((*container, inner)),
            _ => None,
        }
    }

    /// owned 切片容器的结构：(容器种类, 元素节点)。
    pub(crate) fn owned_slice_parts_(&self) -> Option<(OwnedSliceContainer, &Node)> {
        match &self.wire_ {
            Wire::OwnedSlice { container, elem } => Some((*container, elem)),
            _ => None,
        }
    }

    /// 借用切片的结构：(是否 `&mut`, 元素节点)。
    pub(crate) fn slice_parts_(&self) -> Option<(bool, &Node)> {
        match &self.wire_ {
            Wire::Slice { mutable, elem } => Some((*mutable, elem)),
            _ => None,
        }
    }

    /// 序列 / 集合元素是普通 leaf（或 owned Bytes，如 `Vec<Vec<u8>>` 的内层）：
    /// `(容器种类, 元素 leaf kind, 元素是否 Option)`。
    pub(crate) fn seq_leaf_parts_(&self) -> Option<(SeqContainerKind, LeafKind, bool)> {
        let (container, elem) = self.seq_parts_()?;
        let kind = match elem.wire_ {
            Wire::Leaf(kind) => kind,
            Wire::Bytes { mutable: false } if elem.site_.borrow_ == BorrowPlan::Owned => {
                LeafKind::Bytes
            }
            _ => return None,
        };
        Some((container, kind, elem.site_.optional_))
    }

    /// 序列 / 集合元素是已派生用户类型：`(容器种类, 元素是否 Option)`。
    pub(crate) fn seq_user_parts_(&self) -> Option<(SeqContainerKind, bool)> {
        let (container, elem) = self.seq_parts_()?;
        elem.is_user_().then_some((container, elem.site_.optional_))
    }

    /// 序列 / 集合元素是借用 leaf：`(容器种类, 借用 leaf, 元素是否 Option)`。
    pub(crate) fn seq_borrowed_parts_(&self) -> Option<(SeqContainerKind, BorrowedLeaf, bool)> {
        let (container, elem) = self.seq_parts_()?;
        Some((container, elem.borrowed_leaf_()?, elem.site_.optional_))
    }

    /// 序列 / 集合元素是内联序列 / 集合（`Vec<Vec<T>>` 一类）：返回外层容器
    /// 种类与内层节点。
    pub(crate) fn seq_nested_parts_(&self) -> Option<(SeqContainerKind, &Node)> {
        let (container, elem) = self.seq_parts_()?;
        elem.seq_parts_()?;
        Some((container, elem))
    }

    /// 序列 / 集合元素是自由 map（`Vec<BTreeMap<..>>`）：返回外层容器种类、
    /// 外层元素是否 Option 与 map 元素节点。
    pub(crate) fn seq_map_parts_(&self) -> Option<(SeqContainerKind, bool, &Node)> {
        let (container, elem) = self.seq_parts_()?;
        elem.map_parts_()?;
        Some((container, elem.site_.optional_, elem))
    }

    /// 定长数组元素是普通 leaf：`(leaf kind, 长度)`。
    pub(crate) fn array_leaf_parts_(&self) -> Option<(LeafKind, usize)> {
        let (len, elem) = self.array_parts_()?;
        Some((elem.leaf_kind_()?, len))
    }

    /// 定长数组元素是已派生用户类型：`(长度)`。
    pub(crate) fn array_user_parts_(&self) -> Option<usize> {
        let (len, elem) = self.array_parts_()?;
        elem.is_user_().then_some(len)
    }

    /// 定长数组元素是借用 leaf：`(借用 leaf, 长度)`。
    pub(crate) fn array_borrowed_parts_(&self) -> Option<(BorrowedLeaf, usize)> {
        let (len, elem) = self.array_parts_()?;
        Some((elem.borrowed_leaf_()?, len))
    }

    /// 单值包装内部是普通 leaf：`(容器种类, leaf kind)`。
    pub(crate) fn wrapper_leaf_parts_(&self) -> Option<(WrapperKind, LeafKind)> {
        let (container, inner) = self.wrapper_parts_()?;
        let kind = inner.leaf_kind_()?;
        Some((container, kind))
    }

    /// 单值包装内部是已派生用户类型：`(容器种类)`。
    pub(crate) fn wrapper_user_parts_(&self) -> Option<WrapperKind> {
        let (container, inner) = self.wrapper_parts_()?;
        inner.is_user_().then_some(container)
    }

    /// 单值包装内部是借用 leaf：`(容器种类, 借用 leaf)`。
    pub(crate) fn wrapper_borrowed_parts_(&self) -> Option<(WrapperKind, BorrowedLeaf)> {
        let (container, inner) = self.wrapper_parts_()?;
        Some((container, inner.borrowed_leaf_()?))
    }

    /// owned 切片元素是普通 leaf（`u8` 按既有约定返回 [`LeafKind::Bytes`]）：
    /// `(容器种类, leaf kind)`。
    pub(crate) fn owned_slice_leaf_parts_(&self) -> Option<(OwnedSliceContainer, LeafKind)> {
        let (container, elem) = self.owned_slice_parts_()?;
        let kind = match elem.wire_ {
            Wire::Leaf(LeafKind::U8) | Wire::Leaf(LeafKind::Bytes) => LeafKind::Bytes,
            Wire::Leaf(kind) => kind,
            _ => return None,
        };
        Some((container, kind))
    }

    /// owned 切片元素是已派生用户类型：`(容器种类)`。
    pub(crate) fn owned_slice_user_parts_(&self) -> Option<OwnedSliceContainer> {
        let (container, elem) = self.owned_slice_parts_()?;
        elem.is_user_().then_some(container)
    }

    /// 借用切片的元素是普通 leaf：`(leaf kind, 是否 &mut)`。
    pub(crate) fn slice_leaf_parts_(&self) -> Option<(LeafKind, bool)> {
        let (mutable, elem) = self.slice_parts_()?;
        Some((elem.leaf_kind_()?, mutable))
    }

    /// 借用切片的元素是已派生用户类型：`(是否 &mut)`。
    pub(crate) fn slice_user_parts_(&self) -> Option<bool> {
        let (mutable, elem) = self.slice_parts_()?;
        elem.is_user_().then_some(mutable)
    }

    /// 该节点是否是自由 map 且 value 为一层内联序列（`BTreeMap<K, Vec<T>>`）。
    pub(crate) fn map_nested_parts_(&self) -> Option<(MapContainerKind, &Node, &Node)> {
        let (container, key, value) = self.map_parts_()?;
        value.seq_parts_()?;
        Some((container, key, value))
    }

    /// 该节点是否是 map 且 value 是已派生用户类型：`(容器种类, key 节点)`。
    pub(crate) fn map_user_parts_(&self) -> Option<(MapContainerKind, &Node)> {
        let (container, key, value) = self.map_parts_()?;
        value.is_user_().then_some((container, key))
    }

    /// 该节点是否是 map 且 value 是普通 leaf：`(容器种类, key 节点, value kind)`。
    pub(crate) fn map_leaf_parts_(&self) -> Option<(MapContainerKind, &Node, LeafKind)> {
        let (container, key, value) = self.map_parts_()?;
        let value_kind = match value.wire_ {
            Wire::Leaf(kind) => kind,
            Wire::Bytes { mutable: false } if value.site_.borrow_ == BorrowPlan::Owned => {
                LeafKind::Bytes
            }
            _ => return None,
        };
        Some((container, key, value_kind))
    }

    /// 子树中是否存在**任意深度**的借用落点（`&'l str` / `&'l [u8]` /
    /// `&'l [T]` 等）。
    ///
    /// 与 [`Node::is_borrowed_`] 不同：后者只看本节点与直接容器元素（旧门禁
    /// 语义），本 helper 递归整棵树，供「类型是否需要 arena allocator 参数」的
    /// 判定使用（S4 放开任意深度组合后，深层借用同样需要 arena）。
    pub(crate) fn contains_borrow_(&self) -> bool {
        if self.site_.borrow_ != BorrowPlan::Owned {
            return true;
        }
        match &self.wire_ {
            Wire::Seq { elem, .. } | Wire::Set { elem, .. } | Wire::Array { elem, .. } => {
                elem.contains_borrow_()
            }
            Wire::Slice { elem, .. } => elem.contains_borrow_(),
            Wire::Map { key, value, .. } => key.contains_borrow_() || value.contains_borrow_(),
            Wire::Wrapper { inner, .. } => inner.contains_borrow_(),
            Wire::OwnedSlice { elem, .. } => elem.contains_borrow_(),
            Wire::Leaf(_) | Wire::Bytes { .. } | Wire::Str | Wire::User | Wire::Delegate => false,
        }
    }

    /// 子树中第一个已派生用户类型节点的位置（没有用户类型时返回 `None`）。
    ///
    /// 生成器在「用户类型元素接线不支持」时用它把宏期错误定位到具体位置
    ///（S4 起 `ElemPosition` 的真实用途）。
    pub(crate) fn first_user_position_(&self) -> Option<ElemPosition> {
        if matches!(self.wire_, Wire::User) {
            return Some(self.site_.position_);
        }
        match &self.wire_ {
            Wire::Seq { elem, .. } | Wire::Set { elem, .. } | Wire::Array { elem, .. } => {
                elem.first_user_position_()
            }
            Wire::Slice { elem, .. } => elem.first_user_position_(),
            Wire::Map { key, value, .. } => key
                .first_user_position_()
                .or_else(|| value.first_user_position_()),
            Wire::Wrapper { inner, .. } => inner.first_user_position_(),
            Wire::OwnedSlice { elem, .. } => elem.first_user_position_(),
            Wire::Leaf(_) | Wire::Bytes { .. } | Wire::Str | Wire::User | Wire::Delegate => None,
        }
    }

    /// 子树中第一个已派生用户类型节点的中文位置描述（错误消息使用）。
    pub(crate) fn first_user_position_description_(&self) -> Option<&'static str> {
        self.first_user_position_().map(ElemPosition::description_)
    }

    /// 子树中是否存在**需要父机显式配对子机**的已派生用户类型（任意深度）。
    ///
    /// 生成器用它检查「该形态的用户类型元素是否有父机泛型 / 工厂接线」：
    /// 未接线的深层用户类型组合会在宏期给出明确错误，而不是生成无法编译的
    /// 机器（S4 放开任意深度后新增的组合）。
    ///
    /// 自由 map 的 key 不算：key 的叶子形状由 `TrMapKey` 声明、由 map 子机内部
    /// 解码 / 编码，父机不需要为它生成泛型对或工厂槽。
    pub(crate) fn contains_paired_user_(&self) -> bool {
        match &self.wire_ {
            Wire::User => true,
            Wire::Seq { elem, .. } | Wire::Set { elem, .. } | Wire::Array { elem, .. } => {
                elem.contains_paired_user_()
            }
            Wire::Slice { elem, .. } => elem.contains_paired_user_(),
            Wire::Map { value, .. } => value.contains_paired_user_(),
            Wire::Wrapper { inner, .. } => inner.contains_paired_user_(),
            Wire::OwnedSlice { elem, .. } => elem.contains_paired_user_(),
            Wire::Leaf(_) | Wire::Bytes { .. } | Wire::Str | Wire::Delegate => false,
        }
    }

    /// 该节点自身或其直接容器元素 / 数组元素 / 包装内部是否是借用输出
    /// （与旧扁平 `is_borrowed_` 的门禁语义一致，不递归更深层）。
    pub(crate) fn is_borrowed_(&self) -> bool {
        match &self.wire_ {
            Wire::Str => self.site_.borrow_ == BorrowPlan::CopyIntoArena,
            Wire::Bytes { .. } => self.site_.borrow_ == BorrowPlan::CopyIntoArena,
            Wire::Slice { .. } => true,
            Wire::Seq { elem, .. } | Wire::Set { elem, .. } => elem.borrowed_leaf_().is_some(),
            Wire::Array { elem, .. } => elem.borrowed_leaf_().is_some(),
            Wire::Wrapper { inner, .. } => inner.borrowed_leaf_().is_some(),
            Wire::Leaf(_)
            | Wire::Map { .. }
            | Wire::OwnedSlice { .. }
            | Wire::User
            | Wire::Delegate => false,
        }
    }
}

#[cfg(test)]
mod tests_ {
    use super::{
        BorrowPlan, ElemPosition, ElemSite, Node, Wire, container_wire_, elem_node_, leaf_wire_,
        map_key_node_, owned_elem_,
    };
    use crate::schema_::{
        AllocatorKind, BorrowedLeaf, LeafKind, MapContainerKind, OwnedSliceContainer,
        SeqContainerKind, WrapperKind,
    };

    /// 构造声明参数 allocator（`Vec<T, A>` 的 `A`，序号 0）。
    fn param_alloc_() -> AllocatorKind {
        AllocatorKind::Param {
            ident: zyn::proc_macro2::Ident::new("A", zyn::proc_macro2::Span::call_site()),
            index: 0usize,
        }
    }

    /// 构造带 allocator 的序列节点（`Vec<T, A>` 的树形态）。
    fn seq_node_(container: SeqContainerKind, elem: Node, alloc: AllocatorKind) -> Node {
        Node {
            site_: ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: alloc,
                borrow_: BorrowPlan::Owned,
            },
            wire_: container_wire_(container, Box::new(elem), None),
        }
    }

    /// 测试递归树表达任意深度嵌套（三层 `Vec<Vec<Vec<u64>>>`），不需要任何
    /// 扁平投影即可从根走到 leaf。
    /// - 手段：手工构造 `Seq(Seq(Seq(Leaf(U64))))` 树并逐层取 `seq_parts_`。
    /// - 判定：深度为 4 且最内层是 `Leaf(U64)`；`seq_leaf_parts_` 在根层返回
    ///   `None`（说明它不是「元素为 leaf 的一层序列」）。
    #[test]
    fn tree_depth_three_nesting_() {
        let leaf = owned_elem_(leaf_wire_(LeafKind::U64), ElemPosition::SeqElem);
        let level3 = elem_node_(
            container_wire_(SeqContainerKind::Vec, Box::new(leaf), None),
            ElemPosition::SeqElem,
            false,
            BorrowPlan::Owned,
        );
        let level2 = elem_node_(
            container_wire_(SeqContainerKind::Vec, Box::new(level3), None),
            ElemPosition::SeqElem,
            false,
            BorrowPlan::Owned,
        );
        let root = Node {
            site_: ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: AllocatorKind::None,
                borrow_: BorrowPlan::Owned,
            },
            wire_: container_wire_(SeqContainerKind::Vec, Box::new(level2), None),
        };
        assert!(root.seq_leaf_parts_().is_none());
        let (container, elem1) = root.seq_parts_().expect("根是序列");
        assert_eq!(container, SeqContainerKind::Vec);
        let (_, elem2) = elem1.seq_parts_().expect("第二层是序列");
        let (_, elem3) = elem2.seq_parts_().expect("第三层是序列");
        assert_eq!(elem3.leaf_kind_(), Some(LeafKind::U64));
    }

    /// 测试节点位置语义（字段 / 序列元素 / 数组元素 / map key / map value /
    /// 包装内部）由构造 helper 正确落位。
    /// - 手段：分别构造各位置节点并读取 `site_.position_`。
    /// - 判定：位置与 `ElemPosition` 对应项完全一致。
    #[test]
    fn tree_position_semantics_() {
        assert_eq!(
            owned_elem_(leaf_wire_(LeafKind::U8), ElemPosition::Field)
                .site_
                .position_,
            ElemPosition::Field
        );
        assert_eq!(
            owned_elem_(leaf_wire_(LeafKind::U8), ElemPosition::SeqElem)
                .site_
                .position_,
            ElemPosition::SeqElem
        );
        assert_eq!(
            owned_elem_(leaf_wire_(LeafKind::U8), ElemPosition::ArrayElem)
                .site_
                .position_,
            ElemPosition::ArrayElem
        );
        assert_eq!(
            map_key_node_(Wire::Leaf(LeafKind::String)).site_.position_,
            ElemPosition::MapKey
        );
        assert_eq!(
            owned_elem_(leaf_wire_(LeafKind::U8), ElemPosition::MapValue)
                .site_
                .position_,
            ElemPosition::MapValue
        );
        assert_eq!(
            owned_elem_(Wire::User, ElemPosition::WrapperInner)
                .site_
                .position_,
            ElemPosition::WrapperInner
        );
        // 位置描述供宏期错误定位（S4 起 `ElemPosition` 的真实读取）。
        assert_eq!(ElemPosition::Field.description_(), "struct 字段");
        assert_eq!(ElemPosition::SeqElem.description_(), "序列/集合元素");
        assert_eq!(ElemPosition::ArrayElem.description_(), "定长数组元素");
        assert_eq!(ElemPosition::MapValue.description_(), "map value");
    }

    /// 测试 `first_user_position_` 递归定位用户类型元素的位置（错误定位用）。
    /// Test that `first_user_position_` recursively locates the user-typed
    /// element position (used for macro-time error localization).
    ///
    /// - 目标 / Goal：深层容器里的用户类型元素能报出它自己的 `ElemPosition`。
    ///   / A user-typed element nested in containers reports its own
    ///   `ElemPosition`.
    /// - 手段 / Method：构造 `Seq(Seq(User /* SeqElem */))` 与无用户类型的树。
    ///   / Build `Seq(Seq(User /* SeqElem */))` and a tree without user types.
    /// - 判定 / Criteria：前者返回 `Some(SeqElem)` 且描述为「序列/集合元素」；
    ///   后者返回 `None`。
    ///   / The former yields `Some(SeqElem)` and its description; the latter
    ///   yields `None`.
    #[test]
    fn tree_first_user_position_() {
        let user = owned_elem_(Wire::User, ElemPosition::SeqElem);
        let inner = elem_node_(
            container_wire_(SeqContainerKind::Vec, Box::new(user), None),
            ElemPosition::SeqElem,
            false,
            BorrowPlan::Owned,
        );
        let root = seq_node_(SeqContainerKind::Vec, inner, AllocatorKind::None);
        assert_eq!(root.first_user_position_(), Some(ElemPosition::SeqElem));
        assert_eq!(
            root.first_user_position_description_(),
            Some("序列/集合元素")
        );
        let leaf_root = seq_node_(
            SeqContainerKind::Vec,
            owned_elem_(leaf_wire_(LeafKind::U64), ElemPosition::SeqElem),
            AllocatorKind::None,
        );
        assert_eq!(leaf_root.first_user_position_(), None);
        assert_eq!(leaf_root.first_user_position_description_(), None);
    }

    /// 测试借用策略落点（Str/Bytes 即时拷贝、Slice 累积 leak、容器 Owned）。
    /// - 手段：构造 `&str` / `&[u8]` / `&[T]` 与普通容器节点。
    /// - 判定：`borrow_` 与 `borrowed_leaf_` / `slice_parts_` 分类一致，
    ///   `is_borrowed_` 对借用容器为真、对 owned 容器为假。
    #[test]
    fn tree_borrow_plans_() {
        let str_node = elem_node_(
            Wire::Str,
            ElemPosition::Field,
            false,
            BorrowPlan::CopyIntoArena,
        );
        assert_eq!(str_node.borrowed_leaf_(), Some(BorrowedLeaf::Str));
        assert!(str_node.is_borrowed_());
        let bytes_node = elem_node_(
            Wire::Bytes { mutable: true },
            ElemPosition::Field,
            false,
            BorrowPlan::CopyIntoArena,
        );
        assert_eq!(
            bytes_node.borrowed_leaf_(),
            Some(BorrowedLeaf::Bytes { mutable: true })
        );
        let owned_bytes = owned_elem_(Wire::Bytes { mutable: false }, ElemPosition::Field);
        assert_eq!(owned_bytes.borrowed_leaf_(), None);
        assert!(!owned_bytes.is_borrowed_());
        let slice_node = Node {
            site_: ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: AllocatorKind::None,
                borrow_: BorrowPlan::AccumulateAndLeak,
            },
            wire_: Wire::Slice {
                mutable: false,
                elem: Box::new(owned_elem_(
                    leaf_wire_(LeafKind::U32),
                    ElemPosition::SeqElem,
                )),
            },
        };
        assert_eq!(slice_node.slice_leaf_parts_(), Some((LeafKind::U32, false)));
        assert!(slice_node.is_borrowed_());
        // 借用 leaf 作为序列元素（`Vec<&'a str>`）时容器整体也视为借用输出。
        let borrowed_seq = seq_node_(
            SeqContainerKind::Vec,
            elem_node_(
                Wire::Str,
                ElemPosition::SeqElem,
                false,
                BorrowPlan::CopyIntoArena,
            ),
            AllocatorKind::None,
        );
        assert_eq!(
            borrowed_seq.seq_borrowed_parts_(),
            Some((SeqContainerKind::Vec, BorrowedLeaf::Str, false))
        );
        assert!(borrowed_seq.is_borrowed_());
        assert!(borrowed_seq.seq_leaf_parts_().is_none());
        assert!(borrowed_seq.seq_user_parts_().is_none());
    }

    /// 测试 allocator 落点（容器自身 allocator 在 site；嵌套内层 allocator 在
    /// 内层序列节点上）。
    /// - 手段：构造 `Vec<Vec<u64, A>, B>` 形态的树，外层用 `B`、内层用 `A`。
    /// - 判定：外层 `site_.alloc_` 为 `B`、内层节点 `site_.alloc_` 为 `A`，
    ///   leaf 元素无 allocator。
    #[test]
    fn tree_allocator_placement_() {
        let inner = Node {
            site_: ElemSite {
                position_: ElemPosition::SeqElem,
                optional_: false,
                alloc_: param_alloc_(),
                borrow_: BorrowPlan::Owned,
            },
            wire_: container_wire_(
                SeqContainerKind::Vec,
                Box::new(owned_elem_(
                    leaf_wire_(LeafKind::U64),
                    ElemPosition::SeqElem,
                )),
                None,
            ),
        };
        let outer = seq_node_(
            SeqContainerKind::Vec,
            Node {
                site_: ElemSite {
                    position_: ElemPosition::SeqElem,
                    optional_: true,
                    alloc_: inner.site_.alloc_.clone(),
                    borrow_: BorrowPlan::Owned,
                },
                wire_: inner.wire_.clone(),
            },
            AllocatorKind::None,
        );
        let (_, outer_elem) = outer.seq_parts_().expect("外层是序列");
        assert!(outer_elem.site_.optional_);
        assert!(matches!(
            outer_elem.wire_,
            Wire::Seq { .. } | Wire::Set { .. }
        ));
        let (_, inner_elem) = outer_elem.seq_parts_().expect("内层是序列");
        assert!(matches!(inner_elem.site_.alloc_, AllocatorKind::None));
        assert!(matches!(
            outer_elem.site_.alloc_,
            AllocatorKind::Param { .. }
        ));
    }

    /// 测试分类 helper 覆盖全部 wire 形态（leaf / Bytes / 数组 / map /
    /// 包装 / owned 切片 / 用户类型 / 集合）。
    /// - 手段：逐个构造节点并调用对应 helper。
    /// - 判定：返回的容器种类 / leaf kind / 元素节点与构造一致，未命中形态为
    ///   `None`。
    #[test]
    fn tree_classification_helpers_() {
        let set = Node {
            site_: ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: AllocatorKind::None,
                borrow_: BorrowPlan::Owned,
            },
            wire_: container_wire_(
                SeqContainerKind::BTreeSet,
                Box::new(owned_elem_(
                    leaf_wire_(LeafKind::String),
                    ElemPosition::SeqElem,
                )),
                None,
            ),
        };
        assert_eq!(
            set.seq_leaf_parts_(),
            Some((SeqContainerKind::BTreeSet, LeafKind::String, false))
        );
        let array = Node {
            site_: ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: AllocatorKind::None,
                borrow_: BorrowPlan::Owned,
            },
            wire_: Wire::Array {
                len: 3usize,
                elem: Box::new(owned_elem_(
                    leaf_wire_(LeafKind::U8),
                    ElemPosition::ArrayElem,
                )),
            },
        };
        assert_eq!(array.array_leaf_parts_(), Some((LeafKind::U8, 3usize)));
        assert_eq!(array.array_parts_().map(|(len, _)| len), Some(3usize));
        let map = Node {
            site_: ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: AllocatorKind::None,
                borrow_: BorrowPlan::Owned,
            },
            wire_: Wire::Map {
                container: MapContainerKind::BTreeMap,
                key: Box::new(map_key_node_(Wire::Leaf(LeafKind::String))),
                value: Box::new(owned_elem_(
                    leaf_wire_(LeafKind::U64),
                    ElemPosition::MapValue,
                )),
                hasher: None,
            },
        };
        assert_eq!(
            map.map_leaf_parts_().map(|(container, key, value)| (
                container,
                key.leaf_kind_(),
                value
            )),
            Some((
                MapContainerKind::BTreeMap,
                Some(LeafKind::String),
                LeafKind::U64,
            ))
        );
        let wrapper = Node {
            site_: ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: AllocatorKind::None,
                borrow_: BorrowPlan::Owned,
            },
            wire_: Wire::Wrapper {
                container: WrapperKind::Box,
                inner: Box::new(owned_elem_(
                    leaf_wire_(LeafKind::String),
                    ElemPosition::WrapperInner,
                )),
            },
        };
        assert_eq!(
            wrapper.wrapper_leaf_parts_(),
            Some((WrapperKind::Box, LeafKind::String))
        );
        let owned = Node {
            site_: ElemSite {
                position_: ElemPosition::Field,
                optional_: false,
                alloc_: param_alloc_(),
                borrow_: BorrowPlan::Owned,
            },
            wire_: Wire::OwnedSlice {
                container: OwnedSliceContainer::Box,
                elem: Box::new(owned_elem_(leaf_wire_(LeafKind::U8), ElemPosition::SeqElem)),
            },
        };
        assert_eq!(
            owned.owned_slice_leaf_parts_(),
            Some((OwnedSliceContainer::Box, LeafKind::Bytes))
        );
        assert_eq!(owned.owned_slice_user_parts_(), None);
        let user = owned_elem_(Wire::User, ElemPosition::Field);
        assert!(user.is_user_());
        assert_eq!(user.leaf_kind_(), None);
        assert!(user.seq_parts_().is_none());
    }
}
