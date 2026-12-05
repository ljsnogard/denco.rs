//! 驱动层（feature 门控）：把 sans-io 状态机接到真实 IO 设备。
//!
//! 本模块只提供「**一条完整消息**的读取/写出」：协议推进仍由
//! [`TrDecoder`](crate::de::TrDecoder) /
//! [`TrEncoder`](crate::en::TrEncoder) 的 sans-io 状态机完成，驱动只做
//! 「借缓冲 → `feed` → 按状态提交/继续」与设备收尾，不感知具体格式
//! （JSON / MessagePack / 未来格式都复用同一套驱动）。成功时不读取下一条消息；
//! 取消或输入提前结束时消息不完整（需要重试请重新构造 decoder/encoder）。
//!
//! # 四种后端对照
//!
//! | 后端模块 | 设备类型 | runtime 要求 | spawn 语义 | 取消 | 写侧收尾 |
//! | --- | --- | --- | --- | --- | --- |
//! | `sync` | `std::io::Read` / `std::io::Write`（stdio、阻塞 UDS、文件、内存） | 无 | 不 spawn | **无令牌**：靠设备读超时/信号 | 编码结束 `flush`，不 close |
//! | `buffex` | `abs_buff::TrBuffRead` / `abs_buff::TrBuffWrite`（buffex 环、各种适配器、内存切片） | 无 | 不 spawn | 令牌入参，每个 await 点响应 | 不自动收尾（用户对 `TrBuffFlush` 调 flush/close） |
//! | `tokio` | `tokio::io::AsyncRead` / `tokio::io::AsyncWrite`（按值传入） | 在 tokio runtime 内调用 | 不 spawn（适配器按需驱动） | 令牌入参 | `encode` 内置 flush；`encode_close` 再 close |
//! | `compio` | `compio::io::AsyncRead` / `compio::io::AsyncWrite`（按值传入，需 `'static`） | **必须在运行中的 compio runtime 内构造** | 适配器自身 spawn 后台泵；驱动层不 spawn 上层任务 | 令牌入参 | `encode` 内置 flush；`encode_close` 再 close |
//!
//! 四者共用同一套 sans-io 状态机与 [`DriverError`]；`tokio`/`compio` 只是把
//! `buffex` 泛型驱动套上对应运行时的环形缓冲适配器，因此行为（分窗、取消、
//! EOF、错误偏移）保持一致。
//!
//! # feature 与依赖边界
//!
//! 驱动层全部是**默认关闭**的 optional feature；默认构建仍是 `no_std` core、
//! 不拉 tokio/compio/buffex。各 feature 含义见下表：
//!
//! | feature | 提供的后端 | 隐含 | 需要 nightly |
//! | --- | --- | --- | --- |
//! | `driver-std` | `sync`：同步 `std::io` 驱动（stdio / 阻塞 UDS / 内存设备） | `std` | 否 |
//! | `driver-buffex` | `buffex`：泛型 over `abs_buff` 的 sans-io 异步驱动（**no_std**） | `abs_buff`、`abs_cancel`、`gen_mcf2` | 是 |
//! | `driver-tokio` | `tokio`：tokio 异步设备便捷层 | `driver-buffex`、`std`、`tokio`、`buffex_tokio_adapt` | 是 |
//! | `driver-compio` | `compio`：compio 异步设备便捷层 | `driver-buffex`、`std`、`compio`、`buffex_compio_adapt` | 是 |
//! | `driver` | umbrella：以上四种全开（demo/集成测试方便） | 以上全部 | 是 |
//!
//! 要点：
//!
//! * `driver-buffex` **不隐含 `std`**（驱动只用 `core` + `abs_buff` + `abs_cancel`），
//!   `block_on` 也只依赖 `core`；
//! * `driver-std` 不需要 nightly；其余三个（含 umbrella `driver`）需要 nightly
//!   （`abs_buff` 的 nightly features + `gen_mcf2` 生成物用
//!   `impl_trait_in_assoc_type`）；
//! * `driver` **不加入 default**：它会把 tokio 与 compio 两个 runtime 都拉进依赖图，
//!   库用户应只开自己需要的细粒度 feature；
//! * 依赖来源是 gitee 的 `buffex.rs` / `cancel_rs` 仓库（与仓库其它 dev-deps 同源）；
//!   git 依赖**不能发布到 crates.io**，`abs_denco` 若计划发布，D0 驱动 feature 只能在
//!   源仓库内使用，或等这些 crate 发布后切换为 registry 源（见
//!   `dev-notes/2026-12-06-abs-denco-driver-layer.md`）。
//!
//! # 命名提示
//!
//! 模块名与依赖 crate 同名会遮蔽路径：
//!
//! * `driver::sync` 用 `sync` 而非 `std`，避免 `use abs_denco::driver::std;` 遮蔽标准库；
//! * `driver::tokio` / `driver::compio` 与 crate 同名：建议别名导入
//!   `use abs_denco::driver::tokio as tokio_driver;`（compio 同理），否则
//!   `tokio::io::...` 会解析到驱动模块。
//!
//! # 取消与收尾
//!
//! 异步后端（`buffex`/`tokio`/`compio`）的公开函数都接收任意
//! `abs_cancel::TrCancellationToken`：内部每个 await 点用
//! `may_cancel_with(child_token())` 包裹，循环头再查 `is_cancelled()` 快速失败，
//! 令牌触发时返回 [`DriverError::Cancelled`]，不 panic。取消后消息不完整，不能续读。
//!
//! 写侧收尾有两种语义：`flush`（保证数据到达设备，可继续写）与 `close`
//! （shutdown 写半部，让对端读到 EOF）。`sync` 与 `buffex` 不替调用方决定收尾；
//! `tokio`/`compio` 提供 `encode`（flush）与 `encode_close`（flush + close）两个入口。
//!
//! # 错误
//!
//! 所有后端统一返回 [`DriverError`]：状态机错误与设备错误原样携带（不丢偏移），
//! 取消 / EOF / 契约违规由驱动层标注；便捷入口构造适配器失败返回 [`InitError`]
//! （容量非法 / 不在 compio runtime 内）。
//!
//! # Examples
//!
//! 下面是四条使用路径的**形状示意**（`JsonDecoder`/`Record`/`cfg` 来自格式 crate 与
//! derive 生成的用户入口，不在本 crate 内；每个后端可编译的完整示例见对应子模块的
//! rustdoc）：
//!
//! ```ignore
//! // ① 同步 std::io：stdio / 阻塞 UDS / 内存设备
//! use abs_denco::driver::sync;
//! let got: Record = sync::decode(JsonDecoder::new(Record::denco_decoder(&cfg.message), cfg), &mut reader)?;
//! let mut encoder = JsonEncoder::new(resp.denco_encoder(&cfg.message), cfg);
//! sync::encode::<Record, _, _>(&mut encoder, &mut writer)?; // 写完自动 flush
//! ```
//!
//! ```ignore
//! // ② 泛型 abs_buff：无 runtime 的内存设备（也可换成任意 TrBuffRead/TrBuffWrite）
//! use abs_denco::driver::buffex::{self, SliceBuffRead};
//! let mut reader = SliceBuffRead::new(&wire);
//! let got: Record = buffex::block_on(buffex::decode(decoder, &mut reader, token))?;
//! ```
//!
//! ```ignore
//! // ③ tokio：设备按值传入，内部建环；encode_close 让对端读到 EOF
//! use abs_denco::driver::tokio as tokio_driver;
//! let (r, w) = stream.into_split();
//! let got: Record = tokio_driver::decode(decoder, r, tokio_driver::DEFAULT_RING_CAP, token).await?;
//! tokio_driver::encode_close::<Record, _, _, _>(&mut encoder, w, tokio_driver::DEFAULT_RING_CAP, token).await?;
//! ```
//!
//! ```ignore
//! // ④ compio：必须在 compio runtime 内调用，设备需 'static
//! use abs_denco::driver::compio as compio_driver;
//! let (r, w) = stream.into_split();
//! let got: Record = compio_driver::decode(decoder, r, compio_driver::DEFAULT_RING_CAP, token).await?;
//! compio_driver::encode_close::<Record, _, _, _>(&mut encoder, w, compio_driver::DEFAULT_RING_CAP, token).await?;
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
/// 实现 `std::io::Read` / `std::io::Write` 的设备；驱动只接触 sans-io 状态机，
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
