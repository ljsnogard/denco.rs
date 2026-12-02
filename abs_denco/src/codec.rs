use core::borrow::BorrowMut;

/// 类型 `T` 数据的 sans-io 编码器
pub trait TrEncoder<T>
where
    T: ?Sized,
{
    type Machine<'a>: TrEncodeMachine where Self: 'a;

    /// 获取与当前编码器绑定的状态机
    fn machine(&mut self) -> Self::Machine<'_>;
}

/// 类型 `T` 数据的 sans-io 解码器。解码器自身可能持有 IO 或者缓冲区
/// 可以从序列化数据中反序列化出类型 `T`，并暂存在其自身指定的位置。
pub trait TrDecoder<'de, T>
where
    T: ?Sized,
{
    type Machine<'a>: TrDecodeMachine where Self: 'a;
    type Output: 'de + Sized + BorrowMut<T>;

    /// 获取与当前解码器绑定的状态机
    fn machine(&mut self) -> Self::Machine<'_>;

    /// 如果解码器当前状态为已经成功解码，则取出结果，否则返回自身。
    fn try_into_output(self) -> Result<Self::Output, Self> where Self: Sized;
}

pub trait TrEncodeMachine {
    fn feed(&mut self, tx: &mut [u8]) -> EncodeMachineStatus;

    fn status(&mut self) -> EncodeMachineStatus {
        self.feed(&mut [0u8; 0usize])
    }
}

#[derive(Clone, Copy, Debug)]
/// 每步进后的编码器状态
pub enum EncodeMachineStatus {
    /// 编码未完成，需要继续调用 feed 喂入输出缓冲，给出目前已累计消耗多少字节，以及还需要多少字节，
    Progress {
        /// 本次从 feed 返回时输入的 tx 消耗了多少
        written: usize,
        /// 仍需要喂入的字节数量，用 0 表示不确定
        needed: usize,
    },
    /// 编码已完成
    Success {
        /// 本次从 feed 返回时输入的 tx 消耗了多少
        written: usize,
        /// 至完成时出累计消耗了多少字节
        sum: usize,
    },
}

pub trait TrDecodeMachine {
    fn feed(&mut self, rx: &[u8]) -> DecodeMachineStatus;

    fn status(&mut self) -> DecodeMachineStatus {
        self.feed(&[0u8; 0usize])
    }
}

#[derive(Debug)]
pub enum DecodeMachineStatus {
    /// 解码未完成，需要继续调用 feed 喂入输入数据
    Progress {
        /// 本次返回时已从 rx 读取字节数量
        read: usize,
        /// 仍需要喂入的字节数量，用 0 表示不确定
        needed: usize,
    },
    /// 解码失败，，以及错误时输入的缓冲区的偏移位置
    Failure {
        /// 本次失败时已从 rx 读取字节数量（也即非法输入的偏移量）
        read: usize,
        /// 自状态机开始以来至失败时累计消耗字节数量
        sum: usize,
    },
    /// 解码成功，给出累计消耗了多少字节，以及完成时输入的缓冲区消耗了多少
    Success {
        /// 本次返回时已从 rx 读取字节数量
        read: usize,
        /// 自状态机开始以来累计消耗字节数量
        sum: usize,
    },
}

impl EncodeMachineStatus {
    pub const fn written_count(&self) -> usize {
        match self {
            Self::Progress { written, needed: _ } => *written,
            Self::Success { written, sum: _ } => *written,
        }
    }

    pub const fn needed_count(&self) -> Option<usize> {
        match self {
            Self::Progress { written: _, needed } => Option::Some(*needed),
            Self::Success { written: _, sum: _ } => Option::None,
        }
    }

    pub const fn total_consumed(&self) -> Option<usize> {
        if let Self::Success { written: _, sum } = self {
            Option::Some(*sum)
        } else {
            Option::None
        }
    }
}

impl DecodeMachineStatus {
    pub const fn read_count(&self) -> usize {
        match self {
            Self::Progress { read, needed: _ } => *read,
            Self::Failure { read, sum: _ } => *read,
            Self::Success { read, sum: _ } => *read,
        }
    }

    pub const fn needed_count(&self) -> Option<usize> {
        if let Self::Progress { read: _, needed } = self {
            Option::Some(*needed)
        } else {
            Option::None
        }
    }

    pub const fn total_consumed(&self) -> Option<usize> {
        if let Self::Success { read: _, sum } = self {
            Option::Some(*sum)
        } else {
            Option::None
        }
    }
}

/// 仅用于探索同步和异步下的代码模式
#[cfg(test)]
mod _example {
    use core::{fmt, mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};

    use abs_buff::{
        Demand, SliceBuffRead, TrBuffRead, TrBuffTryRead, TrBuffTryWrite, TrBuffWrite,
        buffer::{TrSegmMut, TrSegmRef},
        error::TrTaggedError,
    };
    use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
    use std::{io::BufReader, vec::Vec};

    use super::*;

    /// 以同步的方式写入到 `std::io::Write`
    #[allow(unused)]
    fn encode_to_buff<E, T, W>(
        encoder: &mut E,
        buff_w: &mut W,
    ) -> Result<usize, std::io::Error>
    where
        E: TrEncoder<T>,
        T: ?Sized,
        W: std::io::Write,
    {
        let mut machine = encoder.machine();
        // 缓冲空间大小 64字节是随便写的，
        // 实际上对于 messagepack 格式，最多 9字节就足够了
        let mut buff = [0u8; 64usize];
        let mut pending = 0usize;
        loop {
            let st = machine.feed(&mut buff[pending..]);
            match st {
                EncodeMachineStatus::Progress { written, needed } => {
                    debug_assert!(pending + written <= buff.len());
                    pending += written;
                    if pending == buff.len() {
                        buff_w.write_all(&buff[..pending])?;
                        pending = 0
                    }
                }
                EncodeMachineStatus::Success { written, sum } => {
                    debug_assert!(pending + written <= buff.len());
                    pending += written;
                    buff_w.write_all(&buff[..pending])?;
                    break Result::Ok(sum);
                }
            }
        }
    }

    /// 以异步的方式写入到 `abs_buff::TrBuffWrite<u8>`
    #[allow(unused)]
    async fn encode_to_buffex_async<E, T, W, C>(
        encoder: &mut E,
        buff_w: &mut W,
        cancel: C,
    ) -> Result<usize, <W as TrBuffTryWrite<u8>>::Err>
    where
        E: TrEncoder<T>,
        T: ?Sized,
        W: TrBuffWrite<u8>,
        C: TrCancellationToken,
    {
        let mut machine = encoder.machine();
        let mut st = machine.status();
        loop {
            // 先根据编码状态机的状态，决定该继续编码还是返回编码成功
            if let Option::Some(needed) = st.needed_count() {
                // 根据编码所需的最多字节数，向 buff 借用编码缓冲
                let demand = Demand::no_more_than(needed);
                let mut x = buff_w
                    .write_async(&demand)
                    .may_cancel_with(cancel.child_token())
                    .await;
                if let Option::Some(segm) = x.as_mut().pick_left() {
                    // 从 buff 借出来的缓冲可能包含多段连续内存，尽量都喂给编码状态机
                    'segm_loop:
                    while let Option::Some(mut dst_segm) = segm.first_segm_mut() {
                        let mut buff = dst_segm.into_manual_commit();
                        let tx = unsafe {
                            let p = &mut buff.deref_mut()[0] as *mut MaybeUninit<u8> as *mut u8;
                            &mut *slice_from_raw_parts_mut(p, buff.len())
                        };
                        st = machine.feed(tx);
                        // 每次投喂缓冲区都要及时提交
                        let _ = unsafe { buff.commit_unchecked(st.written_count()) };
                        // total_consumed 不为空，即编码已完成，这里跳出 segm_loop 执行后续动作
                        if st.total_consumed().is_some() {
                            break 'segm_loop;
                        }
                    }
                }
                if let Option::Some(err) = x.pick_right() && err.err_tag().should_terminate() {
                    return Result::Err(err);
                }
            }
            // total_consumed 不为空，即编码已完成
            if let Option::Some(consumed) = st.total_consumed() {
                return Result::Ok(consumed)
            }
        }
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // 解码驱动
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /// 驱动层错误：把 sans-io 状态机的状态与底层设备的错误统一成一种结果。
    ///
    /// 状态机本身不携带错误载荷（[`DecodeMachineStatus::Failure`] 只给出偏移量），
    /// 因此「输入非法」由驱动层包装；底层 IO 错误则原样保留在 [`Self::Io`] 中。
    #[derive(Debug)]
    enum DecodeDriveError<TyIoErr> {
        /// 状态机判定输入非法：`read` 是本次失败时读取的字节数（非法输入偏移），
        /// `sum` 是自解码开始以来累计读取的字节数。
        InvalidInput { read: usize, sum: usize },
        /// 输入已经结束，但状态机还没有完成解码。
        UnexpectedEof,
        /// 窗口里有数据，状态机却一个字节都没消费。
        ///
        /// sans-io 契约要求状态机保存偏解析状态、按字节可恢复；若它拒绝部分
        /// 消费，驱动无法从「借出窗口」的设备拿到更多连续输入，继续循环只会空转。
        Stalled,
        /// 状态机报告成功，但解码器无法交出结果（`try_into_output` 返回自身）。
        Incomplete,
        /// 底层设备返回的错误。
        Io(TyIoErr),
    }

    impl<TyIoErr> fmt::Display for DecodeDriveError<TyIoErr>
    where
        TyIoErr: fmt::Display,
    {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::InvalidInput { read, sum } => write!(
                    f,
                    "解码状态机在第 {read} 字节处拒绝输入（累计 {sum} 字节）"
                ),
                Self::UnexpectedEof => f.write_str("输入已结束，但解码尚未完成"),
                Self::Stalled => f.write_str("非空输入窗口上解码状态机没有任何推进"),
                Self::Incomplete => f.write_str("解码状态机报告成功，却未能交出结果"),
                Self::Io(err) => write!(f, "底层设备错误：{err}"),
            }
        }
    }

    impl<TyIoErr> std::error::Error for DecodeDriveError<TyIoErr>
    where
        TyIoErr: std::error::Error + 'static,
    {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                Self::Io(err) => Option::Some(err),
                _ => Option::None,
            }
        }
    }

    /// 同步反序列化：从 [`std::io::BufRead`] 借窗口，驱动 sans-io 解码状态机。
    ///
    /// 与异步版本唯一的区别是「窗口从哪来、如何提交消费量」：
    ///
    /// * [`BufRead::fill_buf`] 借出当前已缓冲的连续切片；
    /// * [`TrDecodeMachine::feed`] 返回 `read`，即它真正消费掉的前缀长度；
    /// * [`BufRead::consume`] 只提交这 `read` 个字节，窗口里未消费的尾巴仍留在
    ///   `BufRead` 内部，下一次（或下一条消息）还能继续读。
    ///
    /// 这也是这里用 `BufRead` 而不是裸 [`std::io::Read`] 的原因：`Read` 只能把
    /// 数据读进调用方自己的缓冲，一旦一次 `read` 越过了消息边界，多读出来的
    /// lookahead 就没有地方可还，流式解码下一条消息时会直接丢失。
    ///
    /// # Errors
    ///
    /// * [`DecodeDriveError::Io`]：`fill_buf` 失败；
    /// * [`DecodeDriveError::UnexpectedEof`]：读端结束但状态机未完成；
    /// * [`DecodeDriveError::InvalidInput`]：状态机判定输入非法；
    /// * [`DecodeDriveError::Stalled`]：非空窗口上状态机拒绝消费任何字节；
    /// * [`DecodeDriveError::Incomplete`]：状态机成功但解码器给不出输出。
    #[allow(unused)]
    fn decode_from_reader_<D, T, R>(
        mut decoder: D,
        buff_r: &mut R,
    ) -> Result<D::Output, DecodeDriveError<std::io::Error>>
    where
        D: TrDecoder<T>,
        T: ?Sized,
        R: std::io::BufRead,
    {
        let mut machine = decoder.machine();
        let mut st = machine.status();
        let outcome = loop {
            match &st {
                // 还没有解完，继续向设备借输入窗口
                DecodeMachineStatus::Progress { read: _, needed: _ } => {}
                DecodeMachineStatus::Failure { read, sum } => {
                    break Result::Err(DecodeDriveError::InvalidInput {
                        read: *read,
                        sum: *sum,
                    });
                }
                DecodeMachineStatus::Success { read: _, sum: _ } => break Result::Ok(()),
            }
            // 窗口的生命周期只到本次 feed 为止；`consume` 之后下一次 fill_buf
            // 会从新的位置继续暴露内部缓冲。
            let window = match buff_r.fill_buf() {
                Result::Ok(window) => window,
                Result::Err(err) => break Result::Err(DecodeDriveError::Io(err)),
            };
            let window_len = window.len();
            if window_len == 0 {
                break Result::Err(DecodeDriveError::UnexpectedEof);
            }
            st = machine.feed(window);
            let read = st.read_count();
            if read > window_len {
                // 状态机谎报了消费量：继续 consume 会越过窗口边界。
                break Result::Err(DecodeDriveError::Stalled);
            }
            // 只提交状态机实际消费的前缀，未消费的尾巴留在 buff_r 中。
            buff_r.consume(read);
            if read == 0 && matches!(&st, DecodeMachineStatus::Progress { .. }) {
                break Result::Err(DecodeDriveError::Stalled);
            }
        };
        // 状态机借用了 decoder，交出结果前必须先释放它。
        drop(machine);
        match outcome {
            Result::Ok(()) => decoder
                .try_into_output()
                .map_err(|_| DecodeDriveError::Incomplete),
            Result::Err(err) => Result::Err(err),
        }
    }

    /// 异步反序列化：从 [`abs_buff::TrBuffRead`] 借可读段，驱动同一个解码状态机。
    ///
    /// 结构与同步版本一一对应，只是「借窗口 / 提交消费量」换成了 abs_buff 的
    /// 段语义：
    ///
    /// * [`TrBuffRead::read_async`] 借出一个逻辑上的可读段；一个段在物理上可能
    ///   由多段连续内存组成（例如环形缓冲跨末端），用 [`TrSegmRef::first_segm_ref`]
    ///   逐段取出；
    /// * 每段 [`TrSegmRef::into_manual_commit`] 之后把连续切片喂给
    ///   [`TrDecodeMachine::feed`]，再按返回的 `read` 用
    ///   [`ManualCommitSegmRef::commit`](abs_buff::buffer::ManualCommitSegmRef::commit)
    ///   提交。段 drop 时通过 `TrReclaim` 把消费量交还设备，未消费的尾巴留在设备里。
    ///
    /// 与编码示例一样，这里用 `needed_count()` 指导设备借多少：`needed == 0`
    /// 表示「不确定」，此时让设备尽量多借一些（`no_more_than(usize::MAX)`）。
    ///
    /// # Errors
    ///
    /// * [`DecodeDriveError::Io`]：设备返回终止性错误（`err_tag().should_terminate()`）；
    ///   `Drained` / `Unsatisfied` 这类可重试错误会被驱动循环消化；
    /// * 其余同 [`decode_from_reader_`]。
    #[allow(unused)]
    async fn decode_from_buff_async_<D, T, R, C>(
        mut decoder: D,
        buff_r: &mut R,
        cancel: C,
    ) -> Result<D::Output, DecodeDriveError<<R as TrBuffTryRead<u8>>::Err>>
    where
        D: TrDecoder<T>,
        T: ?Sized,
        R: TrBuffRead<u8>,
        C: TrCancellationToken,
    {
        let mut machine = decoder.machine();
        let mut st = machine.status();
        let outcome = 'drive: loop {
            match &st {
                DecodeMachineStatus::Progress { read: _, needed: _ } => {}
                DecodeMachineStatus::Failure { read, sum } => {
                    break Result::Err(DecodeDriveError::InvalidInput {
                        read: *read,
                        sum: *sum,
                    });
                }
                DecodeMachineStatus::Success { read: _, sum: _ } => break Result::Ok(()),
            }
            // 按状态机给出的缺口借窗口；`needed == 0` 表示不确定需要多少，
            // 此时让设备借出它当前能借出的全部。
            let demand = match st.needed_count() {
                Option::Some(needed) if needed > 0 => Demand::no_more_than(needed),
                _ => Demand::no_more_than(usize::MAX),
            };
            let mut x = buff_r
                .read_async(&demand)
                .may_cancel_with(cancel.child_token())
                .await;
            if let Option::Some(segm) = x.as_mut().pick_left() {
                let mut fed = 0usize;
                let mut consumed = 0usize;
                // 一个可读窗口可能由多段连续内存组成；逐段喂给状态机，
                // 每段只提交它实际消费的字节数。
                while let Option::Some(piece) = segm.first_segm_ref() {
                    let manual = piece.into_manual_commit();
                    let piece_len = manual.len();
                    st = machine.feed(&manual[..]);
                    let read = st.read_count();
                    if read > piece_len {
                        // 状态机谎报了消费量；按 0 提交，段原样返回并回收 0。
                        let _ = manual.commit(0usize);
                        break 'drive Result::Err(DecodeDriveError::Stalled);
                    }
                    // 提交失败也不会越过段边界（上面已检查），段 drop 时回收 0。
                    let _ = manual.commit(read);
                    fed += piece_len;
                    consumed += read;
                    if !matches!(&st, DecodeMachineStatus::Progress { .. }) {
                        break;
                    }
                }
                if fed > 0 && consumed == 0 &&
                    matches!(&st, DecodeMachineStatus::Progress { .. })
                {
                    // 有数据可读、状态机却一个字节都没吃下：它要求一次性拿到
                    // 比当前连续窗口更长的输入，违反了「可部分消费」的约定。
                    // 此时再借也只会拿到同一段数据，直接报错而不是空转。
                    break 'drive Result::Err(DecodeDriveError::Stalled);
                }
            }
            if let Option::Some(err) = x.pick_right() && err.err_tag().should_terminate() &&
                matches!(&st, DecodeMachineStatus::Progress { .. })
            {
                // 只在「仍然缺输入」时上报终止性错误。已经成功解出完整值时，
                // 随数据一起到来的错误（例如环形缓冲在 EOF 时交付最后一段并
                // 附带 `Closing`）不应吞掉结果；状态机已判失败时则以状态机的
                // `InvalidInput` 为准。
                break 'drive Result::Err(DecodeDriveError::Io(err));
            }
            // 可重试错误（`Drained` / `Unsatisfied`）与「输入还不够」都回到
            // 顶部：重新观察状态机，再决定借多少。
        };
        // 状态机借用了 decoder，交出结果前必须先释放它。
        drop(machine);
        match outcome {
            Result::Ok(()) => decoder
                .try_into_output()
                .map_err(|_| DecodeDriveError::Incomplete),
            Result::Err(err) => Result::Err(err),
        }
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // 用同一个最小状态机验证两个驱动
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /// 示例状态机的阶段：1 字节长度前缀 → 正文 → 完成。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MockStage {
        Header,
        Body { len_: usize },
        Done,
    }

    /// 示例解码器：既承载状态机的可变状态，也承载最终结果。
    ///
    /// 与真实解码器一样，状态机只是 `&mut self` 的一个视图（[`TrDecoder::machine`]），
    /// 结果留在解码器里，由 [`TrDecoder::try_into_output`] 在成功后取出。
    struct MockDecoder {
        stage_: MockStage,
        body_: Vec<u8>,
        total_: usize,
    }

    impl MockDecoder {
        /// 构造一个从「长度前缀」开始的新解码器。
        fn new_() -> Self {
            MockDecoder {
                stage_: MockStage::Header,
                body_: Vec::new(),
                total_: 0,
            }
        }
    }

    impl TrDecoder<[u8]> for MockDecoder {
        type Machine<'a> = MockDecodeMachine<'a>;
        type Output = Vec<u8>;

        fn machine(&mut self) -> MockDecodeMachine<'_> {
            MockDecodeMachine { decoder_: self }
        }

        fn try_into_output(self) -> Result<Self::Output, Self> {
            if self.stage_ == MockStage::Done {
                Result::Ok(self.body_)
            } else {
                Result::Err(self)
            }
        }
    }

    /// 极简 sans-io 状态机：只做增量解析，不接触任何 IO。
    ///
    /// 它按 sans-io 契约保存偏解析状态：`feed` 可以只消费输入的一部分，
    /// 下次从剩余位置继续；`read` 是本调用消费的字节数，`sum` 是累计消费量。
    struct MockDecodeMachine<'a> {
        decoder_: &'a mut MockDecoder,
    }

    impl TrDecodeMachine for MockDecodeMachine<'_> {
        fn feed(&mut self, rx: &[u8]) -> DecodeMachineStatus {
            let mut read = 0usize;
            loop {
                match self.decoder_.stage_ {
                    MockStage::Header => {
                        let Option::Some(&len) = rx.get(read) else {
                            return DecodeMachineStatus::Progress { read, needed: 1 };
                        };
                        read += 1;
                        self.decoder_.total_ += 1;
                        self.decoder_.stage_ = if len == 0 {
                            MockStage::Done
                        } else {
                            MockStage::Body { len_: len as usize }
                        };
                    }
                    MockStage::Body { len_ } => {
                        let missing = len_ - self.decoder_.body_.len();
                        let take = core::cmp::min(missing, rx.len() - read);
                        self.decoder_.body_.extend_from_slice(&rx[read..read + take]);
                        read += take;
                        self.decoder_.total_ += take;
                        if self.decoder_.body_.len() == len_ {
                            self.decoder_.stage_ = MockStage::Done;
                        } else {
                            let missing = len_ - self.decoder_.body_.len();
                            return DecodeMachineStatus::Progress {
                                read,
                                needed: missing,
                            };
                        }
                    }
                    MockStage::Done => {
                        return DecodeMachineStatus::Success {
                            read,
                            sum: self.decoder_.total_,
                        };
                    }
                }
            }
        }
    }

    /// 轮询一个总会被立即就绪的 future，避免为示例引入异步运行时。
    ///
    /// 本测试的设备是 [`SliceBuffRead`]，它的 `read_async` 返回立即就绪的
    /// [`abs_buff::ReadySegm`]；因此这里只需用 noop waker 驱动，并在轮询次数
    /// 超限时报错，避免死循环。
    fn block_on_<F>(fut: F) -> F::Output
    where
        F: core::future::Future,
    {
        let mut fut = core::pin::pin!(fut);
        let waker = core::task::Waker::noop();
        let mut cx = core::task::Context::from_waker(waker);
        for _ in 0..1024usize {
            if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
                return output;
            }
        }
        panic!("future 在 1024 次轮询内仍未就绪");
    }

    /// 验证同步与异步驱动共用同一个解码状态机，且都只提交一条消息的字节。
    /// Verify the sync and async drivers share one decode state machine and
    /// commit only the bytes of one message.
    ///
    /// - 测试目标 / Goal：`decode_from_reader_`（`BufRead::fill_buf` +
    ///   `consume`）与 `decode_from_buff_async_`（`TrBuffRead` 借段 +
    ///   `commit`）驱动同一个 `MockDecodeMachine` 时结果一致；越过消息边界的
    ///   lookahead 不会被吞掉，所以同一数据源可以连续解出两条消息。
    ///   / Both drivers drive the same `MockDecodeMachine` and produce identical
    ///   results; lookahead past a message boundary is not swallowed, so two
    ///   back-to-back messages decode from one source.
    ///
    /// - 测试手段 / Method：数据源为两条首尾相接的「1 字节长度 + 正文」消息
    ///   `\x02AB\x03CDE`；同步侧用容量 2 的 `BufReader` 强制短窗口，异步侧用
    ///   `SliceBuffRead`（立即就绪），两侧各自连续解码两次。
    ///   / The source is `\x02AB\x03CDE`; the sync side uses a `BufReader` with
    ///   capacity 2 to force short windows, the async side uses a slice-backed
    ///   `SliceBuffRead`; each side decodes twice.
    ///
    /// - 判定标准 / Criteria：两侧第一次都得到 `b"AB"`、第二次都得到 `b"CDE"`；
    ///   第二次能成功即证明第一条消息之后剩余的字节没有被驱动消费掉。
    ///   / Both sides yield `b"AB"` then `b"CDE"`; a successful second decode
    ///   proves the bytes after the first message were not consumed early.
    #[test]
    fn sync_and_async_drivers_share_one_machine_() {
        let wire: &[u8] = b"\x02AB\x03CDE";

        // -- 同步：容量 2 的 BufReader，强制把一条消息切成多个窗口 --
        let mut reader = BufReader::with_capacity(2usize, wire);
        let first = decode_from_reader_(MockDecoder::new_(), &mut reader)
            .unwrap_or_else(|err| panic!("同步解码第一条消息失败：{err}"));
        assert_eq!(first.as_slice(), b"AB");
        let second = decode_from_reader_(MockDecoder::new_(), &mut reader)
            .unwrap_or_else(|err| panic!("同步解码第二条消息失败：{err}"));
        assert_eq!(second.as_slice(), b"CDE");

        // -- 异步：切片设备立即就绪，无需运行时 --
        let mut buff_r = SliceBuffRead::new(wire);
        let first = block_on_(decode_from_buff_async_(
            MockDecoder::new_(),
            &mut buff_r,
            NonCancellableToken::new(),
        ))
        .unwrap_or_else(|err| panic!("异步解码第一条消息失败：{err}"));
        assert_eq!(first.as_slice(), b"AB");
        let second = block_on_(decode_from_buff_async_(
            MockDecoder::new_(),
            &mut buff_r,
            NonCancellableToken::new(),
        ))
        .unwrap_or_else(|err| panic!("异步解码第二条消息失败：{err}"));
        assert_eq!(second.as_slice(), b"CDE");
    }
}
