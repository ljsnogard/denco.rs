//! D0 S2：泛型 `abs_buff` 驱动（`abs_denco::driver::buffex`）的集成测试。
//!
//! 覆盖：`SliceBuffRead`/`SliceBuffWrite` 往返、1 字节粒度窗口、与同步驱动的字节
//! 交叉一致（同时启用 `driver-std` 时）、取消、截断 EOF、设备写满报错、`block_on`、
//! **`.await`（不可取消）与 `.may_cancel_with`（可取消）双路径**，以及写侧手动提交
//! 设备段的取消路径：设备在中途报 `WriteErrTag::Cancelled` 时，驱动必须返回
//! `DriverError::Cancelled`，且状态机在取消前写出的有效前缀已按 `written` 精确提交
//! （不泄漏未初始化字节、不重复提交）。

mod driver_support;

use core::{mem::MaybeUninit, pin::Pin};

use abs_buff::{
    Demand, ReadySegm,
    buffer::{SegmMut, SegmReclaim},
    error::{TrTaggedError, WriteErrTag},
    x_deps::anylr::SomeOf,
};
use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    driver::{
        DriverError,
        buffex::{
            self, CancelledToken, DecodeAsync, EncodeAsync, NonCancellableToken, SliceBuffRead,
            SliceBuffWrite, TrBuffTryWrite, TrBuffWrite, TrMayCancel,
        },
    },
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use driver_support::{MiniDecoder, MiniEncoder, expected_wire_};

/// 验证 `SliceBuffRead` / `SliceBuffWrite` 内存设备上的编解码往返（可取消路径）。
/// Verify the encode/decode round trip over slice-backed devices (cancellable path).
///
/// - 测试目标 / Goal：泛型驱动能驱动无 runtime 的内存设备，且 wire 与长度前缀
///   codec 的预期字节一致；公开入口是 `gen_mcf2` 生成的 `EncodeAsync`/`DecodeAsync`。
///   / The generic driver works on runtime-free in-memory devices and produces the
///   expected length-prefixed wire; the public entries are the generated
///   `EncodeAsync`/`DecodeAsync` types.
/// - 测试手段 / Method：`block_on` 驱动 `EncodeAsync::new(...).may_cancel_with(...)`
///   写进 `SliceBuffWrite`，再用 `DecodeAsync` 从 `SliceBuffRead` 解码。
///   / Drive `EncodeAsync` into a `SliceBuffWrite` and then `DecodeAsync` from a
///   `SliceBuffRead` via `block_on`.
/// - 判定标准 / Criteria：`encode` 返回总字节数、wire 等于预期、`decode` 还原 payload。
///   / `encode` returns the total length, the wire matches the expectation, and
///   `decode` restores the payload.
#[test]
fn slice_buffer_roundtrip_() {
    let payload = b"denco buffex driver".as_slice();

    let mut storage = [0u8; 256usize];
    let written = {
        let mut writer = SliceBuffWrite::new(&mut storage[..]);
        let mut encoder = MiniEncoder::new_(payload);
        buffex::block_on(
            EncodeAsync::new(&mut encoder, &mut writer).may_cancel_with(NonCancellableToken::new()),
        )
        .expect("内存设备编码不应失败")
    };
    assert_eq!(written, payload.len() + 4usize);
    assert_eq!(&storage[..written], expected_wire_(payload).as_slice());

    let mut reader = SliceBuffRead::new(&storage[..written]);
    let decoded = buffex::block_on(
        DecodeAsync::new(MiniDecoder::new_(), &mut reader)
            .may_cancel_with(NonCancellableToken::new()),
    )
    .expect("内存设备解码不应失败");
    assert_eq!(decoded, payload);
}

/// 验证 `.await`（不可取消）路径可直接消费生成类型。
/// Verify the plain `.await` (non-cancellable) path consumes the generated type.
///
/// - 测试目标 / Goal：`DecodeAsync`/`EncodeAsync` 实现 `IntoFuture`，不传取消令牌时
///   也能用 `.await` 驱动（`NonCancellableToken` 由宏自动补齐）。
///   / The generated types implement `IntoFuture`, so `.await` works without a token
///   (the macro supplies `NonCancellableToken`).
/// - 测试手段 / Method：在 `block_on` 的 async 块里直接 `.await` `EncodeAsync` 与
///   `DecodeAsync`（不调用 `may_cancel_with`）。
///   / Inside a `block_on` async block, `.await` `EncodeAsync` and `DecodeAsync`
///   directly without `may_cancel_with`.
/// - 判定标准 / Criteria：往返成功，解码值等于原 payload。
///   / The round trip succeeds and the decoded value equals the payload.
#[test]
fn plain_await_roundtrip_() {
    let payload = b"plain-await".as_slice();
    let mut storage = [0u8; 64usize];
    let written = buffex::block_on(async {
        let mut writer = SliceBuffWrite::new(&mut storage[..]);
        let mut encoder = MiniEncoder::new_(payload);
        EncodeAsync::new(&mut encoder, &mut writer).await
    })
    .expect("不可取消编码");
    assert_eq!(written, payload.len() + 4usize);

    let bytes = &storage[..written];
    let mut reader = SliceBuffRead::new(bytes);
    let decoded =
        buffex::block_on(async { DecodeAsync::new(MiniDecoder::new_(), &mut reader).await })
            .expect("不可取消解码");
    assert_eq!(decoded, payload);
}

/// 验证 1 字节粒度窗口下的编解码往返。
/// Verify the round trip under a one-byte-granularity window.
///
/// - 测试目标 / Goal：状态机每次只请求/写出 1 字节时驱动仍能推进到底（分窗正确）。
///   / The driver keeps progressing when the machine requests/writes one byte at a time.
/// - 测试手段 / Method：用「payload + 0x00 终止符」的 1 字节 codec，其 `needed` 恒为 1、
///   每次 `feed` 最多写 1 字节；`SliceBuffRead/Write` 因此每次只借出 1 字节段。
///   / Use a NUL-terminated codec whose `needed` is always 1 and which writes at most
///   one byte per `feed`, forcing `SliceBuffRead/Write` to lend one-byte segments.
/// - 判定标准 / Criteria：wire 等于 payload+0，解码值等于原 payload。
///   / The wire equals payload+0 and the decoded value equals the payload.
#[test]
fn one_byte_window_roundtrip_() {
    let payload = b"one-byte".as_slice();

    let mut storage = [0u8; 64usize];
    let written = {
        let mut writer = SliceBuffWrite::new(&mut storage[..]);
        let mut encoder = NulEncoder::new_(payload);
        buffex::block_on(
            EncodeAsync::new(&mut encoder, &mut writer).may_cancel_with(NonCancellableToken::new()),
        )
        .expect("1 字节窗口编码")
    };
    assert_eq!(written, payload.len() + 1usize);
    let mut expected = payload.to_vec();
    expected.push(0u8);
    assert_eq!(&storage[..written], expected.as_slice());

    let mut reader = SliceBuffRead::new(&storage[..written]);
    let decoded = buffex::block_on(
        DecodeAsync::new(NulDecoder::new_(), &mut reader)
            .may_cancel_with(NonCancellableToken::new()),
    )
    .expect("1 字节窗口解码");
    assert_eq!(decoded, payload);
}

/// 验证与同步 `std::io` 驱动的字节交叉一致（需要同时启用 `driver-std`）。
/// Verify byte-level agreement with the synchronous `std::io` driver.
///
/// - 测试目标 / Goal：同一 payload 经泛型 abs_buff 驱动与同步驱动编码得到完全相同的
///   字节（同一状态机 + 同一 codec，不同驱动）。
///   / The same payload encoded through the generic abs_buff driver and the sync
///   driver yields identical bytes.
/// - 测试手段 / Method：分别用 `buffex` 与 `driver::sync`（调用方窗口）编码同一 payload。
///   / Encode the same payload with `buffex` and with `driver::sync` (caller window).
/// - 判定标准 / Criteria：两次字节逐字节相等。
///   / Both byte sequences are identical.
#[cfg(feature = "driver-std")]
#[test]
fn cross_check_with_sync_driver_() {
    let payload = b"cross-check".as_slice();

    let mut storage = [0u8; 128usize];
    let n1 = {
        let mut writer = SliceBuffWrite::new(&mut storage[..]);
        let mut encoder = MiniEncoder::new_(payload);
        buffex::block_on(
            EncodeAsync::new(&mut encoder, &mut writer).may_cancel_with(NonCancellableToken::new()),
        )
        .expect("buffex 编码")
    };
    let buffex_bytes = &storage[..n1];

    let mut window = [0u8; 32usize];
    let mut sync_bytes = Vec::new();
    let mut encoder = MiniEncoder::new_(payload);
    abs_denco::driver::sync::encode::<[u8], _, _>(&mut encoder, &mut sync_bytes, &mut window)
        .expect("sync 编码");

    assert_eq!(buffex_bytes, sync_bytes.as_slice());
}

/// 验证取消令牌触发时 `decode` / `encode` 都返回 `Cancelled` 且不 panic。
/// Verify that cancellation makes `decode` / `encode` return `Cancelled` without panic.
///
/// - 测试目标 / Goal：AGENTS #4 的取消约定在泛型驱动上成立（不需要 runtime）。
///   / The AGENTS #4 cancellation contract holds for the generic driver (no runtime
///   needed).
/// - 测试手段 / Method：对已取消的令牌（`CancelledToken`）分别驱动 `DecodeAsync`
///   （空输入）与 `EncodeAsync`。
///   / Drive `DecodeAsync` (empty input) and `EncodeAsync` with an already-cancelled
///   token.
/// - 判定标准 / Criteria：两者都返回 `DriverError::Cancelled`，`is_cancelled()` 为真。
///   / Both return `DriverError::Cancelled` and `is_cancelled()` is true.
#[test]
fn cancel_returns_cancelled_() {
    let bytes = [1u8, 2u8, 3u8];
    let mut reader = SliceBuffRead::new(&bytes[..]);
    match buffex::block_on(
        DecodeAsync::new(MiniDecoder::new_(), &mut reader).may_cancel_with(CancelledToken::new()),
    ) {
        Err(err) => assert!(err.is_cancelled(), "decode 应返回 Cancelled，实际：{err:?}"),
        Ok(_) => panic!("已取消令牌下 decode 不应成功"),
    }

    let mut storage = [0u8; 16usize];
    let mut writer = SliceBuffWrite::new(&mut storage[..]);
    let mut encoder = MiniEncoder::new_(b"cancel".as_slice());
    match buffex::block_on(
        EncodeAsync::new(&mut encoder, &mut writer).may_cancel_with(CancelledToken::new()),
    ) {
        Err(err) => assert!(err.is_cancelled(), "encode 应返回 Cancelled，实际：{err:?}"),
        Ok(_) => panic!("已取消令牌下 encode 不应成功"),
    }
}

/// 验证截断输入报告 `UnexpectedEof` 且 `sum` 是已消费字节数。
/// Verify truncated input reports `UnexpectedEof` with the consumed byte count.
///
/// - 测试目标 / Goal：设备耗尽（SliceBuffRead 返回 `Closing`）且令牌未取消时，
///   驱动合成 EOF 错误。
///   / When the device is exhausted (`SliceBuffRead` returns `Closing`) and the token
///   is not cancelled, the driver synthesizes an EOF error.
/// - 测试手段 / Method：把完整 wire 截掉最后 2 字节再解码。
///   / Decode a wire truncated by the last two bytes.
/// - 判定标准 / Criteria：返回 `UnexpectedEof`，`sum` 等于完整 wire 长度减 2。
///   / It returns `UnexpectedEof` with `sum` equal to the wire length minus two.
#[test]
fn truncated_input_reports_unexpected_eof_() {
    let payload = b"truncated".as_slice();
    let wire = expected_wire_(payload);
    let cut = wire.len() - 2usize;
    let mut reader = SliceBuffRead::new(&wire[..cut]);
    match buffex::block_on(
        DecodeAsync::new(MiniDecoder::new_(), &mut reader)
            .may_cancel_with(NonCancellableToken::new()),
    ) {
        Err(DriverError::UnexpectedEof { sum }) => {
            assert_eq!(sum, cut, "EOF 前应已消费全部截断输入");
        }
        other => panic!("截断输入应报 EOF，实际：{other:?}"),
    }
}

/// 验证空输入报告 `UnexpectedEof`（`sum = 0`）。
/// Verify empty input reports `UnexpectedEof` with `sum = 0`.
///
/// - 测试目标 / Goal：空设备不等于成功，驱动必须报 EOF。
///   / An empty device is not a success; the driver must report EOF.
/// - 测试手段 / Method：对空切片设备解码。
///   / Decode from an empty slice device.
/// - 判定标准 / Criteria：返回 `UnexpectedEof { sum: 0 }`。
///   / It returns `UnexpectedEof { sum: 0 }`.
#[test]
fn empty_input_reports_unexpected_eof_() {
    let bytes = [0u8; 0];
    let mut reader = SliceBuffRead::new(&bytes[..]);
    match buffex::block_on(
        DecodeAsync::new(MiniDecoder::new_(), &mut reader)
            .may_cancel_with(NonCancellableToken::new()),
    ) {
        Err(DriverError::UnexpectedEof { sum }) => assert_eq!(sum, 0usize),
        other => panic!("空输入应报 EOF，实际：{other:?}"),
    }
}

/// 验证设备写满时报告设备错误（`Io`）。
/// Verify a full device reports a device error (`Io`).
///
/// - 测试目标 / Goal：`SliceBuffWrite` 容量不足时驱动把设备的 `Closing` 标签映射为
///   `DriverError::Io`，而不是静默截断或死循环。
///   / When `SliceBuffWrite` is full, the driver maps the device `Closing` tag to
///   `DriverError::Io` instead of silently truncating or looping forever.
/// - 测试手段 / Method：用只有 2 字节容量的写设备编码一条更长的消息。
///   / Encode a longer message into a writer with only two bytes of capacity.
/// - 判定标准 / Criteria：返回 `DriverError::Io`。
///   / It returns `DriverError::Io`.
#[test]
fn full_writer_reports_io_() {
    let payload = b"more than two bytes".as_slice();
    let mut storage = [0u8; 2usize];
    let mut writer = SliceBuffWrite::new(&mut storage[..]);
    let mut encoder = MiniEncoder::new_(payload);
    match buffex::block_on(
        EncodeAsync::new(&mut encoder, &mut writer).may_cancel_with(NonCancellableToken::new()),
    ) {
        Err(DriverError::Io(_)) => {}
        other => panic!("写满设备应报 Io，实际：{other:?}"),
    }
}

/// 验证 `block_on` 能驱动永远就绪的 future，并对永不就绪的 future 及时 panic。
/// Verify `block_on` drives always-ready futures and panics on never-ready ones.
///
/// - 测试目标 / Goal：noop-waker 执行器在 no_std 环境可用，且误用真实 IO future 时
///   不会静默挂起。
///   / The noop-waker executor works in a no_std context and does not hang silently
///   when misused with real-IO futures.
/// - 测试手段 / Method：先驱动 `core::future::ready`，再用 `catch_unwind` 驱动
///   `core::future::pending`。
///   / Drive `core::future::ready`, then drive `core::future::pending` inside
///   `catch_unwind`.
/// - 判定标准 / Criteria：就绪 future 返回其值；pending future 触发 panic。
///   / The ready future returns its value and the pending future panics.
#[test]
fn block_on_ready_and_pending_() {
    assert_eq!(buffex::block_on(core::future::ready(7usize)), 7usize);
    assert!(
        std::panic::catch_unwind(|| buffex::block_on(core::future::pending::<()>())).is_err(),
        "永不就绪的 future 应在轮询上限后 panic"
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 写侧手动提交段：取消路径
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证写侧手动提交段在取消路径上只提交有效前缀、不泄漏未初始化字节。
/// Verify the manual-commit write path only commits the valid prefix on cancellation.
///
/// - 测试目标 / Goal：设备在中途报 `WriteErrTag::Cancelled` 时，驱动返回
///   `DriverError::Cancelled`；取消前状态机写出的有效前缀已按 `written` 提交，
///   其余槽位保持未写入的初始值（既不被设备当成已初始化数据，也不会重复提交）。
///   / When the device reports `WriteErrTag::Cancelled`, the driver returns
///   `DriverError::Cancelled`; the valid prefix written before cancellation is
///   committed exactly once and the remaining slots stay untouched.
/// - 测试手段 / Method：`CancelAfterWriter` 只借出一段 4 字节空间，下一次
///   `write_async` 返回取消标签错误；用大于 4 字节的 payload 驱动 `EncodeAsync`。
///   / `CancelAfterWriter` lends one four-byte segment and returns a cancellation
///   error on the next `write_async`; drive `EncodeAsync` with a payload larger than
///   four bytes.
/// - 判定标准 / Criteria：返回 `Cancelled`；设备 `offset_ == 4`（提交过一次且只提交
///   一次）；前 4 字节等于 wire 前缀；第 4 字节之后仍是初始值 0。
///   / It returns `Cancelled`; the device `offset_` is 4 (committed exactly once);
///   the first four bytes equal the wire prefix and the bytes after offset four
///   remain zero.
#[test]
fn write_cancel_commits_valid_prefix_() {
    let payload = b"manual-commit-cancel".as_slice();
    let mut storage = [0u8; 64usize];
    // `offset_` 只由「已提交量」的 drop 回写推进：若驱动忘了 commit，它仍是 0。
    let (committed, result) = {
        let mut writer = CancelAfterWriter::new_(&mut storage[..]);
        let result = {
            let mut encoder = MiniEncoder::new_(payload);
            buffex::block_on(
                EncodeAsync::new(&mut encoder, &mut writer)
                    .may_cancel_with(NonCancellableToken::new()),
            )
        };
        (writer.offset_, result)
    };
    match result {
        Err(err) => assert!(
            err.is_cancelled(),
            "设备取消标签应映射为 Cancelled，实际：{err:?}"
        ),
        Ok(_) => panic!("设备取消后 encode 不应成功"),
    }
    assert_eq!(committed, 4usize, "取消前写出的 4 字节有效前缀应已手动提交");
    let wire = expected_wire_(payload);
    assert_eq!(
        &storage[..4usize],
        &wire[..4usize],
        "提交的有效前缀内容应等于 wire 前缀"
    );
    assert!(
        storage[4usize..].iter().all(|b| *b == 0u8),
        "未提交的槽位不应被当成已初始化数据写出"
    );
}

/// 只借出一段 4 字节空间、随后报告「取消」标签的测试写设备。
///
/// 用于覆盖 `driver::buffex` 写侧「手动提交设备段 + 取消」的组合：第一段按值
/// 借出（消费它的 `SegmMut` 在提交后 drop，`TrReclaim` 把提交量写回 `offset_`），
/// 第二次 `write_async` 返回 [`WriteErrTag::Cancelled`]。
struct CancelAfterWriter<'a> {
    /// 设备存储。
    storage_: &'a mut [u8],
    /// 已提交的写入偏移（由 `SegmReclaim` 推进）。
    offset_: usize,
    /// 还能借出的段数。
    rounds_: usize,
}

impl<'a> CancelAfterWriter<'a> {
    /// 构造只借出一段 `4` 字节空间的设备。
    fn new_(storage: &'a mut [u8]) -> Self {
        Self {
            storage_: storage,
            offset_: 0usize,
            rounds_: 1usize,
        }
    }
}

/// 取消标签错误：`TrTaggedError<WriteErrTag>::err_tag()` 返回
/// `WriteErrTag::Cancelled`，驱动据此返回 `DriverError::Cancelled`。
#[derive(Debug)]
struct CancelWriteErr;

impl core::fmt::Display for CancelWriteErr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("测试设备：写入被取消")
    }
}

impl core::error::Error for CancelWriteErr {}

impl TrTaggedError<WriteErrTag> for CancelWriteErr {
    fn err_tag(&self) -> WriteErrTag {
        WriteErrTag::Cancelled
    }
}

impl TrBuffTryWrite<u8> for CancelAfterWriter<'_> {
    type SegmMut<'f>
        = SegmMut<'f, u8, SegmReclaim<'f>>
    where
        Self: 'f;
    type Err = CancelWriteErr;

    fn try_write<'f>(
        &'f mut self,
        _demand: &Demand<usize>,
    ) -> SomeOf<Self::SegmMut<'f>, Self::Err> {
        if self.rounds_ == 0usize {
            return SomeOf::new_right(CancelWriteErr);
        }
        self.rounds_ -= 1usize;
        let start = self.offset_;
        let end = (start + 4usize).min(self.storage_.len());
        let target = &mut self.storage_[start..end];
        let len = target.len();
        let ptr = target.as_mut_ptr().cast::<MaybeUninit<u8>>();
        // SAFETY:
        // - `MaybeUninit<u8>` 与 `u8` 同布局同对齐，指针范围来自有效可变切片；
        // - `u8` 没有 drop 资源，把已初始化的 `u8` 槽位视为 `MaybeUninit<u8>`
        //   不会泄漏或重复释放；
        // - 返回的段借用 `self`（`'f`），与 `SegmReclaim`（指向 `self.offset_`）
        //   一起被 `SegmMut` 独占，不存在别名。
        let slots: &'f mut [MaybeUninit<u8>] = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
        let reclaim = SegmReclaim::new(Pin::new(&mut self.offset_));
        SomeOf::new_left(SegmMut::new(slots, reclaim))
    }
}

impl TrBuffWrite<u8> for CancelAfterWriter<'_> {
    type WriteAsync<'f>
        = ReadySegm<Self::SegmMut<'f>, Self::Err>
    where
        Self: 'f;

    fn write_async<'f>(&'f mut self, demand: &'f Demand<usize>) -> Self::WriteAsync<'f> {
        ReadySegm::new(<Self as TrBuffTryWrite<u8>>::try_write(self, demand))
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 1 字节粒度 codec：wire = payload + 0x00 终止符
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 1 字节粒度的最小解码器：每步只请求 1 字节，读到 `0x00` 终止符即成功。
#[derive(Debug, Default)]
struct NulDecoder {
    /// 已累积的 payload。
    payload_: Vec<u8>,
    /// 是否已完成。
    done_: bool,
}

impl NulDecoder {
    /// 构造解码器。
    fn new_() -> Self {
        Self::default()
    }
}

/// `NulDecoder` 的状态机。
struct NulDecodeMachine<'a> {
    /// 被借用的解码器。
    decoder_: &'a mut NulDecoder,
}

impl TrDecoder<Vec<u8>> for NulDecoder {
    type Error = core::convert::Infallible;

    type Machine<'a>
        = NulDecodeMachine<'a>
    where
        Self: 'a;

    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        NulDecodeMachine { decoder_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.payload_)
        } else {
            Err(self)
        }
    }
}

impl TrDecodeMachine for NulDecodeMachine<'_> {
    type Error = core::convert::Infallible;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let Some(&first) = rx.first() else {
            return Ok(DecodeMachineStatus::Progress {
                read: 0usize,
                needed: 1usize,
            });
        };
        if first == 0u8 {
            self.decoder_.done_ = true;
            return Ok(DecodeMachineStatus::Success {
                read: 1usize,
                sum: self.decoder_.payload_.len() + 1usize,
            });
        }
        self.decoder_.payload_.push(first);
        Ok(DecodeMachineStatus::Progress {
            read: 1usize,
            needed: 1usize,
        })
    }
}

/// 1 字节粒度的最小编码器：payload 后写 `0x00` 终止符，每次 `feed` 最多写 1 字节。
#[derive(Clone, Copy, Debug)]
struct NulEncoder<'a> {
    /// 待编码 payload。
    payload_: &'a [u8],
}

impl<'a> NulEncoder<'a> {
    /// 构造编码器。
    fn new_(payload: &'a [u8]) -> Self {
        Self { payload_: payload }
    }
}

/// `NulEncoder` 的状态机。
struct NulEncodeMachine<'m> {
    /// 待编码 payload。
    payload_: &'m [u8],
    /// 已写出的字节数（含终止符）。
    pos_: usize,
}

impl<'a> TrEncoder<[u8]> for NulEncoder<'a> {
    type Error = core::convert::Infallible;

    type Machine<'m>
        = NulEncodeMachine<'m>
    where
        Self: 'm;

    fn machine(&mut self) -> Self::Machine<'_> {
        NulEncodeMachine {
            payload_: self.payload_,
            pos_: 0usize,
        }
    }
}

impl TrEncodeMachine for NulEncodeMachine<'_> {
    type Error = core::convert::Infallible;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let total = self.payload_.len() + 1usize;
        if self.pos_ == total || tx.is_empty() {
            return Ok(EncodeMachineStatus::Progress {
                written: 0usize,
                needed: total - self.pos_,
            });
        }
        let byte = if self.pos_ == self.payload_.len() {
            0u8
        } else {
            self.payload_[self.pos_]
        };
        tx[0] = byte;
        self.pos_ += 1usize;
        if self.pos_ == total {
            Ok(EncodeMachineStatus::Success {
                written: 1usize,
                sum: self.pos_,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written: 1usize,
                needed: 1usize,
            })
        }
    }
}
