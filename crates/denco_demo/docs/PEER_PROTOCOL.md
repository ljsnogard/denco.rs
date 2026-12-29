# denco demo 对端协议（UDS / stdio）

> **P6 完成（2026-12-08）**：七个语言对端全部入库——Rust 是 crate bin，Go / C++ /
> C# / Java / TypeScript / Python 在 `crates/denco_demo/peers/<lang>/`；旧 `gen-peers.sh`
> 与 `.tmp/interop-lab` 依赖已删除。矩阵结果与承诺边界见 [`MATRIX.md`](MATRIX.md)。

本文档是与 demo 通信的**对端进程**必须遵守的完整约定。demo 侧实现见
`src/protocol.rs` / `src/transport.rs`；对端实现见 `src/peers.rs`（Rust）与
`peers/<lang>/`（其它六种语言）。

状态：**P6 完成**——Rust 入口迁移完成，六个非 Rust 语言都是入库的独立工程，由
`scripts/build-peers.sh` 构建。**协议与驱动无关**：四种驱动共用本文的时序、EOF
边界与证据约定，只是 demo 侧使用不同的服务端 bin（§1.1）。

---

## 1. 角色与命令行

统一 CLI（`--help` 可查看；参数错误退出码 2）：

```text
<bin> --role server|client --transport uds|stdio --case <case-id>
      [--path <uds-path>] [--evidence <dir>]
```

| 参数 | 取值 | 说明 |
| --- | --- | --- |
| `--role` | `server` / `client` | demo 是 **server**（bind + accept）；对端是 **client**（connect） |
| `--transport` | `uds` / `stdio` | `stdio` 目前仅 Rust 对端（stdio 对照路径） |
| `--path` | UDS 路径 | `--transport uds` 时必填；`stdio` 时忽略 |
| `--case` | case id | `json-null` / `mp-mapname` / `mp-array` / `mp-enum-h` |
| `--evidence` | 目录 | 对端把 request/response 原始字节写入该目录（可选） |
| `--cancel-demo` | 开关 | 驱动自检模式（仅 demo 驱动 bin）：只跑取消路径检查，不处理协议 |
| `--self-check` | 开关 | 运行时自检模式（仅 `demo_compio`）：探测 io_uring/UDS 可用性 |

`--cancel-demo` / `--self-check` 是自包含模式：不需要 `--role`/`--transport`/`--path`
（`--case` 仍要求但被忽略，便于 `run-all.sh` 用统一 CLI 调用）。

### 1.2 多语言对端（`crates/denco_demo/peers/<lang>/`）

所有非 Rust 对端都入库到 `crates/denco_demo/peers/<lang>/`，用该语言自己的工具链构建；
`scripts/build-peers.sh` 只做编排（命令与各 README 一致）。所有 peer 的 CLI 与
Rust 对端完全一致：

| 语言 | 入库源码 | 构建 / 运行 | 工具链缺失时 |
| --- | --- | --- | --- |
| Go | `peers/go/{main.go,go.mod,go.sum}` | `cd peers/go && go build -o peer_go .`（`build-peers.sh go`） | `SKIP peer=go` |
| C++ | `peers/cpp/{main.cpp,CMakeLists.txt}` | CMake 或 `g++ -std=c++20 -O2 -o peer_cpp main.cpp`（`build-peers.sh cpp`） | `SKIP peer=cpp` |
| C# | `peers/csharp/{PeerCsharp.csproj,Program.cs}` | `dotnet build … -c Release --artifacts-path …`（`build-peers.sh csharp`） | `SKIP peer=csharp` |
| Java | `peers/java/{pom.xml,src/main/java/lab/peer/PeerJava.java}` | `mvn -f peers/java/pom.xml package`（`build-peers.sh java`） | `SKIP peer=java` |
| TypeScript | `peers/typescript/{package.json,package-lock.json,tsconfig.json,src/peer.ts}` | `npm ci && npm run build`（`build-peers.sh ts`），运行 `node dist/peer.js` | `SKIP peer=ts` |
| Python | `peers/python/{peer.py,requirements.txt}` | venv 或系统 `python3`（`build-peers.sh python`） | `SKIP peer=python` |

构建产物统一写 `denco/.tmp/demo-peers/`（`bin/peer_*`、`logs/<lang>.log`），不入库。
`run-all.sh` 对不可用对端打印 `SKIP peer=<lang>（原因）`；`--strict` 下转为 FAIL
（唯一例外：sync 驱动无取消令牌的取消项按设计 SKIP，不转 FAIL）。

### 1.1 demo 服务端 bin ↔ 驱动

| 驱动 | bin | 设备 | 传输标签 | 取消自检 |
| --- | --- | --- | --- | --- |
| `abs_denco::driver::sync` | `demo_sync` | 阻塞 `std::io` | `uds` / `stdio` | 无令牌（SKIP） |
| `abs_denco::driver::buffex` | `demo_buffex` | `SliceBuffRead/Write` 内存设备（UDS 收整条后驱动） | `uds` | `--cancel-demo` |
| `abs_denco::driver::tokio` | `demo_tokio` | tokio UDS 读/写半部（按值传入） | `uds` | 无令牌（SKIP；取消靠 drop future） |
| `abs_denco::driver::compio` | `demo_compio` | compio UDS（按值传入，runtime 内） | `uds` | 无令牌（SKIP；取消靠 drop future）+ `--self-check` |

退出码：`0` 成功；`1` 运行失败（解码/校验/IO）；`2` 用法错误。
成功时双方各打印一行 `OK ...`（demo：`OK demo case=... driver=...`；对端：
`OK peer=<name> case=... request_bytes=... response_bytes=... semantic=ok`），
`run-all.sh` 会校验这两行。

---

## 2. 消息边界：每连接一条消息 × 双向各一条 × EOF 为界

- JSON 与 MessagePack 都是**自定界**格式：denco 解码到 `Success` 即知道一条消息结束，
  **不需要读 EOF、也没有长度前缀**；
- 一个 case 只建立**一条连接**（UDS）或一组 stdio 管道，只交换**一对**消息：
  对端先写自己的编码，demo 解码并校验后回写 denco 的编码；
- 响应以 **EOF** 作为结束边界：demo 写完响应后必须关闭写半部/关闭连接，对端的
  `read_to_end` 才能返回；
- 无效/截断输入：对端提前关闭导致 demo 在消息完成前读到 EOF 时，驱动层合成
  `DriverError::UnexpectedEof { sum }`，demo 打印 FAIL 并非 0 退出，`run-all.sh` 判
  FAIL（不是 SKIP）。

时序（`--case <id>`，demo = server，对端 = client）：

```text
peer(client)                                   demo(server, 四种驱动之一)
  connect(sock) ──────────────────────────────▶ bind → accept
  write(peer_encoding) ───────────────────────▶ sync::decode → Success
                                                 语义校验（与 canonical 比较）
                                                 encode(denco_encoding)
  read_to_end ◀───────────────────────────────  write(denco_encoding)
                                                 shutdown(Write) / close
  EOF ◀───────────────────────────────────────  关闭连接
  对端解码 denco_encoding → 语义校验 → exit(0)    exit(0)
```

要点：

- **不得在解码完成前依赖 EOF**（denco 侧靠 `Success`；对端侧的 EOF 只是读边界）；
- **写半部关闭**：UDS 用 `shutdown(Write)`（Rust）或 `CloseWrite`（Go）；stdio 用进程
  退出/关闭 stdout 让对端读到 EOF；
- 不允许一条连接发多条消息；需要多消息/流式时按 §6 扩展。

---

## 3. 启动、就绪与关闭

1. `run-all.sh` 用 `mktemp -d /tmp/denco-demo-XXXXXX` 生成短 socket 路径
   （`$tmp/uds.sock`，远低于 UDS ~108 B 上限），并 `trap` 清理；
2. 先启动 demo（server）后台，等待其 stdout 出现一行 `READY <path>`（最多 5 秒轮询）；
3. 再启动对端（client），等待其退出码；
4. 双方退出后，`run-all.sh` 校验退出码、双方 `OK` 行、证据文件、字节级判据；
5. 任一进程超时（外层 `timeout 30`；UDS 读写超时 5 秒）判 FAIL。

stdio 对照路径（双 FIFO，仅同步驱动 + Rust 对端）：

```bash
mkfifo "$tmp/in" "$tmp/out"
demo_sync --role server --transport stdio --case json-null <"$tmp/in" >"$tmp/out" 2>demo.log &
peer_serde_json --role client --transport stdio --case json-null >"$tmp/in" <"$tmp/out" 2>peer.log
```

打开顺序很重要：demo 先阻塞在 `<in`（等 peer 的 stdout 写端），peer 再依次打开
`>in`（写）与 `<out`（读），两个阻塞 open 互相解开。stdio 模式下 demo/peer 的
**信息日志一律写 stderr**，stdout 只承载 wire 字节。

---

## 4. 证据文件

对端在 `--evidence <dir>` 下写：

| 文件 | 内容 |
| --- | --- |
| `<peer>-request.bin` | 对端 → demo 的原始字节（对端自己的编码） |
| `<peer>-response.bin` | demo → 对端的原始字节（denco 的编码） |

`run-all.sh` 的证据目录按 `<case>/<driver>-<transport>-<peer>/` 组织（四驱动 ×
七语言对端），并在每 case 目录写 `demo.log`、`peer.log`；BYTE-EQUAL case 写
`byte-equal.txt`（driver/transport/case/peer、字节数、前 64 B hex、`cmp: equal|DIFFER`）。
另在 `<run-id>/cancel/<driver>.log`（取消自检）与 `<run-id>/self-check/compio.log`
（compio 运行时自检）。判定分级见 [`MATRIX.md`](MATRIX.md)。

---

## 5. 对端实现检查清单（新增语言时逐项确认）

- [ ] 解析统一 CLI（至少 `--role client --transport uds --path ... --case ... --evidence ...`）；
- [ ] UDS client：connect → 写请求 → 关闭写半部 → 读到 EOF 得到响应；
- [ ] 请求编码使用该语言库的**默认表示**（或按 MATRIX 注明的适配）；
- [ ] 响应解码后逐字段与 canonical 语义比较，失败打印 `FAIL` 并退出 1；
- [ ] 证据文件命名 `<peer>-request.bin` / `<peer>-response.bin`；
- [ ] 成功打印一行 `OK peer=<name> case=... transport=... request_bytes=... response_bytes=... semantic=ok`；
- [ ] 若该组合不承诺字节一致，不要打印 `expected_byte_equal=true`；
- [ ] 在 `run-all.sh` 注册该语言，并在 `docs/MATRIX.md` 更新状态与不兼容项；
- [ ] 若可选项依赖工具链，构建失败要与「工具链缺失」分开（缺失 → `SKIP peername`，
      编译错误 → `FAIL peer=name`），不要为了绿灯删检查。

新增**驱动**时（本 demo 的四驱动已齐，此清单供扩展参考）：

- [ ] 在 `src/protocol.rs` 加一个 `serve_<driver>` 公开入口，驱动调用保持一行薄封装；
- [ ] `Cargo.toml` 登记新 bin（`required-features = ["driver"]`、`test = false`）；
- [ ] `run-all.sh` 的 `driver_bin_` / `DRIVERS` 支持新驱动；若需要运行时探测，
  实现 `--self-check` 并接入 SKIP 逻辑；
- [ ] 如需取消路径演示，在 `src/checks.rs` 加自检并接入 `--cancel-demo`。

各语言对端实现要点（详见 `peers/<lang>/README.md`）：

- **整数必须是无符号 tag**：denco 的 MP `u64` 解码只接受 positive fixint /
  uint8/16/32/64。Go 用 `uint64`（`int64` 默认写 `0xd3`）、C# 用 `ulong`；Java
  `msgpack-core`、C++ `msgpack-cxx`、TS `@msgpack/msgpack`、Python `msgpack` 的
  正整数实测都是无符号最小表示（Java 显式探测到 128→`cc 80`、300→`cd 01 2c`）。
- **布局**：Go 默认 struct→map 是 MapName，`UseArrayEncodedStructs(true)` 是 Array；
  C++ 用 `MSGPACK_DEFINE_MAP` / `MSGPACK_DEFINE`；C# 由 `[Key("id")]` / `[Key(0)]`
  决定 MapName / Array；Java/TS/Python 手写 map/array。
- **enum H 没有库默认**（Rust 的 serde 外部标签是唯一例外）：各语言都手写分派——
  unit → 裸 variant 名；payload → 单 entry map。
- **字节判据只给 Rust rmp-serde**：其它语言即使实测字节相同，也只写 SEMANTIC。

---

## 6. 扩展点（本次不做，YAGNI）

- **多消息/流式**：`--frame len`（8 B LE 长度前缀）可让一条连接承载多条消息；当前
  「每连接一条消息」下，多 case 用多进程/多连接串行跑；
- **并发**：tokio/compio 适配器/驱动 future 不是 `Send`，服务端单连接顺序处理即可；
  需要并发时由 `run-all.sh` 串行起进程，不用任务 spawn；
- **双向对等**：demo 也可以作 client（`--role client`），目前仅对端使用 client 角色；
- **stdio 扩展**：当前 stdio 只覆盖同步驱动的 Rust 对端；其它语言/驱动保持 UDS。

任何扩展都必须保持「自定界 / EOF 边界 / 一方一条消息」的现有语义，或显式新增
`--frame` 选项并更新本文档与 MATRIX。
