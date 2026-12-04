//! parser/generator 组合方式对比探针。
//!
//! - 方案 A（`a_`）：每类型一个状态机 + 静态子机组合；
//! - 方案 B（`b_`）：扁平 state enum + 显式栈；
//! - `harness_`：同一组协议脚本驱动两者，比较动作序列、输出与错误偏移。
//!
//! 运行：`cargo run --offline`（无外部依赖）。

mod a_;
mod b_;
mod harness_;
mod primitives_;
mod schema_;

fn main() {
    harness_::run_();
}
