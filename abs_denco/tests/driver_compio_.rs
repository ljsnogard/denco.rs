//! D0 S4：compio 独立驱动（`abs_denco::driver::compio`）的集成测试。
//!
//! compio 没有 tokio 的 `duplex` 内存管道，因此用 Unix domain socket 做真实设备：
//! 覆盖双向编解码往返（窗口由调用方按值提供）、1 字节窗口往返、`.await` 与
//! `.may_cancel_with` 双路径、`EncodeCloseAsync` 的 EOF 语义、截断输入的
//! `UnexpectedEof`、预先取消与运行中取消。设备是真实 compio UDS，驱动直接对它读写。

mod driver_support;

use std::time::Duration;

use abs_denco::driver::{
    DriverError,
    compio::{
        CancelledToken, DecodeAsync, EncodeAsync, EncodeCloseAsync, NonCancellableToken,
        TrMayCancel,
    },
};
use cantok_rs::CancellationSource;
use compio::{
    buf::BufResult,
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};
use driver_support::{MiniDecoder, MiniEncoder, SockGuard, expected_wire_};

const TIMEOUT_: Duration = Duration::from_secs(10u64);

/// 在一条 UDS 连接上跑一次「请求 → 解码 → 响应 → 解码」的双向流程。
/// Run one request/decode/response/decode exchange over a single UDS connection.
///
/// `window` 是每条方向各自由调用方提供的窗口缓冲长度（缓冲按值交给完成式 IO）。
/// `window` is the caller-provided window buffer length for each direction (the
/// buffer is moved into the completion-based IO).
async fn exchange_(window: usize, request: &'static [u8], response: &'static [u8]) {
    let guard = SockGuard::new_("compio");
    let listener = UnixListener::bind(guard.path_())
        .await
        .expect("绑定临时 UDS");
    let token = NonCancellableToken::new();

    let server = compio::runtime::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (r, w) = stream.into_split();
        let got = DecodeAsync::new(MiniDecoder::new_(), r, vec![0u8; window])
            .may_cancel_with(token)
            .await
            .expect("服务端解码不应失败");
        assert_eq!(got, request, "服务端解码值不符");
        let mut encoder = MiniEncoder::new_(response);
        EncodeCloseAsync::<[u8], _, _, _>::new(&mut encoder, w, vec![0u8; window])
            .may_cancel_with(token)
            .await
            .expect("服务端编码不应失败");
    });

    let client = async {
        let stream = UnixStream::connect(guard.path_()).await.expect("connect");
        let (r, w) = stream.into_split();
        let mut encoder = MiniEncoder::new_(request);
        EncodeCloseAsync::<[u8], _, _, _>::new(&mut encoder, w, vec![0u8; window])
            .may_cancel_with(token)
            .await
            .expect("客户端编码不应失败");
        let got = DecodeAsync::new(MiniDecoder::new_(), r, vec![0u8; window])
            .may_cancel_with(token)
            .await
            .expect("客户端解码不应失败");
        assert_eq!(got, response, "客户端解码值不符");
    };

    timeout(TIMEOUT_, client)
        .await
        .expect("客户端应在 10 秒内完成");
    server.await.expect("服务端任务不应 panic");
}

/// 验证默认大小窗口（8 KiB）下的 UDS 双向编解码往返。
/// Verify the bidirectional UDS round trip with an 8 KiB caller window.
///
/// - 测试目标 / Goal：compio 驱动的 `DecodeAsync` / `EncodeCloseAsync` 在真实 UDS
///   设备上完成「客户端编码 → 服务端解码 → 服务端编码 → 客户端解码」。
///   / `DecodeAsync` / `EncodeCloseAsync` complete a client-encode/server-decode then
///   server-encode/client-decode exchange over a real UDS device.
/// - 测试手段 / Method：临时短路径 UDS，服务端用 `compio::runtime::spawn` 并发跑，
///   两个方向各由调用方提供 8 KiB 窗口缓冲。
///   / A short temp UDS path, the server runs concurrently via
///   `compio::runtime::spawn`, and each direction supplies an 8 KiB caller window.
/// - 判定标准 / Criteria：双方解码值都等于对端发送的 payload，且 10 秒内完成。
///   / Each side decodes exactly the peer payload and the exchange finishes within
///   ten seconds.
#[compio::test]
async fn uds_roundtrip_() {
    exchange_(
        8192usize,
        b"compio-request".as_slice(),
        b"compio-response".as_slice(),
    )
    .await;
}

/// 验证 1 字节窗口下的 UDS 往返。
/// Verify the UDS round trip with a one-byte window.
///
/// - 测试目标 / Goal：窗口为 1 时驱动仍能推进到底（分窗路径正确）。
///   / The driver still progresses with a window of one (windowing path).
/// - 测试手段 / Method：调用方 1 字节缓冲跑与默认窗口相同的双向流程，消息长 16 字节。
///   / Run the same exchange with caller one-byte buffers and a 16-byte message.
/// - 判定标准 / Criteria：双方解码值等于对端 payload，且 10 秒内完成。
///   / Both sides decode the peer payload and the exchange finishes within ten
///   seconds.
#[compio::test]
async fn small_window_roundtrip_() {
    exchange_(
        1usize,
        b"0123456789abcdef".as_slice(),
        b"small-window-ok".as_slice(),
    )
    .await;
}

/// 验证 `.await`（不可取消）路径：`EncodeAsync`/`EncodeCloseAsync`/`DecodeAsync` 不传
/// 令牌也能用。
/// Verify the plain `.await` (non-cancellable) path for the generated types.
///
/// - 测试目标 / Goal：生成类型实现 `IntoFuture`，不调用 `may_cancel_with` 时可直接
///   `.await`（`NonCancellableToken` 由宏自动补齐）。
///   / The generated types implement `IntoFuture`, so `.await` works without
///   `may_cancel_with` (the macro supplies `NonCancellableToken`).
/// - 测试手段 / Method：客户端 `EncodeAsync::new(...).await`（只 flush）写出请求后
///   shutdown；服务端 `DecodeAsync::new(...).await` 解码。
///   / The client writes the request with `EncodeAsync::new(...).await` (flush only)
///   then shuts down; the server decodes with `DecodeAsync::new(...).await`.
/// - 判定标准 / Criteria：服务端解码值等于请求，且 10 秒内完成。
///   / The server decodes exactly the request within ten seconds.
#[compio::test]
async fn plain_await_roundtrip_() {
    let request = b"plain-await".as_slice();
    let guard = SockGuard::new_("compio-plain");
    let listener = UnixListener::bind(guard.path_())
        .await
        .expect("绑定临时 UDS");

    let server = compio::runtime::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (r, _w) = stream.into_split();
        DecodeAsync::new(MiniDecoder::new_(), r, vec![0u8; 32usize])
            .await
            .expect("不可取消解码")
    });

    let stream = UnixStream::connect(guard.path_()).await.expect("connect");
    let (_r, mut w) = stream.into_split();
    timeout(TIMEOUT_, async move {
        let mut encoder = MiniEncoder::new_(request);
        EncodeAsync::<[u8], _, _, _>::new(&mut encoder, &mut w, vec![0u8; 32usize])
            .await
            .expect("不可取消编码");
        w.shutdown().await.expect("shutdown");
    })
    .await
    .expect("客户端应在 10 秒内完成");

    let got = timeout(TIMEOUT_, server)
        .await
        .expect("服务端应在 10 秒内完成")
        .expect("服务端任务不应 panic");
    assert_eq!(got, request);
}

/// 验证 `EncodeCloseAsync` 会 shutdown 写半部（对端读到 EOF）。
/// Verify `EncodeCloseAsync` shuts the write half down so the peer reads EOF.
///
/// - 测试目标 / Goal：`EncodeCloseAsync` 的收尾语义——写完 `shutdown` 后对端读到 EOF。
///   / `EncodeCloseAsync`'s finish semantics: after writing it shuts the write half
///   down so the peer observes EOF.
/// - 测试手段 / Method：服务端 accept 后用 `read_to_end` 读；客户端 `EncodeCloseAsync`
///   写出 payload 并关闭。
///   / The server reads with `read_to_end` after accepting; the client writes the
///   payload with `EncodeCloseAsync`.
/// - 判定标准 / Criteria：服务端读到的字节等于 codec 完整 wire，`read_to_end` 正常
///   返回（10 秒内）。
///   / The server bytes equal the full codec wire and `read_to_end` returns
///   normally within ten seconds.
#[compio::test]
async fn encode_close_signals_eof_() {
    let payload = b"closing".as_slice();
    let guard = SockGuard::new_("compio-eof");
    let listener = UnixListener::bind(guard.path_())
        .await
        .expect("绑定临时 UDS");

    let server = compio::runtime::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (mut r, _w) = stream.into_split();
        let BufResult(res, buf) = r.read_to_end(Vec::new()).await;
        res.expect("服务端读不应失败");
        buf
    });

    let stream = UnixStream::connect(guard.path_()).await.expect("connect");
    let (_r, w) = stream.into_split();
    timeout(TIMEOUT_, async move {
        let mut encoder = MiniEncoder::new_(payload);
        EncodeCloseAsync::<[u8], _, _, _>::new(&mut encoder, w, vec![0u8; 32usize])
            .may_cancel_with(NonCancellableToken::new())
            .await
            .expect("编码并关闭")
    })
    .await
    .expect("编码应在 10 秒内完成");

    let got = timeout(TIMEOUT_, server)
        .await
        .expect("服务端应在 10 秒内读到 EOF")
        .expect("服务端任务不应 panic");
    assert_eq!(got, expected_wire_(payload));
}

/// 验证截断输入报告 `UnexpectedEof` 且 `sum` 是已消费字节数。
/// Verify truncated input reports `UnexpectedEof` with the consumed byte count.
///
/// - 测试目标 / Goal：对端在消息完成前关闭时，驱动合成 EOF 错误，而不是成功或挂起。
///   / When the peer closes before the message completes, the driver synthesizes an
///   EOF error instead of succeeding or hanging.
/// - 测试手段 / Method：服务端写出完整 wire 去掉最后 2 字节后 `shutdown`；客户端解码。
///   / The server writes the full wire minus its last two bytes then shuts down; the
///   client decodes.
/// - 判定标准 / Criteria：返回 `UnexpectedEof`，`sum` 等于截断后的字节数。
///   / It returns `UnexpectedEof` with `sum` equal to the truncated length.
#[compio::test]
async fn truncated_input_reports_unexpected_eof_() {
    let payload = b"truncated".as_slice();
    let wire = expected_wire_(payload);
    let cut = wire.len() - 2usize;
    let guard = SockGuard::new_("compio-eof-cut");
    let listener = UnixListener::bind(guard.path_())
        .await
        .expect("绑定临时 UDS");

    let server = compio::runtime::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (_r, mut w) = stream.into_split();
        let BufResult(res, _) = w.write_all(wire[..cut].to_vec()).await;
        res.expect("服务端写不应失败");
        w.shutdown().await.expect("服务端 shutdown");
    });

    let stream = UnixStream::connect(guard.path_()).await.expect("connect");
    let (r, _w) = stream.into_split();
    let result = timeout(
        TIMEOUT_,
        DecodeAsync::new(MiniDecoder::new_(), r, vec![0u8; 32usize])
            .may_cancel_with(NonCancellableToken::new()),
    )
    .await
    .expect("截断输入应在 10 秒内返回");
    match result {
        Err(DriverError::UnexpectedEof { sum }) => {
            assert_eq!(sum, cut, "EOF 前应已消费全部截断输入");
        }
        other => panic!("截断输入应报 EOF，实际：{other:?}"),
    }
    server.await.expect("服务端任务不应 panic");
}

/// 验证预先取消的令牌使解码立即返回 `Cancelled`。
/// Verify an already-cancelled token makes decoding return `Cancelled` immediately.
///
/// - 测试目标 / Goal：取消令牌触发时不 panic、不挂起（AGENTS #4）。
///   / A triggered token does not panic or hang (AGENTS #4).
/// - 测试手段 / Method：对 `compio::io::null()`（立即 EOF 的空设备）用
///   `CancelledToken` 解码；取消快速路径应在读取前返回。
///   / Decode from `compio::io::null()` (an empty device that EOFs immediately) with
///   `CancelledToken`; the fast cancellation path returns before reading.
/// - 判定标准 / Criteria：返回 `DriverError::Cancelled`，且 10 秒内返回。
///   / It returns `DriverError::Cancelled` within ten seconds.
#[compio::test]
async fn pre_cancelled_decode_() {
    let result = timeout(
        TIMEOUT_,
        DecodeAsync::new(MiniDecoder::new_(), compio::io::null(), vec![0u8; 8usize])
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
/// - 测试手段 / Method：UDS 服务端接受连接后保持静默，20ms 后取消客户端解码。
///   / The UDS server accepts and stays silent; cancel the client decode after 20ms.
/// - 判定标准 / Criteria：返回 `DriverError::Cancelled`，且 10 秒内结束。
///   / It returns `DriverError::Cancelled` and finishes within ten seconds.
#[compio::test]
async fn cancel_while_waiting_() {
    let guard = SockGuard::new_("compio-cancel");
    let listener = UnixListener::bind(guard.path_())
        .await
        .expect("绑定临时 UDS");
    // 服务端只接受连接并保持静默（不发送数据），让客户端解码 park 在设备等待上。
    let hold = compio::runtime::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        sleep(Duration::from_millis(500u64)).await;
        drop(stream);
    });

    let stream = UnixStream::connect(guard.path_()).await.expect("connect");
    let (r, _w) = stream.into_split();
    let source = CancellationSource::new();
    let task = DecodeAsync::new(MiniDecoder::new_(), r, vec![0u8; 8usize])
        .may_cancel_with(source.child_token());
    let mut task = core::pin::pin!(task);
    let result = timeout(TIMEOUT_, async {
        sleep(Duration::from_millis(20u64)).await;
        source.cancel();
        task.as_mut().await
    })
    .await
    .expect("取消后应在 10 秒内返回");
    match result {
        Err(err) => assert!(err.is_cancelled(), "应返回 Cancelled，实际：{err:?}"),
        Ok(_) => panic!("取消后不应解码成功"),
    }
    drop(hold);
}
