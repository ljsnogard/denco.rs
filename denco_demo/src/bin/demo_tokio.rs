//! tokio 驱动的 demo 服务端。
//!
//! 本 bin 是 [`denco_demo::serve_tokio`] 的薄封装：tokio UDS `into_split()` 后按值
//! 交给 `abs_denco::driver::tokio` 的扩展 `decode_async` / `encode_close_async`；
//! `encode_close_async` 负责 flush + shutdown，让对端读到 EOF。
//!
//! `--cancel-demo` 时运行 tokio 取消自检（预先取消 + 20ms 后运行中取消，均返回
//! `DriverError::Cancelled`）。
//!
//! Tokio demo server: a thin wrapper over `denco_demo::serve_tokio`;
//! `--cancel-demo` runs the tokio cancellation self-check.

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
        denco_demo::cancel_demo_tokio().await
    } else {
        denco_demo::serve_tokio(&cli).await
    };
    if let Err(err) = result {
        eprintln!("FAIL demo_tokio case={}: {err}", cli.case.id());
        process::exit(1);
    }
}
