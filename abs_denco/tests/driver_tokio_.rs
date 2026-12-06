//! D0 S3：tokio 独立驱动（`abs_denco::driver::tokio`）的集成测试。
//!
//! 用 `tokio::io::duplex`（无需 `net` feature）覆盖：双向编解码往返、1 字节窗口
//! 往返、`encode_close_async` 的 EOF 语义、截断输入的 `UnexpectedEof`、预先取消与
//! 运行中取消。测试**不再**依赖 buffex 适配器与初始化错误：设备是真实 tokio 设备，
//! 驱动直接对它读写；窗口由测试提供。

mod driver_support;

use std::time::Duration;

use abs_denco::driver::{
    DriverError,
    tokio::{CancelledToken, TrMayCancel, XtReadDecode, XtWriteEncode},
};
use cantok_rs::CancellationSource;
use driver_support::{MiniDecoder, MiniEncoder, expected_wire_};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    time::{sleep, timeout},
};

/// 测试用默认窗口大小（与旧 `DEFAULT_WINDOW` 同值，仅测试侧常量）。
const WINDOW_: usize = 8192usize;
const TIMEOUT_: Duration = Duration::from_secs(5u64);

/// 在两条 `duplex` 管上跑一次「请求 → 解码 → 响应 → 解码」的双向流程。
/// Run one bidirectional request/decode/response/decode exchange over two duplex pipes.
async fn exchange_(window: usize, request: &[u8], response: &[u8]) {
    let (c2s_tx, mut c2s_rx) = duplex(64usize);
    let (s2c_tx, mut s2c_rx) = duplex(64usize);

    let server = async move {
        let mut window = vec![0u8; window];
        let got = c2s_rx
            .decode_async(MiniDecoder::new_(), &mut window)
            .await
            .expect("服务端解码不应失败");
        assert_eq!(got, request, "服务端解码值不符");
        let mut s2c_tx = s2c_tx;
        let mut encoder = MiniEncoder::new_(response);
        s2c_tx
            .encode_close_async::<_, [u8]>(&mut encoder, &mut window)
            .await
            .expect("服务端编码不应失败");
    };

    let client = async move {
        let mut c2s_tx = c2s_tx;
        let mut window = vec![0u8; window];
        let mut encoder = MiniEncoder::new_(request);
        c2s_tx
            .encode_close_async::<_, [u8]>(&mut encoder, &mut window)
            .await
            .expect("客户端编码不应失败");
        let got = s2c_rx
            .decode_async(MiniDecoder::new_(), &mut window)
            .await
            .expect("客户端解码不应失败");
        assert_eq!(got, response, "客户端解码值不符");
    };

    timeout(TIMEOUT_, async {
        tokio::join!(server, client);
    })
    .await
    .expect("往返应在 5 秒内完成");
}

/// 验证默认窗口下的双向编解码往返。
/// Verify the bidirectional round trip with the default window.
///
/// - 测试目标 / Goal：tokio 扩展 `decode_async` / `encode_close_async` 在一对 duplex
///   设备上完成「客户端编码 → 服务端解码 → 服务端编码 → 客户端解码」。
///   / The tokio `decode_async` / `encode_close_async` extensions complete a
///   client-encode/server-decode then server-encode/client-decode exchange over duplex
///   devices.
/// - 测试手段 / Method：两条 `duplex(64)` 分别承载请求与响应，窗口取测试常量
///   `WINDOW_`，用 `tokio::join!` 并发跑两端。
///   / Two `duplex(64)` pipes carry request and response; the window is the test
///   constant `WINDOW_`; both sides run concurrently with `tokio::join!`.
/// - 判定标准 / Criteria：双方解码值都等于对端发送的 payload，且 5 秒内完成。
///   / Each side decodes exactly the peer payload and the exchange finishes within
///   five seconds.
#[tokio::test(flavor = "current_thread")]
async fn duplex_roundtrip_() {
    exchange_(
        WINDOW_,
        b"tokio-request".as_slice(),
        b"tokio-response".as_slice(),
    )
    .await;
}

/// 验证 1 字节窗口下的往返，覆盖「每次只搬 1 字节」路径。
/// Verify the round trip with a one-byte window, covering the one-byte path.
///
/// - 测试目标 / Goal：窗口为 1 时驱动仍能推进到底（分窗路径正确）。
///   / The driver still makes progress with a window of one (windowing path).
/// - 测试手段 / Method：`duplex(64)` + `window = 1` 跑与默认窗口相同的双向流程，
///   消息长 16 字节（远大于窗口）。
///   / Run the same exchange with `window = 1` over `duplex(64)` and a 16-byte
///   message (much larger than the window).
/// - 判定标准 / Criteria：双方解码值等于对端 payload，且 5 秒内完成。
///   / Both sides decode the peer payload and the exchange finishes within five
///   seconds.
#[tokio::test(flavor = "current_thread")]
async fn small_window_roundtrip_() {
    exchange_(
        1usize,
        b"0123456789abcdef".as_slice(),
        b"small-window-ok".as_slice(),
    )
    .await;
}

/// 验证 `encode_close_async` 会 shutdown 写半部（对端读到 EOF）。
/// Verify `encode_close_async` shuts the write half down so the peer reads EOF.
///
/// - 测试目标 / Goal：`encode_close_async` 的收尾语义——写完 `shutdown` 后设备返回
///   EOF。
///   / `encode_close_async`'s finish semantics: after writing it shuts the write half
///   down so the device returns EOF.
/// - 测试手段 / Method：对 `duplex` 写半部调用 `encode_close_async`，然后在读半部
///   `read_to_end`。
///   / Call `encode_close_async` on the duplex write half, then `read_to_end` on the
///   read half.
/// - 判定标准 / Criteria：读到的字节等于 codec 的完整 wire，且 `read_to_end` 因 EOF
///   正常返回（5 秒内完成）。
///   / The bytes read equal the codec's full wire and `read_to_end` returns normally
///   on EOF within five seconds.
#[tokio::test(flavor = "current_thread")]
async fn encode_close_signals_eof_() {
    let payload = b"closing".as_slice();
    let (mut tx, mut rx) = duplex(64usize);
    let mut window = [0u8; WINDOW_];
    let written = timeout(TIMEOUT_, async move {
        let mut encoder = MiniEncoder::new_(payload);
        tx.encode_close_async::<_, [u8]>(&mut encoder, &mut window)
            .await
            .expect("编码并关闭")
    })
    .await
    .expect("编码应在 5 秒内完成");
    assert_eq!(written, payload.len() + 4usize);

    let mut got = Vec::new();
    timeout(TIMEOUT_, rx.read_to_end(&mut got))
        .await
        .expect("读端应在 5 秒内读到 EOF")
        .expect("读端读取不应失败");
    assert_eq!(got, expected_wire_(payload));
}

/// 验证截断输入报告 `UnexpectedEof` 且 `sum` 是已消费字节数。
/// Verify truncated input reports `UnexpectedEof` with the consumed byte count.
///
/// - 测试目标 / Goal：对端在消息完成前关闭时，驱动合成 EOF 错误，而不是成功或挂起。
///   / When the peer closes before the message completes, the driver synthesizes an
///   EOF error instead of succeeding or hanging.
/// - 测试手段 / Method：先写出完整 wire 去掉最后 2 字节，再 drop 写半部；随后解码。
///   / Write the full wire minus its last two bytes, drop the write half, then decode.
/// - 判定标准 / Criteria：返回 `UnexpectedEof`，`sum` 等于截断后的字节数。
///   / It returns `UnexpectedEof` with `sum` equal to the truncated length.
#[tokio::test(flavor = "current_thread")]
async fn truncated_input_reports_unexpected_eof_() {
    let payload = b"truncated".as_slice();
    let wire = expected_wire_(payload);
    let cut = wire.len() - 2usize;
    let (mut tx, mut rx) = duplex(64usize);
    tx.write_all(&wire[..cut]).await.expect("写截断 wire");
    drop(tx);

    let mut window = [0u8; WINDOW_];
    let result = timeout(TIMEOUT_, rx.decode_async(MiniDecoder::new_(), &mut window))
        .await
        .expect("截断输入应在 5 秒内返回");
    match result {
        Err(DriverError::UnexpectedEof { sum }) => {
            assert_eq!(sum, cut, "EOF 前应已消费全部截断输入");
        }
        other => panic!("截断输入应报 EOF，实际：{other:?}"),
    }
}

/// 验证预先取消的令牌使解码立即返回 `Cancelled`。
/// Verify an already-cancelled token makes decoding return `Cancelled` immediately.
///
/// - 测试目标 / Goal：取消令牌触发时不 panic、不挂起（AGENTS #4）。
///   / A triggered token does not panic or hang (AGENTS #4).
/// - 测试手段 / Method：对保持打开但无数据的 `duplex` 读半部用 `CancelledToken` 解码。
///   / Decode from an open but silent duplex read half with `CancelledToken`.
/// - 判定标准 / Criteria：返回 `DriverError::Cancelled`，且 5 秒内返回。
///   / It returns `DriverError::Cancelled` within five seconds.
#[tokio::test(flavor = "current_thread")]
async fn pre_cancelled_decode_() {
    let (_tx, mut rx) = duplex(16usize);
    let mut window = [0u8; WINDOW_];
    let result = timeout(
        TIMEOUT_,
        rx.decode_async(MiniDecoder::new_(), &mut window)
            .may_cancel_with(CancelledToken::new()),
    )
    .await
    .expect("预先取消应立刻返回");
    match result {
        Err(err) => assert!(err.is_cancelled(), "应返回 Cancelled，实际：{err:?}"),
        Ok(_) => panic!("取消后不应解码成功"),
    }
}

/// 验证运行中取消能在等待数据时打断解码。
/// Verify runtime cancellation interrupts decoding while it waits for data.
///
/// - 测试目标 / Goal：future 已 park 在设备等待上时，`CancellationSource` 触发能让
///   `decode_async` 返回取消错误（取消安全）。
///   / When the future is parked waiting for device data, triggering
///   `CancellationSource` makes `decode_async` return a cancellation error.
/// - 测试手段 / Method：`duplex` 保持打开但不发送数据，20ms 后取消，等待 future。
///   / Keep the duplex open but silent, cancel after 20ms, then await the future.
/// - 判定标准 / Criteria：返回 `DriverError::Cancelled`，且 5 秒内结束。
///   / It returns `DriverError::Cancelled` and finishes within five seconds.
#[tokio::test(flavor = "current_thread")]
async fn cancel_while_waiting_() {
    let (_tx, mut rx) = duplex(16usize);
    let mut window = [0u8; WINDOW_];
    let source = CancellationSource::new();
    let task = rx
        .decode_async(MiniDecoder::new_(), &mut window)
        .may_cancel_with(source.child_token());
    let mut task = core::pin::pin!(task);
    let result = timeout(TIMEOUT_, async {
        sleep(Duration::from_millis(20u64)).await;
        source.cancel();
        task.as_mut().await
    })
    .await
    .expect("取消后应在 5 秒内返回");
    match result {
        Err(err) => assert!(err.is_cancelled(), "应返回 Cancelled，实际：{err:?}"),
        Ok(_) => panic!("取消后不应解码成功"),
    }
}
