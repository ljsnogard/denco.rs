#!/usr/bin/env bash
# denco 跨语言 JSON / MessagePack 互操作 demo：一键跑矩阵并落证据。
#
# 用法 / usage:
#   denco_demo/scripts/run-all.sh [--drivers sync,buffex,tokio,compio]
#                                 [--peers rust,go] [--cases json-null,...]
#                                 [--no-build] [--no-compio] [--all-peers]
#                                 [--matrix interop-lab]
#
# 矩阵维度（默认全跑）：
#   * 驱动：sync（UDS + stdio）、buffex（sans-io 内存设备，UDS 传输）、
#     tokio（UDS）、compio（UDS；不可用/--no-compio 时显式 SKIP）；
#   * 对端：Rust serde_json / rmp-serde 与 Go（gen-peers.sh 生成，不入库）；
#   * case：json-null / mp-mapname / mp-array / mp-enum-h。
# 另跑四个驱动的取消路径自检（`--cancel-demo`）与 compio 运行时自检。
#
# 证据落盘：`denco/.tmp/demo-results/<run-id>/<case>/<driver>-<transport>-<peer>/`
# （request/response 原始字节、双方日志、byte-equal.txt）与 `report.txt`。

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)" # denco_demo/
REPO="$(cd "$ROOT/.." && pwd)"                           # denco 仓库根
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/.tmp/target-demo}"
BINS="$TARGET_DIR/debug"
RESULTS_ROOT="$REPO/.tmp/demo-results"
PEERS_DIR="${DEMO_PEERS_DIR:-$REPO/.tmp/demo-peers}"

PEERS="rust,go"
DRIVERS="sync,buffex,tokio,compio"
CASES=""
NO_BUILD=0
NO_COMPIO=0
ALL_PEERS=0
MATRIX=""

usage_() {
    cat <<'EOF'
用法 / usage:
  run-all.sh [选项 / options]

选项 / options:
  --drivers <list>  驱动列表，逗号分隔；支持 sync、buffex、tokio、compio
                    driver list, comma separated (default: all four)
  --peers <list>    对端语言，逗号分隔；支持 rust、go（默认 rust,go）
                    peer languages, comma separated; `rust` and `go` (default)
  --cases <list>    case 列表，逗号分隔；默认全部
                    comma-separated case list; all cases by default
  --no-build        跳过 cargo 构建，复用 $CARGO_TARGET_DIR/debug 下已有 bin
                    skip the cargo build and reuse existing binaries
  --no-compio       显式跳过 compio 驱动（打印 SKIP，不得静默降级）
                    explicitly skip the compio driver (prints SKIP)
  --all-peers       运行全部可选对端（当前与默认 rust,go 等价）
                    run all optional peers (currently same as the default)
  --matrix <name>   可选矩阵，目前仅支持 interop-lab（CP3 接入）
                    optional matrix; only `interop-lab` (CP3)
  -h, --help        显示本帮助 / show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --drivers)
            DRIVERS="${2:-}"
            shift 2
            ;;
        --peers)
            PEERS="${2:-}"
            shift 2
            ;;
        --cases)
            CASES="${2:-}"
            shift 2
            ;;
        --no-build)
            NO_BUILD=1
            shift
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

# 解析/校验驱动列表。
IFS=',' read -r -a DRIVER_LIST <<<"$DRIVERS"
if [[ "${#DRIVER_LIST[@]}" -eq 0 ]]; then
    echo "FAIL --drivers 不能为空" >&2
    exit 2
fi
for driver in "${DRIVER_LIST[@]}"; do
    case "$driver" in
        sync | buffex | tokio | compio) ;;
        *)
            echo "FAIL 未知驱动 '$driver'（支持 sync、buffex、tokio、compio）" >&2
            exit 2
            ;;
    esac
done

# 解析/校验对端列表。
IFS=',' read -r -a PEER_LIST <<<"$PEERS"
if [[ "${#PEER_LIST[@]}" -eq 0 ]]; then
    echo "FAIL --peers 不能为空" >&2
    exit 2
fi
for lang in "${PEER_LIST[@]}"; do
    case "$lang" in
        rust | go) ;;
        *)
            echo "FAIL 未知对端 '$lang'（当前支持 rust、go；C++/TS 为后续可选）" >&2
            exit 2
            ;;
    esac
done

has_peer_() {
    local wanted="$1" lang
    for lang in "${PEER_LIST[@]}"; do
        [[ "$lang" == "$wanted" ]] && return 0
    done
    return 1
}

has_driver_() {
    local wanted="$1" driver
    for driver in "${DRIVER_LIST[@]}"; do
        [[ "$driver" == "$wanted" ]] && return 0
    done
    return 1
}

driver_bin_() {
    case "$1" in
        sync) echo "demo_sync" ;;
        buffex) echo "demo_buffex" ;;
        tokio) echo "demo_tokio" ;;
        compio) echo "demo_compio" ;;
        *) echo "" ;;
    esac
}

mkdir -p "$RESULTS_ROOT"
RUN_ID="$(date +%Y%m%d-%H%M%S)-$$"
RUN_DIR="$RESULTS_ROOT/$RUN_ID"
mkdir -p "$RUN_DIR"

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

# ---- 构建 -------------------------------------------------------------------
# 注意 `--features driver`：驱动模块与 demo 驱动 bin 是非默认 feature（默认启用
# 会把 abs_denco/driver 泄漏进 `cargo test --workspace` 的 feature 统一，激活
# abs_denco 的 4 个 D0 驱动测试 target，改变 workspace 默认 test target 数）。
echo "==> 构建 denco_demo --features driver（CARGO_TARGET_DIR=$TARGET_DIR）"
if [[ "$NO_BUILD" -eq 1 ]]; then
    echo "SKIP cargo build（--no-build：复用已有二进制）"
    for bin in peer_serde_json peer_rmp_serde; do
        if [[ ! -x "$BINS/$bin" ]]; then
            echo "FAIL --no-build 但缺少已有二进制：$BINS/$bin" >&2
            exit 1
        fi
    done
    for driver in "${DRIVER_LIST[@]}"; do
        bin="$(driver_bin_ "$driver")"
        if [[ ! -x "$BINS/$bin" ]]; then
            echo "FAIL --no-build 但缺少已有二进制：$BINS/$bin" >&2
            exit 1
        fi
    done
elif ! (cd "$REPO" && CARGO_TARGET_DIR="$TARGET_DIR" timeout 300 \
    cargo build -p denco_demo --bins --features driver --offline) \
    >"$RUN_DIR/build.log" 2>&1; then
    echo "FAIL 构建失败，日志：$RUN_DIR/build.log" >&2
    tail -20 "$RUN_DIR/build.log" >&2
    exit 1
fi

# ---- 生成并构建 Go 对端 -----------------------------------------------------
GO_PEER_BIN="$PEERS_DIR/go/peer_go"
GO_READY=0
if has_peer_ go; then
    if ! command -v go >/dev/null 2>&1; then
        skip_ "peer=go（未找到 go 工具链；默认矩阵要求 Rust+Go，验收第 4 条不通过）"
    elif ! (DEMO_PEERS_DIR="$PEERS_DIR" timeout 180 "$ROOT/scripts/gen-peers.sh") \
        >"$RUN_DIR/gen-peers.log" 2>&1; then
        fail_ "peer=go（gen-peers.sh 生成/构建失败，日志：$RUN_DIR/gen-peers.log）"
    else
        GO_READY=1
        echo "==> Go 对端就绪：$GO_PEER_BIN"
    fi
fi

# ---- compio 可用性 ----------------------------------------------------------
COMPIO_OK=0
if has_driver_ compio; then
    if [[ "$NO_COMPIO" -eq 1 ]]; then
        skip_ "driver=compio（--no-compio：验收第 3 条 compio 项不通过）"
    else
        mkdir -p "$RUN_DIR/self-check"
        if timeout 30 "$BINS/demo_compio" --self-check --case json-null \
            >"$RUN_DIR/self-check/compio.log" 2>&1; then
            COMPIO_OK=1
            pass_ "driver=compio transport=memory case=self-check io_uring=ok"
        else
            skip_ "driver=compio（self-check 失败：环境无 io_uring/compio runtime；验收第 3 条 compio 项不通过，见 $RUN_DIR/self-check/compio.log）"
        fi
    fi
fi

# ---- case / peer / driver 元数据 -------------------------------------------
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
    local driver="$1" transport="$2" case_id="$3" peer="$4" dir="$5" rc_demo="$6" rc_peer="$7"
    local label="driver=$driver transport=$transport case=$case_id peer=$peer"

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
            echo "driver=$driver transport=$transport case=$case_id peer=$peer"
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

# ---- UDS 路径（四种驱动共用同一协议） ---------------------------------------
run_driver_uds_() {
    local driver="$1" case_id="$2" peer="$3" peer_bin="$4"
    local dir="$RUN_DIR/$case_id/$driver-uds-$peer"
    local tmp
    tmp="$(mktemp -d /tmp/denco-demo-XXXXXX)" || {
        fail_ "driver=$driver transport=uds case=$case_id peer=$peer（mktemp 失败）"
        return
    }
    local sock="$tmp/uds.sock"
    mkdir -p "$dir"

    timeout 30 "$BINS/$(driver_bin_ "$driver")" --role server --transport uds \
        --path "$sock" --case "$case_id" >"$dir/demo.log" 2>&1 &
    local demo_pid=$!

    if ! wait_ready_ "$dir/demo.log"; then
        kill "$demo_pid" 2>/dev/null
        wait "$demo_pid" 2>/dev/null
        rm -rf "$tmp"
        fail_ "driver=$driver transport=uds case=$case_id peer=$peer（demo 5 秒内未就绪，见 $dir/demo.log）"
        return
    fi

    timeout 30 "$peer_bin" --role client --transport uds \
        --path "$sock" --case "$case_id" --evidence "$dir" >"$dir/peer.log" 2>&1
    local rc_peer=$?
    wait "$demo_pid"
    local rc_demo=$?
    rm -rf "$tmp"
    verdict_ "$driver" "uds" "$case_id" "$peer" "$dir" "$rc_demo" "$rc_peer"
}

# ---- 同步驱动 stdio 对照路径（双 FIFO；仅 Rust 对端） ----------------------
run_sync_stdio_() {
    local case_id="$1" peer="$2"
    local dir="$RUN_DIR/$case_id/sync-stdio-$peer"
    local tmp
    tmp="$(mktemp -d /tmp/denco-demo-XXXXXX)" || {
        fail_ "driver=sync transport=stdio case=$case_id peer=$peer（mktemp 失败）"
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
    verdict_ "sync" "stdio" "$case_id" "$peer" "$dir" "$rc_demo" "$rc_peer"
}

# ---- 驱动取消路径自检 -------------------------------------------------------
run_cancel_demo_() {
    local driver="$1"
    local dir="$RUN_DIR/cancel/$driver"
    mkdir -p "$dir"
    local bin
    bin="$(driver_bin_ "$driver")"
    if timeout 30 "$BINS/$bin" --cancel-demo --case json-null >"$dir/$driver.log" 2>&1 &&
        grep -q '^OK demo driver=' "$dir/$driver.log"; then
        pass_ "driver=$driver transport=memory case=cancel-demo cancelled=ok"
    else
        fail_ "driver=$driver transport=memory case=cancel-demo（见 $dir/$driver.log）"
    fi
}

# ---- 主流程 -----------------------------------------------------------------
if [[ -n "$CASES" ]]; then
    IFS=',' read -r -a CASE_LIST <<<"$CASES"
else
    CASE_LIST=("json-null" "mp-mapname" "mp-array" "mp-enum-h")
fi

echo "==> 驱动=$DRIVERS 对端=$PEERS case=${CASE_LIST[*]}"
for case_id in "${CASE_LIST[@]}"; do
    for driver in "${DRIVER_LIST[@]}"; do
        if [[ "$driver" == "compio" && "$COMPIO_OK" -ne 1 ]]; then
            continue
        fi
        if has_peer_ rust; then
            peer="$(peer_for_case_ "$case_id")"
            if [[ -z "$(peer_bin_ "$peer")" ]]; then
                skip_ "driver=$driver transport=uds case=$case_id peer=rust（未知 case，未找到对端）"
            else
                run_driver_uds_ "$driver" "$case_id" "$peer" "$BINS/$(peer_bin_ "$peer")"
            fi
        fi
        if has_peer_ go && [[ "$GO_READY" -eq 1 ]]; then
            run_driver_uds_ "$driver" "$case_id" "go" "$GO_PEER_BIN"
        fi
    done
done

# stdio 对照路径：JSON 与 MP 各一条（验收要求「也可保留 stdin/stdout 管道作为对照」）。
if has_driver_ sync && has_peer_ rust; then
    for case_id in "json-null" "mp-array"; do
        # 只跑用户显式选择过的 case（默认全跑）。
        if [[ -n "$CASES" && ",${CASES}," != *",${case_id},"* ]]; then
            continue
        fi
        peer="$(peer_for_case_ "$case_id")"
        run_sync_stdio_ "$case_id" "$peer"
    done
fi

# 取消路径自检（异步驱动各一条；compio 不可用时由其 SKIP 覆盖）。
# `sync` 驱动按 D0 设计**没有取消令牌**（靠设备读超时/信号），因此显式 SKIP 而不是
# 假装演示；取消能力由 buffex/tokio/compio 三条 token 路径覆盖。
for driver in "${DRIVER_LIST[@]}"; do
    if [[ "$driver" == "compio" && "$COMPIO_OK" -ne 1 ]]; then
        continue
    fi
    if [[ "$driver" == "sync" ]]; then
        skip_ "driver=sync transport=memory case=cancel-demo（sync 驱动无取消令牌，按 D0 文档靠设备超时/信号；取消路径由 buffex/tokio/compio 演示）"
        continue
    fi
    run_cancel_demo_ "$driver"
done

# ---- 未接入/未运行说明（不得静默降级） -------------------------------------
if [[ -n "$MATRIX" ]]; then
    skip_ "matrix=$MATRIX（.tmp/interop-lab 文件矩阵在 CP3 接入；当前未运行）"
fi

# ---- 报告 -------------------------------------------------------------------
REPORT="$RUN_DIR/report.txt"
{
    echo "denco demo run report"
    echo "run-id: $RUN_ID"
    echo "date: $(date -Is)"
    echo "repo: $REPO"
    echo "cargo target dir: $TARGET_DIR"
    echo "drivers: $DRIVERS"
    echo "peers: $PEERS"
    echo "cases: ${CASE_LIST[*]}"
    echo "build: $([[ "$NO_BUILD" -eq 1 ]] && echo "reused (--no-build)" || echo "cargo build --features driver")"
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
