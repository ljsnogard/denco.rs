//! tokio 驱动的 demo 服务端。
//!
//! 本 bin 是 [`denco_demo::serve_tokio`] 的薄封装：tokio UDS `into_split()` 后按值
//! 交给 `abs_denco::driver::tokio` 的扩展 `decode_async` / `encode_close_async`；
//! `encode_close_async` 负责 flush + shutdown，让对端读到 EOF。
//!
//! `--cancel-demo` 只是 CLI 兼容入口：tokio 驱动是普通 `async fn`，不提供令牌
//! 取消（取消由调用方 drop future；token 取消由 buffex 演示），因此返回明确错误。
//!
//! Tokio demo server: a thin wrapper over `denco_demo::serve_tokio`; `--cancel-demo`
//! is rejected with a clear message because the tokio driver has no token path.

use std::{env, process};

#[tokio::main(flavor = "current_thread")]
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
        Err(
            "tokio 驱动不提供令牌取消（取消由调用方 drop future；token 取消由 buffex 演示）"
                .to_string(),
        )
    } else {
        denco_demo::serve_tokio(&cli).await
    };
    if let Err(err) = result {
        eprintln!("FAIL demo_tokio case={}: {err}", cli.case.id());
        process::exit(1);
    }
}
