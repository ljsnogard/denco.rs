# MP enum 跨语言 typed 消费 fixture（永久回归）

本目录存放**其他语言（C++ / Go / C# / Java / TS）实际产出的 MessagePack wire
字节**，供 `mp_denco/tests/enum_cross_language_fixtures_.rs` 做 denco 侧的
typed 消费回归：H→`MpEnumRepr::external_name()`、NameArray→
`MpEnumRepr::name_array()`、对端 array2 标识输入→`MpEnumRepr::auto()`。
生成环境、五语言矩阵与决策因果见
`dev-notes/2026-12-05-mp-enum-cross-language-typed.md`；实验工程在
`denco/.tmp/interop-lab/`（临时目录，不入库）。

## 模型与期望语义

```rust
enum Kind {
    #[denco(tag = 0)] Unit,
    #[denco(tag = 1)] Num(u64),
    #[denco(tag = 2)] Pair(u64, bool),
    #[denco(tag = 3)] Named { id: u64, tags: Vec<u64> },
}
struct Batch { id: u64, kinds: Vec<Kind> }   // 外层 MpStructLayout::MapName
```

固定样例值（所有 fixture 都是它）：

```text
Batch { id: 42, kinds: [
  Unit,                        // index 0
  Num(7),                      // index 1
  Pair(1, true),               // index 2
  Named { id: 7, tags: [1, 2] } // index 3
] }
```

## 文件清单

| 文件 | 来源（producer） | 形状 | 大小 | sha256（前 16 hex） |
| --- | --- | --- | ---: | --- |
| `h/batch.msgpack` | C++（msgpack-cxx 7.0 手写 packer） | H：`{Map1, Name, Bare}`；unit 为裸 variant 名，payload 为单 entry map | 52 B | `c05f2b8463359759` |
| `name_array/batch.msgpack` | Go（vmihailenco/msgpack v5 手写 Encoder） | NameArray：`[variant 名, payload]`，unit payload `nil` | 54 B | `55dc24c9fa950681` |
| `auto/cpp.msgpack` | C++ | array2 + **整数**标识（`[0, nil]`、`[1, 7]`…） | 38 B | `c2c6716701236ff0` |
| `auto/go.msgpack` | Go | array2 + **整数**标识 | 38 B | `c2c6716701236ff0` |
| `auto/csharp.msgpack` | C#（MessagePack-CSharp 3.1.12 Writer） | array2 + **字符串**标识（`["Unit", nil]`…） | 54 B | `55dc24c9fa950681` |
| `auto/java.msgpack` | Java（msgpack-core 0.9.12 Packer） | array2 + **整数**标识 | 38 B | `c2c6716701236ff0` |
| `auto/ts.msgpack` | TypeScript（@msgpack/msgpack 3.1.3） | array2 + **整数**标识 | 38 B | `c2c6716701236ff0` |

说明：

- 五语言在 enum 模式下**各自重新编码** H 与 NameArray：五份字节彼此、且与
  denco 自身编码逐字节一致（`./run-all.sh enum` 的 `h_bytes=ok` /
  `name_array_bytes=ok` 即此断言）。因此 H 只提交 C++ 那份、NameArray 只提交
  Go 那份作为代表；来源语言可替换而字节不变。
- `auto/csharp.msgpack` 与 `name_array/batch.msgpack` 字节相同：C# 的「字符串
  标识 array2」在 wire 上就等于 NameArray；整数标识的四个文件彼此相同。
- 未提交 Bare（`wrap=Bare`）fixture：它不是单个自定界 MP 值（payload variant
  是「标识 + payload」两个值），只适合 schema 驱动两段读；Bare 验证留在
  `interop-lab`（`fixtures/enum/bare/*.msgpack`），不作为入库回归或通用承诺。
- 所有文件合计 **312 B**（7 个 msgpack），生成/复制均为秒级。

## 字节（便于人工核对）

```text
h/batch.msgpack
82a269642aa56b696e647394a4556e697481a34e756d0781a4506169729201c3
81a54e616d656482a2696407a474616773920102

name_array/batch.msgpack（= auto/csharp.msgpack）
82a269642aa56b696e64739492a4556e6974c092a34e756d0792a4506169729201c3
92a54e616d656482a2696407a474616773920102

auto/cpp.msgpack（= auto/{go,java,ts}.msgpack）
82a269642aa56b696e6473949200c092010792029201c3920382a2696407a474616773920102
```

## 复现 / 重新生成

环境：`denco/.tmp/interop-lab` 五语言工程（工具链见该目录 README），
denco 侧探针为 `denco-probe/`（独立 workspace，不入库）。

```bash
cd /root/projects/me.noli/old-cantare/denco/.tmp/interop-lab

# 1) denco 生成 enum fixture（H / NameArray / Bare）+ 五语言 typed 消费 + 双侧校验
./run-all.sh enum

# 2) 把「对端产出的 wire」复制为永久 fixture（H 取 C++、NameArray 取 Go、
#    auto 取五语言各自的 array2 输入）
F=../../crates/mp_denco/tests/fixtures/enum
mkdir -p "$F"/{h,name_array,auto}
cp results/enum/cpp_h.msgpack            "$F"/h/batch.msgpack
cp results/enum/go_name_array.msgpack    "$F"/name_array/batch.msgpack
for lang in cpp go csharp java ts; do
  cp "results/enum/${lang}_auto.msgpack" "$F"/auto/"${lang}".msgpack
done

# 3) Rust 侧回归
cd ../..
CARGO_TARGET_DIR=.tmp/target-crosslang cargo test -p mp_denco --offline \
    --test enum_cross_language_fixtures_
```

若只需要重新生成、不需要五语言：在 `interop-lab/denco-probe` 下
`cargo run --offline -- gen ../fixtures/enum` 会生成 H / NameArray / Bare 与
`expected.json`；但永久 fixture 要求「对端产出的字节」，请走上面第 1–2 步。
