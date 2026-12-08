//! 打印 Rust 侧的多语言兼容档案（`compat.rs` 的可执行视图）。
//!
//! 用法 / usage:
//!
//! ```bash
//! cargo run -p denco_demo --bin demo_peer_matrix
//! ```
//!
//! 输出为稳定的 TSV（每语言一行），供 `scripts/run-all.sh` / CI / 文档生成
//! 使用；不依赖 `driver` feature，也不需要任何外部工具链。
//!
//! Print the Rust-side language profiles as stable TSV. This is the executable
//! view of `compat.rs`; it does not require the `driver` feature.

use denco_demo::{LANG_PROFILES, LangProfile};

/// 打印一行语言档案的 TSV。
/// Print one language profile as a TSV row.
fn print_row_(profile: &LangProfile) {
    let cases: Vec<&str> = profile.cases.iter().map(|case| case.id()).collect();
    let byte_equal: Vec<&str> = profile.byte_equal.iter().map(|case| case.id()).collect();
    println!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        profile.id,
        profile.source_dir,
        profile.json_library,
        profile.mp_library,
        profile.build.id_(),
        profile.status.id_(),
        cases.join(","),
        byte_equal.join(","),
        profile.int_policy.id_(),
        profile.notes,
    );
}

fn main() {
    println!("lang\tsource\tjson\tmp\tbuild\tstatus\tcases\tbyte_equal\tint\tnotes");
    for profile in LANG_PROFILES {
        print_row_(profile);
    }
}
