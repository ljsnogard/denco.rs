//! 驱动层（feature 门控）：把 sans-io 状态机接到真实 IO 设备。
//!
//! 本模块只提供「**一条完整消息**的读取/写出」：协议推进仍由
//! [`TrDecoder`](crate::de::TrDecoder) /
//! [`TrEncoder`](crate::en::TrEncoder) 的 sans-io 状态机完成，驱动只做
//! 「借缓冲 → `feed` → 按状态提交/继续」与设备收尾，不感知具体格式
//! （JSON / MessagePack / 未来格式都复用同一套驱动）。成功时不读取下一条消息；
//! 取消或输入提前结束时消息不完整（需要重试请重新构造 decoder/encoder）。
//!
//! # 公开形状：设备侧扩展 trait + 命名 `*Async`
//!
//! 每个后端都在**设备侧**提供两个扩展 trait（解码一侧、编码一侧），方法直接
//! 构造 `gen_mcf2::gen_may_cancel_future` 生成的命名类型：
//!
//! | 后端 | 解码扩展 | 返回 | 编码扩展 | 返回 |
//! | --- | --- | --- | --- | --- |
//! | `sync` | `sync::XtReadDecode::decode` | `Result`（不可取消） | `sync::XtWriteEncode::encode` | `Result`（不可取消） |
//! | `buffex` | `buffex::XtBuffReadDecode::decode_async` | `buffex::BuffReadDecodeAsync` | `buffex::XtBuffWriteEncode::encode_async` | `buffex::BuffWriteEncodeAsync` |
//! | `tokio` | `tokio::XtReadDecode::decode_async` | `tokio::TokioReadDecodeAsync` | `tokio::XtWriteEncode::encode_async` | `tokio::TokioWriteEncodeAsync` |
//! | `smol` | `smol::XtReadDecode::decode_async` | `smol::SmolReadDecodeAsync` | `smol::XtWriteEncode::encode_async` | `smol::SmolWriteEncodeAsync` |
//! | `compio` | `compio::XtReadDecode::decode_async` | `compio::CompioReadDecodeAsync` | `compio::XtWriteEncode::encode_async` | `compio::CompioWriteEncodeAsync` |
//!
//! 规则：
//!
//! 1. **异步入口返回命名类型**：`*Async` 实现了 `abs_cancel::TrMayCancel` 与
//!    `IntoFuture`，调用方自行选择取消路径：
//!    `.await` 不可取消；`.may_cancel_with(token).await` 可取消。方法签名里**没有**
//!    取消令牌参数（AGENTS #4 要求的取消能力由返回类型承载）。
//! 2. **同步入口直接叫 `decode` / `encode`**：基于 `std::io::Read` /
//!    `std::io::Write` 的扩展，返回 `Result`，不可取消（阻塞 IO 无法被令牌打断）。
//! 3. **窗口缓冲由调用方提供**：`sync` / `tokio` / `smol` 传 `&mut [u8]`，
//!    `compio` 传 `B: IoBufMut`（按值、被 future 消费）；`buffex` 由设备自己借出
//!    段，不需要窗口参数。驱动内部不做窗口堆分配。
//! 4. `tokio` / `smol` / `compio` 还提供编码收尾变体 `encode_close_async`
//!    （`flush` 后 `shutdown`/`close`，让对端读到 EOF）；`buffex` 不替调用方决定
//!    收尾，用户对 `TrBuffFlush` 调 `flush/close`。
//!
//! # 五种后端对照
//!
//! | 后端模块 | 设备类型 | runtime 要求 | spawn 语义 | 取消 | 写侧收尾 |
//! | --- | --- | --- | --- | --- | --- |
//! | `sync` | `std::io::Read` / `std::io::Write`（stdio、阻塞 UDS、文件、内存） | 无 | 不 spawn | **无令牌**：靠设备读超时/信号 | 编码结束 `flush`，不 close |
//! | `buffex` | `abs_buff::TrBuffRead` / `abs_buff::TrBuffWrite`（buffex 环、各种适配器、内存切片） | 无 | 不 spawn | `.may_cancel_with`，每个 await 点响应 | 不自动收尾（用户对 `TrBuffFlush` 调 flush/close） |
//! | `tokio` | `tokio::io::AsyncRead` / `tokio::io::AsyncWrite` | 在 tokio runtime 内轮询 | 不 spawn | `.may_cancel_with`，每个 await 点用 `OkOr` 竞速 | `encode_async` flush；`encode_close_async` 再 shutdown |
//! | `smol` | `futures_lite::io::AsyncRead` / `AsyncWrite`（smol/async-io/async-net 设备） | 任意执行器（`smol::block_on` 等） | 不 spawn | 同上 | 同上（`close`） |
//! | `compio` | `compio::io::AsyncRead` / `compio::io::AsyncWrite` | **在运行中的 compio runtime 内轮询** | 不 spawn | 同上 | 同上（`shutdown`） |
//!
//! 五者共用同一套 sans-io 状态机与 [`DriverError`]、相同的「一条消息 / EOF /
//! 契约 / 取消 / flush vs close」语义，但**实现各自独立**：`tokio` / `smol` /
//! `compio` 直接对各自的 `AsyncRead` / `AsyncWrite` 写驱动循环，不经 `abs_buff`
//! 适配器，也不依赖 `driver-buffex`。
//!
//! # feature 与依赖边界
//!
//! 驱动层全部是**默认关闭**的 optional feature；默认构建仍是 `no_std` core、
//! 不拉任何 runtime 或 buffex。各 feature 含义见下表：
//!
//! | feature | 提供的后端 | 隐含 | 需要 nightly |
//! | --- | --- | --- | --- |
//! | `nightly` | 驱动层的 nightly-only 实现（`impl_trait_in_assoc_type`）；四个异步/内存后端都隐含它 | — | 是 |
//! | `driver-std` | `sync`：同步 `std::io` 驱动（stdio / 阻塞 UDS / 内存设备） | `std` | 否 |
//! | `driver-buffex` | `buffex`：泛型 over `abs_buff` 的 sans-io 异步驱动（**no_std**） | `nightly`、`abs_buff`、`abs_cancel`、`gen_mcf2` | 是 |
//! | `driver-tokio` | `tokio`：tokio 设备独立驱动 | `nightly`、`std`、`tokio`、`abs_cancel/ok_or`、`gen_mcf2`；**不隐含 `abs_buff` / `driver-buffex`** | 是 |
//! | `driver-smol` | `smol`：futures-lite 设备独立驱动 | `nightly`、`std`、`futures-lite`、`abs_cancel/ok_or`、`gen_mcf2`；**不隐含 `abs_buff` / `driver-buffex`** | 是 |
//! | `driver-compio` | `compio`：compio 设备独立驱动 | `nightly`、`std`、`compio`、`abs_cancel/ok_or`、`gen_mcf2`；**不隐含 `abs_buff` / `driver-buffex`** | 是 |
//! | `driver` | umbrella：以上五种全开（demo/集成测试方便） | `nightly` + 以上全部 | 是 |
//!
//! 要点：
//!
//! * `driver-buffex` **不隐含 `std`**（驱动只用 `core` + `abs_buff` + `abs_cancel`）；
//! * `driver-tokio` / `driver-smol` / `driver-compio` 的依赖树**不含 `abs_buff`**：
//!   这三个 feature 只拉各自 runtime 依赖 + `abs_cancel/ok_or` + `gen_mcf2`，
//!   `abs_buff` 只在显式启用 `driver-buffex`（或 umbrella `driver`）时进入依赖图；
//! * `driver-std` 不需要 nightly；其余四个（含 umbrella `driver`）需要 nightly
//!   （`abs_buff` 的 nightly features + `gen_mcf2` 生成物用
//!   `impl_trait_in_assoc_type`）；
//! * `driver` **不加入 default**：它会把多个 runtime 同时拉进依赖图，库用户应只开
//!   自己需要的细粒度 feature；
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
//! * `driver::tokio` / `driver::smol` / `driver::compio` 与 crate 同名：建议别名导入
//!   `use abs_denco::driver::tokio as tokio_driver;`（smol/compio 同理），否则
//!   `tokio::io::...` / `smol::...` / `compio::...` 会解析到驱动模块。
//!
//! # 取消与收尾
//!
//! 异步后端（`buffex`/`tokio`/`smol`/`compio`）的公开方法都不接收令牌，而是返回
//! `gen_mcf2` 生成的可取消类型：调用方 `.await` 即不可取消，
//! `.may_cancel_with(token).await` 即每个 await 点可取消。内部在 await 点把设备
//! future 与令牌的 `cancellation()` 竞速（`buffex` 用设备 future 自带的
//! `TrMayCancel`；其余三个用 `abs_cancel::ok_or::XtOkOr`），循环头再查
//! `is_cancelled()` 快速失败。令牌触发时返回 [`DriverError::Cancelled`]，不 panic。
//! 取消后消息不完整，不能续读。
//!
//! 写侧收尾有两种语义：`flush`（保证数据到达设备，可继续写）与 `close`
//! （shutdown 写半部，让对端读到 EOF）。`sync` 与 `buffex` 不替调用方决定收尾；
//! `tokio`/`smol`/`compio` 提供 `encode_async`（flush）与 `encode_close_async`
//! （flush + shutdown/close）两个入口。
//!
//! # 错误
//!
//! 所有后端统一返回 [`DriverError`]：状态机错误与设备错误原样携带（不丢偏移），
//! 取消 / EOF / 契约违规由驱动层标注。各后端都是独立实现、不在函数内部构造缓冲
//! 适配器，因此没有「初始化失败」这一类错误（D0 返工时移除了旧的
//! `InitError` / `DriverError::Init`）。
//!
//! # Examples
//!
//! 下面是五条使用路径的**形状示意**（`JsonDecoder`/`Record`/`cfg` 来自格式 crate 与
//! derive 生成的用户入口，不在本 crate 内；每个后端可编译的完整示例见对应子模块的
//! rustdoc）：
//!
//! ```ignore
//! // ① 同步 std::io：窗口由调用方提供（栈数组 / Vec / 复用缓冲均可）
//! use abs_denco::driver::sync::{XtReadDecode, XtWriteEncode};
//! let mut window = [0u8; 8192];
//! let got: Record = reader.decode(JsonDecoder::new(Record::denco_decoder(&cfg.message), cfg), &mut window)?;
//! let mut encoder = JsonEncoder::new(resp.denco_encoder(&cfg.message), cfg);
//! writer.encode::<Record, _>(&mut encoder, &mut window)?; // 写完自动 flush
//! ```
//!
//! ```ignore
//! // ② 泛型 abs_buff：设备自带缓冲，无窗口参数；在任意 async 执行器里 .await
//! use abs_denco::driver::buffex::{SliceBuffRead, XtBuffReadDecode};
//! let mut reader = SliceBuffRead::new(&wire);
//! let got: Record = reader.decode_async(decoder).may_cancel_with(token).await?;
//! ```
//!
//! ```ignore
//! // ③ tokio：设备按 &mut 借用，窗口由调用方提供；encode_close_async 让对端读到 EOF
//! use abs_denco::driver::tokio::{XtReadDecode, XtWriteEncode};
//! let mut window = [0u8; 8192];
//! let got: Record = reader.decode_async(decoder, &mut window).may_cancel_with(token).await?;
//! writer.encode_close_async::<_, Record>(&mut encoder, &mut window).may_cancel_with(token).await?;
//! ```
//!
//! ```ignore
//! // ④ smol / futures-lite：任意执行器；encode_close_async 用 close 收尾
//! use abs_denco::driver::smol::{XtReadDecode, XtWriteEncode};
//! let mut window = [0u8; 8192];
//! let got: Record = reader.decode_async(decoder, &mut window).await?;
//! writer.encode_close_async::<_, Record>(&mut encoder, &mut window).await?;
//! ```
//!
//! ```ignore
//! // ⑤ compio：必须在运行中的 compio runtime 内轮询；窗口按值传入（被 future 消费）
//! use abs_denco::driver::compio::{XtReadDecode, XtWriteEncode};
//! let got: Record = reader.decode_async(decoder, vec![0u8; 8192]).await?;
//! writer.encode_close_async::<_, Record, _>(&mut encoder, vec![0u8; 8192]).await?;
//! ```

mod error_;

#[cfg(feature = "driver-buffex")]
mod buffex_;

#[cfg(feature = "driver-compio")]
mod compio_;

#[cfg(feature = "driver-smol")]
mod smol_;

#[cfg(feature = "driver-std")]
mod sync_;

#[cfg(feature = "driver-tokio")]
mod tokio_;

pub use error_::DriverError;

/// 泛型 `abs_buff` 设备驱动（feature = `driver-buffex`，**no_std**）。
///
/// 只以 `abs_buff` 的 `TrBuffRead` / `TrBuffWrite` trait 泛化设备，不接触具体
/// runtime；buffex 环、tokio/smol/compio 适配器、内存切片设备都能复用同一份驱动代码。
/// 设备自己借出/归还缓冲段，因此**不需要窗口参数**、驱动不做堆分配。
///
/// 公开接口是设备侧扩展 trait `XtBuffReadDecode::decode_async` /
/// `XtBuffWriteEncode::encode_async`，返回命名的 `BuffReadDecodeAsync` /
/// `BuffWriteEncodeAsync`：调用方 `.await` 即不可取消，
/// `.may_cancel_with(token).await` 即每个 await 点可取消（AGENTS #4）。
///
/// 本模块**不提供执行器**：真实设备的异步测试应在 tokio / smol / compio 下各跑
/// 一遍，而不是用一个「假装异步」的同步 `block_on`。
#[cfg(feature = "driver-buffex")]
pub mod buffex {
    pub use abs_buff::{
        Demand, SliceBuffRead, SliceBuffWrite, TrBuffRead, TrBuffTryRead, TrBuffTryWrite,
        TrBuffWrite,
    };
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};

    pub use super::buffex_::{
        BuffReadDecodeAsync, BuffReadDecodeFuture, BuffWriteEncodeAsync, BuffWriteEncodeFuture,
        XtBuffReadDecode, XtBuffWriteEncode,
    };
}

/// tokio 独立驱动（feature = `driver-tokio`）。
///
/// 直接对 `tokio::io::AsyncRead` / `tokio::io::AsyncWrite` 设备写驱动循环。
/// 公开接口是设备侧扩展 trait `XtReadDecode::decode_async` /
/// `XtWriteEncode::encode_async` / `XtWriteEncode::encode_close_async`，
/// 返回命名的 `TokioReadDecodeAsync` / `TokioWriteEncodeAsync` /
/// `TokioWriteEncodeCloseAsync`。
///
/// 窗口缓冲由调用方提供（`&mut [u8]`），驱动无堆分配；`.await` 不可取消，
/// `.may_cancel_with(token).await` 可取消。设备读写 future 需要 tokio reactor，
/// 所以要在 tokio runtime 内 `.await`。内部**不依赖** `abs_buff` / `driver-buffex`。
#[cfg(feature = "driver-tokio")]
pub mod tokio {
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};

    pub use super::tokio_::{
        TokioReadDecodeAsync, TokioReadDecodeFuture, TokioWriteEncodeAsync,
        TokioWriteEncodeCloseAsync, TokioWriteEncodeCloseFuture, TokioWriteEncodeFuture,
        XtReadDecode, XtWriteEncode,
    };
}

/// smol / futures-lite 独立驱动（feature = `driver-smol`）。
///
/// smol 不做 IO：设备 trait 的正身是 `futures_lite::io::{AsyncRead, AsyncWrite}`，
/// `smol::io` 只是它的重导出，`async-net` / `async-io` 的设备可直接传入。本模块
/// **不依赖 smol 本体**，可在 `smol::block_on`、`LocalExecutor` 或任意执行器下轮询。
/// 公开接口是设备侧扩展 trait `XtReadDecode::decode_async` /
/// `XtWriteEncode::encode_async` / `XtWriteEncode::encode_close_async`，
/// 返回命名的 `SmolReadDecodeAsync` / `SmolWriteEncodeAsync` /
/// `SmolWriteEncodeCloseAsync`。
///
/// 窗口缓冲由调用方提供（`&mut [u8]`），驱动无堆分配；`.await` 不可取消，
/// `.may_cancel_with(token).await` 可取消。内部**不依赖** `abs_buff` /
/// `driver-buffex`。
///
/// **命名提示**：模块名与 `smol` crate 同名，建议别名导入
/// `use abs_denco::driver::smol as smol_driver;`。
#[cfg(feature = "driver-smol")]
pub mod smol {
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};

    pub use super::smol_::{
        SmolReadDecodeAsync, SmolReadDecodeFuture, SmolWriteEncodeAsync, SmolWriteEncodeCloseAsync,
        SmolWriteEncodeCloseFuture, SmolWriteEncodeFuture, XtReadDecode, XtWriteEncode,
    };
}

/// compio 独立驱动（feature = `driver-compio`）。
///
/// 直接对 `compio::io::AsyncRead` / `compio::io::AsyncWrite` 设备写驱动循环。
/// 公开接口是设备侧扩展 trait `XtReadDecode::decode_async` /
/// `XtWriteEncode::encode_async` / `XtWriteEncode::encode_close_async`，
/// 返回命名的 `CompioReadDecodeAsync` / `CompioWriteEncodeAsync` /
/// `CompioWriteEncodeCloseAsync`。完成式 IO 的窗口缓冲必须按值传入并实现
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
        CompioReadDecodeAsync, CompioReadDecodeFuture, CompioWriteEncodeAsync,
        CompioWriteEncodeCloseAsync, CompioWriteEncodeCloseFuture, CompioWriteEncodeFuture,
        XtReadDecode, XtWriteEncode,
    };
}

/// 同步 `std::io` 驱动（feature = `driver-std`）。
///
/// 覆盖 `stdin`/`stdout`、阻塞 `UnixStream`、文件、`&[u8]` / `Vec<u8>` 等一切
/// 实现 `std::io::Read` / `std::io::Write` 的设备；驱动只接触 sans-io 状态机，
/// 不感知具体格式。
///
/// 公开接口是设备侧扩展 trait `XtReadDecode::decode` /
/// `XtWriteEncode::encode`，直接返回 `Result`，**不可取消**：阻塞 `read` 无法
/// 被令牌打断，取消由设备读超时（`set_read_timeout`）或操作系统信号负责。
#[cfg(feature = "driver-std")]
pub mod sync {
    pub use super::sync_::{XtReadDecode, XtWriteEncode};
}
