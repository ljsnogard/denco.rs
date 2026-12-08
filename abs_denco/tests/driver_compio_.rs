//! D0 S4：compio 独立驱动（`abs_denco::driver::compio`）的集成测试。
//!
//! compio 没有 tokio 的 `duplex` 内存管道，因此用 Unix domain socket 做真实设备：
//! 覆盖双向编解码往返、1 字节窗口往返、`encode_close_async` 的 EOF 语义、截断输入的
//! `UnexpectedEof`。测试**不再**依赖 buffex 适配器、容量校验或「不在 runtime 内」
//! 初始化错误：设备是真实 compio UDS，驱动直接对它读写。

mod driver_support;

use std::time::Duration;

use abs_denco::driver::{
    DriverError,
    compio::{XtReadDecode, XtWriteEncode},
};
use compio::{
    buf::BufResult,
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};
use driver_support::{MiniDecoder, MiniEncoder, SockGuard, expected_wire_};

/// 测试用默认窗口大小（与旧 `DEFAULT_WINDOW` 同值，仅测试侧常量）。
const WINDOW_: usize = 8192usize;
const TIMEOUT_: Duration = Duration::from_secs(10u64);

/// 在一条 UDS 连接上跑一次「请求 → 解码 → 响应 → 解码」的双向流程。
/// Run one request/decode/response/decode exchange over a single UDS connection.
async fn exchange_(window: usize, request: &'static [u8], response: &'static [u8]) {
    let guard = SockGuard::new_("compio");
    let listener = UnixListener::bind(guard.path_())
        .await
        .expect("绑定临时 UDS");
    let server = compio::runtime::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (mut r, mut w) = stream.into_split();
        let got = r
            .decode_async(MiniDecoder::new_(), vec![0u8; window])
            .await
            .expect("服务端解码不应失败");
        assert_eq!(got, request, "服务端解码值不符");
        let mut encoder = MiniEncoder::new_(response);
        w.encode_close_async::<_, [u8], _>(&mut encoder, vec![0u8; window])
            .await
            .expect("服务端编码不应失败");
    });

    let client = async {
        let stream = UnixStream::connect(guard.path_()).await.expect("connect");
        let (mut r, mut w) = stream.into_split();
        let mut encoder = MiniEncoder::new_(request);
        w.encode_close_async::<_, [u8], _>(&mut encoder, vec![0u8; window])
            .await
            .expect("客户端编码不应失败");
        let got = r
            .decode_async(MiniDecoder::new_(), vec![0u8; window])
            .await
            .expect("客户端解码不应失败");
        assert_eq!(got, response, "客户端解码值不符");
    };

    timeout(TIMEOUT_, client)
        .await
        .expect("客户端应在 10 秒内完成");
    server.await.expect("服务端任务不应 panic");
}

/// 验证默认窗口下的 UDS 双向编解码往返。
/// Verify the bidirectional UDS round trip with the default window.
///
/// - 测试目标 / Goal：compio 驱动 `decode_async` / `encode_close_async` 在真实 UDS 设备上完成
///   「客户端编码 → 服务端解码 → 服务端编码 → 客户端解码」。
///   / `decode_async` / `encode_close_async` complete a client-encode/server-decode then
///   server-encode/client-decode exchange over a real UDS device.
/// - 测试手段 / Method：临时短路径 UDS，服务端用 `compio::runtime::spawn` 并发跑，
///   窗口取测试常量 `WINDOW_`。
///   / A short temp UDS path, the server runs concurrently via
///   `compio::runtime::spawn`, the window is the test constant `WINDOW_`.
/// - 判定标准 / Criteria：双方解码值都等于对端发送的 payload，且 10 秒内完成。
///   / Each side decodes exactly the peer payload and the exchange finishes within
///   ten seconds.
#[compio::test]
async fn uds_roundtrip_() {
    exchange_(
        WINDOW_,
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
/// - 测试手段 / Method：`window = 1` 跑与默认窗口相同的双向流程，消息长 16 字节。
///   / Run the same exchange with `window = 1` and a 16-byte message.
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

/// 验证 `encode_close_async` 会 shutdown 写半部（对端读到 EOF）。
/// Verify `encode_close_async` shuts the write half down so the peer reads EOF.
///
/// - 测试目标 / Goal：`encode_close_async` 的收尾语义——写完 `shutdown` 后对端读到 EOF。
///   / `encode_close_async`'s finish semantics: after writing it shuts the write half down
///   so the peer observes EOF.
/// - 测试手段 / Method：服务端 accept 后用 `read_to_end` 读；客户端 `encode_close_async`
///   写出 payload 并关闭。
///   / The server reads with `read_to_end` after accepting; the client writes the
///   payload with `encode_close_async`.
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
    let (_r, mut w) = stream.into_split();
    timeout(TIMEOUT_, async move {
        let mut encoder = MiniEncoder::new_(payload);
        w.encode_close_async::<_, [u8], _>(&mut encoder, vec![0u8; WINDOW_])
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
    let (mut r, _w) = stream.into_split();
    let result = timeout(
        TIMEOUT_,
        r.decode_async(MiniDecoder::new_(), vec![0u8; WINDOW_])
            .into_future(),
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
