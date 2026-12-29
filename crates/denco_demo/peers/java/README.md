# Java peer

denco demo 的 **Java 协议对端**（Java 21，仅 UDS client）。源码从只读的
`.tmp/interop-lab/java` 文件矩阵程序改造而来，去掉 fixture 文件读写，改成
`crates/denco_demo/docs/PEER_PROTOCOL.md` 规定的「一条连接 × 双向各一条消息 × EOF 为界」：

```text
connect → 写请求 → shutdownOutput() → read 到 -1（EOF）得到响应
        → 按 case 解码 → 与 canonical 语义逐字段比较
        → 写证据（可选）→ stdout 打印一行 OK → 退出 0
```

统一 CLI：

```text
java -cp <classes>:<deps/*> lab.peer.PeerJava \
    --role client --transport uds --path <sock> \
    --case json-null|mp-mapname|mp-array|mp-enum-h \
    [--evidence <dir>]
```

只接受 `--role client` 与 `--transport uds`；参数错误退出 2，运行/语义失败打印
`FAIL peer_java: ...` 到 stderr 并退出 1，成功退出 0。

## 依赖与固定版本

| 用途 | 依赖 | 版本 |
| --- | --- | --- |
| JSON | `com.fasterxml.jackson.core:jackson-databind` | `2.23.0`（传递依赖 jackson-core 2.23.0、jackson-annotations 2.23） |
| MessagePack | `org.msgpack:msgpack-core` | `0.9.12` |
| 构建 | JDK 21 + Maven 3.9+ | — |

没有平台相关 JNI；UDS 使用 JDK 自带的 `java.net.UnixDomainSocketAddress` +
`SocketChannel.open(StandardProtocolFamily.UNIX)`。

## 构建

`pom.xml` 把 `<build><directory>` 指向属性 `demo.build.dir`（默认
`${project.basedir}/target`），并在 `package` 阶段用 `maven-dependency-plugin`
把运行时依赖复制到 `${project.build.directory}/deps`。

**注意**：Maven 会把**相对路径**的 `-Ddemo.build.dir` 按 **POM 所在目录**
解析；若传 `.tmp/demo-peers/java-build`，产物会落到
`crates/denco_demo/peers/java/.tmp/...`（污染仓库）。因此从仓库根构建时请用 `$PWD`
拼成绝对路径：

```bash
cd "$(git rev-parse --show-toplevel)"   # denco 仓库根
OUT="$PWD/.tmp/demo-peers/java-build"
mvn -q -f crates/denco_demo/peers/java/pom.xml \
    -Ddemo.build.dir="$OUT" \
    package dependency:copy-dependencies -DoutputDirectory="$OUT/deps"
```

`package` 已绑定 `copy-dependencies`，命令末尾的显式 goal 只是与历史命令保持一致
（`-DoutputDirectory` 会覆盖到同一目录）；只跑 `package` 也会生成 `deps/`。

本次实测（`OUT=<仓库根>/.tmp/demo-peers/java-build`）
的产物位置：

```text
$OUT/classes/lab/peer/PeerJava.class
$OUT/classes/lab/peer/PeerJava$Record.class
$OUT/classes/lab/peer/PeerJava$Meta.class
$OUT/classes/lab/peer/PeerJava$Options.class
$OUT/classes/lab/peer/PeerJava$UsageException.class
$OUT/deps/jackson-annotations-2.23.jar
$OUT/deps/jackson-core-2.23.0.jar
$OUT/deps/jackson-databind-2.23.0.jar
$OUT/deps/msgpack-core-0.9.12.jar
```

即 classpath 必须是 `"$OUT/classes:$OUT/deps/*"`：`classes` 与 `deps` 是
`$OUT` 的直接子目录（`deps/*` 由 Java 自己展开，命令里要加引号）。

## 运行（不经过 run-all.sh）

demo 侧是 server，必须先启动并等待 `READY <path>`。完整直接命令：

```bash
cd "$(git rev-parse --show-toplevel)"   # denco 仓库根
DEMO="$PWD/.tmp/target-demo/debug/demo_sync"
OUT="$PWD/.tmp/demo-peers/java-build"
CASE=json-null          # 可换成 mp-mapname / mp-array / mp-enum-h

tmp=$(mktemp -d /tmp/denco-java-XXXXXX)
"$DEMO" --role server --transport uds --path "$tmp/uds.sock" --case "$CASE" \
    >"$tmp/demo.log" 2>&1 &
demo_pid=$!
for _ in $(seq 100); do
  grep -q '^READY ' "$tmp/demo.log" && break
  sleep 0.05
done

java -cp "$OUT/classes:$OUT/deps/*" lab.peer.PeerJava \
    --role client --transport uds \
    --path "$tmp/uds.sock" --case "$CASE" \
    --evidence "$tmp/evidence"
peer_rc=$?
wait "$demo_pid"
demo_rc=$?

echo "peer_rc=$peer_rc demo_rc=$demo_rc"
cat "$tmp/demo.log"
rm -rf "$tmp"
```

demo 已在别处监听时，只需一条对端命令：

```bash
java -cp "$OUT/classes:$OUT/deps/*" lab.peer.PeerJava \
    --role client --transport uds \
    --path /tmp/denco-demo.sock --case mp-enum-h \
    --evidence /tmp/denco-java-evidence
```

证据目录不存在会自动 `mkdir -p`；写入 `java-request.bin` / `java-response.bin`。
成功时 stdout **只有一行**：

```text
OK peer=java case=<id> transport=uds request_bytes=<n> response_bytes=<n> semantic=ok expected_byte_equal=false
```

### 四 case 自测循环

```bash
cd "$(git rev-parse --show-toplevel)"   # denco 仓库根
DEMO="$PWD/.tmp/target-demo/debug/demo_sync"
OUT="$PWD/.tmp/demo-peers/java-build"
for case in json-null mp-mapname mp-array mp-enum-h; do
  tmp=$(mktemp -d /tmp/denco-java-XXXXXX)
  "$DEMO" --role server --transport uds --path "$tmp/uds.sock" --case "$case" \
      >"$tmp/demo.log" 2>&1 &
  pid=$!
  for i in $(seq 100); do grep -q '^READY ' "$tmp/demo.log" && break; sleep 0.05; done
  java -cp "$OUT/classes:$OUT/deps/*" lab.peer.PeerJava \
      --role client --transport uds --path "$tmp/uds.sock" --case "$case" \
      --evidence "$tmp/ev" >"$tmp/peer.log" 2>&1
  rc=$?
  wait "$pid"; drc=$?
  echo "case=$case rc=$rc demo_rc=$drc"
  cat "$tmp/peer.log"
  grep '^OK demo' "$tmp/demo.log"
  rm -rf "$tmp"
done
```

2026-12-08 实测结果（`demo_sync`，Java 21.0.13 / Maven 3.9.9）：

| case | peer rc | demo rc | request_bytes | response_bytes | peer OK 行 |
| --- | --- | --- | --- | --- | --- |
| `json-null` | 0 | 0 | 137 | 137 | `OK peer=java case=json-null ... semantic=ok expected_byte_equal=false` |
| `mp-mapname` | 0 | 0 | 101 | 101 | `OK peer=java case=mp-mapname ...` |
| `mp-array` | 0 | 0 | 53 | 53 | `OK peer=java case=mp-array ...` |
| `mp-enum-h` | 0 | 0 | 52 | 52 | `OK peer=java case=mp-enum-h ...` |

四个 case 的 demo 日志均含对应 `OK demo case=<id> driver=sync transport=uds ...`。

## 各 case 的编码/解码

| case | 请求编码 | 响应解码 |
| --- | --- | --- |
| `json-null` | Jackson databind 序列化 `Record` POJO；字段 `@JsonProperty` 显式小写，`note` 显式 `null` | Jackson `readTree` 检查顶层恰好 7 字段 + 嵌套 `meta` 2 字段，再回填 POJO 逐字段比较 |
| `mp-mapname` | `MessagePacker` 手写 str-key map：`id,name,active,score,tags,meta:{lang,weight},note`，顺序按声明 | `unpackValue()` 后按 str key 取字段并逐字段比较 |
| `mp-array` | `MessagePacker` 手写位置数组 `[id,name,active,score,tags,[lang,weight],nil]` | `unpackValue()` 后按下标取字段，嵌套 `meta` 也是数组 |
| `mp-enum-h` | 手写 H：unit → 裸字符串 `"Unit"`；payload → 单 entry map（`{"Num":7}`、`{"Pair":[1,true]}`、`{"Named":{"id":7,"tags":[1,2]}}`） | `unpackValue()` 的 `Value` 树；同 interop-lab `Main.java` 的 `decodeKindH` 形状，逐个校验四个 variant |

canonical 语义值（与 `crates/denco_demo/src/model.rs` 一致）：

```text
Record { id:42, name:"denco 互操作", active:true, score:3.5,
         tags:["rust","json","msgpack"], meta:{lang:"zh",weight:7}, note:null }
Batch  { id:42, kinds:["Unit", {"Num":7}, {"Pair":[1,true]},
                       {"Named":{"id":7,"tags":[1,2]}}] }
```

## 整数策略（实测 tag 字节）

denco 的 `u64` 解码只接受 MessagePack 无符号 tag（positive fixint / uint8 /
uint16 / uint32 / uint64）；有符号 tag `0xd0`–`0xd3` 与负 fixint 会被拒绝。
本 peer 统一用 `MessagePacker.packLong(long)`（不手写字节、也不用
`packBigInteger`）。对 msgpack-core 0.9.12 实测：

| 数值 | 调用 | 写出字节 | tag 类别 | denco `u64` 可解 |
| --- | --- | --- | --- | --- |
| 42（`Record.id` / `Batch.id`） | `packLong(42L)` | `2a` | positive fixint | 是 |
| 7（`meta.weight` / `Num` / `Named.id`） | `packLong(7L)` | `07` | positive fixint | 是 |
| 1（`Pair.0` / `Named.tags[0]`） | `packLong(1L)` | `01` | positive fixint | 是 |
| 2（`Named.tags[1]`） | `packLong(2L)` | `02` | positive fixint | 是 |

补充探测（证明正数不会退化成有符号 tag）：

| 数值 | `packLong` / `packInt` 写出字节 | tag |
| --- | --- | --- |
| 128 | `cc 80` | uint8 |
| 300 | `cd 01 2c` | uint16 |
| 70000 | `ce 00 01 11 70` | uint32 |

结论：**`packLong`/`packInt` 对正数按最小值选择 positive fixint / uint8 /
uint16 / uint32 / uint64，不写 `0xd0`–`0xd3`**，因此 canonical 的 42/7/1/2
无需改用 `packBigInteger(BigInteger)` 或手写字节即可被 denco 解出。实测
`mp-mapname` 请求中的 `id` 是 `... 69 64 2a ...`，`weight` 是
`... 77 65 69 67 68 74 07`；`mp-enum-h` 请求中 `Num` 后是 `07`、`Pair` 的
数组是 `92 01 c3`、`Named.tags` 是 `92 01 02`。

## Jackson 行为

- `ObjectMapper` 不做任何配置，保持 **`FAIL_ON_UNKNOWN_PROPERTIES=true`**
  （Jackson 2.23.0 默认值），与 denco `unknown: Error` 对齐；请求/响应出现未知
  字段会抛 `UnrecognizedPropertyException`，由 `main` 转成
  `FAIL peer_java: ...` 并退出 1。
- 请求 JSON 由 `Record` POJO 产生，**恰好 7 个字段**；`note` 依赖 Jackson 默认
  `JsonInclude.Include.ALWAYS` 显式写成 `null`，不使用 `NON_NULL`。
- `json-null` 响应额外做「顶层恰好 7 字段、`meta` 恰好 2 字段」的存在性检查，
  避免缺失字段被 POJO 默认值掩盖（`note` 缺失本会等同于 `null`）。

## 已知边界

- **只实现 UDS client**：`--role server` / `--transport stdio` 等一律退出 2；
  不支持多消息、流式或一条连接跑多个 case（协议本身也是每连接一条消息）。
- **不承诺字节一致**：OK 行固定 `expected_byte_equal=false`。本次四个 case 实测
  `java-request.bin` 与 `java-response.bin` 恰好 `cmp` 相等（Java 与 denco 都选
  最小整数/相同布局），但这是**观察值，不是承诺**；集成时不要给 Java 打开
  byte-equal 判据。JSON 的转义/键序也不承诺。
- **UDS 平台**：`UnixDomainSocketAddress` / `StandardProtocolFamily.UNIX` 需要
  Linux 或 macOS JDK 21；Windows 不支持，属于协议与本实现的范围外。
- **没有 socket 超时**：connect/read 是阻塞的；对端依赖外层 `timeout`（如
  `run-all.sh` 的 30 秒）兜底，不在进程内自设 5 秒超时。
- **u64 上界**：MP 响应解码用 `IntegerValue.asLong()`，canonical 值都远小于
  `2^63-1`；若未来 case 引入更大的 `u64`，会溢出失败（当前 demo 无此场景）。
- **构建目录**：见上文，`-Ddemo.build.dir` 必须用绝对路径才能稳定落到仓库根
  `.tmp`；相对路径会相对 POM 目录解析。
