//! denco v0.2 跨语言 JSON / MessagePack 兼容 demo（`publish = false`）。
//!
//! 本 crate 演示「用 denco v0.2 的入口 + 配置与其它语言的 JSON/MP 框架互操作」：
//!
//! * **驱动**：只调用 D0 在 `abs_denco::driver` 提供的现成 API（`sync` / `buffex` /
//!   `tokio` / `compio`），demo 内不复制驱动循环、不手写 `feed`、不使用 `unsafe`；
//! * **入口**：`T::decoder_with_ctx` / `value.encoder_with_ctx` + `JsonDecoder`/`JsonEncoder`、
//!   `MpDecoder`/`MpEncoder` 的格式 wrapper，不绕过 token 层；
//! * **协议**：UDS（或 stdio 对照）上「每连接一条消息 × 双向各一条」，JSON/MP 都是
//!   自定界格式，因此没有长度前缀，响应以 EOF 结束；`buffex` 的字节传输仍是 UDS，
//!   编解码在内存切片上由 sans-io 驱动完成（transport 标注仍为 `uds`）；
//! * **对端**：Rust `serde_json` / `rmp-serde`（本 crate 的 bin）；Python 在
//!   `denco_demo/peers/python/`（入库，`build-peers.sh` 构建）；Go/C++/TS 仍由
//!   `scripts/gen-peers.sh` 过渡生成。
//!
//! 详细说明见 `denco_demo/README.md`、`denco_demo/docs/PEER_PROTOCOL.md` 与
//! `denco_demo/docs/MATRIX.md`。
//!
//! 构建/运行（两种构建方式，见 `README.md` §3）：
//!
//! ```bash
//! # ① 默认构建：只构建 demo lib 与两个 Rust 对端 bin，不引入 D0 驱动依赖；
//! #    workspace 的 `cargo build/test --workspace` 走这一模式（默认测试基线不变）。
//! cargo build -p denco_demo --offline
//!
//! # ② demo 可执行构建：打开非默认的 `driver` feature，构建 `demo_sync` 等驱动 bin。
//! cargo build -p denco_demo --bins --features driver --offline
//!
//! # 一键跑互操作矩阵（内部用 ②；Python 由 build-peers.sh 构建，证据落 .tmp）：
//! denco_demo/scripts/run-all.sh
//! ```
//!
//! Cross-language JSON / MessagePack interoperability demo for denco v0.2. All
//! IO progress is delegated to the D0 driver layer (`abs_denco::driver`); no
//! hand-written feed loops and no `unsafe` live in this crate.

mod compat;
mod config;
mod peers;
mod transport;

#[cfg(feature = "driver")]
mod checks;
#[cfg(feature = "driver")]
mod interop;
#[cfg(feature = "driver")]
mod model;
#[cfg(feature = "driver")]
mod protocol;

pub mod cli;

#[cfg(feature = "driver")]
pub use checks::{cancel_demo_buffex, cancel_demo_compio, cancel_demo_tokio, self_check_compio};
pub use cli::{Cli, Role, TransportKind};
pub use compat::{
    ALL_LANGS, IntPolicy, LANG_PROFILES, LangProfile, PeerBuild, PeerLang, PeerStatus,
    byte_equal_required_, profile_for_, supports_case_,
};
pub use config::Case;
#[cfg(feature = "driver")]
pub use interop::{emit_canonical, read_results};
pub use peers::{run_rmp_serde, run_serde_json};
#[cfg(feature = "driver")]
pub use protocol::{serve_buffex, serve_compio, serve_sync, serve_tokio};
