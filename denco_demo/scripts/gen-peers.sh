#!/usr/bin/env bash
# 生成 demo 的非 Rust 对端工程到 `denco/.tmp/demo-peers/`（不入库）。
#
# 设计口径（handoff §2.D「对端工程不入库」）：仓库里只提交本脚本（heredoc 内含
# 对端源码）+ `run-all.sh` + 文档 + fixtures；生成出的工程、go.sum 与二进制全部
# 落在 `**/.tmp`（被 .gitignore 忽略），随时可删可重建。
#
# 当前对端：
#   * go：`encoding/json` + `github.com/vmihailenco/msgpack/v5`（struct map/array
#     两种布局 + 手写 enum H 分派），UDS 客户端，与 Rust 对端同一套 CLI 约定。
#
# 用法 / usage:
#   scripts/gen-peers.sh                 # 生成 go 并构建（默认）
#   scripts/gen-peers.sh --no-build      # 只生成源码，不构建
#   scripts/gen-peers.sh --clean         # 删除已生成的对端目录
#   scripts/gen-peers.sh --help
#
# 环境：Go 1.24+；依赖来自本机模块缓存（首次运行需已通过 interop-lab 或
# `go mod download` 拉取过 vmihailenco/msgpack v5.4.1）。构建用
# `GOFLAGS=-mod=mod`，`GOMODCACHE` 用默认值（不改变用户环境）。

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)" # denco_demo/
REPO="$(cd "$ROOT/.." && pwd)"                           # denco 仓库根
OUT="${DEMO_PEERS_DIR:-$REPO/.tmp/demo-peers}"

NO_BUILD=0
CLEAN=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build)
            NO_BUILD=1
            shift
            ;;
        --clean)
            CLEAN=1
            shift
            ;;
        -h | --help)
            sed -n '1,30p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "未知参数 / unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

if [[ "$CLEAN" -eq 1 ]]; then
    rm -rf "$OUT"
    echo "已清理对端目录 / cleaned: $OUT"
    exit 0
fi

mkdir -p "$OUT/go"

# == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
# Go 对端工程（go.mod / go.sum / main.go）
# == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
cat >"$OUT/go/go.mod" <<'GO_MOD'
module demo/denco-peer-go

go 1.24

require github.com/vmihailenco/msgpack/v5 v5.4.1

require github.com/vmihailenco/tagparser/v2 v2.0.0 // indirect
GO_MOD

# go.sum 与 interop-lab 使用的版本一致（vmihailenco v5.4.1 + tagparser v2.0.0），
# 使模块缓存已存在时可离线构建（无需再访问 sum.golang.org）。
cat >"$OUT/go/go.sum" <<'GO_SUM'
github.com/davecgh/go-spew v1.1.0 h1:ZDRjVQ15GmhC3fiQ8ni8+OwkZQO4DARzQgrnXU1Liz8=
github.com/davecgh/go-spew v1.1.0/go.mod h1:J7Y8YcW2NihsgmVo/mv3lAwl/skON4iLHjSsI+c5H38=
github.com/pmezard/go-difflib v1.0.0 h1:4DBwDE0NGyQoBHbLQYPwSUPoCMWR5BEzIk/f1lZbAQM=
github.com/pmezard/go-difflib v1.0.0/go.mod h1:iKH77koFhYxTK1pcRnkKkqfTogsbg7gZNVY4sRDYZ/4=
github.com/stretchr/testify v1.6.1 h1:hDPOHmpOpP40lSULcqw7IrRb/u7w6RpDC9399XyoNd0=
github.com/stretchr/testify v1.6.1/go.mod h1:6Fq8oRcR53rry900zMqJjRRixrwX3KX962/h/Wwjteg=
github.com/vmihailenco/msgpack/v5 v5.4.1 h1:cQriyiUvjTwOHg8QZaPihLWeRAAVoCpE00IUPn0Bjt8=
github.com/vmihailenco/msgpack/v5 v5.4.1/go.mod h1:GaZTsDaehaPpQVyxrf5mtQlH+pc21PIudVV/E3rRQok=
github.com/vmihailenco/tagparser/v2 v2.0.0 h1:y09buUbR+b5aycVFQs/g70pqKVZNBmxwAhO7/IwNM9g=
github.com/vmihailenco/tagparser/v2 v2.0.0/go.mod h1:Wri+At7QHww0WTrCBeu4J6bNtoV6mEfg5OIWRZA9qds=
gopkg.in/yaml.v3 v3.0.0-20200313102051-9f266ea9e77c h1:dUUwHk2QECo/6vqA44rthZ8ie2QXMNeKRTHCNY2nXvo=
gopkg.in/yaml.v3 v3.0.0-20200313102051-9f266ea9e77c/go.mod h1:K4uyk7z7BCEPqu6E+C64Yfv1cQ7kz7rIZviUmN+EgEM=
GO_SUM

cat >"$OUT/go/main.go" <<'GO_MAIN'
// denco demo 的 Go 对端（UDS，每连接单条消息）。
//
// 能力：
//   - JSON：`encoding/json` 编码/解码 canonical Record（`None → null`）；
//   - MP struct MapName：`vmihailenco/msgpack/v5` 默认 struct→map；
//   - MP struct Array：同库 `UseArrayEncodedStructs(true)` 的按位置数组布局
//     （注意该库对 uint64 写固定 8 字节 0xcf，与 denco 最小编码字节不同，只承诺语义）；
//   - MP enum H：手写 H 分派（unit → 裸 variant 名；payload → 单 entry map），
//     与 denco `MpEnumRepr::external_name()` 双向语义互解。
//
// 与 Rust 对端共用同一套 CLI 约定：
//
//	peer_go --role client --transport uds --path <sock> --case <case-id> [--evidence <dir>]
//
// 协议：先写自己的编码，再关闭写半部，读到 EOF 得到 demo 的编码，最后逐字段
// 校验语义并落证据文件（`go-request.bin` / `go-response.bin`）。
//
// Go peer of the denco demo: JSON via `encoding/json`, MP struct via
// `vmihailenco/msgpack/v5`, and a hand-written H enum dispatch. It speaks the
// same one-message-per-connection protocol as the Rust peers.
package main

import (
	"bytes"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"time"

	"github.com/vmihailenco/msgpack/v5"
)

// ioTimeout 是单次 UDS 读写的超时（run-all.sh 另有 `timeout 30` 兜底）。
const ioTimeout = 5 * time.Second

// Meta 是 canonical 嵌套结构。
//
// 整数用 uint64：denco 的 u64 解码只接受 fixint / uint8/16/32/64 无符号 tag，
// 不接受 int8/16/32/64（含 vmihailenco 对 int64 字段默认写出的 0xd3）；若对端
// 用 int64 字段，反向（对端→denco）会报 InvalidTag。见 docs/MATRIX.md。
type Meta struct {
	Lang   string `json:"lang" msgpack:"lang"`
	Weight uint64 `json:"weight" msgpack:"weight"`
}

// Record 是 canonical 记录（字段顺序与 denco 用户模型一致，供 MP Array 布局对齐）。
type Record struct {
	ID     uint64   `json:"id" msgpack:"id"`
	Name   string   `json:"name" msgpack:"name"`
	Active bool     `json:"active" msgpack:"active"`
	Score  float64  `json:"score" msgpack:"score"`
	Tags   []string `json:"tags" msgpack:"tags"`
	Meta   Meta     `json:"meta" msgpack:"meta"`
	Note   *string  `json:"note" msgpack:"note"`
}

// recordSample 返回与 denco 模型相同的 canonical 语义值。
func recordSample() Record {
	return Record{
		ID:     42,
		Name:   "denco 互操作",
		Active: true,
		Score:  3.5,
		Tags:   []string{"rust", "json", "msgpack"},
		Meta:   Meta{Lang: "zh", Weight: 7},
		Note:   nil,
	}
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 失败处理（对端是独立进程，校验失败直接打印并退出非 0）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

func failf(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "FAIL peer_go: "+format+"\n", args...)
	os.Exit(1)
}

func must(err error, what string) {
	if err != nil {
		failf("%s: %v", what, err)
	}
}

func require(ok bool, format string, args ...any) {
	if !ok {
		failf(format, args...)
	}
}

// checkRecord 逐字段校验 canonical 语义。
func checkRecord(record Record, source string) {
	require(record.ID == 42, source+"：id 不匹配")
	require(record.Name == "denco 互操作", source+"：name 不匹配")
	require(record.Active, source+"：active 不匹配")
	require(record.Score == 3.5, source+"：score 不匹配")
	require(len(record.Tags) == 3 && record.Tags[0] == "rust" &&
		record.Tags[1] == "json" && record.Tags[2] == "msgpack",
		source+"：tags 不匹配")
	require(record.Meta.Lang == "zh", source+"：meta.lang 不匹配")
	require(record.Meta.Weight == 7, source+"：meta.weight 不匹配")
	require(record.Note == nil, source+"：note 应为 nil")
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// MP enum H 手写分派（与 denco `MpEnumRepr::external_name()` 对齐）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

type kind int

const (
	kindUnit kind = iota
	kindNum
	kindPair
	kindNamed
)

type kindValue struct {
	tag       kind
	num       uint64
	pairA     uint64
	pairB     bool
	namedID   uint64
	namedTags []uint64
}

func isStrHead(b byte) bool {
	return (b >= 0xA0 && b <= 0xBF) || b == 0xD9 || b == 0xDA || b == 0xDB
}

func isNilRaw(raw msgpack.RawMessage) bool {
	return len(raw) == 0 || (len(raw) == 1 && raw[0] == 0xC0)
}

func decodeString(raw msgpack.RawMessage, source string) string {
	var out string
	must(msgpack.Unmarshal(raw, &out), source)
	return out
}

func decodeU64(raw msgpack.RawMessage, source string) uint64 {
	var out uint64
	must(msgpack.Unmarshal(raw, &out), source)
	return out
}

func decodeBool(raw msgpack.RawMessage, source string) bool {
	var out bool
	must(msgpack.Unmarshal(raw, &out), source)
	return out
}

func decodeU64Array(raw msgpack.RawMessage, source string) []uint64 {
	var elements []msgpack.RawMessage
	must(msgpack.Unmarshal(raw, &elements), source)
	out := make([]uint64, 0, len(elements))
	for _, element := range elements {
		out = append(out, decodeU64(element, source))
	}
	return out
}

// decodePayload 按 variant 名把 payload 解成 kindValue。
func decodePayload(name string, payload msgpack.RawMessage) kindValue {
	switch name {
	case "Num":
		return kindValue{tag: kindNum, num: decodeU64(payload, "H Num payload")}
	case "Pair":
		var elements []msgpack.RawMessage
		must(msgpack.Unmarshal(payload, &elements), "H Pair payload")
		require(len(elements) == 2, "H：Pair payload 应为 2 元素 array")
		return kindValue{
			tag:   kindPair,
			pairA: decodeU64(elements[0], "H Pair.0"),
			pairB: decodeBool(elements[1], "H Pair.1"),
		}
	case "Named":
		var fields map[string]msgpack.RawMessage
		must(msgpack.Unmarshal(payload, &fields), "H Named payload")
		return kindValue{
			tag:       kindNamed,
			namedID:   decodeU64(fields["id"], "H Named.id"),
			namedTags: decodeU64Array(fields["tags"], "H Named.tags"),
		}
	default:
		failf("H：未知 variant 名 %q", name)
		return kindValue{}
	}
}

// decodeKindH 解 H 形状：裸 str = unit；单 entry map = payload variant。
func decodeKindH(raw msgpack.RawMessage) kindValue {
	require(len(raw) > 0, "H：空 wire")
	if isStrHead(raw[0]) {
		name := decodeString(raw, "H unit")
		require(name == "Unit", "H：裸标识只允许 unit variant，实际 %q", name)
		return kindValue{tag: kindUnit}
	}
	var entry map[string]msgpack.RawMessage
	must(msgpack.Unmarshal(raw, &entry), "H payload")
	require(len(entry) == 1, "H：payload variant 应为单 entry map")
	for name, payload := range entry {
		return decodePayload(name, payload)
	}
	failf("H：不可达")
	return kindValue{}
}

// checkKinds 校验四个 variant 的固定语义值。
func checkKinds(kinds []kindValue, source string) {
	require(len(kinds) == 4, source+"：kinds 长度应为 4")
	require(kinds[0].tag == kindUnit, source+"：kinds[0] 应为 Unit")
	require(kinds[1].tag == kindNum && kinds[1].num == 7, source+"：kinds[1] 应为 Num(7)")
	require(kinds[2].tag == kindPair && kinds[2].pairA == 1 && kinds[2].pairB,
		source+"：kinds[2] 应为 Pair(1,true)")
	require(kinds[3].tag == kindNamed && kinds[3].namedID == 7 &&
		len(kinds[3].namedTags) == 2 && kinds[3].namedTags[0] == 1 &&
		kinds[3].namedTags[1] == 2, source+"：kinds[3] 应为 Named{7,[1,2]}")
}

// newEncoder 返回「紧凑整数」编码器（用于手写 enum H 与非固定宽度布局）。
func newEncoder() (*bytes.Buffer, *msgpack.Encoder) {
	buffer := &bytes.Buffer{}
	encoder := msgpack.NewEncoder(buffer)
	encoder.UseCompactInts(true)
	return buffer, encoder
}

// encodeBatchH 手写 H 形状的 Batch：map{id, kinds}，unit 裸名、payload 单 entry map。
func encodeBatchH() []byte {
	buffer, encoder := newEncoder()
	must(encoder.EncodeMapLen(2), "编码 Batch")
	must(encoder.EncodeString("id"), "编码 Batch.id key")
	must(encoder.EncodeUint(42), "编码 Batch.id")
	must(encoder.EncodeString("kinds"), "编码 Batch.kinds key")
	must(encoder.EncodeArrayLen(4), "编码 Batch.kinds")
	// Unit：裸 variant 名。
	must(encoder.EncodeString("Unit"), "编码 H Unit")
	// Num(7)。
	must(encoder.EncodeMapLen(1), "编码 H Num")
	must(encoder.EncodeString("Num"), "编码 H Num 名")
	must(encoder.EncodeUint(7), "编码 H Num payload")
	// Pair(1, true)。
	must(encoder.EncodeMapLen(1), "编码 H Pair")
	must(encoder.EncodeString("Pair"), "编码 H Pair 名")
	must(encoder.EncodeArrayLen(2), "编码 H Pair payload")
	must(encoder.EncodeUint(1), "编码 H Pair.0")
	must(encoder.EncodeBool(true), "编码 H Pair.1")
	// Named{id: 7, tags: [1, 2]}。
	must(encoder.EncodeMapLen(1), "编码 H Named")
	must(encoder.EncodeString("Named"), "编码 H Named 名")
	must(encoder.EncodeMapLen(2), "编码 H Named payload")
	must(encoder.EncodeString("id"), "编码 H Named.id key")
	must(encoder.EncodeUint(7), "编码 H Named.id")
	must(encoder.EncodeString("tags"), "编码 H Named.tags key")
	must(encoder.EncodeArrayLen(2), "编码 H Named.tags")
	must(encoder.EncodeUint(1), "编码 H Named.tags[0]")
	must(encoder.EncodeUint(2), "编码 H Named.tags[1]")
	return buffer.Bytes()
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 请求编码 / 响应校验（按 case）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

func jsonRequest() []byte {
	data, err := json.Marshal(recordSample())
	must(err, "JSON 编码请求")
	return data
}

func verifyJSON(response []byte) {
	var got Record
	must(json.Unmarshal(response, &got), "JSON 解码 denco 响应")
	checkRecord(got, "JSON 响应")
}

func mpMapNameRequest() []byte {
	data, err := msgpack.Marshal(recordSample())
	must(err, "MP MapName 编码请求")
	return data
}

func verifyMPMapName(response []byte) {
	var got Record
	must(msgpack.Unmarshal(response, &got), "MP MapName 解码 denco 响应")
	checkRecord(got, "MP MapName 响应")
}

func mpArrayRequest() []byte {
	var buffer bytes.Buffer
	encoder := msgpack.NewEncoder(&buffer)
	encoder.UseArrayEncodedStructs(true)
	must(encoder.Encode(recordSample()), "MP Array 编码请求")
	return buffer.Bytes()
}

func verifyMPArray(response []byte) {
	var elements []msgpack.RawMessage
	must(msgpack.Unmarshal(response, &elements), "MP Array 解码 denco 响应")
	require(len(elements) == 7, "MP Array：响应应为 7 元素数组，实际 %d", len(elements))
	require(decodeU64(elements[0], "MP Array id") == 42, "MP Array：id 不匹配")
	require(decodeString(elements[1], "MP Array name") == "denco 互操作",
		"MP Array：name 不匹配")
	require(decodeBool(elements[2], "MP Array active"), "MP Array：active 不匹配")
	var score float64
	must(msgpack.Unmarshal(elements[3], &score), "MP Array score")
	require(score == 3.5, "MP Array：score 不匹配")
	var tags []string
	must(msgpack.Unmarshal(elements[4], &tags), "MP Array tags")
	require(len(tags) == 3 && tags[0] == "rust" && tags[1] == "json" && tags[2] == "msgpack",
		"MP Array：tags 不匹配")
	var meta []msgpack.RawMessage
	must(msgpack.Unmarshal(elements[5], &meta), "MP Array meta")
	require(len(meta) == 2, "MP Array：meta 应为 2 元素 array")
	require(decodeString(meta[0], "MP Array meta.lang") == "zh", "MP Array：meta.lang 不匹配")
	require(decodeU64(meta[1], "MP Array meta.weight") == 7, "MP Array：meta.weight 不匹配")
	require(isNilRaw(elements[6]), "MP Array：note 应为 nil")
}

func verifyMPEnumH(response []byte) {
	var fields map[string]msgpack.RawMessage
	must(msgpack.Unmarshal(response, &fields), "MP enum H 解码 denco 响应 Batch")
	require(decodeU64(fields["id"], "MP enum H id") == 42, "MP enum H：id 不匹配")
	var rawKinds []msgpack.RawMessage
	must(msgpack.Unmarshal(fields["kinds"], &rawKinds), "MP enum H kinds")
	kinds := make([]kindValue, 0, len(rawKinds))
	for _, raw := range rawKinds {
		kinds = append(kinds, decodeKindH(raw))
	}
	checkKinds(kinds, "MP enum H 响应")
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 传输与证据
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

// exchange 完成「写请求 → close write → 读到 EOF」的单条消息交换。
func exchange(sockPath string, request []byte) []byte {
	conn, err := net.Dial("unix", sockPath)
	must(err, "连接 UDS "+sockPath)
	defer conn.Close()
	must(conn.SetDeadline(time.Now().Add(ioTimeout)), "设置 UDS 超时")
	unixConn, ok := conn.(*net.UnixConn)
	require(ok, "UDS 连接应支持 CloseWrite")
	_, err = conn.Write(request)
	must(err, "写请求")
	must(unixConn.CloseWrite(), "关闭写半部")
	response, err := io.ReadAll(conn)
	must(err, "读响应")
	return response
}

// writeEvidence 把请求/响应原始字节写到 --evidence 目录（run-all.sh 收集）。
func writeEvidence(dir, name string, data []byte) {
	if dir == "" {
		return
	}
	must(os.MkdirAll(dir, 0o755), "创建证据目录")
	must(os.WriteFile(filepath.Join(dir, name), data, 0o644), "写证据 "+name)
}

func main() {
	role := flag.String("role", "", "进程角色（对端只支持 client）")
	transport := flag.String("transport", "", "传输种类（对端只支持 uds）")
	sockPath := flag.String("path", "", "UDS 路径")
	caseID := flag.String("case", "", "case id")
	evidence := flag.String("evidence", "", "证据目录（可选）")
	flag.Parse()

	require(*role == "client", "Go 对端只支持 --role client（demo 是 server）")
	require(*transport == "uds", "Go 对端只支持 --transport uds")
	require(*sockPath != "", "缺少 --path <sock>")

	var request []byte
	var verify func([]byte)
	switch *caseID {
	case "json-null":
		request = jsonRequest()
		verify = verifyJSON
	case "mp-mapname":
		request = mpMapNameRequest()
		verify = verifyMPMapName
	case "mp-array":
		request = mpArrayRequest()
		verify = verifyMPArray
	case "mp-enum-h":
		request = encodeBatchH()
		verify = verifyMPEnumH
	default:
		failf("未知 case %q", *caseID)
	}

	response := exchange(*sockPath, request)
	verify(response)
	writeEvidence(*evidence, "go-request.bin", request)
	writeEvidence(*evidence, "go-response.bin", response)
	fmt.Printf("OK peer=go case=%s transport=uds request_bytes=%d response_bytes=%d "+
		"semantic=ok expected_byte_equal=false\n", *caseID, len(request), len(response))
}
GO_MAIN

echo "已生成 Go 对端源码 / generated: $OUT/go"

if [[ "$NO_BUILD" -eq 1 ]]; then
    echo "跳过构建（--no-build）/ build skipped"
    exit 0
fi

if ! command -v go >/dev/null 2>&1; then
    echo "未找到 go 工具链 / go toolchain not found" >&2
    exit 3
fi

echo "==> 构建 Go 对端（GOFLAGS=-mod=mod，GOMODCACHE 用默认值）"
(
    cd "$OUT/go"
    GOFLAGS="${GOFLAGS:--mod=mod}" go build -o peer_go .
)
echo "已构建 / built: $OUT/go/peer_go"
