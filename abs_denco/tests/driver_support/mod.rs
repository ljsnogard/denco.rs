//! D0 驱动集成测试共用的最小「长度前缀」codec。
//!
//! wire 形状：`u32` 小端的 payload 字节数 + payload 本体。它只用于测试驱动层的
//! 「读取/写出一条完整消息」语义（分窗、EOF、错误偏移、设备错误），不是格式实现，
//! 也不属于 `abs_denco` 的公开 API。
//!
//! 本目录名以 `driver_` 开头且位于 `tests/` 的子目录中，因此不会被自动发现为独立
//! 测试目标；只有显式 `mod driver_support;` 的测试文件会编译它。
//!
//! 各测试 target 只用到本模块的一部分 helper（例如 UDS 辅助只在 `driver_stdio_`
//! 里用），因此允许本测试支持模块内存在「当前 target 未使用」的项。
#![allow(dead_code)]

use std::{
    io,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

/// 给同一进程内并行运行的测试分配互不相同的 socket 路径编号。
static NEXT_SOCK_ID_: AtomicUsize = AtomicUsize::new(0usize);

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};

/// 本 codec 允许的最大 payload 字节数（用于构造可预期的格式错误）。
pub const MAX_PAYLOAD: usize = 1usize << 20usize;

/// 构造一条 wire 字节（`u32` LE 长度 + payload）。
pub fn expected_wire_(payload: &[u8]) -> Vec<u8> {
    let mut wire = Vec::with_capacity(4usize + payload.len());
    wire.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    wire.extend_from_slice(payload);
    wire
}

/// 构造一个「长度超过 [`MAX_PAYLOAD`]」的坏头部（解码时应报格式错误）。
pub fn bad_length_header_() -> [u8; 4usize] {
    (u32::MAX).to_le_bytes()
}

/// 最小解码错误：携带失败前本次已消费量与累计消费量（对齐 `TrDecodeError`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MiniDecodeError {
    /// 失败判定前本次 `feed` 已消费的字节数。
    read_: usize,
    /// 失败判定前累计消费的字节数。
    sum_: usize,
}

impl MiniDecodeError {
    /// 构造错误。
    fn new_(read: usize, sum: usize) -> Self {
        Self {
            read_: read,
            sum_: sum,
        }
    }
}

impl core::fmt::Display for MiniDecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("payload 长度超过 mini codec 允许的上限")
    }
}

impl core::error::Error for MiniDecodeError {}

impl TrDecodeError for MiniDecodeError {
    fn read(&self) -> usize {
        self.read_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}

/// 最小解码器：从 `u32` LE 长度 + payload 的 wire 中解码出 payload。
#[derive(Debug, Default)]
pub struct MiniDecoder {
    /// 解码状态。
    state_: MiniDecodeState,
}

/// `MiniDecoder` 的累积状态。
#[derive(Debug, Default)]
struct MiniDecodeState {
    /// 尚未读完的长度头。
    header_: [u8; 4usize],
    /// 长度头已读到的字节数。
    header_len_: usize,
    /// 已解析出的 payload 长度。
    payload_len_: Option<usize>,
    /// 已累积的 payload。
    payload_: Vec<u8>,
    /// 累计消费字节数。
    total_: usize,
    /// 是否已完成（用于 `try_into_output`）。
    done_: bool,
}

impl MiniDecoder {
    /// 构造一个新的最小解码器。
    pub fn new_() -> Self {
        Self::default()
    }
}

impl TrDecoder<[u8]> for MiniDecoder {
    type Error = MiniDecodeError;

    type Machine<'a>
        = MiniDecodeMachine<'a>
    where
        Self: 'a;

    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        MiniDecodeMachine {
            state_: &mut self.state_,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.state_.done_ {
            Ok(self.state_.payload_)
        } else {
            Err(self)
        }
    }
}

/// `MiniDecoder` 的状态机（借用 decoder 的状态）。
pub struct MiniDecodeMachine<'a> {
    /// 被借用的解码状态。
    state_: &'a mut MiniDecodeState,
}

impl TrDecodeMachine for MiniDecodeMachine<'_> {
    type Error = MiniDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let st = &mut *self.state_;
        let mut read = 0usize;
        loop {
            if let Some(len) = st.payload_len_ {
                let need = len - st.payload_.len();
                if need == 0usize {
                    st.total_ += read;
                    st.done_ = true;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: st.total_,
                    });
                }
                if read == rx.len() {
                    break;
                }
                let take = need.min(rx.len() - read);
                st.payload_.extend_from_slice(&rx[read..read + take]);
                read += take;
                continue;
            }
            if read == rx.len() {
                break;
            }
            st.header_[st.header_len_] = rx[read];
            st.header_len_ += 1;
            read += 1;
            if st.header_len_ == 4usize {
                let len = u32::from_le_bytes(st.header_) as usize;
                if len > MAX_PAYLOAD {
                    st.total_ += read;
                    return Err(MiniDecodeError::new_(read, st.total_));
                }
                st.payload_len_ = Some(len);
            }
        }
        st.total_ += read;
        let needed = match st.payload_len_ {
            None => 4usize - st.header_len_,
            Some(len) => len - st.payload_.len(),
        };
        Ok(DecodeMachineStatus::Progress { read, needed })
    }
}

/// 最小编码器：把 payload 编码成 `u32` LE 长度 + payload。
#[derive(Clone, Copy, Debug)]
pub struct MiniEncoder<'a> {
    /// 待编码的 payload。
    payload_: &'a [u8],
}

impl<'a> MiniEncoder<'a> {
    /// 用一段 payload 构造编码器。
    pub fn new_(payload: &'a [u8]) -> Self {
        Self { payload_: payload }
    }
}

impl<'a> TrEncoder<[u8]> for MiniEncoder<'a> {
    type Error = core::convert::Infallible;

    type Machine<'m>
        = MiniEncodeMachine<'m>
    where
        Self: 'm;

    fn machine(&mut self) -> Self::Machine<'_> {
        MiniEncodeMachine {
            payload_: self.payload_,
            pos_: 0usize,
        }
    }
}

/// `MiniEncoder` 的状态机（记录已写出位置）。
pub struct MiniEncodeMachine<'m> {
    /// 待编码的 payload。
    payload_: &'m [u8],
    /// 已写出的总字节数（含长度头）。
    pos_: usize,
}

impl TrEncodeMachine for MiniEncodeMachine<'_> {
    type Error = core::convert::Infallible;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let total = 4usize + self.payload_.len();
        let mut written = 0usize;
        while written < tx.len() && self.pos_ < total {
            let byte = if self.pos_ < 4usize {
                (self.payload_.len() as u32).to_le_bytes()[self.pos_]
            } else {
                self.payload_[self.pos_ - 4usize]
            };
            tx[written] = byte;
            written += 1;
            self.pos_ += 1;
        }
        if self.pos_ == total {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: self.pos_,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: total - self.pos_,
            })
        }
    }
}

/// 一个在写入超过 `limit` 字节后报设备错误的最小 `Write` 实现。
#[derive(Debug)]
pub struct FailingWriter {
    /// 还能成功写出的字节数。
    limit_: usize,
}

impl FailingWriter {
    /// 构造「最多成功写出 `limit` 字节」的失败写端。
    pub fn new_(limit: usize) -> Self {
        Self { limit_: limit }
    }
}

impl io::Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() <= self.limit_ {
            self.limit_ -= buf.len();
            Ok(buf.len())
        } else {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "模拟写失败"))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 短路径 UDS 的测试文件守卫：drop 时删除 socket 文件。
#[derive(Debug)]
pub struct SockGuard {
    /// socket 路径。
    path_: PathBuf,
}

impl SockGuard {
    /// 占用一个以 `tag` 区分、进程内编号唯一的临时 socket 路径
    /// （`/tmp` 下，短于 UDS 路径上限）。
    pub fn new_(tag: &str) -> Self {
        let id = NEXT_SOCK_ID_.fetch_add(1usize, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("denco-d0-{tag}-{}-{id}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Self { path_: path }
    }

    /// socket 路径。
    pub fn path_(&self) -> &std::path::Path {
        &self.path_
    }
}

impl Drop for SockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path_);
    }
}

/// 给阻塞 UDS 设置读写超时，避免测试因驱动 bug 永久挂起（AGENTS #12）。
pub fn set_timeouts_(stream: &std::os::unix::net::UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5u64)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5u64)))?;
    Ok(())
}
