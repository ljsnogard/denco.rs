//! 驱动层（feature 门控）：把 sans-io 状态机接到真实 IO 设备。
//!
//! 本模块只提供「**一条完整消息**的读取/写出」：协议推进仍由
//! [`TrDecoder`](crate::de::TrDecoder) /
//! [`TrEncoder`](crate::en::TrEncoder) 的 sans-io 状态机完成，驱动只做
//! 「借缓冲 → `feed` → 按状态提交/继续」与设备收尾，不感知具体格式
//! （JSON / MessagePack / 未来格式都复用同一套驱动）。
//!
//! # feature
//!
//! 驱动层全部是**默认关闭**的 optional feature；默认构建仍是 `no_std` core、
//! 不拉 tokio/compio/buffex。各 feature 含义见下表：
//!
//! | feature | 提供的后端 | 隐含 | 需要 nightly |
//! | --- | --- | --- | --- |
//! | `driver-std` | `sync`：同步 `std::io::{Read,Write}`（stdio / 阻塞 UDS / 内存设备） | `std` | 否 |
//! | `driver-buffex` | `buffex`：泛型 over `abs_buff` trait 的 sans-io 异步驱动（**待 S2**） | `abs_buff` 等 | 是 |
//! | `driver-tokio` | `tokio`：tokio 异步设备便捷层（**待 S3**） | `driver-buffex`、`std` | 是 |
//! | `driver-compio` | `compio`：compio 异步设备便捷层（**待 S4**） | `driver-buffex`、`std` | 是 |
//! | `driver` | umbrella：以上全部（**待 S4**） | 全部 | 是 |
//!
//! # 与 runtime 的关系
//!
//! `driver::sync` 后端不依赖任何 runtime；异步后端（S2–S4）也**不 spawn** 任务，
//! 因此驱动本身与 runtime 无关（tokio/compio 适配器的约束见后续小节）。
//!
//! # 错误
//!
//! 所有后端统一返回 [`DriverError`]：状态机错误与设备错误原样携带，取消 /
//! EOF / 契约违规由驱动层标注；便捷入口构造失败返回 [`InitError`]。
//!
//! # Examples
//!
//! S1 只提供同步后端，最小用法（解码端形状示意，真实 decoder 来自格式 crate
//! 或 derive 生成的用户入口）：
//!
//! ```ignore
//! use abs_denco::driver::sync;
//!
//! let decoder = JsonDecoder::new(Record::denco_decoder(&cfg.message), cfg);
//! let got: Record = sync::decode(decoder, &mut reader)?;
//! ```

mod error_;

#[cfg(feature = "driver-std")]
mod sync_;

pub use error_::{DriverError, InitError};

/// 同步 `std::io` 驱动（feature = `driver-std`）。
///
/// 覆盖 `stdin`/`stdout`、阻塞 `UnixStream`、文件、`&[u8]` / `Vec<u8>` 等一切
/// 实现 [`std::io::Read`] / [`std::io::Write`] 的设备；驱动只接触 sans-io 状态机，
/// 不感知具体格式。
///
/// 同步路径**不接收取消令牌**：阻塞 `read` 无法被令牌打断，取消由设备读超时
/// （`set_read_timeout`）或操作系统信号负责。
#[cfg(feature = "driver-std")]
pub mod sync {
    pub use super::sync_::{
        DEFAULT_WINDOW, decode, decode_with_window, encode, encode_with_window,
    };
}
