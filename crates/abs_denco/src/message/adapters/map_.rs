//! `adapters::BTreeMap<K, V>` 自由 map 适配器。
//!
//! # 目标类型与 key 策略
//!
//! - 适配器是 newtype `abs_denco::adapters::BTreeMap<K, V>`（避免与内置容器
//!   `TrEncode` / `TrDecode` impl 的 coherence 冲突）；用户写法
//!   `#[denco(as = BTreeMap<_, Vec<DisplayFromStr>>)]`，其中 `_` 解析为 [`Same`]。
//! - 目标类型是默认 allocator 的 `alloc::collections::BTreeMap<K, V>`。
//! - **key 适配器目前仅支持 `Same`**（即 `_`），且要求 `K: TrMapKey<Alloc = Global>`
//!   （内置整数族 / `String` 的 `TrMapKey` 由 `message::map_key_` 模块提供；
//!   `str_alloc` 下的 `abs_str::String<A>` 仅在 `A = Global` 时满足该约束；derive
//!   生成的叶子形状 enum key 也可用）。key 只占一个叶子 token，解码时当场解完。
//! - value 用适配器 `VA`（`VA: AdapterDecode<Global, V>`，在 Global 子上下文里
//!   解码；编码用 `VA: TrEncode<V>`）。
//! - **allocator 限制**：`BTreeMap<K, V, A>` / `BTreeSet<T, A>` 的 allocator 参数
//!   依赖 nightly `allocator_ext` + `btreemap_alloc`（当前 crate 未启用，stable
//!   门禁要求保持关闭），因此本适配器只支持默认 `Global` 容器：
//!   `TrDecode::Alloc = Global`；`AdapterDecode<Outer, ..>` 对任意父 allocator 都
//!   投影 `DecodeCtx<Global, DefaultProvider>` 并继承父动态预算。
//!
//! # wire 动作
//!
//! - 编码：`WriteMapBegin { count }` → 每个 entry：
//!   - key 为单个 concrete kind（`K::KINDS == from_kind(kind)`）时发
//!     [`EncodeAction::WriteEntryBegin`]，否则发
//!     [`EncodeAction::WriteEntryBeginOneOf`]（JSON 对多候选 key 会报
//!     `UnsupportedMapKey`，MP 按 concrete kind 写出）；
//!   - value 子 generator 的动作；
//!   - `WriteEntryEnd`；最后 `WriteMapEnd`。
//! - 解码：`NeedMapBegin` → `NeedEntryOrEnd { key }` → 收到 key 的 `Value` 事件后
//!   当场用 key 子机解出 `K`，返回 value 子机 `start()` 动作 → value 子机 `Done`
//!   后插入 entry 并回到 `NeedEntryOrEnd`；`MapEnd` 收尾。key 形状：`K::KINDS`
//!   只有单个 concrete kind（内置 `String` / 整数 key）时发 `ElemKind::Value(kind)`
//!   （JSON 对象 key 只接受 `Value(kind)`）；多候选（如叶子形状 enum key）时发
//!   `ElemKind::ValueOneOf(K::KINDS)`（MP 支持；JSON 对象 key 恒为字符串，报
//!   `UnsupportedMapKey`）。
//! - 重复 key 沿用 derive map 的行为：`BTreeMap::insert` 覆盖前值（不报
//!   `DuplicateField`）。
//! - `initial_value` 返回 `None`（缺少 map 字段不自动补空 map）。

use alloc::collections::{BTreeMap as AllocBTreeMap, btree_map};
use core::{alloc::Allocator, marker::PhantomData};

use crate::allocator::Global;
use crate::message::{
    AdapterDecode, DecodeAction, DecodeCtx, DefaultProvider, ElemKind, EncodeAck, EncodeAction,
    MessageConfig, TagWidth, TokenEvent, TokenKind, TokenKindMask, TrDecode, TrDecodeCtx, TrEncode,
    TrEncodeCtx, TrMapKey, TrMessageDecoder, TrMessageEncoder, TrMessageError,
};

use super::same_::Same;

/// 以适配器 `VA` 处理 value 的自由 map 适配器（newtype）。
///
/// 泛型参数 `K` 是 key 适配器（目前仅支持 [`Same`]），`VA` 是 value 适配器。
/// 目标类型是默认 allocator 的 `BTreeMap<K, V>`；用户写法
/// `#[denco(as = BTreeMap<_, Vec<DisplayFromStr>>)]`（需
/// `use abs_denco::adapters::BTreeMap;`）。详见模块文档。
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap as StdBTreeMap;
/// use abs_denco::adapters::{BTreeMap as AdapterBTreeMap, DisplayFromStr, Same};
/// use abs_denco::message::{
///     DuplicatePolicy, EncodeAck, EncodeAction, EncodeValue, MessageConfig, OptionRepr,
///     OrderPolicy, TokenKind, TrEncode, TrEncodeCtx, TrMessageEncoder, UnknownPolicy,
/// };
///
/// let config = MessageConfig {
///     order: OrderPolicy::Any,
///     unknown: UnknownPolicy::Error,
///     duplicate: DuplicatePolicy::Error,
///     option_repr: OptionRepr::Absent,
/// };
/// let mut map: StdBTreeMap<String, u16> = StdBTreeMap::new();
/// map.insert("port".into(), 7u16);
/// let mut generator =
///     <AdapterBTreeMap<Same, DisplayFromStr> as TrEncode<StdBTreeMap<String, u16>>>::encoder_with_ctx(
///         &map,
///         config,
///     );
/// assert_eq!(generator.next(), EncodeAction::WriteMapBegin { count: 1 });
/// generator.ack(EncodeAck::MapBegin);
/// assert_eq!(
///     generator.next(),
///     EncodeAction::WriteEntryBegin {
///         kind: TokenKind::String,
///         value: EncodeValue::String("port"),
///     }
/// );
/// generator.ack(EncodeAck::EntryBegin);
/// assert_eq!(
///     generator.next(),
///     EncodeAction::WriteValue {
///         kind: TokenKind::String,
///         value: EncodeValue::OwnedString("7".into()),
///     }
/// );
/// generator.ack(EncodeAck::Value);
/// assert_eq!(generator.next(), EncodeAction::WriteEntryEnd);
/// generator.ack(EncodeAck::EntryEnd);
/// assert_eq!(generator.next(), EncodeAction::WriteMapEnd);
/// generator.ack(EncodeAck::MapEnd);
/// assert_eq!(generator.next(), EncodeAction::Done);
/// ```
pub struct BTreeMap<K, V>(PhantomData<fn() -> (K, V)>);

impl<K, V> Clone for BTreeMap<K, V> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K, V> Copy for BTreeMap<K, V> {}

impl<K, V> Default for BTreeMap<K, V> {
    fn default() -> Self {
        BTreeMap(PhantomData)
    }
}

impl<K, V> core::fmt::Debug for BTreeMap<K, V> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("BTreeMap")
    }
}

/// 自由 map 编码状态机的阶段。
enum MapEncState_<D> {
    /// 尚未发出 `WriteMapBegin`。
    Start,
    /// 选择下一个 entry 或结束。
    Entry,
    /// 已发出 key 动作，等待 `EntryBegin` 的 ack。
    WaitEntryBegin,
    /// 当前 entry 的 value 子机活跃。
    Child(D),
    /// 等待 `WriteEntryEnd` 的 ack。
    EntryEnd,
    /// 等待 `WriteMapEnd` 的 ack。
    End,
    /// 全部完成。
    Done,
}

/// 自由 map 编码器：逐 entry 写 key 与 value 子机动作。
struct MapEncoder_<'v, K, V, VA, F, D>
where
    K: TrMapKey + Ord + 'v,
    V: 'v,
    F: Fn(&'v V, MessageConfig) -> D,
    D: TrMessageEncoder<'v, Value = V>,
{
    map_: &'v AllocBTreeMap<K, V>,
    config_: MessageConfig,
    factory_: F,
    iter_: Option<btree_map::Iter<'v, K, V>>,
    pending_: Option<(&'v K, &'v V)>,
    state_: MapEncState_<D>,
    marker_: PhantomData<fn() -> VA>,
}

impl<'v, K, V, VA, F, D> MapEncoder_<'v, K, V, VA, F, D>
where
    K: TrMapKey + Ord + 'v,
    V: 'v,
    F: Fn(&'v V, MessageConfig) -> D,
    D: TrMessageEncoder<'v, Value = V>,
{
    fn new_(map_: &'v AllocBTreeMap<K, V>, config_: MessageConfig, factory_: F) -> Self {
        MapEncoder_ {
            map_,
            config_,
            factory_,
            iter_: None,
            pending_: None,
            state_: MapEncState_::Start,
            marker_: PhantomData,
        }
    }
}

impl<'v, K, V, VA, F, D> TrMessageEncoder<'v> for MapEncoder_<'v, K, V, VA, F, D>
where
    K: TrMapKey + Ord + 'v,
    V: 'v,
    F: Fn(&'v V, MessageConfig) -> D,
    D: TrMessageEncoder<'v, Value = V>,
{
    type Value = AllocBTreeMap<K, V>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        loop {
            match &mut self.state_ {
                MapEncState_::Start => {
                    self.state_ = MapEncState_::Entry;
                    return EncodeAction::WriteMapBegin {
                        count: self.map_.len(),
                    };
                }
                MapEncState_::Entry => {
                    if self.pending_.is_none() {
                        if self.iter_.is_none() {
                            self.iter_ = Some(self.map_.iter());
                        }
                        self.pending_ = self.iter_.as_mut().and_then(|iter| iter.next());
                    }
                    match self.pending_ {
                        Some((key, _)) => {
                            let (kind, value) = K::key_ref(key);
                            let action = if <K as TrMapKey>::KINDS == TokenKindMask::from_kind(kind)
                            {
                                EncodeAction::WriteEntryBegin { kind, value }
                            } else {
                                EncodeAction::WriteEntryBeginOneOf {
                                    keys: <K as TrMapKey>::KINDS,
                                    kind,
                                    value,
                                }
                            };
                            self.state_ = MapEncState_::WaitEntryBegin;
                            return action;
                        }
                        None => self.state_ = MapEncState_::End,
                    }
                }
                MapEncState_::WaitEntryBegin => {
                    // 正常协议下 `ack(EntryBegin)` 立即推进到 `Child`；重复 `next`
                    // 不应发生，防御性返回 `Done`。
                    return EncodeAction::Done;
                }
                MapEncState_::Child(_) => {
                    let action = match &mut self.state_ {
                        MapEncState_::Child(child) => child.next(),
                        _ => return EncodeAction::Done,
                    };
                    if !matches!(action, EncodeAction::Done) {
                        return action;
                    }
                    self.state_ = MapEncState_::EntryEnd;
                }
                MapEncState_::EntryEnd => return EncodeAction::WriteEntryEnd,
                MapEncState_::End => return EncodeAction::WriteMapEnd,
                MapEncState_::Done => return EncodeAction::Done,
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        if matches!(self.state_, MapEncState_::WaitEntryBegin) {
            if ack == EncodeAck::EntryBegin
                && let Some((_, value)) = self.pending_.take()
            {
                let child = (self.factory_)(value, self.config_);
                self.state_ = MapEncState_::Child(child);
            }
            return;
        }
        match &mut self.state_ {
            MapEncState_::Child(child) => child.ack(ack),
            _ => {
                if matches!(self.state_, MapEncState_::EntryEnd) && ack == EncodeAck::EntryEnd {
                    self.state_ = MapEncState_::Entry;
                } else if matches!(self.state_, MapEncState_::End) && ack == EncodeAck::MapEnd {
                    self.state_ = MapEncState_::Done;
                }
            }
        }
    }
}

impl<K, V, VA> TrEncode<AllocBTreeMap<K, V>> for BTreeMap<Same, VA>
where
    K: TrMapKey + Ord,
    VA: TrEncode<V>,
{
    fn encoder_with_ctx<'v, C>(
        value: &'v AllocBTreeMap<K, V>,
        ctx: C,
    ) -> impl TrMessageEncoder<'v, Value = AllocBTreeMap<K, V>>
    where
        C: TrEncodeCtx,
        AllocBTreeMap<K, V>: 'v,
    {
        let config = ctx.message_config();
        let factory = |value: &'v V, config: MessageConfig| {
            <VA as TrEncode<V>>::encoder_with_ctx(value, config)
        };
        MapEncoder_::<K, V, VA, _, _>::new_(value, config, factory)
    }
}

/// 自由 map 解码状态机：key 子机当场解完，value 子机逐步推进。
struct MapDecoder_<K, V, FK, DK, FV, DV>
where
    K: TrMapKey + Ord,
    FK: Fn() -> DK,
    DK: TrMessageDecoder<Output = K>,
    FV: Fn() -> DV,
    DV: TrMessageDecoder<Output = V>,
{
    key_factory_: FK,
    value_factory_: FV,
    key_child_: Option<DK>,
    value_child_: Option<DV>,
    key_: Option<K>,
    map_: Option<AllocBTreeMap<K, V>>,
    got_: Option<AllocBTreeMap<K, V>>,
}

impl<K, V, FK, DK, FV, DV> MapDecoder_<K, V, FK, DK, FV, DV>
where
    K: TrMapKey + Ord,
    FK: Fn() -> DK,
    DK: TrMessageDecoder<Output = K>,
    FV: Fn() -> DV,
    DV: TrMessageDecoder<Output = V>,
{
    fn new_(key_factory_: FK, value_factory_: FV) -> Self {
        MapDecoder_ {
            key_factory_,
            value_factory_,
            key_child_: None,
            value_child_: None,
            key_: None,
            map_: None,
            got_: None,
        }
    }

    /// entry 位置请求：接受 `K::KINDS` 内任一 concrete key kind 或 map 结束。
    ///
    /// 单候选 kind 必须发 `ElemKind::Value(kind)`：JSON 对象 key 只接受该形状
    /// （`ValueOneOf` 会被 JSON token 层报 `UnsupportedMapKey`）；多候选才发
    /// `ElemKind::ValueOneOf`。
    fn entry_or_end_() -> DecodeAction {
        let key = match single_kind_of_(<K as TrMapKey>::KINDS) {
            Some(kind_) => ElemKind::Value(kind_),
            None => ElemKind::ValueOneOf(<K as TrMapKey>::KINDS),
        };
        DecodeAction::NeedEntryOrEnd { key }
    }
}

/// 把只含单个 concrete kind 的掩码还原为 `TokenKind`；多候选 / 空掩码返回 `None`。
fn single_kind_of_(mask_: TokenKindMask) -> Option<TokenKind> {
    const ALL_KINDS_: [TokenKind; 17] = [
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
        TokenKind::Bool,
        TokenKind::Char,
        TokenKind::Unit,
        TokenKind::String,
        TokenKind::Bytes,
    ];
    ALL_KINDS_
        .into_iter()
        .find(|kind_| TokenKindMask::from_kind(*kind_) == mask_)
}

impl<K, V, FK, DK, FV, DV> TrMessageDecoder for MapDecoder_<K, V, FK, DK, FV, DV>
where
    K: TrMapKey + Ord,
    FK: Fn() -> DK,
    DK: TrMessageDecoder<Output = K>,
    FV: Fn() -> DV,
    DV: TrMessageDecoder<Output = V>,
{
    type Output = AllocBTreeMap<K, V>;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        if self.got_.is_some() {
            return DecodeAction::Done;
        }
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.got_.is_some() {
            return Err(TrMessageError::UnexpectedToken);
        }
        if self.map_.is_none() {
            let TokenEvent::MapBegin { .. } = event else {
                return Err(TrMessageError::UnexpectedToken);
            };
            self.map_ = Some(AllocBTreeMap::new());
            return Ok(Self::entry_or_end_());
        }
        if self.value_child_.is_none() {
            if matches!(event, TokenEvent::MapEnd) {
                if self.key_.is_some() {
                    return Err(TrMessageError::UnexpectedToken);
                }
                let map = self.map_.take().ok_or(TrMessageError::UnexpectedToken)?;
                self.got_ = Some(map);
                return Ok(DecodeAction::Done);
            }
            let TokenEvent::Value { .. } = event else {
                return Err(TrMessageError::UnexpectedToken);
            };
            // key 只占一个叶子 token：构造 key 子机并当场解完。
            let key_child = (self.key_factory_)();
            self.key_child_ = Some(key_child);
            let action = match self.key_child_.as_mut() {
                Some(child) => child.on_event(event)?,
                None => return Err(TrMessageError::UnexpectedToken),
            };
            if !matches!(action, DecodeAction::Done) {
                return Err(TrMessageError::UnexpectedToken);
            }
            let key_child = self
                .key_child_
                .take()
                .ok_or(TrMessageError::UnexpectedToken)?;
            let key = key_child
                .finish()
                .map_err(|_| TrMessageError::UnexpectedToken)?;
            self.key_ = Some(key);
            let value_child = (self.value_factory_)();
            let action = value_child.start();
            self.value_child_ = Some(value_child);
            return Ok(action);
        }
        let action = match self.value_child_.as_mut() {
            Some(child) => child.on_event(event)?,
            None => return Err(TrMessageError::UnexpectedToken),
        };
        if !matches!(action, DecodeAction::Done) {
            return Ok(action);
        }
        let value_child = self
            .value_child_
            .take()
            .ok_or(TrMessageError::UnexpectedToken)?;
        let value = value_child
            .finish()
            .map_err(|_| TrMessageError::UnexpectedToken)?;
        let key = self.key_.take().ok_or(TrMessageError::UnexpectedToken)?;
        let map = self.map_.as_mut().ok_or(TrMessageError::UnexpectedToken)?;
        // 重复 key 覆盖前值（与 derive map 的 `insert` 语义一致）。
        map.insert(key, value);
        Ok(Self::entry_or_end_())
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

impl<K, V, VA> TrDecode<AllocBTreeMap<K, V>> for BTreeMap<Same, VA>
where
    K: TrMapKey<Alloc = Global> + Ord,
    VA: AdapterDecode<Global, V>,
{
    type Alloc = Global;

    fn decoder_with_ctx<C>(ctx: C) -> impl TrMessageDecoder<Output = AllocBTreeMap<K, V>>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        let key_parent = ctx.clone();
        let key_factory = move || <K as TrDecode<K>>::decoder_with_ctx(key_parent.clone());
        let value_parent = ctx;
        let value_factory = move || {
            let child_ctx = <VA as AdapterDecode<Global, V>>::decode_ctx(&value_parent);
            <VA as TrDecode<V>>::decoder_with_ctx(child_ctx)
        };
        MapDecoder_::<K, V, _, _, _, _>::new_(key_factory, value_factory)
    }
}

impl<Outer: Allocator, K, V, VA> AdapterDecode<Outer, AllocBTreeMap<K, V>> for BTreeMap<Same, VA>
where
    K: TrMapKey<Alloc = Global> + Ord,
    VA: AdapterDecode<Global, V>,
{
    type Ctx<C: TrDecodeCtx<Alloc = Outer>> = DecodeCtx<Global, DefaultProvider>;

    fn decode_ctx<C: TrDecodeCtx<Alloc = Outer>>(parent: &C) -> Self::Ctx<C> {
        // 继承父上下文的动态/回溯预算。
        DecodeCtx::default_alloc(parent.message_config())
            .with_dynamic_budget(parent.dynamic_budget())
    }
}
