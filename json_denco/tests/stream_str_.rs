//! 流式字符串编码的窗口回归：同步 1 字节窗口与异步 1 字节 demand 必须与整块
//! 窗口字节完全一致，尤其是字符串末尾的转义序列。
//!
//! Streaming string-encode window regression: 1-byte sync windows and 1-byte
//! async demand must produce exactly the full-window bytes, especially for a
//! trailing escape sequence.
//!
//! 该文件只覆盖 `en::StrEncoder` 的窗口边界，不依赖 `serde` 生态。
//! This file only covers `en::StrEncoder` window boundaries and does not depend
//! on the `serde` ecosystem.

use core::{mem::MaybeUninit, ops::DerefMut, ptr::slice_from_raw_parts_mut};

use abs_buff::{Demand, SliceBuffWrite, TrBuffWrite};
use abs_cancel::{NonCancellableToken, TrMayCancel};
use abs_denco::en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder};
use json_denco::en::StrEncoder;

/// 整块窗口（64 字节）同步编码，作为对照 wire。
/// Full-window (64-byte) sync encode used as the reference wire.
fn encode_full_(value: &str) -> Vec<u8> {
    let mut encoder = StrEncoder::new(value);
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut window = [0u8; 64usize];
        match machine.feed(&mut window).expect("字符串编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&window[..written]);
            }
            EncodeMachineStatus::Success { written, sum } => {
                out.extend_from_slice(&window[..written]);
                assert_eq!(sum, out.len(), "成功时累计写入量必须等于输出长度");
                return out;
            }
        }
    }
}

/// 同步 1 字节输出窗口编码。
/// Sync encode with a 1-byte output window.
fn encode_sync_1byte_(value: &str) -> Vec<u8> {
    let mut encoder = StrEncoder::new(value);
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut window = [0u8; 1usize];
        match machine.feed(&mut window).expect("字符串编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                assert!(written > 0usize, "1 字节窗口下编码必须前进");
                out.extend_from_slice(&window[..written]);
            }
            EncodeMachineStatus::Success { written, sum } => {
                out.extend_from_slice(&window[..written]);
                assert_eq!(sum, out.len(), "成功时累计写入量必须等于输出长度");
                return out;
            }
        }
    }
}

/// 异步 1 字节 demand 编码（`abs_buff::SliceBuffWrite` 设备 + 立即就绪 future）。
/// Async encode with a 1-byte demand (`abs_buff::SliceBuffWrite` device plus
/// immediately-ready futures).
async fn encode_async_1byte_demand_(value: &str) -> Result<Vec<u8>, String> {
    let mut encoder = StrEncoder::new(value);
    let mut machine = encoder.machine();
    let mut st = machine
        .status()
        .map_err(|error| format!("编码状态机错误：{error}"))?;
    let mut out = Vec::new();
    loop {
        if st.total_consumed().is_some() {
            return Ok(out);
        }
        // `StrEncoder` 在正文阶段的 needed 是 0（转义会放大输出，剩余输入量不是
        // 可靠上界）；这里统一取 1 字节 demand，强制逐字节窗口。
        let needed = st.needed_count().unwrap_or(0usize);
        let cap = match needed {
            0usize => 1usize,
            needed => needed.min(1usize),
        };
        let demand = Demand::no_more_than(cap);
        let mut storage = [0u8; 1usize];
        let written = {
            let mut writer = SliceBuffWrite::new(&mut storage[..]);
            let mut x = writer
                .write_async(&demand)
                .may_cancel_with(NonCancellableToken::new())
                .await;
            let Some(segm) = x.as_mut().pick_left() else {
                return Err(String::from("异步设备未给出可写窗口"));
            };
            let Some(dst_segm) = segm.first_segm_mut() else {
                continue;
            };
            let mut buff = dst_segm.into_manual_commit();
            // SAFETY: 沿用基线测试 driver 的契约——`SegmMut` 的槽位是
            // `MaybeUninit<u8>`，`TrEncodeMachine::feed` 只写有效前缀、随后立即用
            // `commit_unchecked` 提交 `written_count()` 字节，因此把这段未初始化
            // 区视作可写字节切片是安全的（不会读取未初始化值）。
            let tx = unsafe {
                let p = &mut buff.deref_mut()[0] as *mut MaybeUninit<u8> as *mut u8;
                &mut *slice_from_raw_parts_mut(p, buff.len())
            };
            let next = machine.feed(tx).expect("字符串编码不应失败");
            st = next;
            let written = st.written_count();
            assert!(written <= buff.len(), "写入量不得超过窗口长度");
            // SAFETY: `written` 来自状态机本次 `feed` 的返回值，且已断言不超过
            // 窗口长度；`feed` 已写入该前缀的全部字节。
            let _ = unsafe { buff.commit_unchecked(written) };
            written
        };
        out.extend_from_slice(&storage[..written]);
    }
}

/// 阻塞轮询一个立即就绪的 future（测试内的最小 block_on）。
/// Block on an immediately-ready future (minimal test-local `block_on`).
fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0usize..1024usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 1024 次轮询内仍未就绪");
}

/// 验证字符串末尾的转义序列在同步 1 字节窗口与异步 1 字节 demand 下都不丢失。
/// Verify a trailing escape sequence survives both 1-byte sync windows and
/// 1-byte async demand.
///
/// - 目标 / Goal：`StrEncoder` 在输入耗尽且还有 pending 转义时先冲刷再进入
///   `Close`；同步小窗口与异步小 demand 的编码字节必须与整块窗口完全一致。
///   / `StrEncoder` flushes a pending escape before entering `Close`; sync small
///   windows and async small demand must produce bytes identical to the full
///   window.
/// - 手段 / Method：对以 `\n`、`\r`、`\b`、`\f`、`"`、`\\`、`\t` 结尾的字符串
///   （含长字符串）分别用整块、同步 1 字节窗口、异步 1 字节 demand 编码。
///   / Strings ending with `\n`, `\r`, `\b`, `\f`, `"`, `\\` or `\t` (including
///   long ones) are encoded with full, sync 1-byte and async 1-byte-demand
///   drivers.
/// - 判定 / Criteria：三种编码字节完全相等；末尾转义在 wire 中可见（不以未转义
///   形式出现）。
///   / All three encodings are byte-identical and the trailing escape is present
///   on the wire (not emitted unescaped).
#[test]
fn trailing_escape_survives_small_windows_() {
    let long = "x".repeat(37usize);
    let cases: [(String, String); 8] = [
        (String::from("abc\n"), String::from("abc\\n")),
        (String::from("abc\r"), String::from("abc\\r")),
        (String::from("abc\u{8}"), String::from("abc\\b")),
        (String::from("abc\u{c}"), String::from("abc\\f")),
        (String::from("abc\""), String::from("abc\\\"")),
        (String::from("abc\\"), String::from("abc\\\\")),
        (String::from("abc\t"), String::from("abc\\t")),
        (format!("{long}\n"), format!("{long}\\n")),
    ];
    for (text, expected_body) in cases {
        let expected_wire = format!("\"{expected_body}\"");
        let full = encode_full_(&text);
        assert_eq!(
            String::from_utf8_lossy(&full),
            expected_wire,
            "{text:?} 的整块窗口 wire 不符（末尾转义必须写出）"
        );
        let sync = encode_sync_1byte_(&text);
        assert_eq!(sync, full, "{text:?} 的同步 1 字节窗口 wire 不一致");
        let streamed = encode_async_1byte_demand_(&text);
        let streamed = block_on_(streamed).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(streamed, full, "{text:?} 的异步 1 字节 demand wire 不一致");
    }
}
