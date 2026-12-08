#!/usr/bin/env bash
# 构建入库的多语言 peer 工程（P2 目前只实现 Python）。
#
# 设计原则：
#   * 只构建 denco_demo/peers/<lang>/ 中**入库的源码**，不生成源码；
#   * 工具链/依赖缺失 → `SKIP peer=<id>（原因）`，源码语法/编译错误 → `FAIL peer=<id>`；
#   * 构建产物只写 `denco/.tmp/demo-peers/`（被 .gitignore 忽略）；
#   * 成功时打印 `READY peer=<id>`，run-all 据此判断是否跑该 peer。
#
# 用法 / usage:
#   build-peers.sh [lang ...]     # 默认 python；后续扩展 go/cpp/csharp/java/ts

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)" # denco_demo/
REPO="$(cd "$ROOT/.." && pwd)"                           # denco/
OUT="${DEMO_PEERS_DIR:-$REPO/.tmp/demo-peers}"
mkdir -p "$OUT"

FAILED=0

# Python：创建 venv（带 system-site-packages，优先复用已安装的 msgpack），
# 缺包时按 requirements.txt 安装；最后做语法检查。
build_python_() {
    local venv="$OUT/python-venv"
    local source="$ROOT/peers/python/peer.py"
    local requirements="$ROOT/peers/python/requirements.txt"

    if ! command -v python3 >/dev/null 2>&1; then
        echo "SKIP peer=python（未找到 python3 工具链）"
        return 0
    fi
    if [[ ! -f "$source" ]]; then
        echo "FAIL peer=python（缺少源码：$source）" >&2
        return 1
    fi
    local python_bin=""
    if python3 -m venv --system-site-packages "$venv" >/dev/null 2>&1; then
        python_bin="$venv/bin/python"
        if ! "$python_bin" -c 'import msgpack' >/dev/null 2>&1; then
            if ! "$venv/bin/pip" install -r "$requirements" >/dev/null 2>&1; then
                python_bin=""
            fi
        fi
    fi
    # 环境可能没有 python3-venv；若系统 python3 已有 msgpack，直接用它作为
    # 构建解释器（README 要求 msgpack==1.0.3，版本由 requirements 固定）。
    if [[ -z "$python_bin" ]] && python3 -c 'import msgpack' >/dev/null 2>&1; then
        python_bin="$(command -v python3)"
    fi
    if [[ -z "$python_bin" ]]; then
        echo "SKIP peer=python（python3 / venv / msgpack 不可用；见 $requirements）"
        return 0
    fi
    if ! "$python_bin" - "$source" <<'PY'
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as source:
    compile(source.read(), path, "exec")
PY
    then
        echo "FAIL peer=python（peer.py 语法错误）" >&2
        return 1
    fi
    printf '%s\n' "$python_bin" >"$OUT/python-interpreter"
    echo "READY peer=python（$python_bin）"
    return 0
}

build_peer_() {
    local peer="$1"
    case "$peer" in
        python) build_python_ ;;
        *)
            echo "FAIL peer=$peer（尚未入库/未实现构建）" >&2
            return 1
            ;;
    esac
}

if [[ "$#" -eq 0 ]]; then
    build_peer_ python || FAILED=1
else
    for peer in "$@"; do
        build_peer_ "$peer" || FAILED=1
    done
fi

if [[ "$FAILED" -ne 0 ]]; then
    exit 1
fi
exit 0
