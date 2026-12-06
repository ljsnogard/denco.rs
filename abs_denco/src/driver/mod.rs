//! 驱动层（feature 门控）：把 sans-io 状态机接到真实 IO 设备。
//!
//! 本模块只提供「**一条完整消息**的读取/写出」：协议推进仍由
//! [`TrDecoder`](crate::de::TrDecoder) /
//! [`TrEncoder`](crate::en::TrEncoder) 的 sans-io 状态机完成，驱动只做
//! 「借缓冲 → `feed` → 按状态提交/继续」与设备收尾，不感知具体格式
//! （JSON / MessagePack / 未来格式都复用同一套驱动）。成功时不读取下一条消息；
//! 取消或输入提前结束时消息不完整（需要重试请重新构造 decoder/encoder）。
//!
//! # 公开接口：可取消类型 + 调用方窗口
//!
//! 异步后端直接公开 `gen_mcf2::gen_may_cancel_future` 生成的可取消类型，而不是
//! 返回 `impl Future` 的包装函数——调用方自行决定取消路径：
//!
//! ```ignore
//! // 不可取消
//! let out = DecodeAsync::new(decoder, reader, &mut window).await?;
//! // 可取消（需 `TrMayCancel` 在作用域内）
//! let out = DecodeAsync::new(decoder, reader, &mut window)
//!     .may_cancel_with(token).await?;
//! ```
//!
//! 窗口缓冲由**调用方**提供，驱动内部不做堆分配：
//!
//! * `sync` / `tokio`：传 `&mut [u8]`；
//! * `compio`：完成式 IO 的缓冲必须转移所有权，传 `B: compio::buf::IoBufMut`
//!   （`[u8; N]` / `Vec<u8>` / `Box<[u8]>`）；缓冲被 future 消费；
//! * `buffex`：设备自己借出/归还段，不需要窗口参数。
//!
//! # 四种后端对照
//!
//! | 后端模块 | 设备类型 | runtime 要求 | spawn 语义 | 取消 | 写侧收尾 |
//! | --- | --- | --- | --- | --- | --- |
//! | `sync` | `std::io::Read` / `std::io::Write`（stdio、阻塞 UDS、文件、内存） | 无 | 不 spawn | **无令牌**：靠设备读超时/信号 | 编码结束 `flush`，不 close |
//! | `buffex` | `abs_buff::TrBuffRead` / `abs_buff::TrBuffWrite`（buffex 环、各种适配器、内存切片） | 无 | 不 spawn | 令牌入参（可 `may_cancel_with`） | 不自动收尾（用户对 `TrBuffFlush` 调 flush/close） |
//! | `tokio` | `tokio::io::AsyncRead` / `tokio::io::AsyncWrite`（按值传入） | 在 tokio runtime 内轮询 | 不 spawn | `may_cancel_with`，每个 await 点用 `OkOr` 竞速 | `EncodeAsync` flush；`EncodeCloseAsync` 再 shutdown |
//! | `compio` | `compio::io::AsyncRead` / `compio::io::AsyncWrite`（按值传入） | **在运行中的 compio runtime 内轮询** | 不 spawn | 同上 | 同上 |
//!
//! 四者共用同一套 sans-io 状态机与 [`DriverError`]、相同的「一条消息 / EOF /
//! 契约 / 取消 / flush vs close」语义，但**实现各自独立**：`tokio` / `compio`
//! 直接对各自的 `AsyncRead` / `AsyncWrite` 写驱动循环，不经 `abs_buff` 适配器，
//! 也不依赖 `driver-buffex`。
//!
//! # feature 与依赖边界
//!
//! 驱动层全部是**默认关闭**的 optional feature；默认构建仍是 `no_std` core、
//! 不拉 tokio/compio/buffex。各 feature 含义见下表：
//!
//! | feature | 提供的后端 | 隐含 | 需要 nightly |
//! | --- | --- | --- | --- |
//! | `driver-std` | `sync`：同步 `std::io` 驱动（stdio / 阻塞 UDS / 内存设备） | `std` | 否 |
//! | `driver-buffex` | `buffex`：泛型 over `abs_buff` 的 sans-io 异步驱动 + `block_on`（**no_std**） | `abs_buff`、`abs_cancel`、`gen_mcf2` | 是 |
//! | `driver-tokio` | `tokio`：tokio 设备独立驱动 | `std`、`tokio`、`abs_cancel/ok_or`、`gen_mcf2`；**不隐含 `abs_buff` / `driver-buffex`** | 是 |
//! | `driver-compio` | `compio`：compio 设备独立驱动 | `std`、`compio`、`abs_cancel/ok_or`、`gen_mcf2`；**不隐含 `abs_buff` / `driver-buffex`** | 是 |
//! | `driver` | umbrella：以上四种全开（demo/集成测试方便） | 以上全部 | 是 |
//!
//! 要点：
//!
//! * `driver-buffex` **不隐含 `std`**（驱动只用 `core` + `abs_buff` + `abs_cancel`），
//!   `block_on` 也只依赖 `core`；
//! * `driver-tokio` / `driver-compio` 的依赖树**不含 `abs_buff`**：这两个 feature
//!   只拉各自 runtime + `abs_cancel`/`gen_mcf2`，`abs_buff` 只在显式启用
//!   `driver-buffex`（或 umbrella `driver`）时进入依赖图——这是「每个 runtime
//!   独立一套实现」而不是「复用 buffex 适配器」的核心理由（feature 真隔离）；
//! * `abs_cancel` 的 `ok_or` feature 只在 `driver-tokio` / `driver-compio` 启用：
//!   `driver-buffex` 的设备 future 本身实现 `TrMayCancel`，不需要 `OkOr`；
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
//! 异步后端（`buffex`/`tokio`/`compio`）的公开类型都由 `gen_mcf2` 生成，调用方用
//! `.may_cancel_with(token)` 选择取消路径；内部每个 await 点响应取消
//! （`buffex` 用设备 future 自带的 `TrMayCancel`；`tokio`/`compio` 的原生 IO
//! future 不实现该 trait，用 `abs_cancel::ok_or::XtOkOr` 与
//! `cancel.child_token().cancellation()` 竞速），循环头再查 `is_cancelled()`
//! 快速失败。令牌触发时返回 [`DriverError::Cancelled`]，不 panic。取消后消息不完整，
//! 不能续读。
//!
//! 写侧收尾有两种语义：`flush`（保证数据到达设备，可继续写）与 `close`
//! （shutdown 写半部，让对端读到 EOF）。`sync` 与 `buffex` 不替调用方决定收尾；
//! `tokio`/`compio` 提供 `EncodeAsync`（flush）与 `EncodeCloseAsync`
//! （flush + shutdown）两个类型。
//!
//! # 错误
//!
//! 所有后端统一返回 [`DriverError`]：状态机错误与设备错误原样携带（不丢偏移），
//! 取消 / EOF / 契约违规由驱动层标注。四个后端都是独立实现、不再在函数内部构造
//! 缓冲适配器，因此没有「初始化失败」这一类错误。
//!
//! # Examples
//!
//! 下面是四条使用路径的**形状示意**（`JsonDecoder`/`Record`/`cfg` 来自格式 crate 与
//! derive 生成的用户入口，不在本 crate 内；每个后端可编译的完整示例见对应子模块的
//! rustdoc）：
//!
//! ```ignore
//! // ① 同步 std::io：窗口由调用方提供（栈数组 / Vec / 复用缓冲均可）
//! use abs_denco::driver::sync;
//! let mut window = [0u8; 8192];
//! let got: Record = sync::decode(JsonDecoder::new(Record::denco_decoder(&cfg.message), cfg), &mut reader, &mut window)?;
//! let mut encoder = JsonEncoder::new(resp.denco_encoder(&cfg.message), cfg);
//! sync::encode::<Record, _, _>(&mut encoder, &mut writer, &mut window)?; // 写完自动 flush
//! ```
//!
//! ```ignore
//! // ② 泛型 abs_buff：无 runtime 的内存设备（设备自带缓冲，无窗口参数）
//! use abs_denco::driver::buffex::{self, DecodeAsync, EncodeAsync, SliceBuffRead};
//! let mut reader = SliceBuffRead::new(&wire);
//! let got: Record = buffex::block_on(DecodeAsync::new(decoder, &mut reader).may_cancel_with(token))?;
//! ```
//!
//! ```ignore
//! // ③ tokio：设备按值传入，窗口由调用方提供；EncodeCloseAsync 让对端读到 EOF
//! use abs_denco::driver::tokio as tokio_driver;
//! let (r, w) = stream.into_split();
//! let mut window = [0u8; 8192];
//! let got: Record = tokio_driver::DecodeAsync::new(decoder, r, &mut window).may_cancel_with(token).await?;
//! tokio_driver::EncodeCloseAsync::new::<Record, _, _, _>(&mut encoder, w, &mut window)
//!     .may_cancel_with(token).await?;
//! ```
//!
//! ```ignore
//! // ④ compio：必须在运行中的 compio runtime 内轮询；窗口按值传入（被 future 消费）
//! use abs_denco::driver::compio as compio_driver;
//! let (r, w) = stream.into_split();
//! let got: Record = compio_driver::DecodeAsync::new(decoder, r, [0u8; 8192]).await?;
//! compio_driver::EncodeCloseAsync::new::<Record, _, _, _>(&mut encoder, w, Vec::with_capacity(8192))
//!     .may_cancel_with(token).await?;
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

pub use error_::DriverError;

/// 泛型 `abs_buff` 设备驱动（feature = `driver-buffex`，**no_std**）。
///
/// 只以 [`abs_buff`] 的 `TrBuffRead` / `TrBuffWrite` trait 泛化设备，不接触具体
/// runtime；设备自己借出/归还缓冲段，因此**不需要窗口参数**、驱动不做堆分配。
///
/// 公开接口是 `gen_mcf2` 生成的 `DecodeAsync` / `EncodeAsync`（及对应
/// `*Future`）：调用方 `.await` 即不可取消，`.may_cancel_with(token).await` 即
/// 可取消（AGENTS #4）。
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

    pub use super::buffex_::{DecodeAsync, DecodeFuture, EncodeAsync, EncodeFuture, block_on};
}

/// tokio 独立驱动（feature = `driver-tokio`）。
///
/// 直接对 `tokio::io::AsyncRead` / `tokio::io::AsyncWrite` 设备写驱动循环。
/// 公开接口是 `gen_mcf2` 生成的可取消类型：
///
/// * `DecodeAsync::new(decoder, reader, &mut window)`；
/// * `EncodeAsync::new(&mut encoder, writer, &mut window)`：写完 `flush`；
/// * `EncodeCloseAsync`：写完 `flush` + `shutdown`（对端读到 EOF）。
///
/// 窗口缓冲由调用方提供，驱动无堆分配；`.await` 不可取消，
/// `.may_cancel_with(token).await` 可取消。设备读写 future 需要 tokio reactor，
/// 所以要在 tokio runtime 内 `.await`。内部**不依赖** `abs_buff` / `driver-buffex`。
#[cfg(feature = "driver-tokio")]
pub mod tokio {
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};

    pub use super::tokio_::{
        DecodeAsync, DecodeFuture, EncodeAsync, EncodeCloseAsync, EncodeCloseFuture, EncodeFuture,
    };
}

/// compio 独立驱动（feature = `driver-compio`）。
///
/// 直接对 `compio::io::AsyncRead` / `compio::io::AsyncWrite` 设备写驱动循环。
/// 公开接口是 `gen_mcf2` 生成的可取消类型（`DecodeAsync` / `EncodeAsync` /
/// `EncodeCloseAsync` 及对应 `*Future`）。完成式 IO 的窗口缓冲必须按值传入并实现
/// `compio::buf::IoBufMut`（`[u8; N]` / `Vec<u8>` / `Box<[u8]>`），缓冲被 future
/// 消费。
///
/// **必须在运行中的 compio runtime 内 `.await`**；本模块不 spawn 任何任务，future
/// 不是 `Send`、绑定本线程 runtime。内部**不依赖** `abs_buff` / `driver-buffex`。
///
/// **命名提示**：模块名与 `compio` crate 同名，建议别名导入
/// `use abs_denco::driver::compio as compio_driver;`。
#[cfg(feature = "driver-compio")]
pub mod compio {
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};

    pub use super::compio_::{
        DecodeAsync, DecodeFuture, EncodeAsync, EncodeCloseAsync, EncodeCloseFuture, EncodeFuture,
    };
}

/// 同步 `std::io` 驱动（feature = `driver-std`）。
///
/// 覆盖 `stdin`/`stdout`、阻塞 `UnixStream`、文件、`&[u8]` / `Vec<u8>` 等一切
/// 实现 `std::io::Read` / `std::io::Write` 的设备；驱动只接触 sans-io 状态机，
/// 不感知具体格式。窗口缓冲由调用方提供（`&mut [u8]`），驱动不做堆分配。
///
/// 同步路径**不接收取消令牌**：阻塞 `read` 无法被令牌打断，取消由设备读超时
/// （`set_read_timeout`）或操作系统信号负责。
#[cfg(feature = "driver-std")]
pub mod sync {
    pub use super::sync_::{decode, encode};
}
