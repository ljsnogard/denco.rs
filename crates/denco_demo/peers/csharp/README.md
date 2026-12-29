# denco demo C# 协议对端（PeerCsharp）

本目录是 denco demo 多语言互操作矩阵中的**入库 C# 协议对端**。它实现
[`../../docs/PEER_PROTOCOL.md`](../../docs/PEER_PROTOCOL.md) 的统一 CLI，作为
**UDS client** 与 demo（server）完成「每连接一条消息 × 双向各一条」的往返：

```text
dotnet PeerCsharp.dll --role client --transport uds --path <sock> \
    --case json-null|mp-mapname|mp-array|mp-enum-h [--evidence <dir>]
```

它不使用 `../../scripts/gen-peers.sh`，也不依赖 `.tmp/interop-lab` 的 fixtures；
四个 case 的请求/响应都在本进程内构造与校验。

- 源码：`Program.cs`（协议、编码/解码、语义校验）
- 工程：`PeerCsharp.csproj`（`net10.0`，`MessagePack` **3.1.12** 固定版本）
- 本文件：构建/运行/整数策略/已知边界/实测结果

## 1. 环境与依赖

| 项 | 值 |
| --- | --- |
| .NET SDK | **10.0.404**（实测；项目目标 `net10.0`） |
| MessagePack | **3.1.12**（`PackageReference` 固定；NuGet 缓存中已存在） |
| JSON | BCL `System.Text.Json` |
| Newtonsoft.Json | **不引用**。旧文件矩阵用它与 STJ 做对照，但本 peer 的协议路径不需要；默认不参与协议 |

构建产物只写 `denco/.tmp/`，不污染仓库源码目录。

## 2. 构建

在仓库根 `denco/` 下执行：

```bash
cd "$(git rev-parse --show-toplevel)"   # denco 仓库根
dotnet build crates/denco_demo/peers/csharp/PeerCsharp.csproj -c Release \
    --artifacts-path .tmp/demo-peers/artifacts-csharp
```

实测结果：**0 个警告、0 个错误**。

`--artifacts-path` 下的 dll 实际位置（本机实测）：

```text
# 仓库根相对路径
.tmp/demo-peers/artifacts-csharp/bin/PeerCsharp/release/PeerCsharp.dll

# 绝对路径
<仓库根>/.tmp/demo-peers/artifacts-csharp/bin/PeerCsharp/release/PeerCsharp.dll
```

> 本环境请用 `dotnet <dll>` 运行。构建同时会生成 apphost 可执行文件
> `.../release/PeerCsharp`，但本机直接执行它提示 `You must install .NET to run this
> application.`（未进一步排查原因）；`dotnet <dll>` 正常，协议测试均使用后者。

## 3. 运行

### 3.1 单条客户端命令

假设 demo server 已在 `$SOCK` 上 `READY`：

```bash
cd "$(git rev-parse --show-toplevel)"   # denco 仓库根
DLL=.tmp/demo-peers/artifacts-csharp/bin/PeerCsharp/release/PeerCsharp.dll
dotnet "$DLL" --role client --transport uds --path "$SOCK" \
    --case json-null --evidence /tmp/denco-cs-evidence
```

成功时 stdout 恰好一行（`request_bytes`/`response_bytes` 以实际为准）：

```text
OK peer=csharp case=json-null transport=uds request_bytes=146 response_bytes=137 semantic=ok expected_byte_equal=false
```

`--evidence` 可选；给出时在目录下写 `csharp-request.bin` / `csharp-response.bin`
（目录不存在会自动创建）。

### 3.2 完整单 case（起 demo + peer，不经过 `run-all.sh`）

以下命令只依赖已构建好的 `demo_sync`（`denco/.tmp/target-demo/debug/demo_sync`）：

```bash
cd "$(git rev-parse --show-toplevel)"   # denco 仓库根
case_id=json-null
DEMO=.tmp/target-demo/debug/demo_sync
DLL=.tmp/demo-peers/artifacts-csharp/bin/PeerCsharp/release/PeerCsharp.dll
tmp=$(mktemp -d /tmp/denco-cs-manual-XXXXXX)

"$DEMO" --role server --transport uds --path "$tmp/uds.sock" \
    --case "$case_id" >"$tmp/demo.log" 2>&1 &
demo_pid=$!
for _ in $(seq 100); do
    grep -q '^READY ' "$tmp/demo.log" && break
    sleep 0.05
done

dotnet "$DLL" --role client --transport uds --path "$tmp/uds.sock" \
    --case "$case_id" --evidence "$tmp/ev"
peer_rc=$?
wait "$demo_pid"
demo_rc=$?

echo "case=$case_id peer_rc=$peer_rc demo_rc=$demo_rc"
cat "$tmp/ev/csharp-request.bin" >/dev/null && ls -l "$tmp/ev"
grep '^OK demo' "$tmp/demo.log"
rm -rf "$tmp"
```

### 3.3 四 case 连续自测

```bash
cd "$(git rev-parse --show-toplevel)"   # denco 仓库根
DEMO=.tmp/target-demo/debug/demo_sync
DLL=.tmp/demo-peers/artifacts-csharp/bin/PeerCsharp/release/PeerCsharp.dll
for case in json-null mp-mapname mp-array mp-enum-h; do
    tmp=$(mktemp -d /tmp/denco-cs-XXXXXX)
    "$DEMO" --role server --transport uds --path "$tmp/uds.sock" \
        --case "$case" >"$tmp/demo.log" 2>&1 &
    pid=$!
    for i in $(seq 100); do
        grep -q '^READY ' "$tmp/demo.log" && break
        sleep 0.05
    done
    dotnet "$DLL" --role client --transport uds --path "$tmp/uds.sock" \
        --case "$case" --evidence "$tmp/ev" >"$tmp/peer.log" 2>&1
    rc=$?
    wait "$pid"
    drc=$?
    echo "case=$case rc=$rc demo_rc=$drc"
    cat "$tmp/peer.log"
    grep '^OK demo' "$tmp/demo.log"
    rm -rf "$tmp"
done
```

### 3.4 CLI 行为

- 只接受 `--role client`、`--transport uds`、`--path <sock>`、`--case <id>`、
  `--evidence <dir>`；未知参数、重复参数、缺值、`--role server`、`--transport stdio`
  一律视为用法错误，打印用法并以 **2** 退出；
- 单独 `--help` / `-h` 打印用法并以 **0** 退出；
- 运行失败（连接/IO/解码/语义不符）打印 `FAIL peer=csharp: ...` 到 stderr，
  以 **1** 退出；
- 成功以 **0** 退出，并在 stdout 打印一行 `OK peer=csharp ...`。
  失败行沿用仓库其它 peer 的 `FAIL peer=<id>: ...` 约定，与成功行的
  `peer=csharp` 对称。

## 4. 四个 case 的编码/解码

canonical 语义值与 `../../src/model.rs` 完全一致：

```text
Record { id:42, name:"denco 互操作", active:true, score:3.5,
         tags:["rust","json","msgpack"], meta:{lang:"zh",weight:7}, note:null }
Batch  { id:42, kinds:["Unit", {"Num":7}, {"Pair":[1,true]},
                       {"Named":{"id":7,"tags":[1,2]}}] }
```

| case | 请求编码（C# → demo） | 响应解码/校验（demo → C#） |
| --- | --- | --- |
| `json-null` | `System.Text.Json`；`JsonRecord` 的 7 个属性全部带 `[JsonPropertyName("...")]` 显式小写；`note` 显式序列化为 `null`；顶层恰好 7 个字段 | `JsonDocument` 先校验顶层字段集合恰为 `id/name/active/score/tags/meta/note`、`meta` 恰为 `lang/weight`、`note` 是 JSON `null`；再用 STJ 反序列化并逐字段比较 |
| `mp-mapname` | `[MessagePackObject]` + `[Key("id")]` 等**字符串 key** → str-key map；嵌套 `MapMeta` 也是 map；`ulong` 字段 | 低层 `MessagePackReader` 校验顶层是 7 字段 map 且 key 集合完全匹配，再用 `MessagePackSerializer.Deserialize<MapRecord>` 反序列化并逐字段比较 |
| `mp-array` | 与 MapName **平行的一套类型**：`[MessagePackObject]` + `[Key(0)..Key(6)]` 位置数组；嵌套 `ArrayMeta` 也是数组 | 低层 Reader 校验顶层是 7 元素 array，再用 `MessagePackSerializer.Deserialize<ArrayRecord>` 反序列化并逐位置比较 |
| `mp-enum-h` | 手写 `MessagePackWriter`：外层 `MapName` map `{id, kinds}`；`Unit` 写裸字符串 `"Unit"`；payload variant 写单 entry map：`{"Num":7}`、`{"Pair":[1,true]}`、`{"Named":{"id":7,"tags":[1,2]}}`。**不依赖库的默认 enum 表示** | 手写 `MessagePackReader` 逐层读取：外层 map 字段顺序不限但必须恰为 `id`/`kinds`；variant 只接受裸 `"Unit"` 或单 entry map；四种 payload 形态逐项校验 |

请求 JSON 顶层**恰好 7 个字段**（demo 配置 `unknown:Error`、`duplicate:Error`），
`meta` 恰好 2 个字段。实际请求示例（STJ 默认会把非 ASCII 转义）：

```json
{"id":42,"name":"denco \u4E92\u64CD\u4F5C","active":true,"score":3.5,
 "tags":["rust","json","msgpack"],"meta":{"lang":"zh","weight":7},"note":null}
```

## 5. 整数策略（关键约束）

denco 的 `u64` 解码**只接受无符号 MessagePack tag**（positive fixint / uint8/16/32/64）；
有符号 tag（`0xd0`–`0xd3`、负 fixint）会被拒绝。因此本 peer：

- 所有协议整数（`id`、`weight`、`Num`、`Pair` 第一项、`Named.id`、`Named.tags`）
  一律用 **`ulong`**；
- 高层序列化使用 `[MessagePackObject]` 的 `ulong` 属性（库走 `UInt64Formatter`）；
- 手写 H 使用 `MessagePackWriter.Write(ulong)`，响应读取使用
  `MessagePackReader.ReadUInt64()`；
- JSON 里同样是 `ulong`（STJ 写出非负 JSON number）。

### 5.1 实测 tag 字节

在 .NET 10 + MessagePack 3.1.12 下用独立探针实测（低层 `MessagePackWriter` 与
`[MessagePackObject]` 的 `ulong` 属性两条路径结果一致）：

| 值 | 低层 `Write(ulong)` | `[MessagePackObject]` 序列化片段（`81 a1 76` = map1 + key `"v"`） | tag 类型 |
| --- | --- | --- | --- |
| 42 | `2a` | `81 a1 76 2a` | positive fixint `0x2a` |
| 7 | `07` | `81 a1 76 07` | positive fixint `0x07` |
| 1 | `01` | `81 a1 76 01` | positive fixint `0x01` |
| 2 | `02` | `81 a1 76 02` | positive fixint `0x02` |

即 42/7/1/2 都落在 positive fixint 区间（`0x00`–`0x7f`），字节就是数值本身，**没有**
`0xcc` 等扩展 tag，也没有任何有符号 tag。

边界值实测（同一探针，低层 Writer；高层 `ulong` 属性一致）：

| 值 | 字节 |
| --- | --- |
| 127 | `7f` |
| 128 | `cc 80` |
| 255 | `cc ff` |
| 256 | `cd 01 00` |
| 65535 | `cd ff ff` |
| 65536 | `ce 00 01 00 00` |
| 4294967295 | `ce ff ff ff ff` |
| 4294967296 | `cf 00 00 00 01 00 00 00 00` |
| `ulong.MaxValue` | `cf ff ff ff ff ff ff ff ff` |

全部是无符号 tag。实际 `mp-enum-h` 请求的十六进制也验证了这一点：

```text
82 a2 69 64 2a a5 6b 69 6e 64 73 94
a4 55 6e 69 74                   # "Unit"
81 a3 4e 75 6d 07                # {"Num":7}
81 a4 50 61 69 72 92 01 c3       # {"Pair":[1,true]}
81 a5 4e 61 6d 65 64 82 a2 69 64 07 a4 74 61 67 73 92 01 02
                                  # {"Named":{"id":7,"tags":[1,2]}}
```

## 6. 时序、证据与退出码

- 连接 UDS → 写完整请求 → `Socket.Shutdown(SocketShutdown.Send)` 关闭写半部 →
  循环 `Receive` 到 EOF 得到响应；连接/收发超时 5 秒；
- 语义校验通过后才写证据：
  - `<evidence>/csharp-request.bin`：C# 自己的编码；
  - `<evidence>/csharp-response.bin`：demo 的编码；
- 成功 stdout 一行：

  ```text
  OK peer=csharp case=<id> transport=uds request_bytes=<n> response_bytes=<n> semantic=ok expected_byte_equal=false
  ```

  四个 case 都不承诺逐字节一致（JSON 文本转义/键序、MP 库编码策略都可能不同），
  因此固定 `expected_byte_equal=false`；
- 退出码：`0` 成功；`1` 运行失败（连接/IO/解码/语义）；`2` 用法错误。

## 7. 实测结果（2026-12-08）

构建命令见 §2；四 case 自测循环见 §3.3。本机结果：

| case | peer rc | demo rc | peer OK 行 | demo 日志 | request/response 字节 |
| --- | --- | --- | --- | --- | --- |
| `json-null` | 0 | 0 | `OK peer=csharp case=json-null ... semantic=ok expected_byte_equal=false` | `OK demo case=json-null driver=sync transport=uds decoded=ok response_bytes=137` | 146 / 137 |
| `mp-mapname` | 0 | 0 | `OK peer=csharp case=mp-mapname ...` | `OK demo case=mp-mapname driver=sync transport=uds decoded=ok response_bytes=101` | 101 / 101 |
| `mp-array` | 0 | 0 | `OK peer=csharp case=mp-array ...` | `OK demo case=mp-array driver=sync transport=uds decoded=ok response_bytes=53` | 53 / 53 |
| `mp-enum-h` | 0 | 0 | `OK peer=csharp case=mp-enum-h ...` | `OK demo case=mp-enum-h driver=sync transport=uds decoded=ok response_bytes=52` | 52 / 52 |

补充验证：

- 用法错误（`--role server`、`--transport stdio`、缺 `--path`、未知 `--case`、
  未知参数）均退出 **2**；`--help` 退出 **0**；
- 用临时假 server 分别返回「id=43」的 JSON / MapName / Array 和「Num=8」的 H，
  四个 case 均打印 `FAIL peer=csharp: ...`（例如
  `json-null: id 期望 42，实际 43`、`mp-enum-h: kinds[1] 应为 Num(7)，实际 Num(8)`）
  并退出 **1**；
- MP 三个 case 本次的请求/响应长度相同，`mp-enum-h` 用 `cmp` 比较字节完全相等；
  但按协议仍只承诺语义，OK 行保持 `expected_byte_equal=false`。

## 8. 已知边界与未做项

- **只实现 client + UDS**：`--role server` / `--transport stdio` 都按用法错误退出 2；
  每进程只跑一个 case、一条连接、一对消息，无长度前缀/多消息/并发；
- **JSON 只承诺语义**：`System.Text.Json` 默认把中文转义为 `\uXXXX`，所以本次
  `json-null` 请求 146 B、demo 响应 137 B；二者语义相同但不是逐字节一致；
- **MP 不承诺字节一致**：本次 canonical 值恰好长度一致（enum H 字节也一致），但
  C# 库与 denco 的整数宽度/浮点/字符串编码策略在其它值上可能不同，故固定
  `expected_byte_equal=false`；
- **整数只覆盖 u64**：canonical 不演示负数、`i64`、128 位整数、bytes、时间、NaN；
  `ulong` 字段也不应传入负值；
- **MessagePack-CSharp 固定 3.1.12**：4.0 的 `MessagePackWriter`/`MessagePackReader`
  是 `ref struct` 且 API 改名，本工程未适配；未启用 LZ4、typeless、Contractless
  等扩展选项（使用 `MessagePackSerializerOptions.Standard`）；
- **note 只有 null**：`string?` 支持非 null，但 canonical 只验证 null；
- **证据只在成功时写**：与 Python peer 一致；失败时不留下半成品证据；
- **运行时**：需要 .NET 10 SDK/runtime；本环境 apphost 直接执行不可用（见 §2），
  请用 `dotnet <dll>`；
- **尚未接入脚本**：本任务只入库 `peers/csharp/` 三个文件，未修改
  `scripts/build-peers.sh` / `scripts/run-all.sh`；矩阵注册由主 agent 集成。
  在上述脚本接入前，请使用 §3.2 / §3.3 的直接命令；
- 不使用 `unsafe`，不依赖 `.tmp/interop-lab` 或 `gen-peers.sh`。
