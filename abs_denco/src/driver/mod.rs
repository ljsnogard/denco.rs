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
//! | `driver-buffex` | `buffex`：泛型 over `abs_buff` trait 的 sans-io 异步驱动（`decode`/`encode`/`block_on`，**no_std**） | `abs_buff`、`abs_cancel`、`gen_mcf2` | 是 |
//! | `driver-tokio` | `tokio`：tokio 异步设备便捷层（`decode`/`encode`/`encode_close`） | `driver-buffex`、`std`、`tokio`、`buffex_tokio_adapt` | 是 |
//! | `driver-compio` | `compio`：compio 异步设备便捷层（`decode`/`encode`/`encode_close`，构造需在 compio runtime 内） | `driver-buffex`、`std`、`compio`、`buffex_compio_adapt` | 是 |
//! | `driver` | umbrella：以上全部（**待 S4**） | 全部 | 是 |
//!
//! # 与 runtime 的关系
//!
//! `driver::sync` 后端不依赖任何 runtime；`driver::buffex`（S2）同样不依赖
//! runtime、不 spawn 任务，只以 `abs_buff` trait 泛化设备。后续 tokio/compio
//! 便捷层（S3/S4）复用 `driver::buffex`，也不 spawn 上层任务（适配器自身的泵
//! 约束见对应模块文档）。
//!
//! # 错误
//!
//! 所有后端统一返回 [`DriverError`]：状态机错误与设备错误原样携带，取消 /
//! EOF / 契约违规由驱动层标注；便捷入口构造失败返回 [`InitError`]。
//!
//! # Examples
//!
//! 最小用法（解码端形状示意，真实 decoder 来自格式 crate 或 derive 生成的用户
//! 入口）：
//!
//! ```ignore
//! use abs_denco::driver::sync;
//!
//! let decoder = JsonDecoder::new(Record::denco_decoder(&cfg.message), cfg);
//! let got: Record = sync::decode(decoder, &mut reader)?;
//! ```
//!
//! 异步设备用 `buffex`（S2）：
//!
//! ```ignore
//! use abs_denco::driver::buffex::{self, SliceBuffRead};
//!
//! let mut reader = SliceBuffRead::new(&wire);
//! let got: Record = buffex::block_on(buffex::decode(decoder, &mut reader, token))?;
//! ```

mod error_;

#[cfg(feature = "driver-buffex")]
mod buffex_;

#[cfg(feature = "driver-compio")]
mod compio_;

#[cfg(feature = "driver-std")]
mod sync_;

#[cfg(feature = "driver-tokio")]
mod tokio_;

pub use error_::{DriverError, InitError};

/// 泛型 `abs_buff` 设备驱动（feature = `driver-buffex`，**no_std**）。
///
/// 只以 [`abs_buff`] 的 `TrBuffRead` / `TrBuffWrite` trait 泛化设备，不接触具体
/// runtime；buffex 环、tokio/compio 适配器、内存切片设备都能复用同一份驱动代码。
/// 取消令牌作为入参，内部每个 await 点都会响应取消（AGENTS #4）。
///
/// `block_on` 是 noop-waker 执行器，用于「每次 poll 都立即就绪」的内存设备
/// （`SliceBuffRead` / `SliceBuffWrite`），不需要 async runtime。
#[cfg(feature = "driver-buffex")]
pub mod buffex {
    pub use abs_buff::{
        Demand, SliceBuffRead, SliceBuffWrite, TrBuffRead, TrBuffTryRead, TrBuffTryWrite,
        TrBuffWrite,
    };
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};

    pub use super::buffex_::{block_on, decode, encode};
}

/// tokio 便捷驱动（feature = `driver-tokio`）。
///
/// 内部复用 [`buffex`]（泛型 `abs_buff` 驱动）+ `buffex_tokio_adapt`：调用方只给
/// 「tokio 设备 + 环容量 + 取消令牌」，适配器与收尾（flush/close）由本模块负责。
/// 不 spawn 任务；future 不是 `Send`（不能 `tokio::spawn`），单连接顺序处理即可。
/// 取消语义与 [`buffex`] 一致（AGENTS #4）。
///
/// 高级逃生口：[`tokio::buffered_read`] / [`tokio::buffered_write`] 自行构造适配器，
/// [`tokio::adapt`] 暴露底层适配器（可用 `take_error` 取设备原始 `io::Error`）。
#[cfg(feature = "driver-tokio")]
pub mod tokio {
    pub use super::tokio_::{AllocConfig, CancelledToken, ConsumerError, NonCancellableToken};
    pub use super::tokio_::{
        DEFAULT_RING_CAP, adapt, buffered_read, buffered_write, decode, encode, encode_close,
    };
    pub use super::tokio_::{ProducerError, ReadIoError, WriteIoError};
}

/// compio 便捷驱动（feature = `driver-compio`）。
///
/// 内部复用 [`buffex`]（泛型 `abs_buff` 驱动）+ `buffex_compio_adapt`：调用方只给
/// 「compio 设备 + 环容量 + 取消令牌」，适配器与收尾（flush/close）由本模块负责。
/// **适配器构造即 spawn 后台泵**，因此必须在运行中的 compio runtime 内调用，否则
/// 返回 `InitError::NotInRuntime`；设备需 `'static`。本模块自身不 spawn 上层任务，
/// future 不是 `Send`、绑定本线程 runtime。取消语义与 [`buffex`] 一致（AGENTS #4）。
///
/// 高级逃生口：[`compio::buffered_read`] / [`compio::buffered_write`] 自行构造适配器，
/// [`compio::adapt`] 暴露底层适配器（可用 `take_error` 取设备原始 `io::Error`）。
///
/// **命名提示**：模块名与 `compio` crate 同名，建议别名导入
/// `use abs_denco::driver::compio as compio_driver;`。
#[cfg(feature = "driver-compio")]
pub mod compio {
    pub use super::compio_::{AdapterInitError, AllocConfig, ConsumerError, ProducerError};
    pub use super::compio_::{CancelledToken, NonCancellableToken, ReadIoError, WriteIoError};
    pub use super::compio_::{
        DEFAULT_RING_CAP, adapt, buffered_read, buffered_write, decode, encode, encode_close,
    };
}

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
