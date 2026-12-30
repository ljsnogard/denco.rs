//! v0.3 静态适配器集成测试：动作序列、事件驱动、owned 动作重放、`initial_value`
//! 与自定义 allocator。
//!
//! 测试不依赖任何 format crate：下方 `Driver_` 是一个极简 token 层，按解码器返回
//! 的 [`DecodeAction`] 从 `TestVal` 值树合成 `TokenEvent`；`actions_to_tree_` 把
//! 编码动作序列还原成 `TestVal` 树，用于「编码 → 动作树 → 解码」往返验证。真实
//! 格式的 1 字节窗口驱动由 `json_denco` / `mp_denco` 与 `denco_derive` 的集成测试
//! 覆盖。

use std::alloc::{AllocError, Allocator, Global, Layout};
use std::collections::BTreeMap as StdBTreeMap;
use std::ptr::NonNull;

use abs_denco::adapters::{
    BTreeMap as AdapterBTreeMap, BTreeSet, Base64, Base64Url, Check, DisplayFromStr, FromInto, Hex,
    Same, TryFromInto, Validate, Vec as AdapterVec,
};
use abs_denco::allocator::Vec as AllocVec;
use abs_denco::message::{
    AdapterDecode, AllocProvider, DecodeAction, DecodeCtx, DuplicatePolicy, DynamicBudget,
    ElemKind, EncodeAck, EncodeAction, EncodeValue, MessageConfig, OptionRepr, OrderPolicy,
    TagWidth, TokenEvent, TokenKind, TokenKindMask, TrDecode, TrDecodeCtx, TrEncode, TrEncodeCtx,
    TrMapKey, TrMessageDecoder, TrMessageEncoder, TrMessageError, TrMessageErrorKind,
    UnknownPolicy, ValueRef,
};

// ============================================================================
// 测试基础设施
// ============================================================================

/// 测试用消息配置（Any / Error / Error / Absent）。
fn config_() -> MessageConfig {
    MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Absent,
    }
}

/// 测试用自定义 allocator：全部委托 `Global`，用于验证 allocator 投影与输出容器。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TestAlloc;

// SAFETY: 所有分配与释放都直接委托给 `Global`，不维护额外状态或指针来源。
unsafe impl Allocator for TestAlloc {
    fn allocate(&self, layout_: Layout) -> Result<NonNull<[u8]>, AllocError> {
        Global.allocate(layout_)
    }

    unsafe fn deallocate(&self, ptr_: NonNull<u8>, layout_: Layout) {
        // SAFETY: 本 allocator 只委托 `Global` 分配，调用方按同一 layout 归还。
        unsafe { Global.deallocate(ptr_, layout_) }
    }
}

/// 测试用中立值树：覆盖适配器测试涉及的叶子与容器。
#[derive(Clone, Debug, PartialEq)]
enum TestVal {
    Null,
    Str(String),
    U8(u8),
    U16(u16),
    U32(u32),
    Seq(Vec<TestVal>),
    Map(Vec<(TestVal, TestVal)>),
}

impl TestVal {
    /// 返回该节点的 concrete 叶子 kind；容器节点返回 `None`。
    fn kind_(&self) -> Option<TokenKind> {
        match self {
            TestVal::Null => Some(TokenKind::Unit),
            TestVal::Str(_) => Some(TokenKind::String),
            TestVal::U8(_) => Some(TokenKind::U8),
            TestVal::U16(_) => Some(TokenKind::U16),
            TestVal::U32(_) => Some(TokenKind::U32),
            TestVal::Seq(_) | TestVal::Map(_) => None,
        }
    }

    /// 把叶子节点借出为 `ValueRef`（容器节点不会被调用）。
    fn value_ref_(&self) -> ValueRef<'_> {
        match self {
            TestVal::Null => ValueRef::Null,
            TestVal::Str(text_) => ValueRef::String(text_.as_str()),
            TestVal::U8(value_) => ValueRef::U8(*value_),
            TestVal::U16(value_) => ValueRef::U16(*value_),
            TestVal::U32(value_) => ValueRef::U32(*value_),
            TestVal::Seq(_) | TestVal::Map(_) => ValueRef::Null,
        }
    }
}

/// 把编码动作里的 `EncodeValue` 转成测试值树节点（只覆盖测试用到的种类）。
fn encode_value_to_val_(value_: &EncodeValue<'_>) -> TestVal {
    match value_ {
        EncodeValue::String(text_) => TestVal::Str(String::from(*text_)),
        EncodeValue::OwnedString(text_) => TestVal::Str(text_.clone()),
        EncodeValue::U8(value_) => TestVal::U8(*value_),
        EncodeValue::U16(value_) => TestVal::U16(*value_),
        EncodeValue::U32(value_) => TestVal::U32(*value_),
        EncodeValue::Null => TestVal::Null,
        other => panic!("测试值树不支持 EncodeValue：{other:?}"),
    }
}

/// 编码动作 → 对应 `EncodeAck`（`Done` / `Fail` 没有 ack）。
fn ack_for_(action_: &EncodeAction<'_>) -> Option<EncodeAck> {
    match action_ {
        EncodeAction::WriteSeqBegin { .. } => Some(EncodeAck::SeqBegin),
        EncodeAction::WriteSeqEnd => Some(EncodeAck::SeqEnd),
        EncodeAction::WriteMapBegin { .. } => Some(EncodeAck::MapBegin),
        EncodeAction::WriteMapEnd => Some(EncodeAck::MapEnd),
        EncodeAction::WriteEntryBegin { .. } | EncodeAction::WriteEntryBeginOneOf { .. } => {
            Some(EncodeAck::EntryBegin)
        }
        EncodeAction::WriteEntryEnd => Some(EncodeAck::EntryEnd),
        EncodeAction::WriteValue { .. } => Some(EncodeAck::Value),
        _ => None,
    }
}

/// 驱动编码 generator 到 `Done`，返回全部 owned 动作；`Fail` 转成 `Err`。
fn drive_encode_<'v, G>(mut generator_: G) -> Result<Vec<EncodeAction<'static>>, TrMessageError>
where
    G: TrMessageEncoder<'v>,
{
    let mut actions_ = Vec::new();
    let mut steps_ = 0usize;
    loop {
        steps_ += 1usize;
        assert!(steps_ < 4096usize, "编码器步数超限（可能死循环）");
        let action_ = generator_.next();
        match &action_ {
            EncodeAction::Done => return Ok(actions_),
            EncodeAction::Fail(error_) => return Err(*error_),
            _ => {}
        }
        let ack_ = ack_for_(&action_).expect("非 Done/Fail 动作必须有 ack");
        actions_.push(action_.into_owned());
        generator_.ack(ack_);
    }
}

/// 用适配器 `A` 编码 `value_` 并驱动到完成，返回 owned 动作序列。
fn encode_actions_<'v, T: ?Sized + 'v, A>(value_: &'v T) -> Vec<EncodeAction<'static>>
where
    A: TrEncode<T>,
{
    let config = config_();
    drive_encode_(<A as TrEncode<T>>::encoder_with_ctx(value_, config)).expect("编码应成功")
}

/// 编码 `value_` 并允许转换失败（用于 `TryFromInto` 的 `EncodeAction::Fail` 测试）。
fn try_encode_actions_<'v, T: ?Sized + 'v, A>(
    value_: &'v T,
) -> Result<Vec<EncodeAction<'static>>, TrMessageError>
where
    A: TrEncode<T>,
{
    let config = config_();
    drive_encode_(<A as TrEncode<T>>::encoder_with_ctx(value_, config))
}

/// 编码动作构造帧：把动作序列还原成 `TestVal` 树。
enum BuildFrame_ {
    Seq_(Vec<TestVal>),
    Map_(Vec<(TestVal, TestVal)>, Option<TestVal>),
}

/// 把已完成的值挂到最近的容器帧或根上。
fn push_built_value_(stack_: &mut [BuildFrame_], root_: &mut Option<TestVal>, value_: TestVal) {
    match stack_.last_mut() {
        Some(BuildFrame_::Seq_(items_)) => items_.push(value_),
        Some(BuildFrame_::Map_(entries_, pending_key_)) => {
            let key_ = pending_key_
                .take()
                .expect("map entry 的 value 之前必须先写出 key");
            entries_.push((key_, value_));
        }
        None => {
            assert!(root_.is_none(), "编码动作产生了多个根值");
            *root_ = Some(value_);
        }
    }
}

/// 把编码动作序列还原成 `TestVal` 树（用于「编码 → 解码」往返）。
fn actions_to_tree_(actions_: &[EncodeAction<'static>]) -> TestVal {
    let mut stack_: Vec<BuildFrame_> = Vec::new();
    let mut root_: Option<TestVal> = None;
    for action_ in actions_ {
        match action_ {
            EncodeAction::WriteSeqBegin { count } => {
                stack_.push(BuildFrame_::Seq_(Vec::with_capacity(*count)));
            }
            EncodeAction::WriteSeqEnd => {
                let Some(BuildFrame_::Seq_(items_)) = stack_.pop() else {
                    panic!("WriteSeqEnd 没有匹配的 WriteSeqBegin");
                };
                push_built_value_(&mut stack_, &mut root_, TestVal::Seq(items_));
            }
            EncodeAction::WriteMapBegin { count } => {
                stack_.push(BuildFrame_::Map_(Vec::with_capacity(*count), None));
            }
            EncodeAction::WriteMapEnd => {
                let Some(BuildFrame_::Map_(entries_, pending_key_)) = stack_.pop() else {
                    panic!("WriteMapEnd 没有匹配的 WriteMapBegin");
                };
                assert!(pending_key_.is_none(), "WriteMapEnd 前缺少 entry value");
                push_built_value_(&mut stack_, &mut root_, TestVal::Map(entries_));
            }
            EncodeAction::WriteEntryBegin { value, .. }
            | EncodeAction::WriteEntryBeginOneOf { value, .. } => {
                let key_ = encode_value_to_val_(value);
                match stack_.last_mut() {
                    Some(BuildFrame_::Map_(_, pending_key_)) => *pending_key_ = Some(key_),
                    _ => panic!("WriteEntryBegin 不在 map entry 位置"),
                }
            }
            EncodeAction::WriteEntryEnd => {}
            EncodeAction::WriteValue { value, .. } => {
                push_built_value_(&mut stack_, &mut root_, encode_value_to_val_(value));
            }
            other => panic!("测试驱动不支持编码动作：{other:?}"),
        }
    }
    assert!(stack_.is_empty(), "编码动作结束时仍有未闭合容器");
    root_.expect("编码动作应产出值")
}

/// 解码帧：序列或自由 map 的游标。
enum Frame_<'a> {
    Seq_ {
        items_: &'a [TestVal],
        next_: usize,
    },
    Map_ {
        entries_: &'a [(TestVal, TestVal)],
        next_: usize,
        value_pending_: bool,
    },
}

/// 极简 token 层：按 `DecodeAction` 从 `TestVal` 树合成 `TokenEvent`。
struct Driver_<'a> {
    root_: &'a TestVal,
    root_used_: bool,
    stack_: Vec<Frame_<'a>>,
}

impl<'a> Driver_<'a> {
    fn new_(root_: &'a TestVal) -> Self {
        Driver_ {
            root_,
            root_used_: false,
            stack_: Vec::new(),
        }
    }

    /// 取当前位置的下一个节点（map value 位置仅在 key 已发出后有效）。
    fn take_node_(&mut self) -> Result<&'a TestVal, TrMessageError> {
        if let Some(frame_) = self.stack_.last_mut() {
            return match frame_ {
                Frame_::Seq_ { items_, next_ } => {
                    let items_: &'a [TestVal] = items_;
                    let node_ = items_.get(*next_).ok_or(TrMessageError::UnexpectedToken)?;
                    *next_ += 1usize;
                    Ok(node_)
                }
                Frame_::Map_ {
                    entries_,
                    next_,
                    value_pending_,
                } => {
                    if !*value_pending_ {
                        return Err(TrMessageError::UnexpectedToken);
                    }
                    let entries_: &'a [(TestVal, TestVal)] = entries_;
                    let node_ = entries_
                        .get(*next_)
                        .map(|(_, value_)| value_)
                        .ok_or(TrMessageError::UnexpectedToken)?;
                    *next_ += 1usize;
                    *value_pending_ = false;
                    Ok(node_)
                }
            };
        }
        if self.root_used_ {
            return Err(TrMessageError::UnexpectedToken);
        }
        self.root_used_ = true;
        Ok(self.root_)
    }

    /// 把一个解码动作转换成事件；容器开始动作会压入对应帧。
    fn respond_(&mut self, action_: DecodeAction) -> Result<TokenEvent<'a>, TrMessageError> {
        match action_ {
            DecodeAction::NeedValue { kind } => {
                let node_ = self.take_node_()?;
                if matches!(node_, TestVal::Null) {
                    return Ok(TokenEvent::Value {
                        kind,
                        value: ValueRef::Null,
                    });
                }
                let actual_ = node_.kind_().ok_or(TrMessageError::UnexpectedToken)?;
                Ok(TokenEvent::Value {
                    kind: actual_,
                    value: node_.value_ref_(),
                })
            }
            DecodeAction::NeedValueOneOf { kinds } => {
                let node_ = self.take_node_()?;
                if matches!(node_, TestVal::Null) {
                    if !kinds.contains(TokenKind::Unit) {
                        return Err(TrMessageError::UnexpectedToken);
                    }
                    return Ok(TokenEvent::Value {
                        kind: TokenKind::Unit,
                        value: ValueRef::Null,
                    });
                }
                let actual_ = node_.kind_().ok_or(TrMessageError::UnexpectedToken)?;
                if !kinds.contains(actual_) {
                    return Err(TrMessageError::UnexpectedToken);
                }
                Ok(TokenEvent::Value {
                    kind: actual_,
                    value: node_.value_ref_(),
                })
            }
            DecodeAction::NeedSeqBegin | DecodeAction::NeedSeqBeginOrNull => {
                let node_ = self.take_node_()?;
                if matches!(action_, DecodeAction::NeedSeqBeginOrNull)
                    && matches!(node_, TestVal::Null)
                {
                    return Ok(TokenEvent::Null);
                }
                let TestVal::Seq(items_) = node_ else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                self.stack_.push(Frame_::Seq_ {
                    items_: items_.as_slice(),
                    next_: 0usize,
                });
                Ok(TokenEvent::SeqBegin {
                    count: Some(items_.len()),
                })
            }
            DecodeAction::NeedMapBegin | DecodeAction::NeedMapBeginOrNull => {
                let node_ = self.take_node_()?;
                if matches!(action_, DecodeAction::NeedMapBeginOrNull)
                    && matches!(node_, TestVal::Null)
                {
                    return Ok(TokenEvent::Null);
                }
                let TestVal::Map(entries_) = node_ else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                self.stack_.push(Frame_::Map_ {
                    entries_: entries_.as_slice(),
                    next_: 0usize,
                    value_pending_: false,
                });
                Ok(TokenEvent::MapBegin {
                    count: Some(entries_.len()),
                })
            }
            DecodeAction::NeedElemOrEnd { elem, allow_null } => {
                let (items_, next_) = match self.stack_.last() {
                    Some(Frame_::Seq_ { items_, next_ }) => (*items_, *next_),
                    _ => return Err(TrMessageError::UnexpectedToken),
                };
                if next_ >= items_.len() {
                    self.stack_.pop();
                    return Ok(TokenEvent::SeqEnd);
                }
                if let Some(Frame_::Seq_ { next_, .. }) = self.stack_.last_mut() {
                    *next_ += 1usize;
                }
                let node_ = &items_[next_];
                if allow_null && matches!(node_, TestVal::Null) {
                    return match elem {
                        ElemKind::Value(kind) => Ok(TokenEvent::Value {
                            kind,
                            value: ValueRef::Null,
                        }),
                        ElemKind::ValueOneOf(_) => Ok(TokenEvent::Value {
                            kind: TokenKind::Unit,
                            value: ValueRef::Null,
                        }),
                        ElemKind::Struct { .. }
                        | ElemKind::Seq
                        | ElemKind::Map
                        | ElemKind::Enum => Ok(TokenEvent::Null),
                    };
                }
                match elem {
                    ElemKind::Value(kind) => {
                        let actual_ = node_.kind_().ok_or(TrMessageError::UnexpectedToken)?;
                        if actual_ != kind {
                            return Err(TrMessageError::WrongType);
                        }
                        Ok(TokenEvent::Value {
                            kind: actual_,
                            value: node_.value_ref_(),
                        })
                    }
                    ElemKind::ValueOneOf(kinds) => {
                        let actual_ = node_.kind_().ok_or(TrMessageError::UnexpectedToken)?;
                        if !kinds.contains(actual_) {
                            return Err(TrMessageError::UnexpectedToken);
                        }
                        Ok(TokenEvent::Value {
                            kind: actual_,
                            value: node_.value_ref_(),
                        })
                    }
                    ElemKind::Seq => {
                        let TestVal::Seq(items_) = node_ else {
                            return Err(TrMessageError::UnexpectedToken);
                        };
                        self.stack_.push(Frame_::Seq_ {
                            items_: items_.as_slice(),
                            next_: 0usize,
                        });
                        Ok(TokenEvent::SeqBegin {
                            count: Some(items_.len()),
                        })
                    }
                    ElemKind::Map => {
                        let TestVal::Map(entries_) = node_ else {
                            return Err(TrMessageError::UnexpectedToken);
                        };
                        self.stack_.push(Frame_::Map_ {
                            entries_: entries_.as_slice(),
                            next_: 0usize,
                            value_pending_: false,
                        });
                        Ok(TokenEvent::MapBegin {
                            count: Some(entries_.len()),
                        })
                    }
                    ElemKind::Struct { .. } | ElemKind::Enum => {
                        Err(TrMessageError::UnexpectedToken)
                    }
                }
            }
            DecodeAction::NeedEntryOrEnd { key } => {
                let (entries_, next_) = match self.stack_.last() {
                    Some(Frame_::Map_ {
                        entries_, next_, ..
                    }) => (*entries_, *next_),
                    _ => return Err(TrMessageError::UnexpectedToken),
                };
                if next_ >= entries_.len() {
                    self.stack_.pop();
                    return Ok(TokenEvent::MapEnd);
                }
                if let Some(Frame_::Map_ { value_pending_, .. }) = self.stack_.last_mut() {
                    *value_pending_ = true;
                }
                let key_node_ = &entries_[next_].0;
                let actual_ = key_node_.kind_().ok_or(TrMessageError::UnexpectedToken)?;
                match key {
                    ElemKind::Value(kind) => {
                        if actual_ != kind {
                            return Err(TrMessageError::UnexpectedToken);
                        }
                    }
                    ElemKind::ValueOneOf(kinds) => {
                        if !kinds.contains(actual_) {
                            return Err(TrMessageError::UnexpectedToken);
                        }
                    }
                    _ => return Err(TrMessageError::UnexpectedToken),
                }
                Ok(TokenEvent::Value {
                    kind: actual_,
                    value: key_node_.value_ref_(),
                })
            }
            DecodeAction::NeedSeqEnd => {
                let (items_, next_) = match self.stack_.last() {
                    Some(Frame_::Seq_ { items_, next_ }) => (*items_, *next_),
                    _ => return Err(TrMessageError::UnexpectedToken),
                };
                if next_ < items_.len() {
                    // 固定长度容器已收满元素但还有多余元素。
                    return Err(TrMessageError::CountMismatch);
                }
                self.stack_.pop();
                Ok(TokenEvent::SeqEnd)
            }
            other => panic!("测试驱动不支持解码动作：{other:?}"),
        }
    }
}

/// 用极简 token 层驱动解码器完成解码。
fn drive_decode_<T, D>(mut decoder_: D, tree_: &TestVal) -> Result<T, TrMessageError>
where
    D: TrMessageDecoder<Output = T>,
{
    let mut driver_ = Driver_::new_(tree_);
    let mut action_ = decoder_.start();
    let mut steps_ = 0usize;
    loop {
        steps_ += 1usize;
        assert!(steps_ < 4096usize, "解码器步数超限（可能死循环）");
        if matches!(action_, DecodeAction::Done) {
            return decoder_
                .finish()
                .map_err(|_| TrMessageError::UnexpectedToken);
        }
        let event_ = driver_.respond_(action_)?;
        let next_ = decoder_.on_event(event_)?;
        action_ = next_;
    }
}

/// 在默认 `Global` 上下文下用适配器 `A` 解码值树。
fn decode_global_<T, A>(tree_: &TestVal) -> Result<T, TrMessageError>
where
    A: TrDecode<T, Alloc = Global>,
{
    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    drive_decode_(<A as TrDecode<T>>::decoder_with_ctx(ctx_), tree_)
}

/// 在自定义 `TestAlloc` 上下文下用适配器 `A` 解码值树。
fn decode_in_<T, A>(tree_: &TestVal) -> Result<T, TrMessageError>
where
    A: TrDecode<T, Alloc = TestAlloc>,
{
    let config = config_();
    let ctx_ = DecodeCtx::<TestAlloc, _>::default_alloc(config);
    drive_decode_(<A as TrDecode<T>>::decoder_with_ctx(ctx_), tree_)
}

/// 在 `Global` 上下文下做「编码 → 动作树 → 解码」往返。
fn roundtrip_global_<'v, T: 'v, A>(value_: &'v T) -> T
where
    A: TrEncode<T> + TrDecode<T, Alloc = Global>,
{
    let actions_ = encode_actions_::<T, A>(value_);
    let tree_ = actions_to_tree_(&actions_);
    decode_global_::<T, A>(&tree_).expect("解码应成功")
}

/// 在自定义 `TestAlloc` 上下文下做「编码 → 动作树 → 解码」往返。
fn roundtrip_in_<'v, T: 'v, A>(value_: &'v T) -> T
where
    A: TrEncode<T> + TrDecode<T, Alloc = TestAlloc>,
{
    let actions_ = encode_actions_::<T, A>(value_);
    let tree_ = actions_to_tree_(&actions_);
    decode_in_::<T, A>(&tree_).expect("解码应成功")
}

// ============================================================================
// 测试用类型：中间表示、校验器与叶子形状 key
// ============================================================================

/// 测试用中间表示：wire 形状为 `U16`，自带 `initial_value = Some(Repr(5))`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Repr(u16);

/// `Repr` 的编码 generator（单个 `WriteValue U16`）。
struct ReprEncoder_ {
    value_: u16,
    done_: bool,
}

impl<'v> TrMessageEncoder<'v> for ReprEncoder_ {
    type Value = Repr;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        if self.done_ {
            EncodeAction::Done
        } else {
            EncodeAction::WriteValue {
                kind: TokenKind::U16,
                value: EncodeValue::U16(self.value_),
            }
        }
    }

    fn ack(&mut self, ack_: EncodeAck) {
        if ack_ == EncodeAck::Value {
            self.done_ = true;
        }
    }
}

impl TrEncode for Repr {
    fn encoder_with_ctx<'v, C>(value_: &'v Self, _ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        ReprEncoder_ {
            value_: value_.0,
            done_: false,
        }
    }
}

/// `Repr` 的解码状态机（等待一个 `U16`）。
struct ReprDecoder_ {
    got_: Option<Repr>,
}

impl TrMessageDecoder for ReprDecoder_ {
    type Output = Repr;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U16,
        }
    }

    fn on_event(&mut self, event_: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event_ {
            TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(value_),
            } => {
                self.got_ = Some(Repr(value_));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value_) => Ok(value_),
            None => Err(self),
        }
    }
}

impl TrDecode for Repr {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        ReprDecoder_ { got_: None }
    }

    fn initial_value<C>(_ctx: &C) -> Option<Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        Some(Repr(5))
    }
}

/// 目标类型 `Port`：与 `Repr` 双向无损转换。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Port(u16);

impl From<Port> for Repr {
    fn from(port_: Port) -> Repr {
        Repr(port_.0)
    }
}

impl From<Repr> for Port {
    fn from(repr_: Repr) -> Port {
        Port(repr_.0)
    }
}

/// 目标类型 `Narrow`：`u8`，`Repr → Narrow` 可能失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Narrow(u8);

impl TryFrom<Narrow> for Repr {
    type Error = ();

    fn try_from(narrow_: Narrow) -> Result<Repr, ()> {
        Ok(Repr(u16::from(narrow_.0)))
    }
}

impl TryFrom<Repr> for Narrow {
    type Error = ();

    fn try_from(repr_: Repr) -> Result<Narrow, ()> {
        u8::try_from(repr_.0).map(Narrow).map_err(|_| ())
    }
}

/// 目标类型 `Tiny`：只接受 ≤3 的值，用来验证 `TryFromInto` 的 `initial_value` 过滤。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tiny(u8);

impl TryFrom<Tiny> for Repr {
    type Error = ();

    fn try_from(tiny_: Tiny) -> Result<Repr, ()> {
        Ok(Repr(u16::from(tiny_.0)))
    }
}

impl TryFrom<Repr> for Tiny {
    type Error = ();

    fn try_from(repr_: Repr) -> Result<Tiny, ()> {
        if repr_.0 <= 3u16 {
            u8::try_from(repr_.0).map(Tiny).map_err(|_| ())
        } else {
            Err(())
        }
    }
}

/// `FromInto<String>` 的测试目标：用字符串作为临时表示。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Label(String);

impl From<Label> for String {
    fn from(label_: Label) -> String {
        label_.0
    }
}

impl From<String> for Label {
    fn from(text_: String) -> Label {
        Label(text_)
    }
}

/// 测试用临时表示：wire 上是两个 `U16` 的序列（验证多动作 owned 缓冲与重放）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pair(u16, u16);

/// `Pair` 的编码 generator（`WriteSeqBegin` + 两个 `U16` + `WriteSeqEnd`）。
struct PairEncoder_<'v> {
    value_: &'v Pair,
    stage_: u8,
}

impl<'v> TrMessageEncoder<'v> for PairEncoder_<'v> {
    type Value = Pair;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        match self.stage_ {
            0 => EncodeAction::WriteSeqBegin { count: 2 },
            1 => EncodeAction::WriteValue {
                kind: TokenKind::U16,
                value: EncodeValue::U16(self.value_.0),
            },
            2 => EncodeAction::WriteValue {
                kind: TokenKind::U16,
                value: EncodeValue::U16(self.value_.1),
            },
            3 => EncodeAction::WriteSeqEnd,
            _ => EncodeAction::Done,
        }
    }

    fn ack(&mut self, ack_: EncodeAck) {
        match (self.stage_, ack_) {
            (0, EncodeAck::SeqBegin)
            | (1, EncodeAck::Value)
            | (2, EncodeAck::Value)
            | (3, EncodeAck::SeqEnd) => self.stage_ += 1,
            _ => {}
        }
    }
}

impl TrEncode for Pair {
    fn encoder_with_ctx<'v, C>(value_: &'v Self, _ctx: C) -> impl TrMessageEncoder<'v, Value = Self>
    where
        C: TrEncodeCtx,
        Self: 'v,
    {
        PairEncoder_ { value_, stage_: 0 }
    }
}

/// `Pair` 的解码状态机。
struct PairDecoder_ {
    stage_: u8,
    first_: Option<u16>,
    got_: Option<Pair>,
}

impl TrMessageDecoder for PairDecoder_ {
    type Output = Pair;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event_: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match self.stage_ {
            0 => match event_ {
                TokenEvent::SeqBegin { count } => {
                    if let Some(count) = count
                        && count != 2usize
                    {
                        return Err(TrMessageError::CountMismatch);
                    }
                    self.stage_ = 1;
                    Ok(DecodeAction::NeedElemOrEnd {
                        elem: ElemKind::Value(TokenKind::U16),
                        allow_null: false,
                    })
                }
                _ => Err(TrMessageError::UnexpectedToken),
            },
            1 => {
                let TokenEvent::Value {
                    kind: TokenKind::U16,
                    value: ValueRef::U16(value_),
                } = event_
                else {
                    return Err(TrMessageError::WrongType);
                };
                self.first_ = Some(value_);
                self.stage_ = 2;
                Ok(DecodeAction::NeedElemOrEnd {
                    elem: ElemKind::Value(TokenKind::U16),
                    allow_null: false,
                })
            }
            2 => {
                let TokenEvent::Value {
                    kind: TokenKind::U16,
                    value: ValueRef::U16(value_),
                } = event_
                else {
                    return Err(TrMessageError::WrongType);
                };
                let Some(first_) = self.first_ else {
                    return Err(TrMessageError::UnexpectedToken);
                };
                self.got_ = Some(Pair(first_, value_));
                self.stage_ = 3;
                Ok(DecodeAction::NeedSeqEnd)
            }
            3 => {
                if matches!(event_, TokenEvent::SeqEnd) {
                    Ok(DecodeAction::Done)
                } else {
                    Err(TrMessageError::UnexpectedToken)
                }
            }
            _ => Err(TrMessageError::UnexpectedToken),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value_) => Ok(value_),
            None => Err(self),
        }
    }
}

impl TrDecode for Pair {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        PairDecoder_ {
            stage_: 0,
            first_: None,
            got_: None,
        }
    }
}

/// `FromInto<Pair>` 的测试目标：用多动作临时表示做转换。
#[derive(Clone, Debug, PartialEq, Eq)]
struct PairBox(Pair);

impl From<PairBox> for Pair {
    fn from(boxed_: PairBox) -> Pair {
        boxed_.0
    }
}

impl From<Pair> for PairBox {
    fn from(pair_: Pair) -> PairBox {
        PairBox(pair_)
    }
}

/// 校验器：非空字符串。
struct NonEmpty;

impl Validate<String> for NonEmpty {
    fn validate(value_: &String) -> Result<(), &'static str> {
        if value_.is_empty() {
            Err("must not be empty")
        } else {
            Ok(())
        }
    }
}

/// 校验器：`Repr` 必须为奇数。
struct Odd;

impl Validate<Repr> for Odd {
    fn validate(value_: &Repr) -> Result<(), &'static str> {
        if value_.0 % 2u16 == 1u16 {
            Ok(())
        } else {
            Err("must be odd")
        }
    }
}

/// 校验器：`Repr` 必须为偶数。
struct Even;

impl Validate<Repr> for Even {
    fn validate(value_: &Repr) -> Result<(), &'static str> {
        if value_.0 % 2u16 == 0u16 {
            Ok(())
        } else {
            Err("must be even")
        }
    }
}

/// 测试用叶子级无 tag 联合 key：`u16 | String`（多候选 `KINDS`）。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Num(u16),
    Text(String),
}

/// `Key` 的解码状态机：接受 `U16` 与 `String` 两种具体 kind。
struct KeyDecoder_ {
    got_: Option<Key>,
}

impl TrMessageDecoder for KeyDecoder_ {
    type Output = Key;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValueOneOf {
            kinds: TokenKindMask::U16.union(TokenKindMask::STRING),
        }
    }

    fn on_event(&mut self, event_: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event_ {
            TokenEvent::Value {
                kind: TokenKind::U16,
                value: ValueRef::U16(value_),
            } => {
                self.got_ = Some(Key::Num(value_));
                Ok(DecodeAction::Done)
            }
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text_),
            } => {
                self.got_ = Some(Key::Text(String::from(text_)));
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value_) => Ok(value_),
            None => Err(self),
        }
    }
}

impl TrDecode for Key {
    type Alloc = Global;

    fn decoder_with_ctx<C>(_ctx: C) -> impl TrMessageDecoder<Output = Self>
    where
        C: TrDecodeCtx<Alloc = Self::Alloc>,
    {
        KeyDecoder_ { got_: None }
    }
}

impl TrMapKey for Key {
    const KINDS: TokenKindMask = TokenKindMask::U16.union(TokenKindMask::STRING);

    fn key_ref(&self) -> (TokenKind, EncodeValue<'_>) {
        match self {
            Key::Num(value_) => (TokenKind::U16, EncodeValue::U16(*value_)),
            Key::Text(text_) => (TokenKind::String, EncodeValue::String(text_.as_str())),
        }
    }
}

// ============================================================================
// Same
// ============================================================================

/// 验证 `Same` 适配器转发自身 codec、保留父上下文预算并转发 `initial_value`。
/// Verify `Same` forwards the self codec, preserves the parent budget and forwards
/// `initial_value`.
///
/// - 目标 / Goal：`Same` 编码/解码 `u16` 与自身实现一致；`AdapterDecode` 克隆父
///   上下文（动态预算保留）；`initial_value` 为 `None`。
///   / `Same` encodes/decodes `u16` like the self impl; `AdapterDecode` clones the
///   parent context (keeping the budget); `initial_value` is `None`.
/// - 手段 / Method：驱动编码动作并解码值树；用带 64 字节预算的 `Global` 父上下文
///   调用 `decode_ctx`；再调用 `initial_value`。
///   / Drive encode actions and decode the value tree; call `decode_ctx` on a
///   `Global` parent with a 64-byte budget; then call `initial_value`.
/// - 判定 / Criteria：动作等于 `WriteValue U16 7`；解码得到 `7`；子上下文预算为 64
///   且配置一致；`initial_value` 为 `None`。
///   / The action equals `WriteValue U16 7`; decoding yields `7`; the child budget is
///   64 with matching config; `initial_value` is `None`.
#[test]
fn same_adapter_encode_decode_initial_() {
    let actions_ = encode_actions_::<u16, Same>(&7u16);
    assert_eq!(
        actions_,
        vec![EncodeAction::WriteValue {
            kind: TokenKind::U16,
            value: EncodeValue::U16(7),
        }]
    );
    assert_eq!(decode_global_::<u16, Same>(&TestVal::U16(7)), Ok(7u16));

    let config = config_();
    let parent_ = DecodeCtx::value(config, Global).with_dynamic_budget(DynamicBudget::new(64));
    let child_ = <Same as AdapterDecode<Global, u16>>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let init_: Option<u16> = <Same as TrDecode<u16>>::initial_value(&child_);
    assert_eq!(init_, None);
}

// ============================================================================
// DisplayFromStr
// ============================================================================

/// 验证 `DisplayFromStr` 的编码动作、解码、错误分类、`initial_value` 与上下文投影。
/// Verify `DisplayFromStr` encode actions, decoding, error classification,
/// `initial_value` and context projection.
///
/// - 目标 / Goal：编码合成 owned 字符串；解码只接受 String 事件并按 `FromStr`
///   解析；解析失败为 `ValidationFailed("DisplayFromStr")`，非 String 事件为
///   `WrongType`；`initial_value` 为 `None`；任意父 allocator 投影 Global 子上下文
///   并继承预算。
///   / Encoding synthesizes an owned string; decoding accepts only String events and
///   parses via `FromStr`; parse failure yields `ValidationFailed("DisplayFromStr")`
///   and non-String events yield `WrongType`; `initial_value` is `None`; any parent
///   allocator projects a Global child context that inherits the budget.
/// - 手段 / Method：编码 `7u16` 比较动作；分别用合法/非法字符串与 `U16` 事件驱动
///   解码器；以 `TestAlloc` 父上下文调用 `AdapterDecode::decode_ctx`。
///   / Encode `7u16` and compare actions; drive the decoder with a valid string, an
///   invalid string and a `U16` event; call `AdapterDecode::decode_ctx` with a
///   `TestAlloc` parent.
/// - 判定 / Criteria：动作是单个 `WriteValue { String, OwnedString("7") }`；合法解码
///   为 `42`；非法/错事件分别得到期望错误种类；子上下文为 Global 且预算 64。
///   / The action is a single `WriteValue { String, OwnedString("7") }`; valid input
///   decodes to `42`; invalid/mismatched input yields the expected error kinds; the
///   child context is Global with a 64-byte budget.
#[test]
fn display_from_str_encode_decode_errors_() {
    let actions_ = encode_actions_::<u16, DisplayFromStr>(&7u16);
    assert_eq!(
        actions_,
        vec![EncodeAction::WriteValue {
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(String::from("7")),
        }]
    );
    assert_eq!(
        decode_global_::<u16, DisplayFromStr>(&TestVal::Str(String::from("42"))),
        Ok(42u16)
    );
    assert_eq!(
        decode_global_::<u16, DisplayFromStr>(&TestVal::Str(String::from("nope"))),
        Err(TrMessageError::validation_failed("DisplayFromStr"))
    );
    assert_eq!(
        decode_global_::<u16, DisplayFromStr>(&TestVal::U16(7)),
        Err(TrMessageError::WrongType)
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<u16> = <DisplayFromStr as TrDecode<u16>>::initial_value(&ctx_);
    assert_eq!(init_, None);

    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ = <DisplayFromStr as AdapterDecode<TestAlloc, u16>>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();
}

// ============================================================================
// Hex / Base64 / Base64Url
// ============================================================================

/// 验证 `Hex` 的三种编码目标与解码（大小写不敏感、错误映射）。
/// Verify `Hex` encoding targets and decoding (case-insensitive, error mapping).
///
/// - 目标 / Goal：`Vec<u8, A>`、`[u8; N]`、`&[u8]` 编码为小写十六进制；解码接受
///   大小写混合；奇数长度/非法字符为 `ValidationFailed("Hex")`；`[u8; N]` 长度不符
///   为 `WrongType`；非 String 事件为 `WrongType`。
///   / `Vec<u8, A>`, `[u8; N]` and `&[u8]` encode to lowercase hex; decoding accepts
///   mixed case; odd length/illegal characters yield `ValidationFailed("Hex")`;
///   `[u8; N]` length mismatch yields `WrongType`; non-String events yield `WrongType`.
/// - 手段 / Method：分别编码 `vec![0x0a, 0xff]`、`[0x0a, 0xff]`、`&[0x0a, 0xff]` 比较
///   动作；用合法/奇数/非法文本与 `Bytes` 事件驱动 `Vec<u8>` 与 `[u8; 2]` 解码。
///   / Encode `vec![0x0a, 0xff]`, `[0x0a, 0xff]` and `&[0x0a, 0xff]` and compare
///   actions; drive `Vec<u8>` and `[u8; 2]` decoders with valid/odd/illegal text and
///   a `Bytes` event.
/// - 判定 / Criteria：动作均为 `WriteValue { String, OwnedString("0aff") }`；`"0aFF"`
///   解码为 `[0x0a, 0xff]`；错误种类与消息符合预期；`[u8; 2]` 对 `"0a"` 报
///   `WrongType`。
///   / All actions are `WriteValue { String, OwnedString("0aff") }`; `"0aFF"` decodes
///   to `[0x0a, 0xff]`; errors match the expected kinds/messages; `[u8; 2]` rejects
///   `"0a"` with `WrongType`.
#[test]
fn hex_encode_decode_errors_() {
    let expected_ = vec![EncodeAction::WriteValue {
        kind: TokenKind::String,
        value: EncodeValue::OwnedString(String::from("0aff")),
    }];
    let bytes: Vec<u8> = vec![0x0au8, 0xffu8];
    assert_eq!(encode_actions_::<Vec<u8>, Hex>(&bytes), expected_);
    assert_eq!(
        encode_actions_::<[u8; 2], Hex>(&[0x0au8, 0xffu8]),
        expected_
    );
    let slice: &[u8] = &[0x0au8, 0xffu8];
    assert_eq!(encode_actions_::<&[u8], Hex>(&slice), expected_);

    assert_eq!(
        decode_global_::<Vec<u8>, Hex>(&TestVal::Str(String::from("0aFF"))),
        Ok(vec![0x0au8, 0xffu8])
    );
    assert_eq!(
        decode_global_::<[u8; 2], Hex>(&TestVal::Str(String::from("0aff"))),
        Ok([0x0au8, 0xffu8])
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Hex>(&TestVal::Str(String::from("0af"))),
        Err(TrMessageError::validation_failed("Hex"))
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Hex>(&TestVal::Str(String::from("zz"))),
        Err(TrMessageError::validation_failed("Hex"))
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Hex>(&TestVal::U16(7)),
        Err(TrMessageError::WrongType)
    );
    assert_eq!(
        decode_global_::<[u8; 2], Hex>(&TestVal::Str(String::from("0a"))),
        Err(TrMessageError::WrongType)
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<Vec<u8>> = <Hex as TrDecode<Vec<u8>>>::initial_value(&ctx_);
    assert_eq!(init_, None);

    // 目标 `Vec<u8, A>` 的同 allocator 投影：父上下文直接克隆。
    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ = <Hex as AdapterDecode<TestAlloc, AllocVec<u8, TestAlloc>>>::decode_ctx(&parent_);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    // 目标 `[u8; N]`（Alloc = Global）的 Global 投影继承预算。
    let child_ = <Hex as AdapterDecode<TestAlloc, [u8; 2]>>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();
}

/// 验证 `Base64` 与 `Base64Url` 的 RFC 4648 编码向量与宽松解码。
/// Verify the RFC 4648 encoding vectors and lenient decoding of `Base64` and
/// `Base64Url`.
///
/// - 目标 / Goal：标准字母表带 padding 的编码向量正确；URL-safe 使用 `-`/`_`；
///   解码接受两种字母表、可选 padding；非法字符/不完整 padding/非零未使用位报
///   `ValidationFailed`；`[u8; N]` 长度不符报 `WrongType`。
///   / Standard-alphabet padded vectors are correct; URL-safe uses `-`/`_`;
///   decoding accepts both alphabets with optional padding; illegal characters,
///   incomplete padding and non-zero unused bits yield `ValidationFailed`;
///   `[u8; N]` length mismatch yields `WrongType`.
/// - 手段 / Method：对 RFC 4648 §10 向量逐个编码并比较；用带/不带 padding 及混合
///   字母表字符串解码；构造非法输入驱动解码。
///   / Encode each RFC 4648 §10 vector and compare; decode padded/unpadded and
///   mixed-alphabet strings; drive decoders with invalid inputs.
/// - 判定 / Criteria：编码字符串逐字相等；合法解码得到原字节；错误种类与消息名为
///   `"Base64"` / `"Base64Url"`。
///   / Encoded strings match exactly; valid inputs round-trip; error kinds carry the
///   messages `"Base64"` / `"Base64Url"`.
#[test]
fn base64_encode_decode_lenient_() {
    let vectors: [(&[u8], &str); 7] = [
        (b"", ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"fooba", "Zm9vYmE="),
        (b"foobar", "Zm9vYmFy"),
    ];
    for (bytes_, expected_) in vectors {
        let actions_ = encode_actions_::<Vec<u8>, Base64>(&bytes_.to_vec());
        assert_eq!(
            actions_,
            vec![EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from(expected_)),
            }]
        );
        assert_eq!(
            decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from(expected_))),
            Ok(bytes_.to_vec())
        );
        // 无 padding 也接受。
        let unpadded_ = expected_.trim_end_matches('=');
        assert_eq!(
            decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from(unpadded_))),
            Ok(bytes_.to_vec())
        );
    }

    // URL-safe 编码。
    let actions_ = encode_actions_::<Vec<u8>, Base64Url>(&vec![0xfbu8, 0xffu8]);
    assert_eq!(
        actions_,
        vec![EncodeAction::WriteValue {
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(String::from("-_8=")),
        }]
    );
    let actions_ = encode_actions_::<Vec<u8>, Base64>(&vec![0xfbu8, 0xffu8]);
    assert_eq!(
        actions_,
        vec![EncodeAction::WriteValue {
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(String::from("+/8=")),
        }]
    );

    // 宽松解码：两个适配器都接受两种字母表（含混用）与可选 padding。
    assert_eq!(
        decode_global_::<Vec<u8>, Base64Url>(&TestVal::Str(String::from("+/8="))),
        Ok(vec![0xfbu8, 0xffu8])
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64Url>(&TestVal::Str(String::from("-_8"))),
        Ok(vec![0xfbu8, 0xffu8])
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from("-_8"))),
        Ok(vec![0xfbu8, 0xffu8])
    );

    // 非法输入：非法字符、长度为 1、非零未使用位、不完整 padding。
    assert_eq!(
        decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from("Z"))),
        Err(TrMessageError::validation_failed("Base64"))
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from("Zg"))),
        Ok(vec![b'f'])
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from("Zm9"))),
        Err(TrMessageError::validation_failed("Base64"))
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from("Zm8"))),
        Ok(vec![b'f', b'o'])
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from("Zh=="))),
        Err(TrMessageError::validation_failed("Base64"))
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64>(&TestVal::Str(String::from("Zg="))),
        Err(TrMessageError::validation_failed("Base64"))
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64Url>(&TestVal::Str(String::from("!!"))),
        Err(TrMessageError::validation_failed("Base64Url"))
    );
    assert_eq!(
        decode_global_::<[u8; 2], Base64>(&TestVal::Str(String::from("Zg=="))),
        Err(TrMessageError::WrongType)
    );
    assert_eq!(
        decode_global_::<Vec<u8>, Base64>(&TestVal::U16(7)),
        Err(TrMessageError::WrongType)
    );
    assert_eq!(
        decode_global_::<[u8; 3], Base64Url>(&TestVal::Str(String::from("Zm9v"))),
        Ok(*b"foo")
    );
}

// ============================================================================
// FromInto / TryFromInto
// ============================================================================

/// 验证 `FromInto` 的编解码、owned 动作重放、`initial_value` 转发与上下文投影。
/// Verify `FromInto` encode/decode, owned action replay, `initial_value`
/// forwarding and context projection.
///
/// - 目标 / Goal：`FromInto<Repr>` 把 `Port` 编成 `Repr` 的 `U16` 动作并解回；
///   临时表示是 `String` / 多动作序列时动作仍完整 owned；`initial_value` 转发
///   `Repr` 的 `Some(Repr(5))` 并转换为 `Port(5)`；任意父 allocator 投影 Global。
///   / `FromInto<Repr>` encodes `Port` into `Repr`'s `U16` action and decodes back;
///   temporary `String` / multi-action sequence representations still yield complete owned
///   actions; `initial_value` forwards `Repr`'s `Some(Repr(5))` as `Port(5)`; any
///   parent allocator projects Global.
/// - 手段 / Method：分别编码 `Port(7)`、`Label("hi")`、`PairBox(Pair(1, 2))` 并比较
///   动作序列；用值树解码；读取 `initial_value`；以 `TestAlloc` 父上下文调用
///   `AdapterDecode::decode_ctx`。
///   / Encode `Port(7)`, `Label("hi")` and `PairBox(Pair(1, 2))` and compare action
///   sequences; decode value trees; read `initial_value`; call
///   `AdapterDecode::decode_ctx` with a `TestAlloc` parent.
/// - 判定 / Criteria：动作分别为单个 `U16(7)`、`OwnedString("hi")` 与
///   `SeqBegin[1, 2]SeqEnd`；解码值正确；`initial_value` 为 `Some(Port(5))`；
///   子上下文为 Global 且预算 64。
///   / Actions are `U16(7)`, `OwnedString("hi")` and `SeqBegin[1, 2]SeqEnd`
///   respectively; decoding yields the expected values; `initial_value` is
///   `Some(Port(5))`; the child context is Global with a 64-byte budget.
#[test]
fn from_into_encode_decode_initial_() {
    assert_eq!(
        encode_actions_::<Port, FromInto<Repr>>(&Port(7)),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::U16,
            value: EncodeValue::U16(7),
        }]
    );
    assert_eq!(
        decode_global_::<Port, FromInto<Repr>>(&TestVal::U16(7)),
        Ok(Port(7))
    );

    // 临时表示为 String（owned 动作缓冲）。
    assert_eq!(
        encode_actions_::<Label, FromInto<String>>(&Label(String::from("hi"))),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(String::from("hi")),
        }]
    );
    assert_eq!(
        decode_global_::<Label, FromInto<String>>(&TestVal::Str(String::from("hi"))),
        Ok(Label(String::from("hi")))
    );

    // 临时表示为多动作序列（多个动作的 owned 缓冲与重放）。
    assert_eq!(
        encode_actions_::<PairBox, FromInto<Pair>>(&PairBox(Pair(1u16, 2u16))),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::U16,
                value: EncodeValue::U16(1),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::U16,
                value: EncodeValue::U16(2),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        decode_global_::<PairBox, FromInto<Pair>>(&TestVal::Seq(vec![
            TestVal::U16(1),
            TestVal::U16(2),
        ])),
        Ok(PairBox(Pair(1u16, 2u16)))
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<Port> = <FromInto<Repr> as TrDecode<Port>>::initial_value(&ctx_);
    assert_eq!(init_, Some(Port(5)));
    let init_: Option<Label> = <FromInto<String> as TrDecode<Label>>::initial_value(&ctx_);
    assert_eq!(init_, None);

    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ = <FromInto<Repr> as AdapterDecode<TestAlloc, Port>>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();
}

/// 验证 `TryFromInto` 的转换成功/失败错误映射与 `initial_value` 过滤。
/// Verify `TryFromInto` conversion success/failure error mapping and
/// `initial_value` filtering.
///
/// - 目标 / Goal：转换成功时正常编码/解码；编码失败发
///   `Fail(ValidationFailed("TryFromInto"))`；解码失败报
///   `ValidationFailed("TryFromInto")`；`initial_value` 转发 `Repr` 并只保留
///   `try_into` 成功的值（`Narrow` 成功、`Tiny` 失败）。
///   / Successful conversions encode/decode normally; encode failure emits
///   `Fail(ValidationFailed("TryFromInto"))`; decode failure reports
///   `ValidationFailed("TryFromInto")`; `initial_value` forwards `Repr` and keeps
///   only values whose `try_into` succeeds (`Narrow` succeeds, `Tiny` fails).
/// - 手段 / Method：`TryFromInto<u32>` 适配 `u8`（解码 300 失败）；`TryFromInto<u8>`
///   适配 `u16`（编码 300 失败、7 成功）；`TryFromInto<Repr>` 适配 `Narrow` /
///   `Tiny` 并读取初始值。
///   / `TryFromInto<u32>` for `u8` (decoding 300 fails); `TryFromInto<u8>` for `u16`
///   (encoding 300 fails, 7 succeeds); `TryFromInto<Repr>` for `Narrow` / `Tiny`
///   with initial values.
/// - 判定 / Criteria：各动作与结果等于预期错误/值；`Narrow` 初值为 `Some(Narrow(5))`，
///   `Tiny` 初值为 `None`；`TryFromInto<u32>` 初值为 `None`。
///   / Actions and results match the expected errors/values; `Narrow` initial is
///   `Some(Narrow(5))`, `Tiny` initial is `None`; `TryFromInto<u32>` initial is `None`.
#[test]
fn try_from_into_encode_decode_errors_() {
    // 解码失败：u32 300 转 u8 失败。
    assert_eq!(
        encode_actions_::<u8, TryFromInto<u32>>(&7u8),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::U32,
            value: EncodeValue::U32(7),
        }]
    );
    assert_eq!(
        decode_global_::<u8, TryFromInto<u32>>(&TestVal::U32(7)),
        Ok(7u8)
    );
    assert_eq!(
        decode_global_::<u8, TryFromInto<u32>>(&TestVal::U32(300)),
        Err(TrMessageError::validation_failed("TryFromInto"))
    );

    // 编码失败：u16 300 转 u8 失败，错误经 EncodeAction::Fail 上报。
    assert_eq!(
        try_encode_actions_::<u16, TryFromInto<u8>>(&300u16),
        Err(TrMessageError::validation_failed("TryFromInto"))
    );
    assert_eq!(
        encode_actions_::<u16, TryFromInto<u8>>(&7u16),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::U8,
            value: EncodeValue::U8(7),
        }]
    );
    assert_eq!(
        decode_global_::<u16, TryFromInto<u8>>(&TestVal::U8(7)),
        Ok(7u16)
    );

    // 初始值转发 + 过滤。
    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<Narrow> = <TryFromInto<Repr> as TrDecode<Narrow>>::initial_value(&ctx_);
    assert_eq!(init_, Some(Narrow(5)));
    let init_: Option<Tiny> = <TryFromInto<Repr> as TrDecode<Tiny>>::initial_value(&ctx_);
    assert_eq!(init_, None);
    let init_: Option<u8> = <TryFromInto<u32> as TrDecode<u8>>::initial_value(&ctx_);
    assert_eq!(init_, None);

    // 编解码：Repr 初值 5 对 Tiny 不可接受，但显式值 2 可往返；300 解码失败。
    assert_eq!(
        encode_actions_::<Tiny, TryFromInto<Repr>>(&Tiny(2)),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::U16,
            value: EncodeValue::U16(2),
        }]
    );
    assert_eq!(
        decode_global_::<Tiny, TryFromInto<Repr>>(&TestVal::U16(2)),
        Ok(Tiny(2))
    );
    assert_eq!(
        decode_global_::<Tiny, TryFromInto<Repr>>(&TestVal::U16(300)),
        Err(TrMessageError::validation_failed("TryFromInto"))
    );
    assert_eq!(
        decode_global_::<Narrow, TryFromInto<Repr>>(&TestVal::U16(200)),
        Ok(Narrow(200))
    );

    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ = <TryFromInto<Repr> as AdapterDecode<TestAlloc, Narrow>>::decode_ctx(&parent_);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();
}

// ============================================================================
// Check / Validate
// ============================================================================

/// 验证 `Check` 的校验失败错误、编码委托与 `initial_value` 过滤。
/// Verify `Check` validation failure errors, encode delegation and
/// `initial_value` filtering.
///
/// - 目标 / Goal：解码完成后校验，失败为
///   `TrMessageErrorKind::ValidationFailed(msg)`；编码完全委托内层适配器（不做
///   校验）；`initial_value` 转发内层并过滤非法值（`Odd` 接受 5、`Even` 拒绝 5）。
///   / Validation runs after decoding and failures are
///   `TrMessageErrorKind::ValidationFailed(msg)`; encoding delegates to the inner
///   adapter (no validation); `initial_value` forwards the inner value and filters it
///   (`Odd` accepts 5, `Even` rejects 5).
/// - 手段 / Method：`Check<Odd>` / `Check<Even>` 适配 `Repr`（默认 `Same`）；
///   `Check<NonEmpty, DisplayFromStr>` 与 `Check<NonEmpty>` 适配 `String`；驱动
///   编解码并读取 `initial_value`。
///   / `Check<Odd>` / `Check<Even>` adapt `Repr` (default `Same`);
///   `Check<NonEmpty, DisplayFromStr>` and `Check<NonEmpty>` adapt `String`; drive
///   encode/decode and read `initial_value`.
/// - 判定 / Criteria：`Repr(4)` 通过 `Even`、`Repr(5)` 报
///   `ValidationFailed("must be even")`；`String("")` 报
///   `ValidationFailed("must not be empty")`；编码动作与内层适配器一致；
///   `Check<Odd>` 初值 `Some(Repr(5))`，`Check<Even>` 初值 `None`。
///   / `Repr(4)` passes `Even` while `Repr(5)` yields `ValidationFailed("must be
///   even")`; `String("")` yields `ValidationFailed("must not be empty")`; encode
///   actions match the inner adapter; `Check<Odd>` initial is `Some(Repr(5))`,
///   `Check<Even>` initial is `None`.
#[test]
fn check_validate_errors_initial_() {
    assert_eq!(
        decode_global_::<Repr, Check<Odd>>(&TestVal::U16(7)),
        Ok(Repr(7))
    );
    let error_ = decode_global_::<Repr, Check<Even>>(&TestVal::U16(5))
        .expect_err("奇数应被 Check<Even> 拒绝");
    assert_eq!(error_, TrMessageError::validation_failed("must be even"));
    assert_eq!(
        error_.kind(),
        TrMessageErrorKind::ValidationFailed("must be even")
    );
    assert_eq!(
        encode_actions_::<Repr, Check<Odd>>(&Repr(7)),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::U16,
            value: EncodeValue::U16(7),
        }]
    );

    // 字符串目标：`Check<NonEmpty, DisplayFromStr>` 与默认 `Same` 都校验解码结果。
    assert_eq!(
        decode_global_::<String, Check<NonEmpty, DisplayFromStr>>(&TestVal::Str(String::from(
            "hi"
        ))),
        Ok(String::from("hi"))
    );
    assert_eq!(
        decode_global_::<String, Check<NonEmpty, DisplayFromStr>>(&TestVal::Str(String::new())),
        Err(TrMessageError::validation_failed("must not be empty"))
    );
    assert_eq!(
        encode_actions_::<String, Check<NonEmpty, DisplayFromStr>>(&String::from("hi")),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(String::from("hi")),
        }]
    );
    assert_eq!(
        decode_global_::<String, Check<NonEmpty>>(&TestVal::Str(String::new())),
        Err(TrMessageError::validation_failed("must not be empty"))
    );
    assert_eq!(
        decode_global_::<String, Check<NonEmpty>>(&TestVal::Str(String::from("ok"))),
        Ok(String::from("ok"))
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<Repr> = <Check<Odd> as TrDecode<Repr>>::initial_value(&ctx_);
    assert_eq!(init_, Some(Repr(5)));
    let init_: Option<Repr> = <Check<Even> as TrDecode<Repr>>::initial_value(&ctx_);
    assert_eq!(init_, None);
    let init_: Option<String> =
        <Check<NonEmpty, DisplayFromStr> as TrDecode<String>>::initial_value(&ctx_);
    assert_eq!(init_, None);
}

// ============================================================================
// Option
// ============================================================================

/// 验证 `Option<A>` 的编码语义：`None` 写显式 null，`Some` 委托子机。
/// Verify `Option<A>` encoding: `None` writes explicit null and `Some` delegates.
///
/// - 目标 / Goal：`None` 一律发单个 `WriteValue { Unit, Null }`（即使配置为
///   `OptionRepr::Absent`）；`Some` 的叶子 / 容器动作与内层适配器一致。
///   / `None` always emits one `WriteValue { Unit, Null }` (even under
///   `OptionRepr::Absent`); `Some` actions match the inner adapter for leaves and
///   containers.
/// - 手段 / Method：编码 `Option<u16>`（`DisplayFromStr`）、
///   `Option<Vec<Vec<u8>>>`（`Vec<Hex>`）、`Option<BTreeMap<String, u16>>`（map 适配器）。
///   / Encode `Option<u16>` (`DisplayFromStr`), `Option<Vec<Vec<u8>>>` (`Vec<Hex>`)
///   and `Option<BTreeMap<String, u16>>` (map adapter).
/// - 判定 / Criteria：`None` 动作是 `WriteValue { Unit, Null }`；`Some` 动作分别等于
///   内层叶子 / 序列 / map 动作序列。
///   / `None` yields `WriteValue { Unit, Null }`; `Some` actions equal the inner
///   leaf / sequence / map action sequences.
#[test]
fn option_encode_explicit_null_() {
    let none_: Option<u16> = None;
    assert_eq!(
        encode_actions_::<Option<u16>, Option<DisplayFromStr>>(&none_),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::Unit,
            value: EncodeValue::Null,
        }]
    );
    let some_: Option<u16> = Some(7u16);
    assert_eq!(
        encode_actions_::<Option<u16>, Option<DisplayFromStr>>(&some_),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(String::from("7")),
        }]
    );

    let none_: Option<Vec<Vec<u8>>> = None;
    assert_eq!(
        encode_actions_::<Option<Vec<Vec<u8>>>, Option<AdapterVec<Hex>>>(&none_),
        vec![EncodeAction::WriteValue {
            kind: TokenKind::Unit,
            value: EncodeValue::Null,
        }]
    );
    let some_: Option<Vec<Vec<u8>>> = Some(vec![vec![0x0au8], vec![0xffu8]]);
    assert_eq!(
        encode_actions_::<Option<Vec<Vec<u8>>>, Option<AdapterVec<Hex>>>(&some_),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0a")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("ff")),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );

    let mut map_: StdBTreeMap<String, u16> = StdBTreeMap::new();
    map_.insert(String::from("a"), 7u16);
    let some_: Option<StdBTreeMap<String, u16>> = Some(map_);
    assert_eq!(
        encode_actions_::<
            Option<StdBTreeMap<String, u16>>,
            Option<AdapterBTreeMap<Same, DisplayFromStr>>,
        >(&some_),
        vec![
            EncodeAction::WriteMapBegin { count: 1 },
            EncodeAction::WriteEntryBegin {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("a")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("7")),
            },
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteMapEnd,
        ]
    );
}

/// 验证 `Option<A>` 的解码语义：null 得 `None`，非 null 委托子机，带 `initial_value`。
/// Verify `Option<A>` decoding: null yields `None`, non-null delegates, and
/// `initial_value` is `Some(None)`.
///
/// - 目标 / Goal：叶子 null（`Value { kind, Null }`）与容器 null（`TokenEvent::Null`）
///   都产出 `Some(None)`；`Some` 值转发给内层适配器；`Option<()>` 把 null 解释为
///   `None`；`initial_value` 为 `Some(None)`。
///   / Leaf null (`Value { kind, Null }`) and container null (`TokenEvent::Null`)
///   both produce `Some(None)`; `Some` values are forwarded to the inner adapter;
///   `Option<()>` interprets null as `None`; `initial_value` is `Some(None)`.
/// - 手段 / Method：用值树驱动叶子 `DisplayFromStr`、容器 `Vec<Hex>`、map 适配器与
///   `Option<Same>`（`()`）解码；读取 `initial_value`；以 `TestAlloc` 父上下文调用
///   `AdapterDecode::decode_ctx`。
///   / Drive decoders for leaf `DisplayFromStr`, container `Vec<Hex>`, the map
///   adapter and `Option<Same>` (`()`) with value trees; read `initial_value`; call
///   `AdapterDecode::decode_ctx` with a `TestAlloc` parent.
/// - 判定 / Criteria：null 全为 `Ok(None)`；`Some` 值正确；`initial_value` 为
///   `Some(None)`；叶子内层的 Global 投影与容器内层的同 allocator 克隆都保留预算
///   64。
///   / Null inputs all yield `Ok(None)`; `Some` values match; `initial_value` is
///   `Some(None)`; both the leaf Global projection and the container same-allocator
///   clone keep the 64-byte budget.
#[test]
fn option_decode_null_some_initial_() {
    assert_eq!(
        decode_global_::<Option<u16>, Option<DisplayFromStr>>(&TestVal::Null),
        Ok(None)
    );
    assert_eq!(
        decode_global_::<Option<u16>, Option<DisplayFromStr>>(&TestVal::Str(String::from("7"))),
        Ok(Some(7u16))
    );
    assert_eq!(
        decode_global_::<Option<u16>, Option<DisplayFromStr>>(&TestVal::Str(String::from("x"))),
        Err(TrMessageError::validation_failed("DisplayFromStr"))
    );

    assert_eq!(
        decode_global_::<Option<Vec<Vec<u8>>>, Option<AdapterVec<Hex>>>(&TestVal::Null),
        Ok(None)
    );
    assert_eq!(
        decode_global_::<Option<Vec<Vec<u8>>>, Option<AdapterVec<Hex>>>(&TestVal::Seq(vec![
            TestVal::Str(String::from("0a")),
            TestVal::Str(String::from("ff")),
        ])),
        Ok(Some(vec![vec![0x0au8], vec![0xffu8]]))
    );
    assert_eq!(
        decode_global_::<Option<Vec<Vec<u8>>>, Option<AdapterVec<Hex>>>(&TestVal::Seq(vec![])),
        Ok(Some(vec![]))
    );

    assert_eq!(
        decode_global_::<
            Option<StdBTreeMap<String, u16>>,
            Option<AdapterBTreeMap<Same, DisplayFromStr>>,
        >(&TestVal::Null),
        Ok(None)
    );
    let decoded_ = decode_global_::<
        Option<StdBTreeMap<String, u16>>,
        Option<AdapterBTreeMap<Same, DisplayFromStr>>,
    >(&TestVal::Map(vec![(
        TestVal::Str(String::from("a")),
        TestVal::Str(String::from("7")),
    )]))
    .expect("map Option 解码应成功");
    let mut expected_: StdBTreeMap<String, u16> = StdBTreeMap::new();
    expected_.insert(String::from("a"), 7u16);
    assert_eq!(decoded_, Some(expected_));

    // `Option<()>` 的 null 解释为 `None`（`Some(())` 在 wire 上不可区分）。
    assert_eq!(
        decode_global_::<Option<()>, Option<Same>>(&TestVal::Null),
        Ok(None)
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<Option<u16>> =
        <Option<DisplayFromStr> as TrDecode<Option<u16>>>::initial_value(&ctx_);
    assert_eq!(init_, Some(None));

    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    // 叶子内层：委托 `DisplayFromStr` 的 Global 投影并继承预算。
    let child_ =
        <Option<DisplayFromStr> as AdapterDecode<TestAlloc, Option<u16>>>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();
    // 容器内层：委托 `Vec<Hex>` 的同 allocator 克隆并继承预算。
    let child_ = <Option<AdapterVec<Hex>> as AdapterDecode<
        TestAlloc,
        Option<AllocVec<AllocVec<u8, TestAlloc>, TestAlloc>>,
    >>::decode_ctx(&parent_);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: TestAlloc = child_.provider().alloc();
}

// ============================================================================
// Vec
// ============================================================================

/// 验证 `adapters::Vec<Hex>` 与 `adapters::Vec<DisplayFromStr>` 的编解码与缺省。
/// Verify `adapters::Vec<Hex>` and `adapters::Vec<DisplayFromStr>` encode/decode
/// and initial values.
///
/// - 目标 / Goal：`Vec<Hex>` 适配 `Vec<Vec<u8>>`（序列动作逐元素委托 `Hex`）；
///   `Vec<DisplayFromStr>` 适配 `Vec<u16>`；空序列与 `initial_value = None`。
///   / `Vec<Hex>` adapts `Vec<Vec<u8>>` (sequence actions delegate to `Hex` per
///   element); `Vec<DisplayFromStr>` adapts `Vec<u16>`; empty sequences work and
///   `initial_value` is `None`.
/// - 手段 / Method：编码 `vec![vec![0x0a, 0xff], vec![]]` 比较完整动作序列；用动作树
///   往返解码；编码/往返空向量；读取 `initial_value`。
///   / Encode `vec![vec![0x0a, 0xff], vec![]]` and compare the full action sequence;
///   round-trip via the action tree; encode/round-trip an empty vector; read
///   `initial_value`.
/// - 判定 / Criteria：动作依次为 `WriteSeqBegin(2)`、两个 `WriteValue(String)` 与
///   `WriteSeqEnd`；往返值相等；空向量动作为 `WriteSeqBegin(0)` + `WriteSeqEnd`；
///   初值为 `None`。
///   / Actions are `WriteSeqBegin(2)`, two `WriteValue(String)` and `WriteSeqEnd`;
///   round-trip equality holds; the empty vector yields `WriteSeqBegin(0)` +
///   `WriteSeqEnd`; `initial_value` is `None`.
#[test]
fn vec_adapter_encode_decode_initial_() {
    let value: Vec<Vec<u8>> = vec![vec![0x0au8, 0xffu8], vec![]];
    assert_eq!(
        encode_actions_::<Vec<Vec<u8>>, AdapterVec<Hex>>(&value),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0aff")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::new()),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<Vec<Vec<u8>>, AdapterVec<Hex>>(&value),
        value
    );

    let empty: Vec<Vec<u8>> = Vec::new();
    assert_eq!(
        encode_actions_::<Vec<Vec<u8>>, AdapterVec<Hex>>(&empty),
        vec![
            EncodeAction::WriteSeqBegin { count: 0 },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<Vec<Vec<u8>>, AdapterVec<Hex>>(&empty),
        empty
    );

    let numbers: Vec<u16> = vec![7u16, 8u16];
    assert_eq!(
        roundtrip_global_::<Vec<u16>, AdapterVec<DisplayFromStr>>(&numbers),
        numbers
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<Vec<Vec<u8>>> =
        <AdapterVec<Hex> as TrDecode<Vec<Vec<u8>>>>::initial_value(&ctx_);
    assert_eq!(init_, None);
}

/// 验证 `Vec<Option<A>>` 的 null 元素（叶子元素与容器元素）编解码。
/// Verify `Vec<Option<A>>` null elements (leaf and container elements).
///
/// - 目标 / Goal：`Vec<Option<Hex>>` 的 `None` 写显式 null、解码收到 null 得
///   `None`；`Vec<Option<Vec<Hex>>>` 的容器元素 null 走 `TokenEvent::Null`。
///   / `Vec<Option<Hex>>` writes explicit null for `None` and decodes null back to
///   `None`; `Vec<Option<Vec<Hex>>>` container elements use `TokenEvent::Null`.
/// - 手段 / Method：编码 `vec![None, Some(vec![0x0a])]` 比较动作并往返；对嵌套容器
///   版本编码/往返 `vec![None, Some(vec![vec![0x0a, 0xff]])]`。
///   / Encode `vec![None, Some(vec![0x0a])]`, compare actions and round-trip; for
///   the nested container version encode/round-trip
///   `vec![None, Some(vec![vec![0x0a, 0xff]])]`.
/// - 判定 / Criteria：动作中 `None` 是 `WriteValue { Unit, Null }`、`Some` 由 `Hex`
///   写出；两个往返均保持原值。
///   / `None` yields `WriteValue { Unit, Null }` while `Some` is written by `Hex`;
///   both round-trips preserve the value.
#[test]
fn vec_adapter_option_elements_() {
    let value: Vec<Option<Vec<u8>>> = vec![None, Some(vec![0x0au8])];
    assert_eq!(
        encode_actions_::<Vec<Option<Vec<u8>>>, AdapterVec<Option<Hex>>>(&value),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: EncodeValue::Null,
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0a")),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<Vec<Option<Vec<u8>>>, AdapterVec<Option<Hex>>>(&value),
        value
    );

    let nested: Vec<Option<Vec<Vec<u8>>>> = vec![None, Some(vec![vec![0x0au8, 0xffu8]])];
    assert_eq!(
        encode_actions_::<Vec<Option<Vec<Vec<u8>>>>, AdapterVec<Option<AdapterVec<Hex>>>>(&nested),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: EncodeValue::Null,
            },
            EncodeAction::WriteSeqBegin { count: 1 },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0aff")),
            },
            EncodeAction::WriteSeqEnd,
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<Vec<Option<Vec<Vec<u8>>>>, AdapterVec<Option<AdapterVec<Hex>>>>(
            &nested
        ),
        nested
    );
}

/// 验证嵌套 `Vec<Vec<Hex>>` 的 Global 与自定义 allocator 往返及预算继承。
/// Verify nested `Vec<Vec<Hex>>` round-trips under Global and a custom allocator,
/// plus budget inheritance.
///
/// - 目标 / Goal：`Vec<Vec<Hex>>` 在 Global 下适配 `Vec<Vec<Vec<u8>>>`，在自定义
///   allocator 下三层容器全部使用同一 `TestAlloc`；`initial_value = None`；
///   `AdapterDecode<TestAlloc, ..>` 克隆父上下文并保留预算。
///   / `Vec<Vec<Hex>>` adapts `Vec<Vec<Vec<u8>>>` under Global and all three levels
///   use the same `TestAlloc` under a custom allocator; `initial_value` is `None`;
///   `AdapterDecode<TestAlloc, ..>` clones the parent and keeps its budget.
/// - 手段 / Method：构造 `Vec<Vec<Vec<u8>>>` 往返；构造 `TestAlloc` 版三层容器往返
///   并比较切片；读取 `initial_value`；用带 64 字节预算的 `TestAlloc` 父上下文
///   调用 `AdapterDecode::decode_ctx`。
///   / Round-trip `Vec<Vec<Vec<u8>>>`; round-trip the three-level `TestAlloc`
///   container and compare slices; read `initial_value`; call
///   `AdapterDecode::decode_ctx` on a `TestAlloc` parent with a 64-byte budget.
/// - 判定 / Criteria：Global 往返相等；自定义 allocator 解码后各层长度与字节一致；
///   初值 `None`；子上下文预算 64 且 provider 产出 `TestAlloc`。
///   / The Global round-trip is equal; the custom-allocator decode matches lengths
///   and bytes; initial is `None`; the child budget is 64 and its provider yields
///   `TestAlloc`.
#[test]
fn vec_adapter_nested_allocators_() {
    let global: Vec<Vec<Vec<u8>>> = vec![vec![vec![1u8, 2u8]], vec![]];
    assert_eq!(
        roundtrip_global_::<Vec<Vec<Vec<u8>>>, AdapterVec<AdapterVec<Hex>>>(&global),
        global
    );

    type Target = AllocVec<AllocVec<AllocVec<u8, TestAlloc>, TestAlloc>, TestAlloc>;
    let mut outer: Target = AllocVec::new_in(TestAlloc);
    let mut middle: AllocVec<AllocVec<u8, TestAlloc>, TestAlloc> = AllocVec::new_in(TestAlloc);
    let mut leaf: AllocVec<u8, TestAlloc> = AllocVec::new_in(TestAlloc);
    leaf.extend_from_slice(&[0x0au8, 0xffu8]);
    middle.push(leaf);
    outer.push(middle);
    let empty_middle: AllocVec<AllocVec<u8, TestAlloc>, TestAlloc> = AllocVec::new_in(TestAlloc);
    outer.push(empty_middle);

    let decoded: Target = roundtrip_in_::<Target, AdapterVec<AdapterVec<Hex>>>(&outer);
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[0].len(), 1);
    assert_eq!(decoded[0][0].as_slice(), &[0x0au8, 0xffu8]);
    assert_eq!(decoded[1].len(), 0);

    let config = config_();
    let ctx_ = DecodeCtx::<TestAlloc, _>::default_alloc(config);
    let init_: Option<Target> =
        <AdapterVec<AdapterVec<Hex>> as TrDecode<Target>>::initial_value(&ctx_);
    assert_eq!(init_, None);

    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ = <AdapterVec<Hex> as AdapterDecode<
        TestAlloc,
        AllocVec<AllocVec<u8, TestAlloc>, TestAlloc>,
    >>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: TestAlloc = child_.provider().alloc();
}

// ============================================================================
// BTreeSet
// ============================================================================

/// 验证 `BTreeSet<Hex>` 的编码顺序、解码去重、缺省与 Global 子上下文预算。
/// Verify `BTreeSet<Hex>` encode ordering, decode deduplication, initial value and
/// Global child-context budget.
///
/// - 目标 / Goal：集合按有序迭代编码；重复元素解码时去重；空集合可往返；
///   `initial_value = None`；`AdapterDecode<TestAlloc, BTreeSet<Vec<u8>>>` 投影
///   Global 子上下文并继承预算。
///   / Sets encode in sorted iteration order; duplicate elements are deduplicated on
///   decode; empty sets round-trip; `initial_value` is `None`;
///   `AdapterDecode<TestAlloc, BTreeSet<Vec<u8>>>` projects a Global child context
///   inheriting the budget.
/// - 手段 / Method：编码 `{[0xff], [0x0a]}` 比较动作序列并往返；用含重复元素的
///   值树解码；编码/往返空集合；读取 `initial_value`；以 `TestAlloc` 父上下文调用
///   `AdapterDecode::decode_ctx`。
///   / Encode `{[0xff], [0x0a]}`, compare actions and round-trip; decode a value
///   tree with duplicates; encode/round-trip an empty set; read `initial_value`;
///   call `AdapterDecode::decode_ctx` with a `TestAlloc` parent.
/// - 判定 / Criteria：动作按 `"0a"`、`"ff"` 顺序；解码去重后集合相等；空集合动作
///   为 `WriteSeqBegin(0)` + `WriteSeqEnd`；初值 `None`；子上下文预算 64。
///   / Actions are ordered `"0a"`, `"ff"`; decoded set equals the deduplicated set;
///   the empty set yields `WriteSeqBegin(0)` + `WriteSeqEnd`; initial is `None`; the
///   child budget is 64.
#[test]
fn btree_set_adapter_encode_decode_initial_() {
    let mut set: BTreeSet<Vec<u8>> = BTreeSet::new();
    set.insert(vec![0xffu8]);
    set.insert(vec![0x0au8]);
    assert_eq!(
        encode_actions_::<BTreeSet<Vec<u8>>, BTreeSet<Hex>>(&set),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0a")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("ff")),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<BTreeSet<Vec<u8>>, BTreeSet<Hex>>(&set),
        set
    );

    let decoded_ = decode_global_::<BTreeSet<Vec<u8>>, BTreeSet<Hex>>(&TestVal::Seq(vec![
        TestVal::Str(String::from("0a")),
        TestVal::Str(String::from("0a")),
        TestVal::Str(String::from("ff")),
    ]))
    .expect("集合解码应成功");
    let mut expected_: BTreeSet<Vec<u8>> = BTreeSet::new();
    expected_.insert(vec![0x0au8]);
    expected_.insert(vec![0xffu8]);
    assert_eq!(decoded_, expected_);

    let empty: BTreeSet<Vec<u8>> = BTreeSet::new();
    assert_eq!(
        encode_actions_::<BTreeSet<Vec<u8>>, BTreeSet<Hex>>(&empty),
        vec![
            EncodeAction::WriteSeqBegin { count: 0 },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<BTreeSet<Vec<u8>>, BTreeSet<Hex>>(&empty),
        empty
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<BTreeSet<Vec<u8>>> =
        <BTreeSet<Hex> as TrDecode<BTreeSet<Vec<u8>>>>::initial_value(&ctx_);
    assert_eq!(init_, None);

    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ =
        <BTreeSet<Hex> as AdapterDecode<TestAlloc, BTreeSet<Vec<u8>>>>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();
}

// ============================================================================
// BTreeMap
// ============================================================================

/// 验证 `BTreeMap<Same, Vec<DisplayFromStr>>` 的字符串 key 编解码、重复 key 覆盖与缺省。
/// Verify string-keyed `BTreeMap<Same, Vec<DisplayFromStr>>` encode/decode,
/// duplicate-key overwrite and initial value.
///
/// - 目标 / Goal：单 kind 字符串 key 用 `WriteEntryBegin`；value 为
///   `Vec<DisplayFromStr>` 嵌套序列；重复 key 由 `insert` 覆盖；空 map 可往返；
///   `initial_value = None`；`AdapterDecode<TestAlloc, ..>` 投影 Global 并继承预算。
///   / Single-kind string keys use `WriteEntryBegin`; values are nested
///   `Vec<DisplayFromStr>` sequences; duplicate keys are overwritten by `insert`;
///   empty maps round-trip; `initial_value` is `None`;
///   `AdapterDecode<TestAlloc, ..>` projects Global and inherits the budget.
/// - 手段 / Method：编码 `{"a": [1, 2], "b": []}` 比较完整动作序列并往返；编码/
///   往返空 map；用重复 key 的值树解码；读取 `initial_value`；以 `TestAlloc` 父
///   上下文调用 `AdapterDecode::decode_ctx`。
///   / Encode `{"a": [1, 2], "b": []}`, compare the full action sequence and
///   round-trip; encode/round-trip an empty map; decode a value tree with duplicate
///   keys; read `initial_value`; call `AdapterDecode::decode_ctx` with a `TestAlloc`
///   parent.
/// - 判定 / Criteria：动作依次为 `WriteMapBegin(2)`、`WriteEntryBegin(String "a")` +
///   序列动作 + `WriteEntryEnd`、`WriteEntryBegin(String "b")` + 空序列 +
///   `WriteEntryEnd`、`WriteMapEnd`；重复 key 保留后值；初值 `None`；子上下文预算
///   64。
///   / Actions are `WriteMapBegin(2)`, `WriteEntryBegin(String "a")` + sequence +
///   `WriteEntryEnd`, `WriteEntryBegin(String "b")` + empty sequence +
///   `WriteEntryEnd`, `WriteMapEnd`; duplicate keys keep the later value; initial is
///   `None`; the child budget is 64.
#[test]
fn btree_map_adapter_string_keys_() {
    type Map = StdBTreeMap<String, Vec<u16>>;
    type Adapter = AdapterBTreeMap<Same, AdapterVec<DisplayFromStr>>;

    let mut map: Map = StdBTreeMap::new();
    map.insert(String::from("a"), vec![1u16, 2u16]);
    map.insert(String::from("b"), Vec::new());
    assert_eq!(
        encode_actions_::<Map, Adapter>(&map),
        vec![
            EncodeAction::WriteMapBegin { count: 2 },
            EncodeAction::WriteEntryBegin {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("a")),
            },
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("1")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("2")),
            },
            EncodeAction::WriteSeqEnd,
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteEntryBegin {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("b")),
            },
            EncodeAction::WriteSeqBegin { count: 0 },
            EncodeAction::WriteSeqEnd,
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteMapEnd,
        ]
    );
    assert_eq!(roundtrip_global_::<Map, Adapter>(&map), map);

    let empty: Map = StdBTreeMap::new();
    assert_eq!(
        encode_actions_::<Map, Adapter>(&empty),
        vec![
            EncodeAction::WriteMapBegin { count: 0 },
            EncodeAction::WriteMapEnd,
        ]
    );
    assert_eq!(roundtrip_global_::<Map, Adapter>(&empty), empty);

    let decoded_ = decode_global_::<Map, Adapter>(&TestVal::Map(vec![
        (
            TestVal::Str(String::from("a")),
            TestVal::Seq(vec![TestVal::Str(String::from("1"))]),
        ),
        (
            TestVal::Str(String::from("a")),
            TestVal::Seq(vec![TestVal::Str(String::from("2"))]),
        ),
    ]))
    .expect("重复 key 解码应成功");
    let mut expected_: Map = StdBTreeMap::new();
    expected_.insert(String::from("a"), vec![2u16]);
    assert_eq!(decoded_, expected_);

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<Map> = <Adapter as TrDecode<Map>>::initial_value(&ctx_);
    assert_eq!(init_, None);

    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ = <AdapterBTreeMap<Same, DisplayFromStr> as AdapterDecode<
        TestAlloc,
        StdBTreeMap<String, u16>,
    >>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();
}

/// 验证整数 key、多候选 `KINDS` key 与 `Option` value 的 map 编解码。
/// Verify integer keys, multi-kind `KINDS` keys and `Option` values in maps.
///
/// - 目标 / Goal：`u16` key 用 `WriteEntryBegin`；`Key`（`u16 | String`）用
///   `WriteEntryBeginOneOf` 且解码按 `NeedEntryOrEnd{ValueOneOf}` 接受两种 key；
///   value 为 `Option<DisplayFromStr>` 时 null 解为 `None`。
///   / `u16` keys use `WriteEntryBegin`; `Key` (`u16 | String`) uses
///   `WriteEntryBeginOneOf` and decoding accepts both kinds via
///   `NeedEntryOrEnd{ValueOneOf}`; `Option<DisplayFromStr>` values decode null as
///   `None`.
/// - 手段 / Method：编码 `{2: 9}` 与 `{Num(7): 9, Text("a"): 8}` 比较动作并往返；
///   解码 `Option` value 的 map 值树；编码含 `None` value 的 map。
///   / Encode `{2: 9}` and `{Num(7): 9, Text("a"): 8}`, compare actions and
///   round-trip; decode a map value tree with `Option` values; encode a map with a
///   `None` value.
/// - 判定 / Criteria：整数 key 动作是 `WriteEntryBegin { U16, U16(2) }`；`Key` 动作是
///   `WriteEntryBeginOneOf { keys: U16|STRING, .. }`；往返相等；`None` value 解码为
///   `None`、编码为 null。
///   / The integer-key action is `WriteEntryBegin { U16, U16(2) }`; `Key` actions
///   are `WriteEntryBeginOneOf { keys: U16|STRING, .. }`; round-trips are equal;
///   `None` values decode/encode as null.
#[test]
fn btree_map_adapter_integer_and_multi_kind_keys_() {
    // 整数 key：单 kind 走 WriteEntryBegin。
    let mut integers: StdBTreeMap<u16, u16> = StdBTreeMap::new();
    integers.insert(2u16, 9u16);
    assert_eq!(
        encode_actions_::<StdBTreeMap<u16, u16>, AdapterBTreeMap<Same, DisplayFromStr>>(&integers),
        vec![
            EncodeAction::WriteMapBegin { count: 1 },
            EncodeAction::WriteEntryBegin {
                kind: TokenKind::U16,
                value: EncodeValue::U16(2),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("9")),
            },
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteMapEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<StdBTreeMap<u16, u16>, AdapterBTreeMap<Same, DisplayFromStr>>(
            &integers
        ),
        integers
    );

    // 多候选 key（u16 | String）：走 WriteEntryBeginOneOf。
    let mut multi: StdBTreeMap<Key, u16> = StdBTreeMap::new();
    multi.insert(Key::Num(7), 9u16);
    multi.insert(Key::Text(String::from("a")), 8u16);
    let keys_mask_ = TokenKindMask::U16.union(TokenKindMask::STRING);
    assert_eq!(
        encode_actions_::<StdBTreeMap<Key, u16>, AdapterBTreeMap<Same, DisplayFromStr>>(&multi),
        vec![
            EncodeAction::WriteMapBegin { count: 2 },
            EncodeAction::WriteEntryBeginOneOf {
                keys: keys_mask_,
                kind: TokenKind::U16,
                value: EncodeValue::U16(7),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("9")),
            },
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteEntryBeginOneOf {
                keys: keys_mask_,
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("a")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("8")),
            },
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteMapEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<StdBTreeMap<Key, u16>, AdapterBTreeMap<Same, DisplayFromStr>>(&multi),
        multi
    );
    let decoded_ = decode_global_::<StdBTreeMap<Key, u16>, AdapterBTreeMap<Same, DisplayFromStr>>(
        &TestVal::Map(vec![
            (TestVal::U16(7), TestVal::Str(String::from("9"))),
            (
                TestVal::Str(String::from("a")),
                TestVal::Str(String::from("8")),
            ),
        ]),
    )
    .expect("多候选 key 解码应成功");
    assert_eq!(decoded_, multi);

    // Option value：null 解为 None，编码 None 为显式 null。
    type OptMap = StdBTreeMap<String, Option<u16>>;
    type OptAdapter = AdapterBTreeMap<Same, Option<DisplayFromStr>>;
    let decoded_ = decode_global_::<OptMap, OptAdapter>(&TestVal::Map(vec![
        (TestVal::Str(String::from("a")), TestVal::Null),
        (
            TestVal::Str(String::from("b")),
            TestVal::Str(String::from("7")),
        ),
    ]))
    .expect("Option value 解码应成功");
    let mut expected_: OptMap = StdBTreeMap::new();
    expected_.insert(String::from("a"), None);
    expected_.insert(String::from("b"), Some(7u16));
    assert_eq!(decoded_, expected_);
    let mut none_map: OptMap = StdBTreeMap::new();
    none_map.insert(String::from("a"), None);
    assert_eq!(
        encode_actions_::<OptMap, OptAdapter>(&none_map),
        vec![
            EncodeAction::WriteMapBegin { count: 1 },
            EncodeAction::WriteEntryBegin {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("a")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: EncodeValue::Null,
            },
            EncodeAction::WriteEntryEnd,
            EncodeAction::WriteMapEnd,
        ]
    );
    assert_eq!(roundtrip_global_::<OptMap, OptAdapter>(&none_map), none_map);
}

// ============================================================================
// 数组
// ============================================================================

/// 验证数组适配器的编码/解码、计数不符与缺省。
/// Verify array adapter encode/decode, count mismatch and initial value.
///
/// - 目标 / Goal：`[Hex; 2]` 适配 `[[u8; 2]; 2]`、`[DisplayFromStr; N]` 适配
///   `[u16; N]`；零长数组可往返；元素不足/多余报 `CountMismatch`；内层 `[u8; 2]`
///   长度不符报 `WrongType`；`initial_value = None`。
///   / `[Hex; 2]` adapts `[[u8; 2]; 2]` and `[DisplayFromStr; N]` adapts `[u16; N]`;
///   zero-length arrays round-trip; too few/extra elements yield `CountMismatch`;
///   inner `[u8; 2]` length mismatch yields `WrongType`; `initial_value` is `None`.
/// - 手段 / Method：编码 `[[0x0a, 0xff], [0x01, 0x02]]` 比较动作并往返；编码/往返
///   `[u16; 0]`；用 1 个/3 个元素与错误内层长度的值树驱动解码；读取
///   `initial_value`。
///   / Encode `[[0x0a, 0xff], [0x01, 0x02]]`, compare actions and round-trip;
///   encode/round-trip `[u16; 0]`; drive decoders with 1/3 elements and a wrong inner
///   length; read `initial_value`.
/// - 判定 / Criteria：动作依次为 `WriteSeqBegin(2)`、两个字符串 `WriteValue` 与
///   `WriteSeqEnd`；零长数组动作是 `WriteSeqBegin(0)` + `WriteSeqEnd`；错误种类符合
///   预期；初值 `None`。
///   / Actions are `WriteSeqBegin(2)`, two string `WriteValue`s and `WriteSeqEnd`;
///   the zero-length array yields `WriteSeqBegin(0)` + `WriteSeqEnd`; errors match;
///   initial is `None`.
#[test]
fn array_adapter_encode_decode_errors_() {
    let value: [[u8; 2]; 2] = [[0x0au8, 0xffu8], [0x01u8, 0x02u8]];
    assert_eq!(
        encode_actions_::<[[u8; 2]; 2], [Hex; 2]>(&value),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0aff")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0102")),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(roundtrip_global_::<[[u8; 2]; 2], [Hex; 2]>(&value), value);

    let numbers: [u16; 2] = [7u16, 8u16];
    assert_eq!(
        roundtrip_global_::<[u16; 2], [DisplayFromStr; 2]>(&numbers),
        numbers
    );

    let empty: [u16; 0] = [];
    assert_eq!(
        encode_actions_::<[u16; 0], [DisplayFromStr; 0]>(&empty),
        vec![
            EncodeAction::WriteSeqBegin { count: 0 },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<[u16; 0], [DisplayFromStr; 0]>(&empty),
        empty
    );

    // 元素不足（1 个）与多余（3 个）。
    assert_eq!(
        decode_global_::<[[u8; 2]; 2], [Hex; 2]>(&TestVal::Seq(vec![TestVal::Str(String::from(
            "0aff"
        ))])),
        Err(TrMessageError::CountMismatch)
    );
    assert_eq!(
        decode_global_::<[[u8; 2]; 2], [Hex; 2]>(&TestVal::Seq(vec![
            TestVal::Str(String::from("0aff")),
            TestVal::Str(String::from("0102")),
            TestVal::Str(String::from("0304")),
        ])),
        Err(TrMessageError::CountMismatch)
    );

    // 内层 `[u8; 2]` 解码长度不符。
    assert_eq!(
        decode_global_::<[[u8; 2]; 2], [Hex; 2]>(&TestVal::Seq(vec![
            TestVal::Str(String::from("0a")),
            TestVal::Str(String::from("0102")),
        ])),
        Err(TrMessageError::WrongType)
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<[[u8; 2]; 2]> = <[Hex; 2] as TrDecode<[[u8; 2]; 2]>>::initial_value(&ctx_);
    assert_eq!(init_, None);
}

/// 验证数组适配器的自定义 allocator 投影（首元素为容器适配器）。
/// Verify the custom-allocator projection of array adapters (container element
/// adapter).
///
/// - 目标 / Goal：`[Vec<Hex>; 2]` 适配 `[Vec<Vec<u8>, TestAlloc>; 2]`，数组
///   `Alloc` 与元素适配器一致（`TestAlloc`）；`[Hex; 2]` 的 `AdapterDecode` 委托
///   `Hex` 的 Global 投影并继承预算。
///   / `[Vec<Hex>; 2]` adapts `[Vec<Vec<u8>, TestAlloc>; 2]` with the array `Alloc`
///   matching the element adapter (`TestAlloc`); `[Hex; 2]`'s `AdapterDecode`
///   delegates to `Hex`'s Global projection and inherits the budget.
/// - 手段 / Method：构造 `TestAlloc` 元素数组并往返比较切片；以 `TestAlloc` 父上下文
///   调用 `[Hex; 2]` 的 `AdapterDecode::decode_ctx`。
///   / Build a `TestAlloc` element array and round-trip comparing slices; call
///   `[Hex; 2]`'s `AdapterDecode::decode_ctx` with a `TestAlloc` parent.
/// - 判定 / Criteria：解码后元素长度与字节一致；子上下文为 Global 且预算 64。
///   / Decoded element lengths and bytes match; the child context is Global with a
///   64-byte budget.
#[test]
fn array_adapter_custom_allocator_() {
    type Elem = AllocVec<Vec<u8, TestAlloc>, TestAlloc>;
    let mut first: Elem = AllocVec::new_in(TestAlloc);
    let mut leaf: AllocVec<u8, TestAlloc> = AllocVec::new_in(TestAlloc);
    leaf.extend_from_slice(&[0x0au8, 0xffu8]);
    first.push(leaf);
    let second: Elem = AllocVec::new_in(TestAlloc);
    let value: [Elem; 2] = [first, second];

    let decoded: [Elem; 2] = roundtrip_in_::<[Elem; 2], [AdapterVec<Hex>; 2]>(&value);
    assert_eq!(decoded[0].len(), 1);
    assert_eq!(decoded[0][0].as_slice(), &[0x0au8, 0xffu8]);
    assert_eq!(decoded[1].len(), 0);

    let config = config_();
    let ctx_ = DecodeCtx::<TestAlloc, _>::default_alloc(config);
    let init_: Option<[Elem; 2]> =
        <[AdapterVec<Hex>; 2] as TrDecode<[Elem; 2]>>::initial_value(&ctx_);
    assert_eq!(init_, None);

    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ = <[Hex; 2] as AdapterDecode<TestAlloc, [[u8; 2]; 2]>>::decode_ctx(&parent_);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();
}

// ============================================================================
// 元组
// ============================================================================

/// 验证 2/3/4 元组适配器的编解码、计数不符与缺省。
/// Verify 2/3/4-tuple adapter encode/decode, count mismatch and initial value.
///
/// - 目标 / Goal：`(DisplayFromStr, Hex)` 适配 `(u16, Vec<u8>)`；3/4 元组逐位置
///   委托；`Option` 元素可接受 null；元素不足/多余报 `CountMismatch`；
///   `initial_value = None`。
///   / `(DisplayFromStr, Hex)` adapts `(u16, Vec<u8>)`; 3/4-tuples delegate per
///   position; `Option` elements accept null; too few/extra elements yield
///   `CountMismatch`; `initial_value` is `None`.
/// - 手段 / Method：编码 2 元组与 `Option` 元素元组比较动作；往返 2/3/4 元组；用
///   1 个/3 个元素值树解码 2 元组；读取 `initial_value`。
///   / Encode a 2-tuple and a tuple with an `Option` element and compare actions;
///   round-trip 2/3/4-tuples; decode a 2-tuple from 1/3-element trees; read
///   `initial_value`.
/// - 判定 / Criteria：2 元组动作是 `WriteSeqBegin(2)` + 两个字符串 `WriteValue` +
///   `WriteSeqEnd`；`None` 元素写显式 null；各往返相等；计数错误为
///   `CountMismatch`；初值 `None`。
///   / The 2-tuple actions are `WriteSeqBegin(2)`, two string `WriteValue`s and
///   `WriteSeqEnd`; a `None` element writes explicit null; round-trips are equal;
///   count errors are `CountMismatch`; initial is `None`.
#[test]
fn tuple_adapter_encode_decode_errors_() {
    let value: (u16, Vec<u8>) = (7u16, vec![0x0au8]);
    assert_eq!(
        encode_actions_::<(u16, Vec<u8>), (DisplayFromStr, Hex)>(&value),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("7")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0a")),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(
        roundtrip_global_::<(u16, Vec<u8>), (DisplayFromStr, Hex)>(&value),
        value
    );

    let value3: (u16, Vec<u8>, u32) = (7u16, vec![0x0au8], 9u32);
    assert_eq!(
        roundtrip_global_::<(u16, Vec<u8>, u32), (DisplayFromStr, Hex, DisplayFromStr)>(&value3),
        value3
    );

    let value4: (u16, Vec<u8>, u32, u16) = (7u16, vec![0x0au8], 9u32, 11u16);
    assert_eq!(
        roundtrip_global_::<
            (u16, Vec<u8>, u32, u16),
            (DisplayFromStr, Hex, DisplayFromStr, DisplayFromStr),
        >(&value4),
        value4
    );

    // Option 元素：None 写显式 null、解码 null 为 None。
    type OptTuple = (Option<u16>, Vec<u8>);
    type OptAdapter = (Option<DisplayFromStr>, Hex);
    let some_: OptTuple = (Some(7u16), vec![0x0au8]);
    assert_eq!(
        encode_actions_::<OptTuple, OptAdapter>(&some_),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("7")),
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0a")),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );
    let none_: OptTuple = (None, vec![0x0au8]);
    assert_eq!(
        encode_actions_::<OptTuple, OptAdapter>(&none_),
        vec![
            EncodeAction::WriteSeqBegin { count: 2 },
            EncodeAction::WriteValue {
                kind: TokenKind::Unit,
                value: EncodeValue::Null,
            },
            EncodeAction::WriteValue {
                kind: TokenKind::String,
                value: EncodeValue::OwnedString(String::from("0a")),
            },
            EncodeAction::WriteSeqEnd,
        ]
    );
    assert_eq!(roundtrip_global_::<OptTuple, OptAdapter>(&none_), none_);
    assert_eq!(roundtrip_global_::<OptTuple, OptAdapter>(&some_), some_);

    // 元素不足 / 多余。
    assert_eq!(
        decode_global_::<(u16, Vec<u8>), (DisplayFromStr, Hex)>(&TestVal::Seq(vec![TestVal::Str(
            String::from("7")
        ),])),
        Err(TrMessageError::CountMismatch)
    );
    assert_eq!(
        decode_global_::<(u16, Vec<u8>), (DisplayFromStr, Hex)>(&TestVal::Seq(vec![
            TestVal::Str(String::from("7")),
            TestVal::Str(String::from("0a")),
            TestVal::Str(String::from("ff")),
        ])),
        Err(TrMessageError::CountMismatch)
    );

    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let init_: Option<(u16, Vec<u8>)> =
        <(DisplayFromStr, Hex) as TrDecode<(u16, Vec<u8>)>>::initial_value(&ctx_);
    assert_eq!(init_, None);
}

/// 验证元组适配器在自定义 allocator 下的逐位置投影与预算继承。
/// Verify per-position projection and budget inheritance of tuple adapters under a
/// custom allocator.
///
/// - 目标 / Goal：`(Vec<Hex>, DisplayFromStr)` 适配
///   `(Vec<Vec<u8>, TestAlloc>, u16)`，首位置容器使用 `TestAlloc`、第二位置叶子
///   使用 Global；`(DisplayFromStr, Hex)` 的 `AdapterDecode` 委托 Global 投影并
///   继承预算；`(Vec<Hex>, DisplayFromStr)` 的 `AdapterDecode` 克隆父上下文。
///   / `(Vec<Hex>, DisplayFromStr)` adapts `(Vec<Vec<u8>, TestAlloc>, u16)` with the
///   first container on `TestAlloc` and the second leaf on Global;
///   `(DisplayFromStr, Hex)`'s `AdapterDecode` delegates Global and inherits the
///   budget; `(Vec<Hex>, DisplayFromStr)`'s `AdapterDecode` clones the parent.
/// - 手段 / Method：构造 `TestAlloc` 首元素的二元组并往返比较；分别以
///   `TestAlloc` 父上下文调用两种元组的 `AdapterDecode::decode_ctx`。
///   / Build a `TestAlloc` first-element pair and round-trip; call
///   `AdapterDecode::decode_ctx` on both tuples with a `TestAlloc` parent.
/// - 判定 / Criteria：往返后首位置切片一致、第二位置为 `7`；叶子首位置元组的子
///   上下文为 Global、预算 64；容器首位置元组的子上下文为 `TestAlloc`、预算 64。
///   / After round-trip the first slice matches and the second element is `7`; the
///   leaf-first tuple's child context is Global with budget 64; the container-first
///   tuple's child context is `TestAlloc` with budget 64.
#[test]
fn tuple_adapter_custom_allocator_() {
    type Elem = AllocVec<Vec<u8, TestAlloc>, TestAlloc>;
    let mut elems: Elem = AllocVec::new_in(TestAlloc);
    let mut leaf: AllocVec<u8, TestAlloc> = AllocVec::new_in(TestAlloc);
    leaf.extend_from_slice(&[0x0au8, 0xffu8]);
    elems.push(leaf);
    let value: (Elem, u16) = (elems, 7u16);

    let decoded: (Elem, u16) =
        roundtrip_in_::<(Elem, u16), (AdapterVec<Hex>, DisplayFromStr)>(&value);
    assert_eq!(decoded.0.len(), 1);
    assert_eq!(decoded.0[0].as_slice(), &[0x0au8, 0xffu8]);
    assert_eq!(decoded.1, 7u16);

    let config = config_();
    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));
    let child_ =
        <(DisplayFromStr, Hex) as AdapterDecode<TestAlloc, (u16, Vec<u8>)>>::decode_ctx(&parent_);
    assert_eq!(child_.message_config(), config);
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: Global = child_.provider().alloc();

    let child_ =
        <(AdapterVec<Hex>, DisplayFromStr) as AdapterDecode<TestAlloc, (Elem, u16)>>::decode_ctx(
            &parent_,
        );
    assert_eq!(TrDecodeCtx::dynamic_budget(&child_).max_buffer_bytes, 64);
    let _: TestAlloc = child_.provider().alloc();
}

// ============================================================================
// 预算继承与 initial_value 矩阵
// ============================================================================

/// 验证所有 Global 投影适配器都继承父 `DecodeCtx` 的动态预算。
/// Verify every Global-projecting adapter inherits the parent `DecodeCtx` dynamic
/// budget.
///
/// - 目标 / Goal：叶子、`FromInto`/`TryFromInto`、字节数组目标、`Option`、map、set、
///   数组、元组与 `Check` 的 `AdapterDecode` 子上下文都携带父上下文设置的 64 字节
///   预算。
///   / Leaf adapters, `FromInto`/`TryFromInto`, byte array targets, `Option`, map,
///   set, array, tuple and `Check` `AdapterDecode` child contexts all carry the
///   64-byte budget configured on the parent.
/// - 手段 / Method：以 64 字节预算构造 `TestAlloc`（或 Global）父上下文，逐一调用
///   各适配器的 `decode_ctx` 并断言 `dynamic_budget()`。
///   / Build a `TestAlloc` (or Global) parent with a 64-byte budget and call each
///   adapter's `decode_ctx`, asserting `dynamic_budget()`.
/// - 判定 / Criteria：每个子上下文预算均为 64；同 allocator 克隆保留预算。
///   / Every child budget equals 64; same-allocator clones keep the budget.
#[test]
fn adapter_decode_budget_inheritance_() {
    fn expect_budget_(child_budget_: usize) {
        assert_eq!(child_budget_, 64usize);
    }

    let config = config_();
    let parent_ = DecodeCtx::value(config, TestAlloc).with_dynamic_budget(DynamicBudget::new(64));

    expect_budget_(
        TrDecodeCtx::dynamic_budget(
            &<DisplayFromStr as AdapterDecode<TestAlloc, u16>>::decode_ctx(&parent_),
        )
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(
            &<FromInto<Repr> as AdapterDecode<TestAlloc, Port>>::decode_ctx(&parent_),
        )
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(
            &<TryFromInto<Repr> as AdapterDecode<TestAlloc, Narrow>>::decode_ctx(&parent_),
        )
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(&<Hex as AdapterDecode<TestAlloc, [u8; 2]>>::decode_ctx(
            &parent_,
        ))
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(&<Base64 as AdapterDecode<TestAlloc, [u8; 2]>>::decode_ctx(
            &parent_,
        ))
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(
            &<Base64Url as AdapterDecode<TestAlloc, [u8; 2]>>::decode_ctx(&parent_),
        )
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(&<Option<DisplayFromStr> as AdapterDecode<
            TestAlloc,
            Option<u16>,
        >>::decode_ctx(&parent_))
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(&<AdapterBTreeMap<Same, DisplayFromStr> as AdapterDecode<
            TestAlloc,
            StdBTreeMap<String, u16>,
        >>::decode_ctx(&parent_))
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(&<BTreeSet<Hex> as AdapterDecode<
            TestAlloc,
            BTreeSet<Vec<u8>>,
        >>::decode_ctx(&parent_))
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(
            &<[Hex; 2] as AdapterDecode<TestAlloc, [[u8; 2]; 2]>>::decode_ctx(&parent_),
        )
        .max_buffer_bytes,
    );
    expect_budget_(
        TrDecodeCtx::dynamic_budget(&<(DisplayFromStr, Hex) as AdapterDecode<
            TestAlloc,
            (u16, Vec<u8>),
        >>::decode_ctx(&parent_))
        .max_buffer_bytes,
    );

    // 同 allocator 克隆保留预算。
    let vec_child_ = <AdapterVec<Hex> as AdapterDecode<
        TestAlloc,
        AllocVec<AllocVec<u8, TestAlloc>, TestAlloc>,
    >>::decode_ctx(&parent_);
    expect_budget_(TrDecodeCtx::dynamic_budget(&vec_child_).max_buffer_bytes);
    let _: TestAlloc = vec_child_.provider().alloc();

    // `Check` 委托 `Same`：Global 父上下文的克隆保留预算。
    let global_parent_ =
        DecodeCtx::value(config, Global).with_dynamic_budget(DynamicBudget::new(64));
    let check_child_ = <Check<Odd> as AdapterDecode<Global, Repr>>::decode_ctx(&global_parent_);
    expect_budget_(TrDecodeCtx::dynamic_budget(&check_child_).max_buffer_bytes);
}

/// 验证各适配器 `initial_value` 的完整矩阵。
/// Verify the full `initial_value` matrix of the adapters.
///
/// - 目标 / Goal：`Option` 为 `Some(None)`；`Check` 过滤非法初值；`FromInto`/
///   `TryFromInto` 转发内层并转换；`DisplayFromStr`/`Hex`/`Base64`/`Base64Url` 与
///   各容器适配器返回 `None`。
///   / `Option` yields `Some(None)`; `Check` filters invalid initial values;
///   `FromInto`/`TryFromInto` forward and convert; `DisplayFromStr`/`Hex`/`Base64`/
///   `Base64Url` and all container adapters return `None`.
/// - 手段 / Method：构造 Global 上下文，逐一调用 `<Adapter as TrDecode<T>>::initial_value`
///   并比较结果。
///   / Build a Global context and call `<Adapter as TrDecode<T>>::initial_value` for
///   every adapter, comparing results.
/// - 判定 / Criteria：返回值与上述规则逐一相符（`Check<Odd>` 为 `Some(Repr(5))`、
///   `Check<Even>` 为 `None`、`Tiny` 为 `None`、`Narrow` 为 `Some(Narrow(5))` 等）。
///   / Results match the rules (`Check<Odd>` is `Some(Repr(5))`, `Check<Even>` is
///   `None`, `Tiny` is `None`, `Narrow` is `Some(Narrow(5))`, etc.).
#[test]
fn initial_value_matrix_() {
    let config = config_();
    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);

    assert_eq!(
        <DisplayFromStr as TrDecode<u16>>::initial_value(&ctx_),
        None
    );
    assert_eq!(<Hex as TrDecode<Vec<u8>>>::initial_value(&ctx_), None);
    assert_eq!(<Base64 as TrDecode<Vec<u8>>>::initial_value(&ctx_), None);
    assert_eq!(<Base64Url as TrDecode<Vec<u8>>>::initial_value(&ctx_), None);
    assert_eq!(
        <AdapterVec<Hex> as TrDecode<Vec<Vec<u8>>>>::initial_value(&ctx_),
        None
    );
    assert_eq!(
        <BTreeSet<Hex> as TrDecode<BTreeSet<Vec<u8>>>>::initial_value(&ctx_),
        None
    );
    assert_eq!(
        <AdapterBTreeMap<Same, DisplayFromStr> as TrDecode<StdBTreeMap<String, u16>>>::initial_value(
            &ctx_
        ),
        None
    );
    assert_eq!(
        <[Hex; 2] as TrDecode<[[u8; 2]; 2]>>::initial_value(&ctx_),
        None
    );
    assert_eq!(
        <(DisplayFromStr, Hex) as TrDecode<(u16, Vec<u8>)>>::initial_value(&ctx_),
        None
    );

    assert_eq!(
        <Option<DisplayFromStr> as TrDecode<Option<u16>>>::initial_value(&ctx_),
        Some(None)
    );
    assert_eq!(
        <Option<AdapterVec<Hex>> as TrDecode<Option<Vec<Vec<u8>>>>>::initial_value(&ctx_),
        Some(None)
    );
    assert_eq!(
        <FromInto<Repr> as TrDecode<Port>>::initial_value(&ctx_),
        Some(Port(5))
    );
    assert_eq!(
        <TryFromInto<Repr> as TrDecode<Narrow>>::initial_value(&ctx_),
        Some(Narrow(5))
    );
    assert_eq!(
        <TryFromInto<Repr> as TrDecode<Tiny>>::initial_value(&ctx_),
        None
    );
    assert_eq!(
        <Check<Odd> as TrDecode<Repr>>::initial_value(&ctx_),
        Some(Repr(5))
    );
    assert_eq!(<Check<Even> as TrDecode<Repr>>::initial_value(&ctx_), None);
    assert_eq!(
        <Check<NonEmpty, DisplayFromStr> as TrDecode<String>>::initial_value(&ctx_),
        None
    );
}

/// 验证 map 解码的 `NeedEntryOrEnd` key 形状：单 kind 用 `Value`，多候选用 `ValueOneOf`。
/// Verify the `NeedEntryOrEnd` key shape of map decoding: `Value` for a single-kind
/// key and `ValueOneOf` for multi-kind keys.
///
/// - 目标 / Goal：`String` / `u16` key 请求 `ElemKind::Value(String)` /
///   `ElemKind::Value(U16)`（JSON 对象 key 只接受该形状）；`Key`（`u16 | String`）
///   请求 `ElemKind::ValueOneOf(U16 | STRING)`（MP 支持，JSON 报 `UnsupportedMapKey`）。
///   / `String` / `u16` keys request `ElemKind::Value(String)` /
///   `ElemKind::Value(U16)` (JSON object keys only accept this shape); `Key`
///   (`u16 | String`) requests `ElemKind::ValueOneOf(U16 | STRING)` (supported by
///   MP; JSON reports `UnsupportedMapKey`).
/// - 手段 / Method：直接驱动三个 map 解码器的 `start` 与 `MapBegin` 事件，断言返回的
///   `NeedEntryOrEnd` 动作。
///   / Directly drive `start` and a `MapBegin` event on three map decoders and
///   assert the returned `NeedEntryOrEnd` action.
/// - 判定 / Criteria：返回动作与上述 key 形状逐字相等。
///   / The returned actions equal the key shapes above.
#[test]
fn btree_map_key_request_shape_() {
    let config = config_();

    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let mut decoder_ = <AdapterBTreeMap<Same, DisplayFromStr> as TrDecode<
        StdBTreeMap<String, u16>,
    >>::decoder_with_ctx(ctx_);
    assert_eq!(decoder_.start(), DecodeAction::NeedMapBegin);
    let action_ = decoder_
        .on_event(TokenEvent::MapBegin { count: None })
        .expect("MapBegin 应被接受");
    assert_eq!(
        action_,
        DecodeAction::NeedEntryOrEnd {
            key: ElemKind::Value(TokenKind::String),
        }
    );

    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let mut decoder_ =
        <AdapterBTreeMap<Same, DisplayFromStr> as TrDecode<StdBTreeMap<u16, u16>>>::decoder_with_ctx(
            ctx_,
        );
    let action_ = decoder_
        .on_event(TokenEvent::MapBegin { count: None })
        .expect("MapBegin 应被接受");
    assert_eq!(
        action_,
        DecodeAction::NeedEntryOrEnd {
            key: ElemKind::Value(TokenKind::U16),
        }
    );

    let ctx_ = DecodeCtx::<Global, _>::default_alloc(config);
    let mut decoder_ =
        <AdapterBTreeMap<Same, DisplayFromStr> as TrDecode<StdBTreeMap<Key, u16>>>::decoder_with_ctx(
            ctx_,
        );
    let action_ = decoder_
        .on_event(TokenEvent::MapBegin { count: None })
        .expect("MapBegin 应被接受");
    assert_eq!(
        action_,
        DecodeAction::NeedEntryOrEnd {
            key: ElemKind::ValueOneOf(TokenKindMask::U16.union(TokenKindMask::STRING)),
        }
    );
}
