//! 序列类容器适配器（`Vec` / `BTreeSet` / 数组）复用的编码与解码骨架。
//!
//! 本模块不导出到公共 API：
//!
//! - [`SeqEncoder_`]：按 `WriteSeqBegin` → 逐元素子 generator → `WriteSeqEnd`
//!   写出序列；元素子机由工厂闭包构造，借用源容器中的元素（无缓冲）。
//! - [`SeqDecoder_`]：按 `NeedSeqBegin` → 反复 `NeedElemOrEnd`（元素子机起始动作
//!   经 [`elem_or_end_request_`] 转换）→ `SeqEnd` 收尾；输出缓冲由
//!   [`SeqSink_`] 抽象（`Vec`、`BTreeSet`、定长数组各自实现）。
//!
//! 定长容器（数组）在收满元素后返回 [`DecodeAction::NeedSeqEnd`]，不使用
//! `NeedElemOrEnd` 请求额外元素；`SeqBegin { count: Some(c) }` 与长度不符或元素数
//! 不足时报 [`TrMessageError::CountMismatch`]。

use core::marker::PhantomData;

use crate::message::{
    DecodeAction, EncodeAck, EncodeAction, MessageConfig, TagWidth, TokenEvent, TrMessageDecoder,
    TrMessageEncoder, TrMessageError,
};

use super::wire_::elem_or_end_request_;

/// 序列编码状态机的阶段。
pub(crate) enum SeqEncState_<D> {
    /// 尚未发出 `WriteSeqBegin`。
    Start,
    /// 等待构造下一个元素子机（或序列已耗尽）。
    Next,
    /// 当前元素子机活跃。
    Child(D),
    /// 正在等待 `WriteSeqEnd` 的 ack。
    End,
    /// 已全部完成。
    Done,
}

/// 把借用源容器的元素逐个交给子 generator 的序列编码器。
///
/// `V` 是逻辑源容器类型（用于 [`TrMessageEncoder::Value`]），`T` 是元素类型；
/// `I` 产出 `&'v T`（`Vec::iter` / `BTreeSet::iter` / 数组切片迭代器），`F` 用
/// 元素适配器构造子 generator。
pub(crate) struct SeqEncoder_<'v, V: ?Sized, T, I, F, D>
where
    T: 'v,
    I: Iterator<Item = &'v T>,
    F: Fn(&'v T, MessageConfig) -> D,
    D: TrMessageEncoder<'v, Value = T>,
{
    count_: usize,
    iter_: I,
    config_: MessageConfig,
    factory_: F,
    state_: SeqEncState_<D>,
    marker_: PhantomData<&'v (T, V)>,
}

impl<'v, V: ?Sized, T, I, F, D> SeqEncoder_<'v, V, T, I, F, D>
where
    T: 'v,
    I: Iterator<Item = &'v T>,
    F: Fn(&'v T, MessageConfig) -> D,
    D: TrMessageEncoder<'v, Value = T>,
{
    /// 用序列长度、元素迭代器、消息配置与元素子机工厂构造编码器。
    pub(crate) fn new_(count_: usize, iter_: I, config_: MessageConfig, factory_: F) -> Self {
        SeqEncoder_ {
            count_,
            iter_,
            config_,
            factory_,
            state_: SeqEncState_::Start,
            marker_: PhantomData,
        }
    }
}

impl<'v, V: ?Sized + 'v, T, I, F, D> TrMessageEncoder<'v> for SeqEncoder_<'v, V, T, I, F, D>
where
    T: 'v,
    I: Iterator<Item = &'v T>,
    F: Fn(&'v T, MessageConfig) -> D,
    D: TrMessageEncoder<'v, Value = T>,
{
    type Value = V;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'v> {
        loop {
            match &mut self.state_ {
                SeqEncState_::Start => {
                    self.state_ = SeqEncState_::Next;
                    return EncodeAction::WriteSeqBegin { count: self.count_ };
                }
                SeqEncState_::Next => match self.iter_.next() {
                    Some(element) => {
                        let child = (self.factory_)(element, self.config_);
                        self.state_ = SeqEncState_::Child(child);
                    }
                    None => self.state_ = SeqEncState_::End,
                },
                SeqEncState_::Child(_) => {
                    let action = match &mut self.state_ {
                        SeqEncState_::Child(child) => child.next(),
                        _ => return EncodeAction::Done,
                    };
                    if !matches!(action, EncodeAction::Done) {
                        return action;
                    }
                    self.state_ = SeqEncState_::Next;
                }
                SeqEncState_::End => return EncodeAction::WriteSeqEnd,
                SeqEncState_::Done => return EncodeAction::Done,
            }
        }
    }

    fn ack(&mut self, ack: EncodeAck) {
        match &mut self.state_ {
            SeqEncState_::Child(child) => child.ack(ack),
            _ => {
                if matches!(self.state_, SeqEncState_::End) && ack == EncodeAck::SeqEnd {
                    self.state_ = SeqEncState_::Done;
                }
            }
        }
    }
}

/// 序列解码的输出缓冲抽象。
pub(crate) trait SeqSink_<T>: Sized {
    /// 解码产物（`Vec<T, AOuter>` / `BTreeSet<T>` / `[T; N]`）。
    type Output;

    /// 收到 `SeqBegin` 时初始化缓冲；`count` 是格式声明的元素数（未知为 `None`）。
    ///
    /// # Errors
    ///
    /// 定长容器在 `count` 与长度不符时返回 [`TrMessageError::CountMismatch`]。
    fn begin_(&mut self, count: Option<usize>) -> Result<(), TrMessageError>;

    /// 追加一个已完成解码的元素。
    ///
    /// # Errors
    ///
    /// 定长容器超出长度时返回 [`TrMessageError::CountMismatch`]。
    fn push_(&mut self, value: T) -> Result<(), TrMessageError>;

    /// 是否已收满固定数量的元素（仅定长容器返回 `true`）。
    fn elements_full_(&self) -> bool {
        false
    }

    /// 收尾并产出容器；元素数不足时返回 [`TrMessageError::CountMismatch`]。
    ///
    /// # Errors
    ///
    /// 缓冲不完整或定长容器未收满时返回错误。
    fn finish_(self) -> Result<Self::Output, TrMessageError>;
}

/// 通用的序列解码状态机：驱动元素子机并把输出交给 [`SeqSink_`]。
pub(crate) struct SeqDecoder_<T, S, D, F>
where
    S: SeqSink_<T>,
    D: TrMessageDecoder<Output = T>,
    F: Fn() -> D,
{
    factory_: F,
    sink_: Option<S>,
    opened_: bool,
    child_: Option<D>,
    child_started_: bool,
    got_: Option<S::Output>,
}

impl<T, S, D, F> SeqDecoder_<T, S, D, F>
where
    S: SeqSink_<T>,
    D: TrMessageDecoder<Output = T>,
    F: Fn() -> D,
{
    /// 用元素子机工厂与空 sink 构造解码器。
    pub(crate) fn new_(factory_: F, sink_: S) -> Self {
        SeqDecoder_ {
            factory_,
            sink_: Some(sink_),
            opened_: false,
            child_: None,
            child_started_: false,
            got_: None,
        }
    }

    /// 构造下一个元素子机并返回对应的 `NeedElemOrEnd` 请求。
    fn begin_next_(&mut self) -> Result<DecodeAction, TrMessageError> {
        let child = (self.factory_)();
        let request = elem_or_end_request_(child.start())?;
        self.child_ = Some(child);
        self.child_started_ = false;
        Ok(request)
    }
}

impl<T, S, D, F> TrMessageDecoder for SeqDecoder_<T, S, D, F>
where
    S: SeqSink_<T>,
    D: TrMessageDecoder<Output = T>,
    F: Fn() -> D,
{
    type Output = S::Output;

    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn start(&self) -> DecodeAction {
        if self.got_.is_some() {
            return DecodeAction::Done;
        }
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        if self.got_.is_some() {
            return Err(TrMessageError::UnexpectedToken);
        }
        if !self.opened_ {
            let TokenEvent::SeqBegin { count } = event else {
                return Err(TrMessageError::UnexpectedToken);
            };
            let mut sink = self.sink_.take().ok_or(TrMessageError::UnexpectedToken)?;
            let begin = sink.begin_(count);
            self.sink_ = Some(sink);
            begin?;
            self.opened_ = true;
            if self.sink_.as_ref().is_some_and(SeqSink_::elements_full_) {
                return Ok(DecodeAction::NeedSeqEnd);
            }
            return self.begin_next_();
        }
        if !self.child_started_ && matches!(event, TokenEvent::SeqEnd) {
            let sink = self.sink_.take().ok_or(TrMessageError::UnexpectedToken)?;
            let output = sink.finish_()?;
            self.got_ = Some(output);
            return Ok(DecodeAction::Done);
        }
        let action = match self.child_.as_mut() {
            Some(child) => child.on_event(event)?,
            None => return Err(TrMessageError::UnexpectedToken),
        };
        self.child_started_ = true;
        if !matches!(action, DecodeAction::Done) {
            return Ok(action);
        }
        let child = self.child_.take().ok_or(TrMessageError::UnexpectedToken)?;
        let value = child
            .finish()
            .map_err(|_| TrMessageError::UnexpectedToken)?;
        let sink = self.sink_.as_mut().ok_or(TrMessageError::UnexpectedToken)?;
        sink.push_(value)?;
        if sink.elements_full_() {
            // 固定长度容器收满后不再重建子机；清掉子机开始标志，使随后的
            // `SeqEnd` 走收尾分支。
            self.child_started_ = false;
            return Ok(DecodeAction::NeedSeqEnd);
        }
        self.begin_next_()
    }

    fn finish(self) -> Result<Self::Output, Self> {
        match self.got_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}
