# denco demo 对端协议（UDS / stdio）

本文档是与 demo 通信的**对端进程**必须遵守的完整约定。demo 侧实现见
`src/protocol.rs` / `src/transport.rs`；对端实现见 `src/peers.rs`（Rust）与
`scripts/gen-peers.sh`（Go 等）。

状态：S6（同步驱动 + Rust/Go 对端）。协议本身与驱动无关，CP2 的 abs_buff/tokio/
compio 复用同一时序。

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

`run-all.sh` 另外在每 case 目录写 `demo.log`、`peer.log`；BYTE-EQUAL case 写
`byte-equal.txt`（字节数、前 64 B hex、`cmp: equal|DIFFER`）。判定分级见
[`MATRIX.md`](MATRIX.md)。

---

## 5. 对端实现检查清单（新增语言时逐项确认）

- [ ] 解析统一 CLI（至少 `--role client --transport uds --path ... --case ... --evidence ...`）；
- [ ] UDS client：connect → 写请求 → 关闭写半部 → 读到 EOF 得到响应；
- [ ] 请求编码使用该语言库的**默认表示**（或按 MATRIX 注明的适配）；
- [ ] 响应解码后逐字段与 canonical 语义比较，失败打印 `FAIL` 并退出 1；
- [ ] 证据文件命名 `<peer>-request.bin` / `<peer>-response.bin`；
- [ ] 成功打印一行 `OK peer=<name> case=... transport=... request_bytes=... response_bytes=... semantic=ok`；
- [ ] 若该组合不承诺字节一致，不要打印 `expected_byte_equal=true`；
- [ ] 在 `run-all.sh` 注册该语言，并在 `docs/MATRIX.md` 更新状态与不兼容项。

Go 对端实现要点（本仓库 `scripts/gen-peers.sh` 生成）：

- MP `u64` 字段必须用 **`uint64`**（vmihailenco 对 `int64` 默认写 `int64` tag `0xd3`，
  denco 的 u64 解码只接受无符号 tag，会报 `InvalidTag`）；
- 默认 struct→map 是 MapName 布局；`UseArrayEncodedStructs(true)` 是 Array 布局；
  两者都按定宽整数写出，因此字节与 denco 最小编码不同（只承诺语义）；
- enum H 无库默认，需手写分派：unit → 裸 variant 名；payload → 单 entry map。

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
