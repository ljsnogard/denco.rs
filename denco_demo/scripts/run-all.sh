#!/usr/bin/env bash
# denco 跨语言 JSON / MessagePack 互操作 demo：一键跑矩阵并落证据。
#
# 用法 / usage:
#   denco_demo/scripts/run-all.sh [--peers rust] [--cases json-null,mp-array,...]
#                                 [--no-compio] [--all-peers] [--matrix interop-lab]
#
# 本脚本（CP1，S1+S2）覆盖：同步驱动 `abs_denco::driver::sync` 的 UDS + stdio 两条
# 传输路径 × Rust 对端 `serde_json` / `rmp-serde`。CP2 起的 abs_buff / tokio / compio
# 三个 bin 与 CP3 的 Go 对端会在后续检查点接入同一份脚本。
#
# 证据落盘：`denco/.tmp/demo-results/<run-id>/`（每 case 的 request/response 原始
# 字节、日志、byte-equal.txt）与 `report.txt`。
#
# One-shot interoperability matrix for the denco demo. CP1 (S1+S2) covers the sync
# driver over UDS + stdio with the Rust peers; later checkpoints extend the same
# script with abs_buff / tokio / compio and the Go peer.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)" # denco_demo/
REPO="$(cd "$ROOT/.." && pwd)"                           # denco 仓库根
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/.tmp/target-demo}"
BINS="$TARGET_DIR/debug"
RESULTS_ROOT="$REPO/.tmp/demo-results"

PEERS="rust"
CASES=""
NO_COMPIO=0
ALL_PEERS=0
MATRIX=""

usage_() {
    cat <<'EOF'
用法 / usage:
  run-all.sh [选项 / options]

选项 / options:
  --peers <list>    对端语言，逗号分隔；当前只支持 rust（默认）
                    peer languages, comma separated; only `rust` is supported
  --cases <list>    case 列表，逗号分隔；默认全部
                    comma-separated case list; all cases by default
  --no-compio       显式跳过 compio 驱动（打印 SKIP，不得静默降级）
                    explicitly skip the compio driver (prints SKIP)
  --all-peers       运行全部可选对端（当前与 --peers rust 等价）
                    run all optional peers (currently same as --peers rust)
  --matrix <name>   可选矩阵，目前仅支持 interop-lab（后续检查点接入）
                    optional matrix; only `interop-lab` (later checkpoint)
  -h, --help        显示本帮助 / show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --peers)
            PEERS="${2:-}"
            shift 2
            ;;
        --cases)
            CASES="${2:-}"
            shift 2
            ;;
        --no-compio)
            NO_COMPIO=1
            shift
            ;;
        --all-peers)
            ALL_PEERS=1
            shift
            ;;
        --matrix)
            MATRIX="${2:-}"
            shift 2
            ;;
        -h | --help)
            usage_
            exit 0
            ;;
        *)
            echo "未知参数 / unknown argument: $1" >&2
            usage_ >&2
            exit 2
            ;;
    esac
done

if [[ -n "$MATRIX" && "$MATRIX" != "interop-lab" ]]; then
    echo "未知矩阵 / unknown matrix: $MATRIX（仅支持 interop-lab）" >&2
    exit 2
fi
if [[ "$PEERS" != "rust" ]]; then
    echo "FAIL 当前脚本（CP1）只支持 --peers rust；Go 对端在 S6 接入" >&2
    exit 2
fi

mkdir -p "$RESULTS_ROOT"
RUN_ID="$(date +%Y%m%d-%H%M%S)-$$"
RUN_DIR="$RESULTS_ROOT/$RUN_ID"
mkdir -p "$RUN_DIR"

# ---- 构建 -------------------------------------------------------------------
# 注意 `--features driver`：驱动模块与 demo 驱动 bin 是非默认 feature（默认启用
# 会把 abs_denco/driver 泄漏进 `cargo test --workspace` 的 feature 统一，激活
# abs_denco 的 4 个 D0 驱动测试 target，改变 workspace 默认 test target 数）。
echo "==> 构建 denco_demo --features driver（CARGO_TARGET_DIR=$TARGET_DIR）"
if ! (cd "$REPO" && CARGO_TARGET_DIR="$TARGET_DIR" timeout 300 \
    cargo build -p denco_demo --bins --features driver --offline) \
    >"$RUN_DIR/build.log" 2>&1; then
    echo "FAIL 构建失败，日志：$RUN_DIR/build.log" >&2
    tail -20 "$RUN_DIR/build.log" >&2
    exit 1
fi

# ---- 汇总状态 ---------------------------------------------------------------
FAILED=0
PASSED=0
SKIPPED=0
SUMMARY=()

pass_() {
    PASSED=$((PASSED + 1))
    SUMMARY+=("PASS $*")
    echo "PASS $*"
}
fail_() {
    FAILED=$((FAILED + 1))
    SUMMARY+=("FAIL $*")
    echo "FAIL $*" >&2
}
skip_() {
    SKIPPED=$((SKIPPED + 1))
    SUMMARY+=("SKIP $*")
    echo "SKIP $*"
}

# ---- case / peer 元数据 -----------------------------------------------------
peer_for_case_() {
    case "$1" in
        json-null) echo "serde_json" ;;
        *) echo "rmp_serde" ;;
    esac
}

peer_bin_() {
    case "$1" in
        serde_json) echo "peer_serde_json" ;;
        rmp_serde) echo "peer_rmp_serde" ;;
        *) echo "" ;;
    esac
}

byte_equal_required_() {
    # 与 config.rs::byte_equal_required_ 保持一致：MP × rmp-serde 才承诺字节级。
    [[ "$1" != "json-null" && "$2" == "rmp_serde" ]]
}

# 等待服务端打印 READY（最多 5 秒）。
wait_ready_() {
    local log="$1"
    local waited=0
    while ((waited < 100)); do
        if grep -q '^READY ' "$log" 2>/dev/null; then
            return 0
        fi
        sleep 0.05
        waited=$((waited + 1))
    done
    return 1
}

hex_prefix_() {
    xxd -l 64 -p "$1" 2>/dev/null | tr -d '\n'
}

# 判定一次运行：双方退出码、双方 OK 行、证据文件、字节级（按 case 标志）。
verdict_() {
    local case_id="$1" peer="$2" transport="$3" dir="$4" rc_demo="$5" rc_peer="$6"
    local label="case=$case_id peer=$peer transport=$transport"

    if [[ "$rc_demo" -ne 0 || "$rc_peer" -ne 0 ]]; then
        fail_ "$label（退出码 demo=$rc_demo peer=$rc_peer，见 $dir）"
        return
    fi
    if ! grep -q '^OK demo ' "$dir/demo.log" 2>/dev/null; then
        fail_ "$label（demo 日志缺少 OK 行）"
        return
    fi
    if ! grep -q '^OK peer=' "$dir/peer.log" 2>/dev/null; then
        fail_ "$label（peer 日志缺少 OK 行）"
        return
    fi

    local request="$dir/$peer-request.bin"
    local response="$dir/$peer-response.bin"
    if [[ ! -f "$request" || ! -f "$response" ]]; then
        fail_ "$label（缺少 request/response 证据字节）"
        return
    fi

    if byte_equal_required_ "$case_id" "$peer"; then
        local evidence="$dir/byte-equal.txt"
        {
            echo "case=$case_id peer=$peer transport=$transport"
            echo "request_bytes=$(stat -c %s "$request") response_bytes=$(stat -c %s "$response")"
            echo "request_hex=$(hex_prefix_ "$request")"
            echo "response_hex=$(hex_prefix_ "$response")"
        } >"$evidence"
        if cmp -s "$request" "$response"; then
            echo "cmp: equal" >>"$evidence"
            pass_ "$label byte-equal=yes"
        else
            echo "cmp: DIFFER" >>"$evidence"
            fail_ "$label byte-equal=no（见 $evidence）"
        fi
    else
        pass_ "$label semantic=ok"
    fi
}

# ---- 同步驱动：UDS 路径 -----------------------------------------------------
run_sync_uds_() {
    local case_id="$1" peer="$2"
    local dir="$RUN_DIR/$case_id/uds-$peer"
    local tmp
    tmp="$(mktemp -d /tmp/denco-demo-XXXXXX)" || {
        fail_ "case=$case_id peer=$peer transport=uds（mktemp 失败）"
        return
    }
    local sock="$tmp/uds.sock"
    mkdir -p "$dir"

    timeout 30 "$BINS/demo_sync" --role server --transport uds --path "$sock" \
        --case "$case_id" >"$dir/demo.log" 2>&1 &
    local demo_pid=$!

    if ! wait_ready_ "$dir/demo.log"; then
        kill "$demo_pid" 2>/dev/null
        wait "$demo_pid" 2>/dev/null
        rm -rf "$tmp"
        fail_ "case=$case_id peer=$peer transport=uds（demo 5 秒内未就绪，见 $dir/demo.log）"
        return
    fi

    timeout 30 "$BINS/$(peer_bin_ "$peer")" --role client --transport uds \
        --path "$sock" --case "$case_id" --evidence "$dir" >"$dir/peer.log" 2>&1
    local rc_peer=$?
    wait "$demo_pid"
    local rc_demo=$?
    rm -rf "$tmp"
    verdict_ "$case_id" "$peer" "uds" "$dir" "$rc_demo" "$rc_peer"
}

# ---- 同步驱动：stdio 对照路径（双 FIFO） ------------------------------------
run_sync_stdio_() {
    local case_id="$1" peer="$2"
    local dir="$RUN_DIR/$case_id/stdio-$peer"
    local tmp
    tmp="$(mktemp -d /tmp/denco-demo-XXXXXX)" || {
        fail_ "case=$case_id peer=$peer transport=stdio（mktemp 失败）"
        return
    }
    local input="$tmp/in" output="$tmp/out"
    mkdir -p "$dir"
    mkfifo "$input" "$output"

    # 打开顺序很重要：demo 先阻塞在 `<in`（等 peer 的 stdout 写端），peer 再依次
    # 打开 `>in`（写）与 `<out`（读），两个阻塞 open 互相解开。
    timeout 30 "$BINS/demo_sync" --role server --transport stdio --case "$case_id" \
        <"$input" >"$output" 2>"$dir/demo.log" &
    local demo_pid=$!
    sleep 0.2

    timeout 30 "$BINS/$(peer_bin_ "$peer")" --role client --transport stdio \
        --case "$case_id" --evidence "$dir" >"$input" <"$output" 2>"$dir/peer.log"
    local rc_peer=$?
    wait "$demo_pid"
    local rc_demo=$?
    rm -rf "$tmp"
    verdict_ "$case_id" "$peer" "stdio" "$dir" "$rc_demo" "$rc_peer"
}

# ---- 主流程 -----------------------------------------------------------------
if [[ -n "$CASES" ]]; then
    IFS=',' read -r -a CASE_LIST <<<"$CASES"
else
    CASE_LIST=("json-null" "mp-mapname" "mp-array" "mp-enum-h")
fi

for case_id in "${CASE_LIST[@]}"; do
    peer="$(peer_for_case_ "$case_id")"
    if [[ -z "$(peer_bin_ "$peer")" ]]; then
        skip_ "case=$case_id（未知 case，未找到对端）"
        continue
    fi
    run_sync_uds_ "$case_id" "$peer"
done

# stdio 对照路径：JSON 与 MP 各一条（验收要求「也可保留 stdin/stdout 管道作为对照」）。
for case_id in "json-null" "mp-array"; do
    # 只跑用户显式选择过的 case（默认全跑）。
    if [[ -n "$CASES" && ",${CASES}," != *",${case_id},"* ]]; then
        continue
    fi
    peer="$(peer_for_case_ "$case_id")"
    run_sync_stdio_ "$case_id" "$peer"
done

# ---- 未接入驱动/对端说明（不得静默降级） ------------------------------------
if [[ "$NO_COMPIO" -eq 1 ]]; then
    skip_ "driver=compio（--no-compio：验收第 3 条 compio 项不通过）"
fi
skip_ "driver=buffex/tokio/compio（CP1 尚未接入，S3-S5 在 CP2 接入；验收第 3 条当前未满足）"
if [[ -n "$MATRIX" ]]; then
    skip_ "matrix=$MATRIX（.tmp/interop-lab 文件矩阵在 S7 接入；当前未运行）"
fi

# ---- 报告 -------------------------------------------------------------------
REPORT="$RUN_DIR/report.txt"
{
    echo "denco demo run report"
    echo "run-id: $RUN_ID"
    echo "date: $(date -Is)"
    echo "repo: $REPO"
    echo "cargo target dir: $TARGET_DIR"
    echo "peers: $PEERS"
    echo
    echo "== 结果 / results =="
    printf '%s\n' "${SUMMARY[@]}"
    echo
    echo "PASS=$PASSED FAIL=$FAILED SKIP=$SKIPPED"
    echo
    echo "证据 / evidence: $RUN_DIR"
} >"$REPORT"

echo
echo "== 汇总 / summary =="
printf '%s\n' "${SUMMARY[@]}"
echo "PASS=$PASSED FAIL=$FAILED SKIP=$SKIPPED"
echo "证据目录 / evidence: $RUN_DIR"
echo "报告 / report: $REPORT"

if [[ "$FAILED" -ne 0 ]]; then
    exit 1
fi
exit 0
