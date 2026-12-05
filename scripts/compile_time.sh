#!/usr/bin/env bash
# C2 场景 3：编译时间基准脚本（不进 bench 面，不受 bench harness 承担）。
#
# Compile-time benchmark (C2 scenario 3): run N cold builds in a dedicated
# target directory and report the median, then produce a `--timings` report.
#
# 安全约束 / Safety:
#   * 本脚本**绝不**使用共享 workspace target（`denco/target`）：默认使用
#     `denco/.tmp/target-compiletime`；可以用 `COMPILE_TIME_TARGET_DIR` 覆盖。
#   * `cargo clean` / `rm -rf` 只作用于上述独立 target 目录，脚本在检测到
#     target 指向 `<仓库>/target` 时直接拒绝运行。
#
# 用法 / Usage:
#   RUNS=3 ./scripts/compile_time.sh
#   RUNS=1 COMPILE_TIME_CMD="build --workspace" ./scripts/compile_time.sh
#
# 默认编译目标 / Default target command:
#   `cargo test --workspace --no-run --offline`
#   说明：`cargo build` 没有 `--no-run`；`test --no-run` 表示「编译全部测试
#   目标但不运行」，能覆盖新增 dev-dep（如 trybuild）带来的编译成本。
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root"

runs="${RUNS:-3}"
target_dir="${COMPILE_TIME_TARGET_DIR:-$repo_root/.tmp/target-compiletime}"

# 防御：拒绝清空共享 workspace target（例如有人误设 COMPILE_TIME_TARGET_DIR）。
case "$target_dir" in
    "$repo_root/target" | "$repo_root/target/"*)
        echo "拒绝运行：COMPILE_TIME_TARGET_DIR 指向共享 workspace target（$target_dir）。" >&2
        echo "请改用独立目录，例如 $repo_root/.tmp/target-compiletime。" >&2
        exit 2
        ;;
esac

export CARGO_TARGET_DIR="$target_dir"
export CARGO_NET_OFFLINE=true

cmd="${COMPILE_TIME_CMD:-test --workspace --no-run}"
times_file="$(mktemp "${TMPDIR:-/tmp}/denco-compile-time.XXXXXX")"
trap 'rm -f "$times_file"' EXIT

echo "== C2 场景 3：编译时间基准 =="
echo "target dir : $target_dir"
echo "command    : cargo $cmd --offline"
echo "runs       : $runs"
echo

for i in $(seq 1 "$runs"); do
    echo "-- run $i/$runs：清理独立 target"
    cargo clean --quiet
    start_ns="$(date +%s%N)"
    cargo $cmd --offline > /dev/null
    end_ns="$(date +%s%N)"
    elapsed_ms=$(( (end_ns - start_ns) / 1000000 ))
    echo "$elapsed_ms" >> "$times_file"
    echo "   冷编译耗时：${elapsed_ms} ms"
done

median_ms="$(sort -n "$times_file" | awk '{ times[NR] = $1 } END { print times[int((NR + 1) / 2)] }')"
echo
echo "各轮耗时（ms）：$(tr '\n' ' ' < "$times_file")"
echo "中位数：${median_ms} ms"
echo

echo "-- 归因：再冷编译一次并生成 --timings 报告"
cargo clean --quiet
cargo $cmd --offline --timings > /dev/null
timings_dir="$target_dir/cargo-timings"
echo "timings 报告目录：$timings_dir"
ls -1 "$timings_dir" | sed 's/^/    /'
