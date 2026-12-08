# denco_demo 多语言 peer 工程

本目录是 denco demo 的**入库多语言对端源码**。每个子目录是一个独立工程，必须能用
该语言自己的工具链构建/运行，不依赖 `scripts/gen-peers.sh` 的 heredoc，也不依赖
`denco/.tmp/interop-lab`。

## 约定

- 所有 peer 实现相同的 CLI / UDS 协议（见 `../docs/PEER_PROTOCOL.md`）：
  `--role client --transport uds --path <sock> --case <id> --evidence <dir>`；
- 请求/响应原始字节写 `<peer>-request.bin` / `<peer>-response.bin`；
- 成功打印一行 `OK peer=<id> case=... transport=uds request_bytes=... response_bytes=... semantic=ok`；
- 失败打印 `FAIL peer=<id>: ...` 并以非 0 退出；
- 构建清单与运行命令写在各自 README；`scripts/build-peers.sh` 只做编排。

## 状态

| 语言 | 目录 | 状态 |
| --- | --- | --- |
| Python | `python/` | P2 已接入：stdlib `json` + `msgpack` |
| Go | `go/` | 待从 `gen-peers.sh` 迁入 |
| C++ | `cpp/` | 待从 `gen-peers.sh` 迁入 |
| C# | `csharp/` | 待从 `.tmp/interop-lab` 迁入为协议 peer |
| Java | `java/` | 待从 `.tmp/interop-lab` 迁入为协议 peer |
| TypeScript | `typescript/` | 待从 `gen-peers.sh` 迁入 |

## canonical 语义值

与 `../src/model.rs` / `../fixtures/canonical.json` 一致：

```text
Record { id:42, name:"denco 互操作", active:true, score:3.5,
         tags:["rust","json","msgpack"], meta:{lang:"zh",weight:7}, note:null }
Batch  { id:42, kinds:["Unit", {"Num":7}, {"Pair":[1,true]},
                       {"Named":{"id":7,"tags":[1,2]}}] }
```

所有 peer 不演示 bytes/时间/128 位整数/NaN；这些边界见 `../docs/MATRIX.md`。
