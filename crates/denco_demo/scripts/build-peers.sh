#!/usr/bin/env bash
# 构建入库的多语言 peer 工程（crates/denco_demo/peers/<lang>/）。
#
# 设计原则：
#   * 只构建 `crates/denco_demo/peers/<lang>/` 中**入库的源码**，不生成源码；
#   * 工具链/依赖缺失 → `SKIP peer=<id>（原因）`，源码语法/编译错误 → `FAIL peer=<id>`；
#   * 构建产物只写 `denco/.tmp/demo-peers/`（被 .gitignore 忽略），不污染仓库；
#   * 成功时打印 `READY peer=<id>`，run-all 据此判断是否跑该 peer；
#   * 每个语言的实际构建命令与其 README 一致（README 的命令可直接复制执行）。
#
# 用法 / usage:
#   build-peers.sh [lang ...]     # 默认全部；支持 go cpp csharp java ts python
#   build-peers.sh go cpp         # 只构建指定语言
#
# 产物：
#   .tmp/demo-peers/bin/peer_go / peer_cpp / peer_csharp / peer_java（可执行/包装脚本）
#   .tmp/demo-peers/python-interpreter（Python 解释器路径）
#   .tmp/demo-peers/logs/<lang>.log（构建日志）

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)" # crates/denco_demo/
REPO="$(cd "$ROOT/../.." && pwd)"                        # denco/
OUT="${DEMO_PEERS_DIR:-$REPO/.tmp/demo-peers}"
BIN="$OUT/bin"
LOGS="$OUT/logs"
mkdir -p "$BIN" "$LOGS"

FAILED=0

skip_() {
    echo "SKIP peer=$1（$2）"
}

fail_() {
    echo "FAIL peer=$1（$2）" >&2
    FAILED=1
    return 1
}

ready_() {
    echo "READY peer=$1（$2）"
}

# ---- Go：标准库 encoding/json + vmihailenco/msgpack/v5 ---------------------
build_go_() {
    local src="$ROOT/peers/go" bin="$BIN/peer_go"
    if ! command -v go >/dev/null 2>&1; then
        skip_ go "未找到 go 工具链"
        return 0
    fi
    if [[ ! -f "$src/main.go" ]]; then
        fail_ go "缺少源码：$src/main.go"
        return 1
    fi
    # Go 默认把构建缓存放 `$HOME/.cache/go-build`；沙箱/CI 的 HOME 可能只读，导致
    # `go build` 因 trim cache 失败。把 GOCACHE 指到仓库 .tmp（用户显式设置时尊重）。
    local gocache="${GOCACHE:-$REPO/.tmp/go-cache}"
    mkdir -p "$gocache"
    if (
        cd "$src" &&
            GOCACHE="$gocache" GOFLAGS="${GOFLAGS:--mod=mod}" \
                go build -o "$bin" .
    ) >"$LOGS/go.log" 2>&1; then
        ready_ go "$bin"
    else
        fail_ go "go build 失败（见 $LOGS/go.log）"
    fi
}

# ---- C++：nlohmann/json + msgpack-cxx（CMake 优先，回退 g++） ----------------
build_cpp_() {
    local src="$ROOT/peers/cpp" bin="$BIN/peer_cpp" build="$OUT/cpp-build"
    if [[ ! -f "$src/main.cpp" ]]; then
        fail_ cpp "缺少源码：$src/main.cpp"
        return 1
    fi
    local compiled=0
    if command -v cmake >/dev/null 2>&1; then
        rm -rf "$build"
        if cmake -S "$src" -B "$build" -DCMAKE_BUILD_TYPE=Release \
            >"$LOGS/cpp.log" 2>&1 &&
            cmake --build "$build" >>"$LOGS/cpp.log" 2>&1; then
            if cp "$build/peer_cpp" "$bin"; then
                compiled=1
            fi
        fi
    fi
    if [[ "$compiled" -eq 0 ]]; then
        if ! command -v g++ >/dev/null 2>&1; then
            skip_ cpp "未找到 cmake/g++ 工具链"
            return 0
        fi
        if g++ -std=c++20 -O2 -Wall -Wextra -o "$bin" "$src/main.cpp" \
            >>"$LOGS/cpp.log" 2>&1; then
            compiled=1
        fi
    fi
    if [[ "$compiled" -eq 1 ]]; then
        ready_ cpp "$bin"
    else
        fail_ cpp "编译失败（见 $LOGS/cpp.log）"
    fi
}

# ---- C#：System.Text.Json + MessagePack-CSharp -----------------------------
build_csharp_() {
    local project="$ROOT/peers/csharp/PeerCsharp.csproj" artifacts="$OUT/artifacts-csharp"
    local wrapper="$BIN/peer_csharp"
    if ! command -v dotnet >/dev/null 2>&1; then
        skip_ csharp "未找到 dotnet 工具链"
        return 0
    fi
    if [[ ! -f "$project" ]]; then
        fail_ csharp "缺少工程：$project"
        return 1
    fi
    if ! dotnet build "$project" -c Release --artifacts-path "$artifacts" \
        >"$LOGS/csharp.log" 2>&1; then
        fail_ csharp "dotnet build 失败（见 $LOGS/csharp.log）"
        return 1
    fi
    local dll
    dll="$(find "$artifacts" -type f -name 'PeerCsharp.dll' 2>/dev/null | head -n 1)"
    if [[ -z "$dll" ]]; then
        fail_ csharp "构建成功但未找到 PeerCsharp.dll（见 $LOGS/csharp.log）"
        return 1
    fi
    cat >"$wrapper" <<WRAPPER
#!/usr/bin/env bash
# build-peers.sh 生成的 C# 启动包装（产物在 .tmp，不提交）。
exec dotnet "$dll" "\$@"
WRAPPER
    chmod +x "$wrapper"
    ready_ csharp "$wrapper"
}

# ---- Java：Jackson databind + msgpack-core ---------------------------------
build_java_() {
    local pom="$ROOT/peers/java/pom.xml" build="$OUT/java-build"
    local wrapper="$BIN/peer_java"
    if ! command -v mvn >/dev/null 2>&1; then
        skip_ java "未找到 mvn 工具链"
        return 0
    fi
    if ! command -v java >/dev/null 2>&1; then
        skip_ java "未找到 java 运行时"
        return 0
    fi
    if [[ ! -f "$pom" ]]; then
        fail_ java "缺少工程：$pom"
        return 1
    fi
    rm -rf "$build"
    # 注意：Maven 把**相对路径**的 -Ddemo.build.dir 按 POM 所在目录解析，这里必须用
    # 绝对路径，产物才会稳定落在 .tmp（不污染 peers/java/target）。
    if ! mvn -q -f "$pom" -Ddemo.build.dir="$build" package \
        dependency:copy-dependencies -DoutputDirectory="$build/deps" \
        >"$LOGS/java.log" 2>&1; then
        fail_ java "mvn package 失败（见 $LOGS/java.log）"
        return 1
    fi
    if [[ ! -d "$build/classes" ]]; then
        fail_ java "构建成功但缺少 classes（见 $LOGS/java.log）"
        return 1
    fi
    cat >"$wrapper" <<WRAPPER
#!/usr/bin/env bash
# build-peers.sh 生成的 Java 启动包装（产物在 .tmp，不提交）。
exec java -cp "$build/classes:$build/deps/*" lab.peer.PeerJava "\$@"
WRAPPER
    chmod +x "$wrapper"
    ready_ java "$wrapper"
}

# ---- TypeScript/Node：原生 JSON + @msgpack/msgpack --------------------------
build_ts_() {
    local src="$ROOT/peers/typescript"
    if ! command -v node >/dev/null 2>&1; then
        skip_ ts "未找到 node 工具链"
        return 0
    fi
    if ! command -v npm >/dev/null 2>&1; then
        skip_ ts "未找到 npm 工具链"
        return 0
    fi
    if [[ ! -f "$src/package.json" || ! -f "$src/tsconfig.json" ]]; then
        fail_ ts "缺少 package.json/tsconfig.json"
        return 1
    fi
    if (
        cd "$src" &&
            npm ci --no-audit --no-fund &&
            npm run build
    ) >"$LOGS/ts.log" 2>&1; then
        if [[ -f "$src/dist/peer.js" ]]; then
            ready_ ts "$src/dist/peer.js"
        else
            fail_ ts "构建成功但缺少 dist/peer.js（见 $LOGS/ts.log）"
        fi
    else
        fail_ ts "npm ci / npm run build 失败（见 $LOGS/ts.log）"
    fi
}

# ---- Python：标准库 json + msgpack ----------------------------------------
# 优先创建 venv（带 system-site-packages，优先复用已安装的 msgpack），缺包时按
# requirements.txt 安装；环境没有 python3-venv 时回退系统 python3（需已有 msgpack）。
build_python_() {
    local venv="$OUT/python-venv"
    local source="$ROOT/peers/python/peer.py"
    local requirements="$ROOT/peers/python/requirements.txt"

    if ! command -v python3 >/dev/null 2>&1; then
        skip_ python "未找到 python3 工具链"
        return 0
    fi
    if [[ ! -f "$source" ]]; then
        fail_ python "缺少源码：$source"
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
    if [[ -z "$python_bin" ]] && python3 -c 'import msgpack' >/dev/null 2>&1; then
        python_bin="$(command -v python3)"
    fi
    if [[ -z "$python_bin" ]]; then
        skip_ python "python3 / venv / msgpack 不可用；见 $requirements"
        return 0
    fi
    if ! "$python_bin" - "$source" <<'PY'
import sys

path = sys.argv[1]
with open(path, encoding="utf-8") as source:
    compile(source.read(), path, "exec")
PY
    then
        fail_ python "peer.py 语法错误"
        return 1
    fi
    printf '%s\n' "$python_bin" >"$OUT/python-interpreter"
    ready_ python "$python_bin $source"
}

build_peer_() {
    local peer="$1"
    case "$peer" in
        go) build_go_ ;;
        cpp) build_cpp_ ;;
        csharp) build_csharp_ ;;
        java) build_java_ ;;
        ts) build_ts_ ;;
        python) build_python_ ;;
        *)
            fail_ "$peer" "未知/未入库的语言"
            ;;
    esac
}

ALL_PEERS=(go cpp csharp java ts python)

if [[ "$#" -eq 0 ]]; then
    for peer in "${ALL_PEERS[@]}"; do
        build_peer_ "$peer" || true
    done
else
    for peer in "$@"; do
        build_peer_ "$peer" || true
    done
fi

if [[ "$FAILED" -ne 0 ]]; then
    exit 1
fi
exit 0
