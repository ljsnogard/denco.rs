//! Rust `rmp-serde` 对端（MessagePack 语言侧的最小真实用户）。
//!
//! 覆盖 MP struct 的 Array（`to_vec`）/ MapName（`to_vec_named`）两种布局，以及
//! serde 默认外部标签（H）enum 表示。本 bin 是 [`denco_demo::run_rmp_serde`] 的
//! 薄封装。
//!
//! Rust `rmp-serde` peer: a minimal real-user MessagePack side covering the
//! Array (`to_vec`) / MapName (`to_vec_named`) struct layouts and serde's default
//! externally-tagged (H) enum representation. A thin wrapper over
//! `denco_demo::run_rmp_serde`.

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
    if let Err(err) = denco_demo::run_rmp_serde(&cli) {
        eprintln!("FAIL peer_rmp_serde case={}: {err}", cli.case.id());
        process::exit(1);
    }
}
