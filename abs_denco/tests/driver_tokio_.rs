//! D0 S3：tokio 独立驱动（`abs_denco::driver::tokio`）的集成测试。
//!
//! 用 `tokio::io::duplex`（无需 `net` feature）覆盖：双向编解码往返（窗口由调用方
//! 提供）、1 字节窗口往返、`.await` 与 `.may_cancel_with` 双路径、
//! `EncodeCloseAsync` 的 EOF 语义、截断输入的 `UnexpectedEof`、预先取消与运行中取消。
//! 设备是真实 tokio 设备，驱动直接对它读写。

mod driver_support;

use std::time::Duration;

use abs_denco::driver::{
    DriverError,
    tokio::{
        CancelledToken, DecodeAsync, EncodeAsync, EncodeCloseAsync, NonCancellableToken,
        TrMayCancel,
    },
};
use cantok_rs::CancellationSource;
use driver_support::{MiniDecoder, MiniEncoder, expected_wire_};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    time::{sleep, timeout},
};

const TIMEOUT_: Duration = Duration::from_secs(5u64);

/// 在两条 `duplex` 管上跑一次「请求 → 解码 → 响应 → 解码」的双向流程。
/// Run one bidirectional request/decode/response/decode exchange over two duplex pipes.
///
/// `window` 是每条方向各自由调用方提供的窗口缓冲长度（驱动不做堆分配）。
/// `window` is the caller-provided window buffer length for each direction.
async fn exchange_(window: usize, request: &[u8], response: &[u8]) {
    let (c2s_tx, c2s_rx) = duplex(64usize);
    let (s2c_tx, s2c_rx) = duplex(64usize);
    let token = NonCancellableToken::new();

    let server = async move {
        let mut window = vec![0u8; window];
        let got = DecodeAsync::new(MiniDecoder::new_(), c2s_rx, &mut window)
            .may_cancel_with(token)
            .await
            .expect("服务端解码不应失败");
        assert_eq!(got, request, "服务端解码值不符");
        let mut encoder = MiniEncoder::new_(response);
        EncodeCloseAsync::<[u8], _, _>::new(&mut encoder, s2c_tx, &mut window)
            .may_cancel_with(token)
            .await
            .expect("服务端编码不应失败");
    };

    let client = async move {
        let mut window = vec![0u8; window];
        let mut encoder = MiniEncoder::new_(request);
        EncodeCloseAsync::<[u8], _, _>::new(&mut encoder, c2s_tx, &mut window)
            .may_cancel_with(token)
            .await
            .expect("客户端编码不应失败");
        let got = DecodeAsync::new(MiniDecoder::new_(), s2c_rx, &mut window)
            .may_cancel_with(token)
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

/// 验证默认大小窗口（8 KiB）下的双向编解码往返。
/// Verify the bidirectional round trip with an 8 KiB caller window.
///
/// - 测试目标 / Goal：tokio 驱动的 `DecodeAsync` / `EncodeCloseAsync` 在一对 duplex
///   设备上完成「客户端编码 → 服务端解码 → 服务端编码 → 客户端解码」。
///   / `DecodeAsync` / `EncodeCloseAsync` complete a client-encode/server-decode then
///   server-encode/client-decode exchange over duplex devices.
/// - 测试手段 / Method：两条 `duplex(64)` 分别承载请求与响应，窗口由调用方各提供
///   8 KiB 缓冲，用 `tokio::join!` 并发跑两端。
///   / Two `duplex(64)` pipes carry request and response; each direction supplies an
///   8 KiB caller window; both sides run concurrently with `tokio::join!`.
/// - 判定标准 / Criteria：双方解码值都等于对端发送的 payload，且 5 秒内完成。
///   / Each side decodes exactly the peer payload and the exchange finishes within
///   five seconds.
#[tokio::test(flavor = "current_thread")]
async fn duplex_roundtrip_() {
    exchange_(
        8192usize,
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
/// - 测试手段 / Method：`duplex(64)` + 调用方 1 字节缓冲跑与默认窗口相同的双向流程，
///   消息长 16 字节（远大于窗口）。
///   / Run the same exchange with a one-byte caller window over `duplex(64)` and a
///   16-byte message (much larger than the window).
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

/// 验证 `.await`（不可取消）路径：`EncodeAsync` / `EncodeCloseAsync` / `DecodeAsync`
/// 不传令牌也能用。
/// Verify the plain `.await` (non-cancellable) path for the generated types.
///
/// - 测试目标 / Goal：生成类型实现 `IntoFuture`，不调用 `may_cancel_with` 时可直接
///   `.await`（`NonCancellableToken` 由宏自动补齐）。
///   / The generated types implement `IntoFuture`, so `.await` works without
///   `may_cancel_with` (the macro supplies `NonCancellableToken`).
/// - 测试手段 / Method：客户端用 `EncodeAsync::new(...).await`（只 flush）写出请求后
///   drop 写半部；服务端用 `DecodeAsync::new(...).await` 解码。
///   / The client writes the request with `EncodeAsync::new(...).await` (flush only)
///   and drops the write half; the server decodes with `DecodeAsync::new(...).await`.
/// - 判定标准 / Criteria：服务端解码值等于请求，且 5 秒内完成。
///   / The server decodes exactly the request within five seconds.
#[tokio::test(flavor = "current_thread")]
async fn plain_await_roundtrip_() {
    let request = b"plain-await".as_slice();
    let (mut tx, rx) = duplex(64usize);
    timeout(TIMEOUT_, async move {
        let mut window = [0u8; 32usize];
        let mut encoder = MiniEncoder::new_(request);
        EncodeAsync::<[u8], _, _>::new(&mut encoder, &mut tx, &mut window)
            .await
            .expect("不可取消编码");
        drop(tx);

        let mut window = [0u8; 32usize];
        let got = DecodeAsync::new(MiniDecoder::new_(), rx, &mut window)
            .await
            .expect("不可取消解码");
        assert_eq!(got, request);
    })
    .await
    .expect("往返应在 5 秒内完成");
}

/// 验证 `EncodeCloseAsync` 会 shutdown 写半部（对端读到 EOF）。
/// Verify `EncodeCloseAsync` shuts the write half down so the peer reads EOF.
///
/// - 测试目标 / Goal：`EncodeCloseAsync` 的收尾语义——写完 `shutdown` 后设备返回 EOF。
///   / `EncodeCloseAsync`'s finish semantics: after writing it shuts the write half
///   down so the device returns EOF.
/// - 测试手段 / Method：对 `duplex` 写半部调用 `EncodeCloseAsync`，然后在读半部
///   `read_to_end`。
///   / Call `EncodeCloseAsync` on the duplex write half, then `read_to_end` on the
///   read half.
/// - 判定标准 / Criteria：读到的字节等于 codec 的完整 wire，且 `read_to_end` 因 EOF
///   正常返回（5 秒内完成）。
///   / The bytes read equal the codec's full wire and `read_to_end` returns normally
///   on EOF within five seconds.
#[tokio::test(flavor = "current_thread")]
async fn encode_close_signals_eof_() {
    let payload = b"closing".as_slice();
    let (tx, mut rx) = duplex(64usize);
    let written = timeout(TIMEOUT_, async move {
        let mut window = [0u8; 32usize];
        let mut encoder = MiniEncoder::new_(payload);
        EncodeCloseAsync::<[u8], _, _>::new(&mut encoder, tx, &mut window)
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
    let (mut tx, rx) = duplex(64usize);
    tx.write_all(&wire[..cut]).await.expect("写截断 wire");
    drop(tx);

    let mut window = [0u8; 32usize];
    let result = timeout(
        TIMEOUT_,
        DecodeAsync::new(MiniDecoder::new_(), rx, &mut window)
            .may_cancel_with(NonCancellableToken::new()),
    )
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
    let (_tx, rx) = duplex(16usize);
    let mut window = [0u8; 8usize];
    let result = timeout(
        TIMEOUT_,
        DecodeAsync::new(MiniDecoder::new_(), rx, &mut window)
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
///   `DecodeAsync` 返回取消错误（取消安全）。
///   / When the future is parked waiting for device data, triggering
///   `CancellationSource` makes `DecodeAsync` return a cancellation error.
/// - 测试手段 / Method：`duplex` 保持打开但不发送数据，20ms 后取消，等待 future。
///   / Keep the duplex open but silent, cancel after 20ms, then await the future.
/// - 判定标准 / Criteria：返回 `DriverError::Cancelled`，且 5 秒内结束。
///   / It returns `DriverError::Cancelled` and finishes within five seconds.
#[tokio::test(flavor = "current_thread")]
async fn cancel_while_waiting_() {
    let (_tx, rx) = duplex(16usize);
    let source = CancellationSource::new();
    let mut window = [0u8; 8usize];
    let task = DecodeAsync::new(MiniDecoder::new_(), rx, &mut window)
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
