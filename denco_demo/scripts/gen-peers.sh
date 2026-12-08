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

# Go 默认把构建缓存放 `$HOME/.cache/go-build`；沙箱/CI 的 HOME 可能只读，导致
# `go build` 因 trim cache 失败。把 GOCACHE 指到仓库 .tmp（用户显式设置时尊重）。
GOCACHE="${GOCACHE:-$REPO/.tmp/go-cache}"
export GOCACHE
mkdir -p "$GOCACHE"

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

# == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
# C++ 对端工程（nlohmann/json + msgpack-cxx）
# == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
mkdir -p "$OUT/cpp"

cat >"$OUT/cpp/main.cpp" <<'CPP_PEER_MAIN'
// denco demo 的 C++ 对端（UDS，每连接一条消息）。
//
// 能力：
//   - JSON：`nlohmann/json`（object、显式 null）；
//   - MP struct MapName：`msgpack-cxx` 的 `MSGPACK_DEFINE_MAP`（str key map）；
//   - MP struct Array：`MSGPACK_DEFINE`（按位置数组；嵌套 struct 也是数组）；
//   - MP enum H：手写 H 分派（unit → 裸 variant 名；payload → 单 entry map）。
//
// 与 Rust 对端共用同一套 CLI 约定：
//   peer_cpp --role client --transport uds --path <sock> --case <id> [--evidence <dir>]
//
// 协议：先写自己的编码，再 shutdown(SHUT_WR)，读到 EOF 得到 demo 的编码，最后逐字段
// 校验语义并落证据文件（`cpp-request.bin` / `cpp-response.bin`）。
//
// C++ peer of the denco demo: JSON via nlohmann/json, MP struct via msgpack-cxx
// (`MSGPACK_DEFINE_MAP` / `MSGPACK_DEFINE`) and a hand-written H enum dispatch.

#include <arpa/inet.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

#include <cerrno>
#include <cstdint>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

#include <msgpack.hpp>
#include <nlohmann/json.hpp>

namespace {

using json = nlohmann::json;

constexpr int TIMEOUT_SECONDS_ = 5;

[[noreturn]] void fail_(const std::string& message) {
    throw std::runtime_error(message);
}

void require_(bool condition, const std::string& message) {
    if (!condition) {
        fail_(message);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// canonical 模型（MapName 与 Array 两种布局各一个平行 struct）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct MetaArray {
    std::string lang;
    std::uint64_t weight = 0;
    MSGPACK_DEFINE(lang, weight)
};

struct RecordArray {
    std::uint64_t id = 0;
    std::string name;
    bool active = false;
    double score = 0.0;
    std::vector<std::string> tags;
    MetaArray meta;
    std::optional<std::string> note;
    MSGPACK_DEFINE(id, name, active, score, tags, meta, note)
};

struct MetaMap {
    std::string lang;
    std::uint64_t weight = 0;
    MSGPACK_DEFINE_MAP(lang, weight)
};

struct RecordMap {
    std::uint64_t id = 0;
    std::string name;
    bool active = false;
    double score = 0.0;
    std::vector<std::string> tags;
    MetaMap meta;
    std::optional<std::string> note;
    MSGPACK_DEFINE_MAP(id, name, active, score, tags, meta, note)
};

RecordArray record_array_sample_() {
    RecordArray record;
    record.id = 42u;
    record.name = "denco 互操作";
    record.active = true;
    record.score = 3.5;
    record.tags = {"rust", "json", "msgpack"};
    record.meta.lang = "zh";
    record.meta.weight = 7u;
    record.note = std::nullopt;
    return record;
}

RecordMap record_map_sample_() {
    RecordMap record;
    record.id = 42u;
    record.name = "denco 互操作";
    record.active = true;
    record.score = 3.5;
    record.tags = {"rust", "json", "msgpack"};
    record.meta.lang = "zh";
    record.meta.weight = 7u;
    record.note = std::nullopt;
    return record;
}

template <typename TyMeta>
void check_meta_(const TyMeta& meta, const std::string& source) {
    require_(meta.lang == "zh", source + "：meta.lang 不匹配");
    require_(meta.weight == 7u, source + "：meta.weight 不匹配");
}

template <typename TyRecord>
void check_record_(const TyRecord& record, const std::string& source) {
    require_(record.id == 42u, source + "：id 不匹配");
    require_(record.name == "denco 互操作", source + "：name 不匹配");
    require_(record.active, source + "：active 不匹配");
    require_(record.score == 3.5, source + "：score 不匹配");
    require_(record.tags.size() == 3 && record.tags[0] == "rust" &&
                  record.tags[1] == "json" && record.tags[2] == "msgpack",
              source + "：tags 不匹配");
    check_meta_(record.meta, source);
    require_(!record.note.has_value(), source + "：note 应为 null/nil");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// MP enum H（手写分派）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct Kind {
    enum class Tag { Unit, Num, Pair, Named } tag = Tag::Unit;
    std::uint64_t num = 0;
    std::uint64_t pair_a = 0;
    bool pair_b = false;
    std::uint64_t named_id = 0;
    std::vector<std::uint64_t> named_tags;
};

std::string_view kind_name_(Kind::Tag tag) {
    switch (tag) {
        case Kind::Tag::Unit:
            return "Unit";
        case Kind::Tag::Num:
            return "Num";
        case Kind::Tag::Pair:
            return "Pair";
        case Kind::Tag::Named:
            return "Named";
    }
    fail_("未知 Kind tag");
}

std::vector<Kind> batch_sample_() {
    return {
        Kind{Kind::Tag::Unit, 0u, 0u, false, 0u, {}},
        Kind{Kind::Tag::Num, 7u, 0u, false, 0u, {}},
        Kind{Kind::Tag::Pair, 0u, 1u, true, 0u, {}},
        Kind{Kind::Tag::Named, 0u, 0u, false, 7u, {1u, 2u}},
    };
}

void pack_payload_(msgpack::packer<msgpack::sbuffer>& packer, const Kind& kind) {
    switch (kind.tag) {
        case Kind::Tag::Unit:
            packer.pack_nil();
            break;
        case Kind::Tag::Num:
            packer.pack_uint64(kind.num);
            break;
        case Kind::Tag::Pair:
            packer.pack_array(2);
            packer.pack_uint64(kind.pair_a);
            packer.pack(kind.pair_b);
            break;
        case Kind::Tag::Named:
            packer.pack_map(2);
            packer.pack_str(2);
            packer.pack_str_body("id", 2);
            packer.pack_uint64(kind.named_id);
            packer.pack_str(4);
            packer.pack_str_body("tags", 4);
            packer.pack_array(static_cast<std::uint32_t>(kind.named_tags.size()));
            for (const std::uint64_t tag : kind.named_tags) {
                packer.pack_uint64(tag);
            }
            break;
    }
}

void pack_batch_h_(msgpack::sbuffer& out, const std::vector<Kind>& kinds) {
    msgpack::packer<msgpack::sbuffer> packer(out);
    packer.pack_map(2);
    packer.pack_str(2);
    packer.pack_str_body("id", 2);
    packer.pack_uint64(42u);
    packer.pack_str(5);
    packer.pack_str_body("kinds", 5);
    packer.pack_array(static_cast<std::uint32_t>(kinds.size()));
    for (const Kind& kind : kinds) {
        if (kind.tag == Kind::Tag::Unit) {
            packer.pack_str(4);
            packer.pack_str_body("Unit", 4);
            continue;
        }
        packer.pack_map(1);
        const std::string_view name = kind_name_(kind.tag);
        packer.pack_str(static_cast<std::uint32_t>(name.size()));
        packer.pack_str_body(name.data(), name.size());
        pack_payload_(packer, kind);
    }
}

const msgpack::object* find_map_value_(const msgpack::object& object,
                                       std::string_view key) {
    require_(object.type == msgpack::type::MAP, "期望 MessagePack map");
    for (std::uint32_t index = 0; index < object.via.map.size; ++index) {
        const msgpack::object_kv& entry = object.via.map.ptr[index];
        if (entry.key.type != msgpack::type::STR) {
            continue;
        }
        const std::string_view entry_key(entry.key.via.str.ptr,
                                         entry.key.via.str.size);
        if (entry_key == key) {
            return &entry.val;
        }
    }
    return nullptr;
}

std::string as_str_(const msgpack::object& object, const std::string& source) {
    require_(object.type == msgpack::type::STR, source + "：期望 str");
    return std::string(object.via.str.ptr, object.via.str.size);
}

std::uint64_t as_u64_(const msgpack::object& object, const std::string& source) {
    std::uint64_t value = 0;
    try {
        object.convert(value);
    } catch (const std::exception&) {
        fail_(source + "：期望整数");
    }
    return value;
}

Kind decode_payload_(std::string_view name, const msgpack::object& payload) {
    Kind kind;
    if (name == "Num") {
        kind.tag = Kind::Tag::Num;
        kind.num = as_u64_(payload, "H Num payload");
        return kind;
    }
    if (name == "Pair") {
        require_(payload.type == msgpack::type::ARRAY &&
                     payload.via.array.size == 2,
                 "H：Pair payload 应为 2 元素 array");
        kind.tag = Kind::Tag::Pair;
        kind.pair_a = as_u64_(payload.via.array.ptr[0], "H Pair.0");
        require_(payload.via.array.ptr[1].type == msgpack::type::BOOLEAN,
                 "H：Pair.1 应为 bool");
        kind.pair_b = payload.via.array.ptr[1].via.boolean;
        return kind;
    }
    if (name == "Named") {
        const msgpack::object* id = find_map_value_(payload, "id");
        const msgpack::object* tags = find_map_value_(payload, "tags");
        require_(id != nullptr && tags != nullptr, "H：Named 缺少 id/tags");
        require_(tags->type == msgpack::type::ARRAY,
                 "H：Named.tags 应为 array");
        kind.tag = Kind::Tag::Named;
        kind.named_id = as_u64_(*id, "H Named.id");
        for (std::uint32_t index = 0; index < tags->via.array.size; ++index) {
            kind.named_tags.push_back(
                as_u64_(tags->via.array.ptr[index], "H Named.tags[]"));
        }
        return kind;
    }
    fail_("H：未知 variant 名 " + std::string(name));
}

Kind decode_kind_h_(const msgpack::object& object) {
    if (object.type == msgpack::type::STR) {
        require_(as_str_(object, "H unit") == "Unit",
                 "H：裸标识只允许 unit variant");
        return Kind{};
    }
    require_(object.type == msgpack::type::MAP && object.via.map.size == 1,
             "H：payload variant 应为单 entry map");
    const msgpack::object_kv& entry = object.via.map.ptr[0];
    const std::string name = as_str_(entry.key, "H variant 名");
    return decode_payload_(name, entry.val);
}

std::vector<Kind> decode_batch_h_(const msgpack::object& object) {
    const msgpack::object* id = find_map_value_(object, "id");
    const msgpack::object* kinds = find_map_value_(object, "kinds");
    require_(id != nullptr && kinds != nullptr, "H：Batch 缺少 id/kinds");
    require_(as_u64_(*id, "H Batch.id") == 42u, "H：Batch.id 不匹配");
    require_(kinds->type == msgpack::type::ARRAY, "H：kinds 应为 array");
    std::vector<Kind> out;
    for (std::uint32_t index = 0; index < kinds->via.array.size; ++index) {
        out.push_back(decode_kind_h_(kinds->via.array.ptr[index]));
    }
    return out;
}

void check_batch_(const std::vector<Kind>& kinds, const std::string& source) {
    require_(kinds.size() == 4, source + "：kinds 长度应为 4");
    require_(kinds[0].tag == Kind::Tag::Unit, source + "：kinds[0] 应为 Unit");
    require_(kinds[1].tag == Kind::Tag::Num && kinds[1].num == 7u,
             source + "：kinds[1] 应为 Num(7)");
    require_(kinds[2].tag == Kind::Tag::Pair && kinds[2].pair_a == 1u &&
                 kinds[2].pair_b,
             source + "：kinds[2] 应为 Pair(1,true)");
    require_(kinds[3].tag == Kind::Tag::Named && kinds[3].named_id == 7u &&
                 kinds[3].named_tags == std::vector<std::uint64_t>{1u, 2u},
             source + "：kinds[3] 应为 Named{7,[1,2]}");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 传输（UDS）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

int connect_uds_(const std::string& path) {
    const int fd = ::socket(AF_UNIX, SOCK_STREAM, 0);
    require_(fd >= 0, "创建 UDS socket 失败");
    sockaddr_un address{};
    address.sun_family = AF_UNIX;
    require_(path.size() < sizeof(address.sun_path), "UDS 路径过长");
    std::memcpy(address.sun_path, path.c_str(), path.size());
    if (::connect(fd, reinterpret_cast<sockaddr*>(&address), sizeof(address)) !=
        0) {
        ::close(fd);
        fail_("连接 UDS 失败：" + path);
    }
    timeval timeout{};
    timeout.tv_sec = TIMEOUT_SECONDS_;
    ::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout));
    ::setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout));
    return fd;
}

void write_all_(int fd, const std::string& bytes) {
    std::size_t offset = 0;
    while (offset < bytes.size()) {
        const ssize_t written =
            ::send(fd, bytes.data() + offset, bytes.size() - offset, MSG_NOSIGNAL);
        if (written > 0) {
            offset += static_cast<std::size_t>(written);
            continue;
        }
        if (written < 0 && errno == EINTR) {
            continue;
        }
        fail_("写请求失败");
    }
}

std::string read_all_(int fd) {
    std::string out;
    std::vector<char> chunk(4096);
    while (true) {
        const ssize_t count = ::read(fd, chunk.data(), chunk.size());
        if (count > 0) {
            out.append(chunk.data(), static_cast<std::size_t>(count));
            continue;
        }
        if (count == 0) {
            return out;
        }
        if (errno == EINTR) {
            continue;
        }
        fail_("读响应失败");
    }
}

std::string exchange_(const std::string& path, const std::string& request) {
    const int fd = connect_uds_(path);
    write_all_(fd, request);
    require_(::shutdown(fd, SHUT_WR) == 0, "关闭写半部失败");
    std::string response = read_all_(fd);
    ::close(fd);
    return response;
}

void write_evidence_(const std::string& dir, const std::string& name,
                     const std::string& bytes) {
    if (dir.empty()) {
        return;
    }
    std::filesystem::create_directories(dir);
    std::ofstream output(dir + "/" + name, std::ios::binary);
    require_(output.good(), "打开证据文件失败");
    output.write(bytes.data(), static_cast<std::streamsize>(bytes.size()));
    require_(output.good(), "写证据文件失败");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 请求编码 / 响应校验（按 case）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

std::string json_request_() {
    json document;
    document["id"] = 42u;
    document["name"] = "denco 互操作";
    document["active"] = true;
    document["score"] = 3.5;
    document["tags"] = json::array({"rust", "json", "msgpack"});
    document["meta"] = json{{"lang", "zh"}, {"weight", 7u}};
    document["note"] = nullptr;
    return document.dump();
}

void verify_json_(const std::string& response) {
    json document;
    try {
        document = json::parse(response);
    } catch (const std::exception& error) {
        fail_(std::string("JSON 解析 denco 响应失败：") + error.what());
    }
    require_(document.at("id").get<std::uint64_t>() == 42u, "JSON：id 不匹配");
    require_(document.at("name").get<std::string>() == "denco 互操作",
             "JSON：name 不匹配");
    require_(document.at("active").get<bool>(), "JSON：active 不匹配");
    require_(document.at("score").get<double>() == 3.5, "JSON：score 不匹配");
    const auto tags = document.at("tags").get<std::vector<std::string>>();
    require_(tags == std::vector<std::string>{"rust", "json", "msgpack"},
             "JSON：tags 不匹配");
    require_(document.at("meta").at("lang").get<std::string>() == "zh",
             "JSON：meta.lang 不匹配");
    require_(document.at("meta").at("weight").get<std::uint64_t>() == 7u,
             "JSON：meta.weight 不匹配");
    require_(document.at("note").is_null(), "JSON：note 应为 null");
}

std::string mp_mapname_request_() {
    msgpack::sbuffer buffer;
    msgpack::pack(buffer, record_map_sample_());
    return std::string(buffer.data(), buffer.size());
}

void verify_mp_mapname_(const std::string& response) {
    msgpack::object_handle handle;
    try {
        handle = msgpack::unpack(response.data(), response.size());
    } catch (const std::exception& error) {
        fail_(std::string("MP MapName 解析 denco 响应失败：") + error.what());
    }
    RecordMap record;
    handle.get().convert(record);
    check_record_(record, "MP MapName 响应");
}

std::string mp_array_request_() {
    msgpack::sbuffer buffer;
    msgpack::pack(buffer, record_array_sample_());
    return std::string(buffer.data(), buffer.size());
}

void verify_mp_array_(const std::string& response) {
    msgpack::object_handle handle;
    try {
        handle = msgpack::unpack(response.data(), response.size());
    } catch (const std::exception& error) {
        fail_(std::string("MP Array 解析 denco 响应失败：") + error.what());
    }
    RecordArray record;
    handle.get().convert(record);
    check_record_(record, "MP Array 响应");
}

std::string mp_enum_h_request_() {
    msgpack::sbuffer buffer;
    pack_batch_h_(buffer, batch_sample_());
    return std::string(buffer.data(), buffer.size());
}

void verify_mp_enum_h_(const std::string& response) {
    msgpack::object_handle handle;
    try {
        handle = msgpack::unpack(response.data(), response.size());
    } catch (const std::exception& error) {
        fail_(std::string("MP enum H 解析 denco 响应失败：") + error.what());
    }
    check_batch_(decode_batch_h_(handle.get()), "MP enum H 响应");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// main
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct Args {
    std::string role;
    std::string transport;
    std::string path;
    std::string case_id;
    std::string evidence;
};

Args parse_args_(int argc, char** argv) {
    Args args;
    for (int index = 1; index < argc; ++index) {
        const std::string_view flag = argv[index];
        auto take_value = [&](std::string& target) {
            require_(index + 1 < argc, std::string("缺少取值：") + flag.data());
            target = argv[++index];
        };
        if (flag == "--role") {
            take_value(args.role);
        } else if (flag == "--transport") {
            take_value(args.transport);
        } else if (flag == "--path") {
            take_value(args.path);
        } else if (flag == "--case") {
            take_value(args.case_id);
        } else if (flag == "--evidence") {
            take_value(args.evidence);
        } else {
            fail_("未知参数：" + std::string(flag));
        }
    }
    return args;
}

}  // namespace

int main(int argc, char** argv) {
    try {
        const Args args = parse_args_(argc, argv);
        require_(args.role == "client",
                 "C++ 对端只支持 --role client（demo 是 server）");
        require_(args.transport == "uds", "C++ 对端只支持 --transport uds");
        require_(!args.path.empty(), "缺少 --path <sock>");

        std::string request;
        std::string case_id = args.case_id;
        if (case_id == "json-null") {
            request = json_request_();
        } else if (case_id == "mp-mapname") {
            request = mp_mapname_request_();
        } else if (case_id == "mp-array") {
            request = mp_array_request_();
        } else if (case_id == "mp-enum-h") {
            request = mp_enum_h_request_();
        } else {
            fail_("未知 case：" + case_id);
        }

        const std::string response = exchange_(args.path, request);
        if (case_id == "json-null") {
            verify_json_(response);
        } else if (case_id == "mp-mapname") {
            verify_mp_mapname_(response);
        } else if (case_id == "mp-array") {
            verify_mp_array_(response);
        } else {
            verify_mp_enum_h_(response);
        }

        write_evidence_(args.evidence, "cpp-request.bin", request);
        write_evidence_(args.evidence, "cpp-response.bin", response);
        std::cout << "OK peer=cpp case=" << case_id
                  << " transport=uds request_bytes=" << request.size()
                  << " response_bytes=" << response.size()
                  << " semantic=ok expected_byte_equal=false" << std::endl;
        return 0;
    } catch (const std::exception& error) {
        std::cerr << "FAIL peer_cpp: " << error.what() << std::endl;
        return 1;
    }
}
CPP_PEER_MAIN

echo "已生成 C++ 对端源码 / generated: $OUT/cpp/main.cpp"

# == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
# TS/Node 对端（@msgpack/msgpack 复用 .tmp/interop-lab/ts/node_modules）
# == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
mkdir -p "$OUT/ts"

cat >"$OUT/ts/peer_ts.mjs" <<'TS_PEER_MAIN'
#!/usr/bin/env node
// denco demo 的 TypeScript/Node 对端（UDS，每连接一条消息）。
//
// 能力：
//   - JSON：原生 `JSON.stringify` / `JSON.parse`（object、显式 null）；
//   - MP struct MapName：`@msgpack/msgpack` 的 object → map 默认表示；
//   - MP struct Array：手写位置数组（`[id, name, active, score, tags, [lang,
//     weight], null]`，嵌套 struct 也是数组）；
//   - MP enum H：手写 H 形状（unit → 裸 variant 名；payload → 单 entry map）。
//
// 与 Rust 对端共用同一套 CLI 约定：
//   node peer_ts.mjs --role client --transport uds --path <sock> --case <id>
//                    [--evidence <dir>]
//
// 依赖：`@msgpack/msgpack` 通过 gen-peers.sh 符号链接到
// `.tmp/interop-lab/ts/node_modules`（生成物不入库）。
//
// TypeScript/Node peer of the denco demo: native JSON, `@msgpack/msgpack` for MP,
// hand-written Array and H enum representations.

import { mkdir, writeFile } from 'node:fs/promises';
import net from 'node:net';

import { decode, encode } from '@msgpack/msgpack';

const TIMEOUT_MS = 5000;

function fail(message) {
    process.stderr.write(`FAIL peer_ts: ${message}\n`);
    process.exit(1);
}

function require_(condition, message) {
    if (!condition) {
        fail(message);
    }
}

function parseArgs(argv) {
    const args = { role: '', transport: '', path: '', caseId: '', evidence: '' };
    for (let index = 0; index < argv.length; index += 1) {
        const flag = argv[index];
        const take = () => {
            require_(index + 1 < argv.length, `缺少取值：${flag}`);
            index += 1;
            return argv[index];
        };
        switch (flag) {
            case '--role':
                args.role = take();
                break;
            case '--transport':
                args.transport = take();
                break;
            case '--path':
                args.path = take();
                break;
            case '--case':
                args.caseId = take();
                break;
            case '--evidence':
                args.evidence = take();
                break;
            default:
                fail(`未知参数：${flag}`);
        }
    }
    return args;
}

function recordSample() {
    return {
        id: 42,
        name: 'denco 互操作',
        active: true,
        score: 3.5,
        tags: ['rust', 'json', 'msgpack'],
        meta: { lang: 'zh', weight: 7 },
        note: null,
    };
}

function checkRecord(record, source) {
    require_(record !== null && typeof record === 'object', `${source}：应为 object`);
    require_(record.id === 42, `${source}：id 不匹配`);
    require_(record.name === 'denco 互操作', `${source}：name 不匹配`);
    require_(record.active === true, `${source}：active 不匹配`);
    require_(record.score === 3.5, `${source}：score 不匹配`);
    require_(
        Array.isArray(record.tags) &&
            record.tags.length === 3 &&
            record.tags[0] === 'rust' &&
            record.tags[1] === 'json' &&
            record.tags[2] === 'msgpack',
        `${source}：tags 不匹配`,
    );
    require_(
        record.meta !== null &&
            typeof record.meta === 'object' &&
            record.meta.lang === 'zh' &&
            record.meta.weight === 7,
        `${source}：meta 不匹配`,
    );
    require_(record.note === null, `${source}：note 应为 null/nil`);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 请求编码 / 响应校验（按 case）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

function buildRequest(caseId) {
    switch (caseId) {
        case 'json-null':
            return Buffer.from(JSON.stringify(recordSample()), 'utf8');
        case 'mp-mapname':
            // @msgpack/msgpack 默认把 object 编码成 map（str key）。
            return Buffer.from(encode(recordSample()));
        case 'mp-array':
            // denco MP Array：按位置数组；嵌套 struct 也是数组。
            return Buffer.from(
                encode([
                    42,
                    'denco 互操作',
                    true,
                    3.5,
                    ['rust', 'json', 'msgpack'],
                    ['zh', 7],
                    null,
                ]),
            );
        case 'mp-enum-h':
            // denco H：unit 裸名；payload 单 entry map。
            return Buffer.from(
                encode({
                    id: 42,
                    kinds: [
                        'Unit',
                        { Num: 7 },
                        { Pair: [1, true] },
                        { Named: { id: 7, tags: [1, 2] } },
                    ],
                }),
            );
        default:
            fail(`未知 case：${caseId}`);
    }
}

function verifyResponse(caseId, response) {
    switch (caseId) {
        case 'json-null': {
            let parsed;
            try {
                parsed = JSON.parse(response.toString('utf8'));
            } catch (error) {
                fail(`JSON 解析 denco 响应失败：${error.message}`);
            }
            checkRecord(parsed, 'JSON 响应');
            return;
        }
        case 'mp-mapname': {
            let parsed;
            try {
                parsed = decode(response);
            } catch (error) {
                fail(`MP MapName 解码 denco 响应失败：${error.message}`);
            }
            checkRecord(parsed, 'MP MapName 响应');
            return;
        }
        case 'mp-array': {
            let parsed;
            try {
                parsed = decode(response);
            } catch (error) {
                fail(`MP Array 解码 denco 响应失败：${error.message}`);
            }
            require_(Array.isArray(parsed), 'MP Array：响应应为数组');
            require_(parsed.length === 7, 'MP Array：响应应为 7 元素数组');
            require_(parsed[0] === 42, 'MP Array：id 不匹配');
            require_(parsed[1] === 'denco 互操作', 'MP Array：name 不匹配');
            require_(parsed[2] === true, 'MP Array：active 不匹配');
            require_(parsed[3] === 3.5, 'MP Array：score 不匹配');
            require_(
                Array.isArray(parsed[4]) &&
                    parsed[4].length === 3 &&
                    parsed[4][0] === 'rust' &&
                    parsed[4][1] === 'json' &&
                    parsed[4][2] === 'msgpack',
                'MP Array：tags 不匹配',
            );
            require_(
                Array.isArray(parsed[5]) &&
                    parsed[5].length === 2 &&
                    parsed[5][0] === 'zh' &&
                    parsed[5][1] === 7,
                'MP Array：meta 不匹配',
            );
            require_(parsed[6] === null, 'MP Array：note 应为 nil');
            return;
        }
        case 'mp-enum-h': {
            let parsed;
            try {
                parsed = decode(response);
            } catch (error) {
                fail(`MP enum H 解码 denco 响应失败：${error.message}`);
            }
            checkH(parsed);
            return;
        }
        default:
            fail(`未知 case：${caseId}`);
    }
}

function checkPayload(name, payload) {
    switch (name) {
        case 'Num':
            require_(payload === 7, 'H：Num payload 应为 7');
            return;
        case 'Pair':
            require_(
                Array.isArray(payload) &&
                    payload.length === 2 &&
                    payload[0] === 1 &&
                    payload[1] === true,
                'H：Pair payload 不匹配',
            );
            return;
        case 'Named':
            require_(
                payload !== null &&
                    typeof payload === 'object' &&
                    payload.id === 7 &&
                    Array.isArray(payload.tags) &&
                    payload.tags.length === 2 &&
                    payload.tags[0] === 1 &&
                    payload.tags[1] === 2,
                'H：Named payload 不匹配',
            );
            return;
        default:
            fail(`H：未知 variant 名 ${name}`);
    }
}

function checkH(batch) {
    require_(
        batch !== null && typeof batch === 'object',
        'H：Batch 应为 object（map）',
    );
    require_(batch.id === 42, 'H：Batch.id 不匹配');
    require_(Array.isArray(batch.kinds), 'H：kinds 应为数组');
    require_(batch.kinds.length === 4, 'H：kinds 长度应为 4');
    const [unit, num, pair, named] = batch.kinds;
    require_(unit === 'Unit', 'H：kinds[0] 应为裸名 Unit');
    require_(
        num !== null && typeof num === 'object' && Object.keys(num).length === 1,
        'H：kinds[1] 应为单 entry map',
    );
    checkPayload('Num', num.Num);
    require_(
        pair !== null && typeof pair === 'object' && Object.keys(pair).length === 1,
        'H：kinds[2] 应为单 entry map',
    );
    checkPayload('Pair', pair.Pair);
    require_(
        named !== null &&
            typeof named === 'object' &&
            Object.keys(named).length === 1,
        'H：kinds[3] 应为单 entry map',
    );
    checkPayload('Named', named.Named);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 传输（UDS）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

function exchange(path, request) {
    return new Promise((resolve, reject) => {
        const socket = net.connect(path);
        const chunks = [];
        let settled = false;
        const finish = (callback, value) => {
            if (settled) {
                return;
            }
            settled = true;
            callback(value);
        };
        socket.setTimeout(TIMEOUT_MS);
        socket.on('connect', () => {
            socket.write(request);
            // end() 发送 FIN（关闭写半部），demo 解码完响应后由它关闭连接。
            socket.end();
        });
        socket.on('data', (chunk) => chunks.push(chunk));
        socket.on('end', () => finish(resolve, Buffer.concat(chunks)));
        socket.on('error', (error) => finish(reject, error));
        socket.on('timeout', () =>
            finish(reject, new Error('UDS 读写超时')),
        );
    });
}

async function writeEvidence(dir, name, bytes) {
    if (!dir) {
        return;
    }
    await mkdir(dir, { recursive: true });
    await writeFile(`${dir}/${name}`, bytes);
}

async function main() {
    const args = parseArgs(process.argv.slice(2));
    require_(args.role === 'client', 'TS 对端只支持 --role client（demo 是 server）');
    require_(args.transport === 'uds', 'TS 对端只支持 --transport uds');
    require_(args.path !== '', '缺少 --path <sock>');

    const request = buildRequest(args.caseId);
    const response = await exchange(args.path, request);
    verifyResponse(args.caseId, response);

    await writeEvidence(args.evidence, 'ts-request.bin', request);
    await writeEvidence(args.evidence, 'ts-response.bin', response);
    process.stdout.write(
        `OK peer=ts case=${args.caseId} transport=uds request_bytes=${request.length} ` +
            `response_bytes=${response.length} semantic=ok expected_byte_equal=false\n`,
    );
}

main().catch((error) => fail(error.message));
TS_PEER_MAIN

echo "已生成 TS 对端源码 / generated: $OUT/ts/peer_ts.mjs"

echo "已生成对端源码 / generated: $OUT/{go,cpp,ts}"

if [[ "$NO_BUILD" -eq 1 ]]; then
    echo "跳过构建（--no-build）/ build skipped"
    exit 0
fi

FAILED_PEERS=0

# ---- Go ---------------------------------------------------------------------
if ! command -v go >/dev/null 2>&1; then
    echo "SKIP peer=go（未找到 go 工具链；模块缓存：$GOMODCACHE 默认）"
else
    echo "==> 构建 Go 对端（GOFLAGS=-mod=mod，GOMODCACHE 用默认值）"
    if (
        cd "$OUT/go"
        GOFLAGS="${GOFLAGS:--mod=mod}" go build -o peer_go .
    ); then
        echo "已构建 / built: $OUT/go/peer_go"
    else
        echo "FAIL peer=go（go build 失败）" >&2
        FAILED_PEERS=1
    fi
fi

# ---- C++ --------------------------------------------------------------------
echo "==> 构建 C++ 对端（g++ -std=c++20，nlohmann/json + msgpack-cxx 头文件）"
if ! command -v g++ >/dev/null 2>&1; then
    echo "SKIP peer=cpp（未找到 g++ 工具链）"
elif ! printf '#include <nlohmann/json.hpp>\n#include <msgpack.hpp>\nint main() { return 0; }\n' \
    | g++ -std=c++20 -x c++ - -o /dev/null 2>/dev/null; then
    echo "SKIP peer=cpp（缺少 nlohmann/json 或 msgpack-cxx 头文件）"
else
    if g++ -std=c++20 -O2 -Wall -Wextra -o "$OUT/cpp/peer_cpp" "$OUT/cpp/main.cpp"; then
        echo "已构建 / built: $OUT/cpp/peer_cpp"
    else
        echo "FAIL peer=cpp（g++ 编译失败）" >&2
        FAILED_PEERS=1
    fi
fi

# ---- TypeScript / Node ------------------------------------------------------
echo "==> 准备 TS 对端（Node ESM + @msgpack/msgpack）"
TS_NODE_MODULES="$REPO/.tmp/interop-lab/ts/node_modules"
if ! command -v node >/dev/null 2>&1; then
    echo "SKIP peer=ts（未找到 node 工具链）"
elif [[ ! -d "$TS_NODE_MODULES/@msgpack/msgpack" ]]; then
    echo "SKIP peer=ts（缺少 $TS_NODE_MODULES/@msgpack/msgpack；先跑过 interop-lab/ts 的 npm install）"
else
    # ESM 的 import 解析从脚本所在目录向上找 node_modules，这里符号链接复用
    # interop-lab 已安装的依赖（不复制、不改动 interop-lab）。
    ln -sfn "$TS_NODE_MODULES" "$OUT/ts/node_modules"
    if node --check "$OUT/ts/peer_ts.mjs"; then
        echo "已就绪 / ready: $OUT/ts/peer_ts.mjs（node_modules → interop-lab）"
    else
        echo "FAIL peer=ts（peer_ts.mjs 语法检查失败）" >&2
        FAILED_PEERS=1
    fi
fi

exit "$FAILED_PEERS"
