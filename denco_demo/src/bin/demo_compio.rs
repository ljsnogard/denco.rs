//! compio 驱动的 demo 服务端。
//!
//! 本 bin 是 [`denco_demo::serve_compio`] 的薄封装（`#[compio::main]`）：compio UDS
//! `into_split()` 后借用给 `abs_denco::driver::compio` 的扩展 `decode_async` / `encode_close_async`。
//! 必须在 compio runtime 内轮询（completion-based IO）。
//!
//! `--self-check`：最小 io_uring/UDS 探测（`run-all.sh` 用它在跑矩阵前判断 compio
//! 是否可用，不可用则显式 SKIP）；`--cancel-demo` 只是 CLI 兼容入口：compio 驱动
//! 是普通 `async fn`，不提供令牌取消（取消由调用方 drop future；token 取消由
//! buffex 演示），因此返回明确错误。
//!
//! Compio demo server (thin wrapper over `denco_demo::serve_compio`);
//! `--self-check` probes io_uring availability and `--cancel-demo` is rejected
//! because the compio driver has no token path.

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
        Err(
            "compio 驱动不提供令牌取消（取消由调用方 drop future；token 取消由 buffex 演示）"
                .to_string(),
        )
    } else {
        denco_demo::serve_compio(&cli).await
    };
    if let Err(err) = result {
        eprintln!("FAIL demo_compio case={}: {err}", cli.case.id());
        process::exit(1);
    }
}
