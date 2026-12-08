# denco

> **一台 sans-io 状态机，同步与异步共用；一份配置，七种语言互通。**

denco 是 Rust 的 JSON / MessagePack 编解码框架。它把「解析状态」从 IO 里剥出来：
derive 给你的类型生成一台**与 IO 无关的状态机**，再由驱动层把它接到阻塞 `std::io`、
内存切片、tokio、smol 或 compio 上——**状态机不换，只换宿主**。同一台状态机由一份
`MessageConfig` 描述 wire：JSON 还是 MessagePack、MapName 还是 Array、enum 用哪种
标签、`None` 写 `null` 还是省略，全部是配置，不是新类型、也不是新实现。

这个仓库里的 [`denco_demo/`](denco_demo/) 把它跑成了可复现的证据：
**七种语言 × 四种驱动 × 四个 case 的 112 条 UDS 互操作全部 PASS**，加上 stdio 对照、
取消自检与 compio 自检共 **118 条 PASS / 0 FAIL / 1 SKIP**（唯一 SKIP 是 sync 驱动
无取消令牌的按设计项，见 [`MATRIX.md`](denco_demo/docs/MATRIX.md)）。

开发中（crate 版本 `0.1.0`，未发布）。核心 `no_std`；tokio / smol / compio / buffex
驱动需要 nightly。

---

## 1. 核心：同一台状态机，五种宿主

```rust
use std::alloc::Global;

use abs_denco::de::TrDecoder;
use abs_denco::message::{DecodeCtx, TrDecode};
use denco_macro::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonFormatConfig};

// ① 用户类型：derive 出「编码 / 解码」两台状态机，wire 由配置决定。
#[derive(Clone, Debug, PartialEq, Encode, Decode)]
struct Record {
    id: u64,
    name: String,
    active: bool,
    score: f64,
    tags: Vec<String>,
    meta: Meta,
    note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Encode, Decode)]
struct Meta {
    lang: String,
    weight: u64,
}

// ② 一台与 IO 无关的状态机 + 格式 wrapper：返回可直接喂给任意驱动的 decoder。
fn decoder_for(cfg: JsonFormatConfig) -> impl TrDecoder<Record, Output = Record> {
    let parser = Record::decoder_with_ctx(DecodeCtx::<Global, _>::default_alloc(cfg.message));
    JsonDecoder::new(parser, cfg) // wrapper 持有解码状态与配置，暴露成驱动可用的 TrDecoder
}

// ③ 同一条消息，四个宿主推进同一台状态机（demo 实测的四种；smol 同形）。
let mut win = [0u8; 8192];
let got_sync   = reader.decode(decoder_for(cfg), &mut win)?;                     // std::io::Read
let got_buffex = reader.decode_async(decoder_for(cfg)).await?;                   // abs_buff：设备自带缓冲，无窗口
let got_tokio  = reader.decode_async(decoder_for(cfg), &mut win).await?;         // tokio：窗口由调用方给
let got_compio = reader.decode_async(decoder_for(cfg), vec![0u8; 8192]).await?;  // compio：窗口按值、IoBufMut
```

- 第 ③ 段是**形状对照**：四个分支各自独立编译（不同设备 trait、不同 `use`），但
  `decoder_for(cfg)` 返回的是**同一个类型**——`JsonDecoder<impl TrMessageDecoder<Output = Record>>`，
  驱动只看到 `impl TrDecoder<Record, Output = Record>`。
- 驱动只做「借窗口 → `feed` → 按 `Status` 提交/继续」，不感知 JSON / MessagePack，
  也不感知你用的是哪个运行时。完整实现见
  [`denco_demo/src/protocol.rs`](denco_demo/src/protocol.rs) 的四个薄封装。
- 每处理一条消息**重建一次** decoder：状态机按值 move、无内部可变状态，因此不需要
  `Clone`，错误偏移也不会残留到下一条消息（驱动 future 本身按各 backend 的约定
  是否 `Send`，详见对应模块文档）。
- 编码侧对称：`value.encoder_with_ctx(cfg.message)` 生成 generator，`encode` /
  `encode_async` / `encode_close_async`（异步收尾时 flush + shutdown）由驱动完成。

同一份状态机，五个后端各自只差「字节从哪来、什么时候到」；`denco_demo` 实测其中
四种（`sync` / `buffex` / `tokio` / `compio`），`smol` 由 `abs_denco` 自身测试覆盖：

| 后端 | 设备 | runtime | 取消 |
| --- | --- | --- | --- |
| `driver::sync` | `std::io::Read` / `Write` | 无 | 无令牌（靠设备超时/信号） |
| `driver::buffex` | `abs_buff::TrBuffRead` / `TrBuffWrite`（no_std） | 任意执行器 | `.may_cancel_with(token)` |
| `driver::tokio` | `tokio::io::AsyncRead` / `AsyncWrite` | tokio | 同上 |
| `driver::smol` | `futures_lite::io::AsyncRead` / `AsyncWrite` | 任意执行器 | 同上 |
| `driver::compio` | `compio::io::AsyncRead` / `AsyncWrite` | compio | 同上 |

---

## 2. 同一份模型，七种语言

`denco_demo/peers/` 下是七个**可独立构建**的协议对端，它们与 Rust 侧交换同一个
canonical 语义值。先看它们各自怎么写同一份数据：

### Rust —— 类型即契约，derive 出状态机

见上一节的 `Record`：没有手写解析器，也没有为 JSON / MessagePack 各写一份模型。

### Go —— struct tag + 一次库调用

```go
// denco_demo/peers/go/main.go
type Record struct {
	ID     uint64   `json:"id" msgpack:"id"`
	Name   string   `json:"name" msgpack:"name"`
	Active bool     `json:"active" msgpack:"active"`
	Score  float64  `json:"score" msgpack:"score"`
	Tags   []string `json:"tags" msgpack:"tags"`
	Meta   Meta     `json:"meta" msgpack:"meta"`
	Note   *string  `json:"note" msgpack:"note"` // nil → null
}

data, _ := json.Marshal(record)    // json-null
data, _ := msgpack.Marshal(record) // mp-mapname：uint64 写定宽 0xcf，denco 能解
```

### C++ —— 宏声明布局

```cpp
// denco_demo/peers/cpp/main.cpp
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

msgpack::sbuffer out;
msgpack::pack(out, record); // mp-mapname；换 MSGPACK_DEFINE 就是 mp-array
```

### C# —— 特性声明 key 形状

```csharp
// denco_demo/peers/csharp/Program.cs
[MessagePackObject]
public sealed class MapRecord
{
    [Key("id")]   public ulong Id   { get; set; }
    [Key("name")] public string Name { get; set; } = "";
    // … active / score / tags / meta / note；[Key(0)] 则得到 Array 布局
}

var mp   = MessagePackSerializer.Serialize(record);       // mp-mapname
var json = JsonSerializer.Serialize(record, jsonOptions); // json-null（System.Text.Json）
```

### Java —— 显式 packer，wire 完全可控

```java
// denco_demo/peers/java/src/main/java/lab/peer/PeerJava.java
try (MessagePacker packer = MessagePack.newDefaultPacker(out)) {
    packer.packMapHeader(7);
    packer.packString("id");   packer.packLong(42);
    packer.packString("name"); packer.packString("denco 互操作");
    // … active / score / tags / meta
    packer.packString("note"); packer.packNil();
}
byte[] json = MAPPER.writeValueAsBytes(record); // json-null（Jackson）
```

### TypeScript —— 对象就是 map

```ts
// denco_demo/peers/typescript/src/peer.ts
const record = {
    id: 42, name: 'denco 互操作', active: true, score: 3.5,
    tags: ['rust', 'json', 'msgpack'],
    meta: { lang: 'zh', weight: 7 },
    note: null,
};

const json = Buffer.from(JSON.stringify(record));
const mp   = Buffer.from(encode(record)); // object → map
```

### Python —— dict 就是 map

```python
# denco_demo/peers/python/peer.py
record = {
    "id": 42, "name": "denco 互操作", "active": True, "score": 3.5,
    "tags": ["rust", "json", "msgpack"],
    "meta": {"lang": "zh", "weight": 7},
    "note": None,
}

json_bytes = json.dumps(record, ensure_ascii=False).encode("utf-8")
mp_bytes   = msgpack.packb(record, use_bin_type=True)
```

七段代码形状不同，但交换的是**同一份 wire 语义**。差异被逐条记录、逐条实测：

| 语言 | 差异点（实测） | 判据 |
| --- | --- | --- |
| Go | `uint64` 写定宽 `0xcf`：117 B → denco 101 B | SEMANTIC |
| C++ | `nlohmann::json` 对象按 key 字典序 dump | SEMANTIC |
| C# | `System.Text.Json` 默认把中文转义成 `\uXXXX`：146 B → 137 B | SEMANTIC |
| Java | `packLong` 正数写无符号最小表示；Jackson 默认拒绝未知字段 | SEMANTIC |
| TypeScript | 只演示 `<= 2^53-1` 的安全整数 | SEMANTIC |
| Python | 任意精度整数，实际宽度由 `msgpack` 决定 | SEMANTIC |
| Rust `rmp-serde` | 与 denco 逐字节一致 | **BYTE-EQUAL** |

只有 Rust `rmp-serde` 的 MP 组合承诺字节级；其余语言即使实测字节相同，也只承诺
语义——不把库版本的偶然一致写成契约。完整矩阵见
[`denco_demo/docs/MATRIX.md`](denco_demo/docs/MATRIX.md)。

---

## 3. 配置即 wire

换一种方言，不需要换类型、不需要换 derive、更不需要换驱动——只换一份配置：

```rust
// denco_demo/src/config.rs：case → wire 的唯一映射，编码/解码共用同一份
fn config_for_(case: Case) -> DencoConfig {
    match case {
        Case::JsonNull => DencoConfig::Json(JsonFormatConfig::new(MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Null,
        })),
        Case::MpMapName => DencoConfig::Mp(
            MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null),
        ),
        Case::MpArray => DencoConfig::Mp(MpFormatConfig::array_default()),
        Case::MpEnumH => DencoConfig::Mp(
            MpFormatConfig::map_name_default()
                .with_option_repr(OptionRepr::Null)
                .with_enum_repr(MpEnumRepr::external_name()),
        ),
    }
}
```

四个分支对应四种主流 wire 形态，而 `Record` / `Batch` 类型、状态机、驱动全部不动：

| case | wire 形态 |
| --- | --- |
| `json-null` | JSON object；未知字段/重复 key 报错，`None → null` |
| `mp-mapname` | MP struct = str-key map（对齐 `rmp_serde::to_vec_named`） |
| `mp-array` | MP struct = 位置数组（对齐 `rmp_serde::to_vec`） |
| `mp-enum-h` | MP enum = 外部标签 H（unit 裸名 / payload 单 entry map） |

这就是「跨语言兼容」在 denco 里的含义：**协议是配置，不是每个对端一份手写实现**。
对端只负责按自己语言的惯用写法产出同样的 wire；denco 侧用一份配置同时描述编码与
解码，避免两侧漂移。

---

## 4. 为什么其它语言的库不是这个形状

这不是说其它语言做不到流式/增量解析——很多库都有（`json.Decoder`、
`Utf8JsonReader`、`MessageUnpacker`）。区别在**默认抽象**：

| 维度 | denco | 主流 JSON / MessagePack 库 |
| --- | --- | --- |
| 解析的形态 | sans-io 状态机：`feed(&[u8]) → Status { read, sum }`，可在任意字节边界暂停 | 一次性函数（`Unmarshal([]byte)`、`Serialize(obj)`）或库自带的流式入口 |
| IO 归属 | **调用方**：状态机完全不碰 IO | **库**：函数内部决定读多少、怎么缓冲 |
| 同步 vs 异步 | **同一台状态机**，换驱动即可 | 通常是两套 API，或异步线程里跑阻塞函数 |
| 窗口 / 缓冲 | 调用方给（可复用、零堆分配） | 库内部决定 |
| 取消 | 每个 await 点 `.may_cancel_with(token)` | drop future / 关 socket / 靠超时 |
| `no_std` | 核心 `no_std + alloc` | 多数依赖 `std` 或运行时 |
| wire 契约 | 一份配置描述格式、布局、enum 表示、`None` 表示 | 每个库各自默认，跨语言靠人工对齐 |

`denco_demo` 的七语言对端正好暴露了这件事：它们的序列化代码清一色是「把对象编成
字节」，而「字节从哪来、什么时候到、能不能取消」被各自的库藏起来了。denco 把这三
件事拆开，所以同一份状态机能被同步 IO、内存切片和三种 async runtime 推进；也所以
七个语言可以只对齐一份配置，而不是各自发明一套框架。

---

## 5. 它由什么组成

```text
用户类型 ──derive──▶ parser / generator（sans-io 状态机）
                          │  feed(&[u8]) → Status { read, sum }
              ┌───────────┼────────────┬────────────┐
           sync         buffex        tokio        compio
       std::io::Read   abs_buff    AsyncRead      AsyncRead
```

（示意图只画 demo 实测的四种后端；`smol` 与 `tokio` 同形，复用同一台状态机。）

| crate | 角色 |
| --- | --- |
| [`abs_denco`](abs_denco/) | sans-io 状态机 core（`de` / `en`）+ 消息层（`DecodeCtx` / `TrEncode` / `TrDecode`）+ 驱动层 |
| [`denco_macro`](denco_macro/) | derive 宏：为 `Encode` / `Decode` 生成 parser / generator 与用户入口 |
| [`json_denco`](json_denco/) | JSON 格式 wrapper：token 解析、错误偏移、布局配置 |
| [`mp_denco`](mp_denco/) | MessagePack 格式 wrapper：struct 布局、enum 表示、整数宽度 |
| [`denco_demo`](denco_demo/) | 跨语言互操作 demo（`publish = false`）：四种驱动 × 七种语言 |

---

## 6. 快速开始

```bash
# 默认构建：不拉任何驱动依赖（workspace 基线与 test target 数不变）
cargo build --workspace
cargo test --workspace

# 跑 demo 的完整互操作矩阵（需要 nightly；先构建 driver feature 与六个语言 peer）
denco_demo/scripts/run-all.sh --all-peers
```

单个 Rust 进程调试：

```bash
# 在 denco 仓库根执行
T=$(mktemp -d /tmp/denco-demo-XXXXXX)
.tmp/target-demo/debug/demo_tokio --role server --transport uds \
    --path "$T/uds.sock" --case mp-array
.tmp/target-demo/debug/peer_rmp_serde --role client --transport uds \
    --path "$T/uds.sock" --case mp-array --evidence "$T"
rm -rf "$T"
```

各语言 peer 不经过 `run-all.sh` 也能直接构建/运行，命令见各自目录的 README：
[`go`](denco_demo/peers/go/README.md) ·
[`cpp`](denco_demo/peers/cpp/README.md) ·
[`csharp`](denco_demo/peers/csharp/README.md) ·
[`java`](denco_demo/peers/java/README.md) ·
[`typescript`](denco_demo/peers/typescript/README.md) ·
[`python`](denco_demo/peers/python/README.md)。

---

## 7. 能力与边界

**能做的**

- JSON 与 MessagePack 的 struct / 容器 / enum；`MapName`、`Array`、`MapTag`、
  `NameArray`、`IndexMin`、H 等布局与表示；
- 未知字段 / 重复 key / 字段顺序 / `Option` 表示全部可配置；
- 同一份用户类型同时产出 JSON 与 MP 的编解码状态机；
- 同步、内存设备、tokio、smol、compio 五种宿主；异步路径逐 await 点可取消；
- 解码可借用输入（零拷贝字符串）或按 allocator 分配（`Global` / arena）。

**明确不做 / 不承诺**

- 128 位整数、JSON bytes、时间 / ext、NaN / Inf：跨语言不承诺（见 MATRIX §4）；
- 非 Rust 对端只承诺语义（SEMANTIC），不承诺字节一致；
- UDS 协议以 Linux 为准，Windows 命名管道未做；
- tokio / smol / compio / buffex 驱动需要 nightly（`gen_mcf2` 生成物），
  `driver-std` 不需要；
- `MapTag`（FNV 整数 key 的 denco 私有布局）没有库的默认对应，跨语言矩阵未覆盖；
- git 依赖（`abs_buff` / `cancel_rs`）意味着驱动 feature 暂不能发布到 crates.io。

---

## 8. 文档

- [`dev-notes/README.md`](dev-notes/README.md)：设计摘要索引与 GitHub issue 约定
  （设计讨论走 issue，dev-notes 只留稳定结论）；
- [`denco_demo/README.md`](denco_demo/README.md)：demo 的构建、驱动与验收；
- [`denco_demo/docs/PEER_PROTOCOL.md`](denco_demo/docs/PEER_PROTOCOL.md)：对端 CLI、
  UDS 时序、EOF 边界与证据约定；
- [`denco_demo/docs/MATRIX.md`](denco_demo/docs/MATRIX.md)：case × 对端 × 驱动的
  判据矩阵与不兼容项。

## License

AGPL-3.0-or-later，见 [`LICENSE`](LICENSE)。
