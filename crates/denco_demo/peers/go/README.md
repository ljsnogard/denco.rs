# Go peer

denco demo 的 Go 对端：标准库 `encoding/json` + `github.com/vmihailenco/msgpack/v5`。

本目录是**入库的独立工程**，不依赖 `scripts/gen-peers.sh`、不依赖
`denco/.tmp/interop-lab`，可直接用 Go 工具链构建。

## 依赖

- Go 1.24+
- `github.com/vmihailenco/msgpack/v5 v5.4.1`（`go.mod` / `go.sum` 已锁定；首次构建
  需要模块可下载，或模块缓存中已有该版本）

## 构建

```bash
cd crates/denco_demo/peers/go
go build -o peer_go .
```

`scripts/build-peers.sh go` 是同一命令的编排版本，产物写到
`denco/.tmp/demo-peers/bin/peer_go`（`GOCACHE` 默认指到 `denco/.tmp/go-cache`，
避免只读 `$HOME` 下 trim cache 失败）。

## 运行

demo 侧先 `bind`/`accept`（`run-all.sh` 会自动启动），本进程作为 client：

```bash
./peer_go --role client --transport uds \
  --path /tmp/denco-demo.sock \
  --case json-null \
  --evidence /tmp/denco-demo-evidence
```

或由仓库根目录一键跑：

```bash
crates/denco_demo/scripts/run-all.sh --peers go
```

## 四个 case

| case | 编码方式 | 判据 |
| --- | --- | --- |
| `json-null` | `encoding/json` 编码 `Record`，`note` 用 `*string`（`nil → null`） | SEMANTIC |
| `mp-mapname` | `msgpack.Marshal(record)`：默认 struct→str-key map | SEMANTIC |
| `mp-array` | `UseArrayEncodedStructs(true)`：按位置数组，嵌套 `Meta` 也是数组 | SEMANTIC |
| `mp-enum-h` | 手写 H 分派：unit → 裸 variant 名；payload → 单 entry map | SEMANTIC |

响应由对应库解码后逐字段与 canonical 语义比较；成功打印
`OK peer=go case=... transport=uds request_bytes=... response_bytes=... semantic=ok`，
失败打印 `FAIL peer_go: ...` 并退出 1。

## 整数策略（实测）

- **字段一律用 `uint64`**：denco 的 MP `u64` 解码只接受无符号 tag
  （positive fixint / uint8/16/32/64）；若字段用 `int64`，vmihailenco 会写
  `int64` tag `0xd3`，反向（对端 → denco）报 `InvalidTag`。见
  [`docs/MATRIX.md`](../../docs/MATRIX.md) §4 #6。
- 本库对 `uint64` 字段写**定宽** `0xcf`（8 字节），与 denco 的最小编码字节不同：
  `mp-mapname` 117 B → denco 101 B，`mp-array` 69 B → 53 B；因此只承诺 SEMANTIC。
- `mp-enum-h` 手写编码用 `UseCompactInts(true)`，实测 42/7/1/2 写 positive fixint
  （与 denco 相同字节），但仍只承诺 SEMANTIC（不把库策略的偶然一致写成契约）。
- JSON 只承诺语义：字段顺序、空白、转义、浮点文本都不保证字节一致。
