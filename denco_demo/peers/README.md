# denco_demo 多语言 peer 工程

本目录是 denco demo 的**入库多语言对端源码**。每个子目录是一个独立工程，必须能用
该语言自己的工具链构建/运行；P6 起不再有源码 heredoc 生成器（旧 `gen-peers.sh`
已删除），也不依赖 `denco/.tmp/interop-lab`。

## 约定

- 所有 peer 实现相同的 CLI / UDS 协议（见 `../docs/PEER_PROTOCOL.md`）：
  `--role client --transport uds --path <sock> --case <id> --evidence <dir>`；
- 请求/响应原始字节写 `<peer>-request.bin` / `<peer>-response.bin`；
- 成功打印一行 `OK peer=<id> case=... transport=uds request_bytes=... response_bytes=... semantic=ok`；
- 失败打印 `FAIL peer=<id>: ...` 并以非 0 退出；
- 构建清单与运行命令写在各自 README；`scripts/build-peers.sh` 只做编排。

## 状态（P6 完成：七个语言全部入库）

| 语言 | 目录 | 库 | 构建方式 |
| --- | --- | --- | --- |
| Rust | `../src/bin/` | `serde_json` / `rmp-serde` | crate bin（`cargo build --features driver`） |
| Go | `go/` | `encoding/json` + `vmihailenco/msgpack v5` | `go build` |
| C++ | `cpp/` | `nlohmann/json` + `msgpack-cxx` | CMake 或 `g++` |
| C# | `csharp/` | `System.Text.Json` + `MessagePack-CSharp` | `dotnet build` |
| Java | `java/` | Jackson databind + `msgpack-core` | `mvn package` |
| TypeScript | `typescript/` | Node 原生 `JSON` + `@msgpack/msgpack` | `npm ci && npm run build` |
| Python | `python/` | stdlib `json` + `msgpack` | venv / 系统 `python3` |

七个语言各 4 case，四种驱动 × 4 case × 7 peer 全量实测：
**PASS=118 FAIL=0 SKIP=1**（唯一 SKIP 是 sync 驱动无取消令牌的按设计项），
证据 `denco/.tmp/demo-results/20261208-220433-1824321/`。判据与边界见
[`../docs/MATRIX.md`](../docs/MATRIX.md)；构建编排见
[`../scripts/build-peers.sh`](../scripts/build-peers.sh)（只编排，命令与各 README 一致）。

## canonical 语义值

与 `../src/model.rs` / `../fixtures/canonical.json` 一致：

```text
Record { id:42, name:"denco 互操作", active:true, score:3.5,
         tags:["rust","json","msgpack"], meta:{lang:"zh",weight:7}, note:null }
Batch  { id:42, kinds:["Unit", {"Num":7}, {"Pair":[1,true]},
                       {"Named":{"id":7,"tags":[1,2]}}] }
```

所有 peer 不演示 bytes/时间/128 位整数/NaN；这些边界见 `../docs/MATRIX.md`。
