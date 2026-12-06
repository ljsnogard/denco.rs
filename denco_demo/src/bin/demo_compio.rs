//! compio 驱动的 demo 服务端。
//!
//! 本 bin 是 [`denco_demo::serve_compio`] 的薄封装（`#[compio::main]`）：compio UDS
//! `into_split()` 后借用给 `abs_denco::driver::compio` 的扩展 `decode_async` / `encode_close_async`。
//! 必须在 compio runtime 内轮询（completion-based IO）。
//!
//! `--self-check`：最小 io_uring/UDS 探测（`run-all.sh` 用它在跑矩阵前判断 compio
//! 是否可用，不可用则显式 SKIP）；`--cancel-demo`：compio 取消自检（预先取消 +
//! 静默 UDS 上运行中取消，均返回 `DriverError::Cancelled`）。
//!
//! Compio demo server (thin wrapper over `denco_demo::serve_compio`);
//! `--self-check` probes io_uring availability and `--cancel-demo` runs the
//! compio cancellation self-check.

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
    let result = if cli.self_check {
        denco_demo::self_check_compio().await
    } else if cli.cancel_demo {
        denco_demo::cancel_demo_compio().await
    } else {
        denco_demo::serve_compio(&cli).await
    };
    if let Err(err) = result {
        eprintln!("FAIL demo_compio case={}: {err}", cli.case.id());
        process::exit(1);
    }
}
