//! buffex（sans-io 内存设备）驱动的 demo 服务端。
//!
//! 本 bin 是 [`denco_demo::serve_buffex`] 的薄封装：UDS 收整条请求 → 内存切片上
//! 用 `abs_denco::driver::buffex`（`SliceBuffRead` / `SliceBuffWrite`）驱动状态机
//! → 响应字节写回 UDS。
//!
//! buffex 体系优先匹配 **compio**：本 bin 用 `#[compio::main]`，UDS 传输与 buffex
//! future 都在 compio runtime 内推进，**不使用任何 `block_on`**。
//!
//! `--cancel-demo` 时运行 buffex 取消自检（预先取消令牌 → `DriverError::Cancelled`）。
//!
//! Buffex (sans-io memory device) demo server: a thin wrapper over
//! `denco_demo::serve_buffex`; runs inside the compio runtime and never uses
//! `block_on`; `--cancel-demo` runs the cancellation self-check.

use std::{env, process};

#[compio::main]
async fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cli = match denco_demo::cli::parse(args) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("{err}");
            process::exit(2);
        }
    };
    let result = if cli.cancel_demo {
        denco_demo::cancel_demo_buffex().await
    } else {
        denco_demo::serve_buffex(&cli).await
    };
    if let Err(err) = result {
        eprintln!("FAIL demo_buffex case={}: {err}", cli.case.id());
        process::exit(1);
    }
}
