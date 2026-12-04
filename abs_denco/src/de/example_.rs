//! 解码驱动的同步/异步/零拷贝写法探索。

use core::{convert::Infallible, fmt};

use abs_buff::{
    Demand, SliceBuffRead, TrBuffRead, TrBuffTryRead, buffer::TrSegmRef, error::TrTaggedError,
};
use abs_cancel::{NonCancellableToken, TrCancellationToken, TrMayCancel};
use std::{io::BufReader, vec::Vec};

use super::*;

/// 驱动层错误：把 sans-io 状态机的状态与底层设备的错误统一成一种结果。
///
/// 格式错误由状态机通过 `feed` 返回，并携带 `read`/`sum`；这里只负责包装。
#[derive(Debug)]
enum DecodeDriveError<TyDecErr, TyIoErr> {
    /// 状态机报告解码错误；偏移量由错误自身携带。
    Machine(TyDecErr),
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

impl<TyDecErr, TyIoErr> fmt::Display for DecodeDriveError<TyDecErr, TyIoErr>
where
    TyDecErr: TrDecodeError,
    TyIoErr: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine(err) => write!(
                f,
                "解码失败于偏移 {}（累计 {} 字节）：{err}",
                err.read(),
                err.sum()
            ),
            Self::UnexpectedEof => f.write_str("输入已结束，但解码尚未完成"),
            Self::Stalled => f.write_str("非空输入窗口上解码状态机没有任何推进"),
            Self::Incomplete => f.write_str("解码状态机报告成功，却未能交出结果"),
            Self::Io(err) => write!(f, "底层设备错误：{err}"),
        }
    }
}

impl<TyDecErr, TyIoErr> std::error::Error for DecodeDriveError<TyDecErr, TyIoErr>
where
    TyDecErr: TrDecodeError + 'static,
    TyIoErr: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Machine(err) => Option::Some(err),
            Self::Io(err) => Option::Some(err),
            _ => Option::None,
        }
    }
}

/// 同步反序列化：从 [`std::io::BufRead`] 借窗口，驱动流式解码状态机。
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
/// * [`DecodeDriveError::Machine`]：状态机返回的解码错误，携带失败偏移；
/// * [`DecodeDriveError::Io`]：`fill_buf` 失败；
/// * [`DecodeDriveError::UnexpectedEof`]：读端结束但状态机未完成；
/// * [`DecodeDriveError::Stalled`]：非空窗口上状态机拒绝消费任何字节；
/// * [`DecodeDriveError::Incomplete`]：状态机成功但解码器给不出输出。
#[allow(unused)]
fn decode_from_reader_<D, T, R>(
    mut decoder: D,
    buff_r: &mut R,
) -> Result<D::Output, DecodeDriveError<D::Error, std::io::Error>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: std::io::BufRead,
{
    let mut machine = decoder.machine();
    let mut st = match machine.status() {
        Result::Ok(st) => st,
        Result::Err(err) => return Result::Err(DecodeDriveError::Machine(err)),
    };
    let outcome = loop {
        match &st {
            // 还没有解完，继续向设备借输入窗口
            DecodeMachineStatus::Progress { read: _, needed: _ } => {}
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
        match machine.feed(window) {
            Result::Ok(next) => {
                st = next;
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
            }
            Result::Err(err) => {
                // 失败时错误声明的 read 是本次窗口里的合法前缀，先提交它。
                let read = err.read();
                if read > window_len {
                    break Result::Err(DecodeDriveError::Stalled);
                }
                buff_r.consume(read);
                break Result::Err(DecodeDriveError::Machine(err));
            }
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

/// 异步反序列化：从 [`abs_buff::TrBuffRead`] 借可读段，驱动流式解码状态机。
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
/// * [`DecodeDriveError::Machine`]：状态机返回的解码错误，携带失败偏移；
/// * [`DecodeDriveError::Io`]：设备返回终止性错误（`err_tag().should_terminate()`）；
///   `Drained` / `Unsatisfied` 这类可重试错误会被驱动循环消化；
/// * 其余同 [`decode_from_reader_`]。
#[allow(unused)]
async fn decode_from_buff_async_<D, T, R, C>(
    mut decoder: D,
    buff_r: &mut R,
    cancel: C,
) -> Result<D::Output, DecodeDriveError<D::Error, <R as TrBuffTryRead<u8>>::Err>>
where
    D: TrDecoder<T>,
    T: ?Sized,
    R: TrBuffRead<u8>,
    C: TrCancellationToken,
{
    let mut machine = decoder.machine();
    let mut st = match machine.status() {
        Result::Ok(st) => st,
        Result::Err(err) => return Result::Err(DecodeDriveError::Machine(err)),
    };
    let outcome = 'drive: loop {
        match &st {
            DecodeMachineStatus::Progress { read: _, needed: _ } => {}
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
                match machine.feed(&manual[..]) {
                    Result::Ok(next) => {
                        st = next;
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
                    Result::Err(err) => {
                        // 失败时只提交错误声明的合法前缀。
                        let read = err.read();
                        if read > piece_len {
                            let _ = manual.commit(0usize);
                            break 'drive Result::Err(DecodeDriveError::Stalled);
                        }
                        let _ = manual.commit(read);
                        break 'drive Result::Err(DecodeDriveError::Machine(err));
                    }
                }
            }
            if fed > 0 && consumed == 0 && matches!(&st, DecodeMachineStatus::Progress { .. }) {
                // 有数据可读、状态机却一个字节都没吃下：它要求一次性拿到
                // 比当前连续窗口更长的输入，违反了「可部分消费」的约定。
                // 此时再借也只会拿到同一段数据，直接报错而不是空转。
                break 'drive Result::Err(DecodeDriveError::Stalled);
            }
        }
        if let Option::Some(err) = x.pick_right()
            && err.err_tag().should_terminate()
            && matches!(&st, DecodeMachineStatus::Progress { .. })
        {
            // 只在「仍然缺输入」时上报终止性错误。已经成功解出完整值时，
            // 随数据一起到来的错误（例如环形缓冲在 EOF 时交付最后一段并
            // 附带 `Closing`）不应吞掉结果；状态机已判失败时则以状态机的
            // 错误为准。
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

/// 零拷贝反序列化：从一段稳定的输入切片驱动借用型状态机。
///
/// `input` 必须活到输出使用结束：状态机可以保存它的子切片，
/// [`TrBorrowingDecoder::Output`] 也可以直接指向它。返回后再 `input` 不能被
/// 覆盖或释放，否则输出失效。
///
/// # Errors
///
/// * [`DecodeDriveError::Machine`]：状态机返回的解码错误，携带失败偏移；
/// * [`DecodeDriveError::UnexpectedEof`]：输入耗尽但状态机未完成；
/// * [`DecodeDriveError::Stalled`]：非空窗口上状态机拒绝消费；
/// * [`DecodeDriveError::Incomplete`]：状态机成功但解码器给不出输出。
#[allow(unused)]
fn decode_from_slice_<'buf, D, T>(
    mut decoder: D,
    input: &'buf [u8],
) -> Result<D::Output, DecodeDriveError<D::Error, Infallible>>
where
    D: TrBorrowingDecoder<'buf, T>,
    T: ?Sized,
{
    let mut machine = decoder.machine();
    let mut offset = 0usize;
    let outcome = loop {
        let rest = &input[offset..];
        match machine.feed(rest) {
            Result::Ok(st) => {
                let read = st.read_count();
                if read > rest.len() {
                    // 状态机谎报了消费量：继续偏移会越过输入边界。
                    break Result::Err(DecodeDriveError::Stalled);
                }
                match st {
                    DecodeMachineStatus::Progress { read: _, needed: _ } => {
                        if read == 0 {
                            break Result::Err(if offset == input.len() {
                                DecodeDriveError::UnexpectedEof
                            } else {
                                DecodeDriveError::Stalled
                            });
                        }
                        offset += read;
                    }
                    DecodeMachineStatus::Success { read: _, sum: _ } => break Result::Ok(()),
                }
            }
            Result::Err(err) => {
                let read = err.read();
                if read > rest.len() {
                    break Result::Err(DecodeDriveError::Stalled);
                }
                offset += read;
                break Result::Err(DecodeDriveError::Machine(err));
            }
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用同一个最小状态机验证三个驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 示例状态机的阶段：1 字节长度前缀 → 正文 → 完成。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MockStage {
    Header,
    Body { len_: usize },
    Done,
}

/// 流式示例解码器：既承载状态机的可变状态，也承载最终结果。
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
    type Error = Infallible;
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

/// 极简流式 sans-io 状态机：只做增量解析，不接触任何 IO。
///
/// 它按 sans-io 契约保存偏解析状态：`feed` 可以只消费输入的一部分，
/// 下次从剩余位置继续；`read` 是本调用消费的字节数，`sum` 是累计消费量。
struct MockDecodeMachine<'a> {
    decoder_: &'a mut MockDecoder,
}

impl TrDecodeMachine for MockDecodeMachine<'_> {
    type Error = Infallible;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            match self.decoder_.stage_ {
                MockStage::Header => {
                    let Option::Some(&len) = rx.get(read) else {
                        return Result::Ok(DecodeMachineStatus::Progress { read, needed: 1 });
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
                    self.decoder_
                        .body_
                        .extend_from_slice(&rx[read..read + take]);
                    read += take;
                    self.decoder_.total_ += take;
                    if self.decoder_.body_.len() == len_ {
                        self.decoder_.stage_ = MockStage::Done;
                    } else {
                        let missing = len_ - self.decoder_.body_.len();
                        return Result::Ok(DecodeMachineStatus::Progress {
                            read,
                            needed: missing,
                        });
                    }
                }
                MockStage::Done => {
                    return Result::Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.decoder_.total_,
                    });
                }
            }
        }
    }
}

/// 零拷贝示例解码器：输出直接借用输入缓存里的正文。
struct MockBorrowingDecoder<'buf> {
    stage_: MockStage,
    body_: Option<&'buf [u8]>,
    total_: usize,
}

impl<'buf> MockBorrowingDecoder<'buf> {
    /// 构造一个从「长度前缀」开始的新解码器。
    fn new_() -> Self {
        MockBorrowingDecoder {
            stage_: MockStage::Header,
            body_: None,
            total_: 0,
        }
    }
}

impl<'buf> TrBorrowingDecoder<'buf, [u8]> for MockBorrowingDecoder<'buf> {
    type Error = Infallible;
    type Machine<'a>
        = MockBorrowingMachine<'a, 'buf>
    where
        Self: 'a;
    type Output = &'buf [u8];

    fn machine(&mut self) -> Self::Machine<'_> {
        MockBorrowingMachine { decoder_: self }
    }

    fn try_into_output(mut self) -> Result<Self::Output, Self> {
        if self.stage_ == MockStage::Done {
            match self.body_.take() {
                Option::Some(body) => Result::Ok(body),
                Option::None => Result::Err(self),
            }
        } else {
            Result::Err(self)
        }
    }
}

/// 零拷贝状态机：`feed` 的切片活到 `'buf`，正文直接保存为输入的切片。
///
/// 本示例只演示“整段正文在同一个切片里”的情况；跨段正文需要调用方先把输入
/// 拼成一块稳定缓存，否则无法产出连续的 `&'buf [u8]`。
struct MockBorrowingMachine<'a, 'buf> {
    decoder_: &'a mut MockBorrowingDecoder<'buf>,
}

impl<'buf, 'a> TrBorrowingDecodeMachine<'buf> for MockBorrowingMachine<'a, 'buf> {
    type Error = Infallible;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            match self.decoder_.stage_ {
                MockStage::Header => {
                    let Option::Some(&len) = rx.get(read) else {
                        return Result::Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    };
                    read += 1;
                    self.decoder_.total_ += 1;
                    if len == 0 {
                        self.decoder_.body_ = Option::Some(&[]);
                        self.decoder_.stage_ = MockStage::Done;
                    } else {
                        self.decoder_.stage_ = MockStage::Body { len_: len as usize };
                    }
                }
                MockStage::Body { len_ } => {
                    let available = rx.len() - read;
                    if available < len_ {
                        // 零拷贝输出必须是连续切片；不做跨段拼接。
                        return Result::Ok(DecodeMachineStatus::Progress {
                            read,
                            needed: len_ - available,
                        });
                    }
                    let start = read;
                    self.decoder_.body_ = Option::Some(&rx[start..start + len_]);
                    read += len_;
                    self.decoder_.total_ += len_;
                    self.decoder_.stage_ = MockStage::Done;
                }
                MockStage::Done => {
                    return Result::Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.decoder_.total_,
                    });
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

/// 验证零拷贝驱动让输出直接借用输入缓存，而不是复制一份。
/// Verify the zero-copy driver lets the output borrow the input buffer instead
/// of copying it.
///
/// - 测试目标 / Goal：`TrBorrowingDecoder` + `decode_from_slice_` 能解出
///   `&'buf [u8]`，且输出的指针落在输入缓冲内部。
///   / The borrowing decoder produces a `&'buf [u8]` whose pointer points into
///   the input buffer.
/// - 测试手段 / Method：输入 `\x05hello`，用 `MockBorrowingDecoder` 解码，比较
///   输出与输入正文的 `as_ptr()`。
///   / Decode `\x05hello` with `MockBorrowingDecoder` and compare the pointer of
///   the output with the body inside the input.
/// - 判定标准 / Criteria：输出等于 `b"hello"`，且 `output.as_ptr()` 等于
///   `input[1..].as_ptr()`。
///   / The output equals `b"hello"` and its pointer equals `input[1..].as_ptr()`.
#[test]
fn zero_copy_driver_borrows_input_() {
    let input: &[u8] = b"\x05hello";
    let output = decode_from_slice_(MockBorrowingDecoder::new_(), input)
        .unwrap_or_else(|err| panic!("零拷贝解码失败：{err}"));
    assert_eq!(output, &b"hello"[..]);
    assert_eq!(
        output.as_ptr(),
        input[1..].as_ptr(),
        "输出必须直接借用输入，而不是复制"
    );
}
