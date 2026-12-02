//! 编码驱动的同步/异步写法探索。

use core::{mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};

use abs_buff::{
    Demand, TrBuffTryWrite, TrBuffWrite,
    buffer::TrSegmMut,
    error::TrTaggedError,
};
use abs_cancel::{TrCancellationToken, TrMayCancel};

use super::*;

/// 以同步的方式写入到 `std::io::Write`。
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

/// 以异步的方式写入到 `abs_buff::TrBuffWrite<u8>`。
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
