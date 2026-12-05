//! Rust `serde_json` 对端（JSON 语言侧的最小真实用户）。
//!
//! 本 bin 是 [`denco_demo::run_serde_json`] 的薄封装；对端使用 serde 平行类型，
//! 按 UDS / stdio 协议先写请求、再读到 EOF 并校验 demo 响应。
//!
//! Rust `serde_json` peer: a minimal real-user JSON side. A thin wrapper over
//! `denco_demo::run_serde_json`.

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
    if let Err(err) = denco_demo::run_serde_json(&cli) {
        eprintln!("FAIL peer_serde_json case={}: {err}", cli.case.id());
        process::exit(1);
    }
}
