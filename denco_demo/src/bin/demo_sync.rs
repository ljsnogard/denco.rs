//! 同步 `std::io` 驱动（`abs_denco::driver::sync`）的 demo 服务端。
//!
//! 本 bin 是 [`denco_demo::serve_sync`] 的薄封装：设备与消息时序都在 lib 里，
//! 这里只负责命令行解析与退出码（0 成功 / 1 运行失败 / 2 用法错误）。
//!
//! Sync `std::io` driver demo server: a thin wrapper over
//! `denco_demo::serve_sync` handling CLI parsing and exit codes.

use std::{env, process};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cli = match denco_demo::cli::parse(args) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("{err}");
            process::exit(2);
        }
    };
    if let Err(err) = denco_demo::serve_sync(&cli) {
        eprintln!("FAIL demo_sync case={}: {err}", cli.case.id());
        process::exit(1);
    }
}
