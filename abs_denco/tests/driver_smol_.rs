//! D0 S5：smol / futures-lite 驱动（`abs_denco::driver::smol`）的集成测试。
//!
//! smol 不做 IO：设备 trait 的正身是 `futures_lite::io::{AsyncRead, AsyncWrite}`。
//! 本测试用 `async_net` 的真实 Unix domain socket 覆盖：双向编解码往返、1 字节
//! 窗口往返、`encode_close_async` 的 EOF 语义、截断输入的 `UnexpectedEof`。
//! 驱动本身不依赖 `smol` crate；这里只是用 `smol::block_on` 作为执行器，
//! 并用 `async_io::Timer` 给每个场景加超时。

mod driver_support;

use std::{future::Future, time::Duration};

use abs_denco::driver::{
    DriverError,
    smol::{XtReadDecode, XtWriteEncode},
};
use async_net::unix::{UnixListener, UnixStream};
use driver_support::{MiniDecoder, MiniEncoder, SockGuard, expected_wire_};
use futures_lite::io::{AsyncReadExt, AsyncWriteExt};

/// 测试用默认窗口大小（与旧 `DEFAULT_WINDOW` 同值，仅测试侧常量）。
const WINDOW_: usize = 8192usize;
const TIMEOUT_: Duration = Duration::from_secs(10u64);

/// 给 smol 场景加超时：`future` 与一个 `async_io::Timer` 竞速。
/// Add a timeout to a smol scenario by racing it against an `async_io::Timer`.
async fn with_timeout_<F, T>(duration: Duration, future: F) -> T
where
    F: Future<Output = T>,
{
    futures_lite::future::or(future, async move {
        async_io::Timer::after(duration).await;
        panic!("smol 测试在 {duration:?} 内未完成");
    })
    .await
}

/// 在一条 UDS 连接上跑一次「请求 → 解码 → 响应 → 解码」的双向流程。
/// Run one request/decode/response/decode exchange over a single UDS connection.
async fn exchange_(window: usize, request: &[u8], response: &[u8]) {
    let guard = SockGuard::new_("smol");
    let listener = UnixListener::bind(guard.path_()).expect("绑定临时 UDS");

    let server = async {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut window = vec![0u8; window];
        let got = stream
            .decode_async(MiniDecoder::new_(), &mut window)
            .await
            .expect("服务端解码不应失败");
        assert_eq!(got, request, "服务端解码值不符");
        let mut encoder = MiniEncoder::new_(response);
        stream
            .encode_close_async::<_, [u8]>(&mut encoder, &mut window)
            .await
            .expect("服务端编码不应失败");
    };

    let client = async {
        let mut stream = UnixStream::connect(guard.path_()).await.expect("connect");
        let mut window = vec![0u8; window];
        let mut encoder = MiniEncoder::new_(request);
        stream
            .encode_close_async::<_, [u8]>(&mut encoder, &mut window)
            .await
            .expect("客户端编码不应失败");
        let got = stream
            .decode_async(MiniDecoder::new_(), &mut window)
            .await
            .expect("客户端解码不应失败");
        assert_eq!(got, response, "客户端解码值不符");
    };

    with_timeout_(TIMEOUT_, futures_lite::future::zip(server, client)).await;
}

/// 验证默认窗口下的 UDS 双向编解码往返。
/// Verify the bidirectional UDS round trip with the default window.
///
/// - 测试目标 / Goal：smol 扩展 `decode_async` / `encode_close_async` 在真实 UDS
///   设备上完成「客户端编码 → 服务端解码 → 服务端编码 → 客户端解码」。
///   / The smol `decode_async` / `encode_close_async` extensions complete a
///   client-encode/server-decode then server-encode/client-decode exchange over a
///   real UDS device.
/// - 测试手段 / Method：临时短路径 UDS，服务端与客户端用 `future::zip` 并发跑，
///   窗口取测试常量 `WINDOW_`。
///   / A short temp UDS path, server and client run concurrently via `future::zip`,
///   the window is the test constant `WINDOW_`.
/// - 判定标准 / Criteria：双方解码值都等于对端发送的 payload，且 10 秒内完成。
///   / Each side decodes exactly the peer payload and the exchange finishes within
///   ten seconds.
#[test]
fn uds_roundtrip_() {
    smol::block_on(exchange_(
        WINDOW_,
        b"smol-request".as_slice(),
        b"smol-response".as_slice(),
    ));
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
#[test]
fn small_window_roundtrip_() {
    smol::block_on(exchange_(
        1usize,
        b"0123456789abcdef".as_slice(),
        b"small-window-ok".as_slice(),
    ));
}

/// 验证 `encode_close_async` 会 close 写半部（对端读到 EOF）。
/// Verify `encode_close_async` closes the write half so the peer reads EOF.
///
/// - 测试目标 / Goal：`encode_close_async` 的收尾语义——写完 `close` 后对端读到 EOF。
///   / `encode_close_async`'s finish semantics: after writing it closes the write half
///   so the peer observes EOF.
/// - 测试手段 / Method：服务端 accept 后用 `read_to_end` 读；客户端 `encode_close_async`
///   写出 payload 并关闭。
///   / The server reads with `read_to_end` after accepting; the client writes the
///   payload with `encode_close_async` and closes.
/// - 判定标准 / Criteria：服务端读到的字节等于 codec 完整 wire，`read_to_end` 正常
///   返回（10 秒内）。
///   / The server bytes equal the full codec wire and `read_to_end` returns
///   normally within ten seconds.
#[test]
fn encode_close_signals_eof_() {
    smol::block_on(async {
        let payload = b"closing".as_slice();
        let guard = SockGuard::new_("smol-eof");
        let listener = UnixListener::bind(guard.path_()).expect("绑定临时 UDS");

        let server = async {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut got = Vec::new();
            stream
                .read_to_end(&mut got)
                .await
                .expect("服务端读不应失败");
            got
        };

        let client = async {
            let mut stream = UnixStream::connect(guard.path_()).await.expect("connect");
            let mut window = vec![0u8; WINDOW_];
            let mut encoder = MiniEncoder::new_(payload);
            stream
                .encode_close_async::<_, [u8]>(&mut encoder, &mut window)
                .await
                .expect("编码并关闭");
        };

        let (got, ()) = with_timeout_(TIMEOUT_, futures_lite::future::zip(server, client)).await;
        assert_eq!(got, expected_wire_(payload));
    });
}

/// 验证截断输入报告 `UnexpectedEof` 且 `sum` 是已消费字节数。
/// Verify truncated input reports `UnexpectedEof` with the consumed byte count.
///
/// - 测试目标 / Goal：对端在消息完成前关闭时，驱动合成 EOF 错误，而不是成功或挂起。
///   / When the peer closes before the message completes, the driver synthesizes an
///   EOF error instead of succeeding or hanging.
/// - 测试手段 / Method：服务端写出完整 wire 去掉最后 2 字节后 `close`；客户端解码。
///   / The server writes the full wire minus its last two bytes then closes; the
///   client decodes.
/// - 判定标准 / Criteria：返回 `UnexpectedEof`，`sum` 等于截断后的字节数。
///   / It returns `UnexpectedEof` with `sum` equal to the truncated length.
#[test]
fn truncated_input_reports_unexpected_eof_() {
    smol::block_on(async {
        let payload = b"truncated".as_slice();
        let wire = expected_wire_(payload);
        let cut = wire.len() - 2usize;
        let guard = SockGuard::new_("smol-eof-cut");
        let listener = UnixListener::bind(guard.path_()).expect("绑定临时 UDS");

        let server = async {
            let (mut stream, _) = listener.accept().await.expect("accept");
            stream.write_all(&wire[..cut]).await.expect("服务端写");
            stream.close().await.expect("服务端 close");
        };

        let client = async {
            let mut stream = UnixStream::connect(guard.path_()).await.expect("connect");
            let mut window = vec![0u8; WINDOW_];
            stream.decode_async(MiniDecoder::new_(), &mut window).await
        };

        let ((), result) = with_timeout_(TIMEOUT_, futures_lite::future::zip(server, client)).await;
        match result {
            Err(DriverError::UnexpectedEof { sum }) => {
                assert_eq!(sum, cut, "EOF 前应已消费全部截断输入");
            }
            other => panic!("截断输入应报 EOF，实际：{other:?}"),
        }
    });
}
