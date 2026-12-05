//! D0 S4：compio 便捷驱动（`abs_denco::driver::compio`）的集成测试。
//!
//! compio 没有 tokio 的 `duplex` 内存管道，因此用 Unix domain socket 做真实设备：
//! 覆盖双向编解码往返、小环容量、预先取消与运行中取消、非法容量与「不在 runtime
//! 内」两种 `InitError` 路径。

mod driver_support;

use std::time::Duration;

use abs_denco::driver::{
    DriverError, InitError,
    compio::{self as compio_driver, CancelledToken, NonCancellableToken},
};
use cantok_rs::CancellationSource;
use compio::{
    net::{UnixListener, UnixStream},
    time::{sleep, timeout},
};
use driver_support::{MiniDecoder, MiniEncoder, SockGuard};

const TIMEOUT_: Duration = Duration::from_secs(10u64);

/// 在一条 UDS 连接上跑一次「请求 → 解码 → 响应 → 解码」的双向流程。
/// Run one request/decode/response/decode exchange over a single UDS connection.
async fn exchange_(cap: usize, request: &'static [u8], response: &'static [u8]) {
    let guard = SockGuard::new_("compio");
    let listener = UnixListener::bind(guard.path_())
        .await
        .expect("绑定临时 UDS");
    let token = NonCancellableToken::new();

    let server = compio::runtime::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (r, w) = stream.into_split();
        let got = compio_driver::decode(MiniDecoder::new_(), r, cap, token)
            .await
            .expect("服务端解码不应失败");
        assert_eq!(got, request, "服务端解码值不符");
        let mut encoder = MiniEncoder::new_(response);
        compio_driver::encode_close::<[u8], _, _, _>(&mut encoder, w, cap, token)
            .await
            .expect("服务端编码不应失败");
    });

    let client = async {
        let stream = UnixStream::connect(guard.path_()).await.expect("connect");
        let (r, w) = stream.into_split();
        let mut encoder = MiniEncoder::new_(request);
        compio_driver::encode_close::<[u8], _, _, _>(&mut encoder, w, cap, token)
            .await
            .expect("客户端编码不应失败");
        let got = compio_driver::decode(MiniDecoder::new_(), r, cap, token)
            .await
            .expect("客户端解码不应失败");
        assert_eq!(got, response, "客户端解码值不符");
    };

    timeout(TIMEOUT_, client)
        .await
        .expect("客户端应在 10 秒内完成");
    server.await.expect("服务端任务不应 panic");
}

/// 验证默认环容量下的 UDS 双向编解码往返。
/// Verify the bidirectional UDS round trip with the default ring capacity.
///
/// - 测试目标 / Goal：compio 便捷入口 `decode` / `encode_close` 在真实 UDS 设备上完成
///   「客户端编码 → 服务端解码 → 服务端编码 → 客户端解码」。
///   / `decode` / `encode_close` complete a client-encode/server-decode then
///   server-encode/client-decode exchange over a real UDS device.
/// - 测试手段 / Method：临时短路径 UDS，服务端用 `compio::runtime::spawn` 并发跑，
///   环容量取 `DEFAULT_RING_CAP`。
///   / A short temp UDS path, the server runs concurrently via
///   `compio::runtime::spawn`, ring capacity is `DEFAULT_RING_CAP`.
/// - 判定标准 / Criteria：双方解码值都等于对端发送的 payload，且 10 秒内完成。
///   / Each side decodes exactly the peer payload and the exchange finishes within
///   ten seconds.
#[compio::test]
async fn uds_roundtrip_() {
    exchange_(
        compio_driver::DEFAULT_RING_CAP,
        b"compio-request".as_slice(),
        b"compio-response".as_slice(),
    )
    .await;
}

/// 验证极小环容量（1 字节）下的 UDS 往返。
/// Verify the UDS round trip with a one-byte ring.
///
/// - 测试目标 / Goal：环容量为 1 时驱动仍能推进到底（分窗/背压路径正确）。
///   / The driver still progresses with a ring capacity of one (windowing and
///   backpressure path).
/// - 测试手段 / Method：`ring cap = 1` 跑与默认容量相同的双向流程，消息长 16 字节。
///   / Run the same exchange with `ring cap = 1` and a 16-byte message.
/// - 判定标准 / Criteria：双方解码值等于对端 payload，且 10 秒内完成。
///   / Both sides decode the peer payload and the exchange finishes within ten
///   seconds.
#[compio::test]
async fn small_ring_roundtrip_() {
    exchange_(
        1usize,
        b"0123456789abcdef".as_slice(),
        b"small-ring-ok".as_slice(),
    )
    .await;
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
        compio_driver::decode(
            MiniDecoder::new_(),
            compio::io::null(),
            compio_driver::DEFAULT_RING_CAP,
            CancelledToken::new(),
        ),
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
///   `decode` 返回取消错误（取消安全）。
///   / When the future is parked waiting for device data, triggering
///   `CancellationSource` makes `decode` return a cancellation error.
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
    let task = compio_driver::decode(
        MiniDecoder::new_(),
        r,
        compio_driver::DEFAULT_RING_CAP,
        source.child_token(),
    );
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

/// 验证非法环容量映射为 `DriverError::Init(InvalidCapacity)`。
/// Verify an invalid ring capacity maps to `DriverError::Init(InvalidCapacity)`.
///
/// - 测试目标 / Goal：便捷入口在构造适配器失败时返回初始化错误，而不是 panic。
///   / Convenience entries return an init error instead of panicking when adapter
///   construction fails.
/// - 测试手段 / Method：在 compio runtime 内用 `cap = 0` 调用 `decode`、
///   `buffered_read`、`buffered_write`。
///   / Inside the compio runtime, call `decode`, `buffered_read`, and
///   `buffered_write` with `cap = 0`.
/// - 判定标准 / Criteria：`decode` 返回 `DriverError::Init`；两个构造函数返回
///   `InitError::InvalidCapacity(0)`。
///   / `decode` returns `DriverError::Init` and both constructors return
///   `InitError::InvalidCapacity(0)`.
#[compio::test]
async fn invalid_capacity_maps_to_init_() {
    match compio_driver::decode(
        MiniDecoder::new_(),
        compio::io::null(),
        0usize,
        NonCancellableToken::new(),
    )
    .await
    {
        Err(DriverError::Init(InitError::InvalidCapacity(0usize))) => {}
        other => panic!("cap=0 应报 Init(InvalidCapacity(0))，实际：{other:?}"),
    }

    assert_eq!(
        compio_driver::buffered_read(compio::io::null(), 0usize).unwrap_err(),
        InitError::InvalidCapacity(0usize)
    );
    assert_eq!(
        compio_driver::buffered_write(compio::io::null(), 0usize).unwrap_err(),
        InitError::InvalidCapacity(0usize)
    );
}

/// 验证不在 compio runtime 内构造适配器映射为 `InitError::NotInRuntime`。
/// Verify adapter construction outside a compio runtime maps to
/// `InitError::NotInRuntime`.
///
/// - 测试目标 / Goal：构造失败的两种原因（容量非法 / 不在 runtime 内）都能被调用方
///   区分，而不是 panic。
///   / Both construction failure causes (invalid capacity / not in runtime) are
///   distinguishable by the caller instead of panicking.
/// - 测试手段 / Method：在普通 `#[test]`（无 compio runtime 的线程）里调用
///   `buffered_read` / `buffered_write`。
///   / Call `buffered_read` / `buffered_write` inside a plain `#[test]` thread that
///   has no compio runtime.
/// - 判定标准 / Criteria：两者都返回 `InitError::NotInRuntime`。
///   / Both return `InitError::NotInRuntime`.
#[test]
fn not_in_runtime_maps_to_init_error_() {
    assert_eq!(
        compio_driver::buffered_read(compio::io::null(), compio_driver::DEFAULT_RING_CAP)
            .unwrap_err(),
        InitError::NotInRuntime
    );
    assert_eq!(
        compio_driver::buffered_write(compio::io::null(), compio_driver::DEFAULT_RING_CAP)
            .unwrap_err(),
        InitError::NotInRuntime
    );
}
