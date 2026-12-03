//! 真实 tokio 运行时下的背压与取消测试。
//!
//! 这里使用 `tokio::io::duplex` 作为有界设备：写端环 + duplex 容量共同制造
//! 背压；取消信号来自 `cantok_rs::CancellationSource`。状态机与 format-layer
//! 不感知 tokio，只有驱动层接触 `TrBuffRead` / `TrBuffWrite`。

mod support;

use std::time::Duration;

use abs_cancel::NonCancellableToken;
use buffex_tokio_adapt::{BuffRead, BuffWrite, DefaultAllocConfig};
use cantok_rs::CancellationSource;
use mp_denco::{de::StrDecoder, en::StrEncoder};
use tokio::{io::duplex, time::timeout};

use support::{decode_async_, encode_async_};

const TIMEOUT_: Duration = Duration::from_secs(5);

/// 验证有界 duplex 背压下大字符串编解码仍然完成。
/// Verify a large string codec completes under bounded duplex backpressure.
///
/// - 测试目标 / Goal：`StrEncoder` / `StrDecoder` 的同一个状态机在真实 tokio
///   设备上，写端被小容量 duplex 反压时仍能持续推进。
///   / The same state machines keep progressing while a small duplex exerts
///   backpressure on the writer.
/// - 测试手段 / Method：duplex 容量 32 字节、适配器环 4 KiB、字符串 64 KiB；
///   服务端编码后 close，客户端同时解码。
///   / Duplex capacity 32 bytes, adapter ring 4 KiB, 64 KiB string; encode and
///   close on one side while decoding on the other.
/// - 判定标准 / Criteria：编码写入量正确，解码文本等于原字符串，5 秒内完成。
///   / The written size is correct, the decoded text equals the original, and
///   the case finishes within five seconds.
#[tokio::test(flavor = "current_thread")]
async fn duplex_backpressure_roundtrip_() {
    let (tx, rx) = duplex(32usize);
    let big = "x".repeat(64usize * 1024usize);
    let expected_len = big.len() + 5usize; // 64 KiB 走 str32 头

    let outcome = timeout(TIMEOUT_, async {
        let mut writer =
            BuffWrite::<_, DefaultAllocConfig>::try_new(tx, 4096usize, DefaultAllocConfig)
                .expect("写端容量合法");
        let mut reader =
            BuffRead::<_, DefaultAllocConfig>::try_new(rx, 4096usize, DefaultAllocConfig)
                .expect("读端容量合法");
        let mut encoder = StrEncoder::new(&big);
        let decoder = StrDecoder::new();

        let write = async {
            let written = encode_async_(&mut encoder, &mut writer, NonCancellableToken::new())
                .await
                .unwrap_or_else(|err| panic!("编码失败：{err:?}"));
            writer
                .close_async()
                .await
                .unwrap_or_else(|err| panic!("close 失败：{err:?}"));
            written
        };
        let read = decode_async_(decoder, &mut reader, NonCancellableToken::new());
        let (written, text) = tokio::join!(write, read);
        let text = text.unwrap_or_else(|err| panic!("解码失败：{err:?}"));
        (written, text)
    })
    .await
    .expect("背压往返应当在 5 秒内完成");

    assert_eq!(outcome.0, expected_len);
    assert_eq!(&*outcome.1, big);
}

/// 验证写端背压等待时取消令牌能及时打断编码。
/// Verify cancellation can interrupt encoding while the writer waits on
/// backpressure.
///
/// - 测试目标 / Goal：`write_async` 因设备满而挂起时，取消信号能让驱动返回
///   错误而不是永久 park。
///   / When `write_async` parks because the device is full, cancellation makes
///   the driver return an error instead of parking forever.
/// - 测试手段 / Method：duplex 容量 16 字节、无人读取；编码 1 MiB 字符串，
///   20ms 后取消。
///   / Duplex capacity 16 bytes with no reader; encode a 1 MiB string and cancel
///   after 20 ms.
/// - 判定标准 / Criteria：编码 future 返回 `Err`，整体在 5 秒内结束。
///   / The encode future returns `Err` and the whole case finishes within five
///   seconds.
#[tokio::test(flavor = "current_thread")]
async fn encode_cancel_under_backpressure_() {
    let (tx, _rx) = duplex(16usize);
    let big = "x".repeat(1024usize * 1024usize);

    let outcome = timeout(TIMEOUT_, async {
        let mut writer =
            BuffWrite::<_, DefaultAllocConfig>::try_new(tx, 4096usize, DefaultAllocConfig)
                .expect("写端容量合法");
        let mut encoder = StrEncoder::new(&big);
        let source = CancellationSource::new();

        let task = encode_async_(&mut encoder, &mut writer, source.child_token());
        let mut task = core::pin::pin!(task);
        tokio::time::sleep(Duration::from_millis(20)).await;
        source.cancel();
        task.as_mut().await
    })
    .await
    .expect("取消应当在 5 秒内返回");

    assert!(outcome.is_err(), "取消后编码应返回错误");
}

/// 验证读端等待时取消令牌能及时打断解码。
/// Verify cancellation can interrupt decoding while the reader waits.
///
/// - 测试目标 / Goal：`read_async` 因无数据而挂起时，取消信号能让驱动返回
///   错误。
///   / When `read_async` parks with no data, cancellation makes the driver
///   return an error.
/// - 测试手段 / Method：duplex 保持打开但不发送数据，20ms 后取消解码。
///   / Keep the duplex open but send no data; cancel decoding after 20 ms.
/// - 判定标准 / Criteria：解码 future 返回 `Err`，整体在 5 秒内结束。
///   / The decode future returns `Err` and the whole case finishes within five
///   seconds.
#[tokio::test(flavor = "current_thread")]
async fn decode_cancel_while_waiting_() {
    let (_tx, rx) = duplex(16usize);

    let outcome = timeout(TIMEOUT_, async {
        let mut reader =
            BuffRead::<_, DefaultAllocConfig>::try_new(rx, 4096usize, DefaultAllocConfig)
                .expect("读端容量合法");
        let decoder = StrDecoder::new();
        let source = CancellationSource::new();

        let task = decode_async_(decoder, &mut reader, source.child_token());
        let mut task = core::pin::pin!(task);
        tokio::time::sleep(Duration::from_millis(20)).await;
        source.cancel();
        task.as_mut().await
    })
    .await
    .expect("取消应当在 5 秒内返回");

    assert!(outcome.is_err(), "取消后解码应返回错误");
}
