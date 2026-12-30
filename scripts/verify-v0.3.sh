#!/usr/bin/env bash
# v0.3 集成验证脚本：在仓库根目录直接运行（或 `bash scripts/verify-v0.3.sh`）。
# 所有 cargo 调用都带 --offline；每个步骤都有超时上限，失败即停止。
set -euo pipefail

cd "$(dirname "$0")/.."

run_() {
    echo "=== $* ==="
    timeout 900 "$@"
}

# 1. 默认 workspace 门禁（AGENTS.md 约定）
run_ cargo test --workspace --offline
run_ cargo clippy --workspace --all-targets --offline
run_ cargo doc --workspace --no-deps --offline

# 2. stable 工具链构建（默认 feature 的库构建）
run_ cargo +stable build --workspace --offline

# 3. no_std 最小面（core + alloc，无默认 feature）与 stable/dynamic 组合
run_ cargo check -p abs_denco --no-default-features --offline
run_ cargo check -p abs_denco --no-default-features --features dynamic --offline
run_ cargo +stable check -p abs_denco --no-default-features --offline
run_ cargo +stable check -p abs_denco --features dynamic --offline

# 4. 动态层 / 回溯适配器 / Layer（dynamic feature）
run_ cargo test --workspace --features dynamic --offline
run_ cargo clippy --workspace --all-targets --features dynamic --offline
run_ cargo doc -p abs_denco -p json_denco -p mp_denco --features dynamic --no-deps --offline

# 5. 五种驱动（sync stdio / buffex / tokio / smol / compio）
run_ cargo test -p abs_denco --features driver --offline

# 6. type-id derive
run_ cargo test -p denco_derive --features type-id --offline

# 7. 端到端 demo（跨语言 JSON/MP 互操作 + 五种驱动）
run_ cargo build -p denco_demo --features driver --offline

# 8. import 风格门禁（AGENTS.md §5）
run_ python3 ../format_use_imports.py --check crates/abs_denco crates/denco_derive crates/json_denco crates/mp_denco crates/denco_demo

echo "verify-v0.3: all checks passed"
