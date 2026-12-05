//! interop-lab 文件矩阵的桥（可选，`run-all.sh --matrix interop-lab`）。
//!
//! 两个子命令（由 `scripts/prepare-interop.py` 调用）：
//!
//! ```text
//! demo_interop --emit-canonical <interop-results-dir>
//! demo_interop --read-results   <interop-results-dir>
//! ```
//!
//! * `--emit-canonical`：用 denco 写 `denco.json`（JSON `OptionRepr::Null`）与
//!   `denco.msgpack`（MP `MapName`+`Null`），供中立 `verify.py` 与五语言结果一起校验；
//! * `--read-results`：解码五语言写出的 `<lang>.{json,msgpack}` 并与 canonical 比对。
//!
//! 用法见 `README.md` 与 `docs/MATRIX.md`；本 bin 不参与 socket 协议矩阵。
//!
//! interop-lab file-matrix bridge: `--emit-canonical` writes denco's bytes for the
//! neutral verifier; `--read-results` decodes the five languages' outputs.

use std::{env, path::Path, process};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() != 2 {
        eprintln!("用法 / usage: demo_interop --emit-canonical <dir> | --read-results <dir>");
        process::exit(2);
    }
    let dir = Path::new(&args[1]);
    let result = match args[0].as_str() {
        "--emit-canonical" => denco_demo::emit_canonical(dir),
        "--read-results" => denco_demo::read_results(dir),
        other => {
            eprintln!("未知模式 / unknown mode: {other}");
            process::exit(2);
        }
    };
    if let Err(err) = result {
        eprintln!("FAIL demo_interop: {err}");
        process::exit(1);
    }
}
