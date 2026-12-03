//! 编码驱动的同步/异步写法探索。

use core::{fmt, mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};

use abs_buff::{Demand, TrBuffTryWrite, TrBuffWrite, buffer::TrSegmMut, error::TrTaggedError};
use abs_cancel::{TrCancellationToken, TrMayCancel};

use super::*;

/// 编码驱动层错误：格式错误由状态机返回，IO 错误由设备返回。
#[derive(Debug)]
enum EncodeDriveError<TyEncErr, TyIoErr> {
    /// 状态机报告格式错误；`written`/`sum` 由错误自身携带。
    Machine(TyEncErr),
    /// 底层设备错误。
    Io(TyIoErr),
    /// 状态机违反输出缓冲契约（写入量越过 `tx`）。
    Contract,
}

impl<TyEncErr, TyIoErr> fmt::Display for EncodeDriveError<TyEncErr, TyIoErr>
where
    TyEncErr: TrEncodeError,
    TyIoErr: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine(err) => write!(f, "编码在累计写入 {} 字节后失败：{err}", err.sum()),
            Self::Io(err) => write!(f, "底层设备错误：{err}"),
            Self::Contract => f.write_str("编码状态机违反了输出缓冲契约"),
        }
    }
}

impl<TyEncErr, TyIoErr> std::error::Error for EncodeDriveError<TyEncErr, TyIoErr>
where
    TyEncErr: TrEncodeError + 'static,
    TyIoErr: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Machine(err) => Option::Some(err),
            Self::Io(err) => Option::Some(err),
            Self::Contract => Option::None,
        }
    }
}

/// 以同步的方式写入到 `std::io::Write`。
#[allow(unused)]
fn encode_to_buff<E, T, W>(
    encoder: &mut E,
    buff_w: &mut W,
) -> Result<usize, EncodeDriveError<E::Error, std::io::Error>>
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
        match machine.feed(&mut buff[pending..]) {
            Result::Ok(EncodeMachineStatus::Progress { written, needed: _ }) => {
                debug_assert!(pending + written <= buff.len());
                pending += written;
                if pending == buff.len() {
                    buff_w
                        .write_all(&buff[..pending])
                        .map_err(EncodeDriveError::Io)?;
                    pending = 0
                }
            }
            Result::Ok(EncodeMachineStatus::Success { written, sum }) => {
                debug_assert!(pending + written <= buff.len());
                pending += written;
                buff_w
                    .write_all(&buff[..pending])
                    .map_err(EncodeDriveError::Io)?;
                break Result::Ok(sum);
            }
            Result::Err(err) => {
                // 失败时 tx[..err.written()] 是有效前缀，先把它刷出去再报错。
                let written = err.written();
                if pending + written > buff.len() {
                    break Result::Err(EncodeDriveError::Contract);
                }
                pending += written;
                buff_w
                    .write_all(&buff[..pending])
                    .map_err(EncodeDriveError::Io)?;
                break Result::Err(EncodeDriveError::Machine(err));
            }
        }
    }
}

/// 以异步的方式写入到 `abs_buff::TrBuffWrite<u8>`。
#[allow(unused)]
async fn encode_to_buffex_async<E, T, W, C>(
    encoder: &mut E,
    buff_w: &mut W,
    cancel: C,
) -> Result<usize, EncodeDriveError<E::Error, <W as TrBuffTryWrite<u8>>::Err>>
where
    E: TrEncoder<T>,
    T: ?Sized,
    W: TrBuffWrite<u8>,
    C: TrCancellationToken,
{
    let mut machine = encoder.machine();
    let mut st = machine.status().map_err(EncodeDriveError::Machine)?;
    loop {
        // 先根据编码状态机的状态，决定该继续编码还是返回编码成功
        if let Option::Some(needed) = st.needed_count() {
            // `needed == 0` 表示不确定还需要多少，此时向 buff 借尽可能大的窗口；
            // 否则按提示借，避免无谓的小段轮询。
            let demand = match needed {
                0 => Demand::no_more_than(usize::MAX),
                needed => Demand::no_more_than(needed),
            };
            let mut x = buff_w
                .write_async(&demand)
                .may_cancel_with(cancel.child_token())
                .await;
            if let Option::Some(segm) = x.as_mut().pick_left() {
                // 从 buff 借出来的缓冲可能包含多段连续内存，尽量都喂给编码状态机
                'segm_loop: while let Option::Some(mut dst_segm) = segm.first_segm_mut() {
                    let mut buff = dst_segm.into_manual_commit();
                    let tx = unsafe {
                        let p = &mut buff.deref_mut()[0] as *mut MaybeUninit<u8> as *mut u8;
                        &mut *slice_from_raw_parts_mut(p, buff.len())
                    };
                    match machine.feed(tx) {
                        Result::Ok(next) => {
                            st = next;
                            // 每次投喂缓冲区都要及时提交
                            let _ = unsafe { buff.commit_unchecked(st.written_count()) };
                            // total_consumed 不为空，即编码已完成，这里跳出 segm_loop
                            if st.total_consumed().is_some() {
                                break 'segm_loop;
                            }
                        }
                        Result::Err(err) => {
                            // 失败时只提交错误声明的有效前缀；其余内容丢弃。
                            let written = err.written();
                            if written > buff.len() {
                                let _ = unsafe { buff.commit_unchecked(0usize) };
                                return Result::Err(EncodeDriveError::Contract);
                            }
                            let _ = unsafe { buff.commit_unchecked(written) };
                            return Result::Err(EncodeDriveError::Machine(err));
                        }
                    }
                }
            }
            if let Option::Some(err) = x.pick_right()
                && err.err_tag().should_terminate()
            {
                return Result::Err(EncodeDriveError::Io(err));
            }
        }
        // total_consumed 不为空，即编码已完成
        if let Option::Some(consumed) = st.total_consumed() {
            return Result::Ok(consumed);
        }
    }
}
