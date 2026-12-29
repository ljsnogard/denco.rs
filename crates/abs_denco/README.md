# abs_denco

`denco`（Decode and Encode）的格式无关抽象层：sans-io 的编解码 trait、复合层（`message`）
的语义原语/错误/配置，以及 derive 生成物与格式产品机之间的公共契约。

本 crate 的 `message` 层只依赖 `core`：token 事件只借出值（`ValueRef`），不分配、不持有
owned 值；具体 wire 格式由 `mp_denco` / `json_denco` 的 token 层实现，用户类型状态机由
`denco_macro` 生成，format wrapper 再把两者组合成 `TrDecoder` / `TrEncoder`。

本 README 重点记录 v0.2 复合层的一个**架构选择**（见 §2–§4）：解码时「谁决定下一个
token 是什么」。这个选择解释了 `message` 模块里为什么会有 `DecodeAction`、`ElemKind`、
`NeedValue { kind }`、`...OrNull` 这些看起来“在表达期待”的类型，也解释了它们的边界在哪。

---

## 1. 分层与职责

```text
驱动（同步 / 异步 IO）
  └─ format wrapper（MpDecoder / MpEncoder / JsonDecoder / JsonEncoder）
       │   只负责把「token 层 + parser/generator」拼成 TrDecoder / TrEncoder
       ├─ token 层（mp_denco / json_denco 的 message/ 模块）
       │   唯一接触字节、窗口、scratch、绝对偏移与格式错误
       └─ 复合层 / 消息层（abs_denco::message）
            ├─ 原语：TokenEvent / ValueRef / FieldKey / DecodeAction / EncodeAction ...
            └─ parser / generator（denco_macro 生成；用户类型状态机）
                只看到语义 token 与动作，不感知 JSON / MessagePack 类型
```

- **token 层**：把字节流解析成语义 token（`TokenEvent`），把 `DecodeAction` 翻译成下一次
  读取；把 `EncodeAction` 写成字节；在 1 字节窗口下跨 `feed` 保存解析状态；给错误附加
  绝对偏移。它知道格式级配置（例如 MP 的 `MpStructLayout`），但不知道用户类型的 schema
  （字段表、是 struct 还是 enum、key 是哪种类型……）。
- **parser / generator**：用户类型一个状态机。parser 消费 `TokenEvent` 并返回
  `DecodeAction`；generator 逐条产出 `EncodeAction` 并接收 `EncodeAck`。二者都不感知
  窗口与 IO。
- **本 crate**：只定义上面两层的公共契约与原语，不实现任何 wire 格式。

---

## 2. 两种解码架构

### 2.1 思路 A（denco 采用）：typed token 事件 + schema 定向读取请求

token 层**不自己判断“下一个值是什么”**。parser 每次消费完一个事件，就返回一个
`DecodeAction`，明确告诉 token 层“下一步读什么”；token 层按这个动作读字节，并发出与该
动作对应的 typed 事件。也就是说，parser 的返回值既是“期待”，也是读取请求：

```text
token 层 ──TokenEvent──▶ parser.on_event ──DecodeAction──▶ token 层（读下一段）
```

事件词表是 schema 形状的（typed）：

```rust
pub enum TokenEvent<'k> {
    StructBegin { count: Option<usize> },
    StructEnd,
    SeqBegin { count: Option<usize> },
    SeqEnd,
    MapBegin { count: Option<usize> },
    MapEnd,
    VariantTag(u32),
    VariantName(&'k str),
    FieldKey(FieldKey<'k>),          // Name / Tag / Index
    Value { kind: TokenKind, value: ValueRef<'k> },  // 每个标量一个 ValueRef 变体
    Null,                            // 容器位置的显式 null（无 kind）
}
```

读取请求也是 schema 形状的，例如：

| 读取请求 | 含义 |
| --- | --- |
| `NeedValue { kind }` | 按目标标量类型解码一个叶子值（含范围检查） |
| `NeedStructBegin { key_width }` | 读 struct 头；按 layout 读 key（固定宽度 tag / 名字 / 位置） |
| `NeedStructBeginOrNull` | 同上，但该位置允许格式显式 null |
| `NeedSeqBegin` / `NeedSeqBeginOrNull` / `NeedSeqEnd` | 数组 / 序列头、尾；`OrNull` 表示允许 null |
| `NeedVariantTag { tag_width }` | 按 schema 的 tag 宽度读 union variant 标识 |
| `NeedFieldOrEnd` | struct 字段位置：key 或 struct 结束 |
| `NeedMapBegin` / `NeedMapBeginOrNull` / `NeedEntryOrEnd { key }` | 自由 map 头（`OrNull` 表示允许 null）；entry 位置（结束或下一个 key） |
| `NeedElemOrEnd { elem: ElemKind, allow_null }` | 元素位置：元素 / 显式 null / 序列结束 |
| `NeedStructEnd` / `Done` / `SkipValue` | 保留 / 解码完成 / 跳过一个完整值 |

其中**元素位置**的析取需要携带“元素是什么形状”，这就是 `ElemKind`：

```rust
pub enum ElemKind {
    Value(TokenKind),               // 叶子：直接解码该标量
    Struct { key_width: TagWidth }, // 嵌套 struct：token 层 push Struct 帧
    Seq,                            // 嵌套序列 / enum union：push Seq 帧
    Map,                            // 嵌套自由 map（如 Vec<BTreeMap<..>>）：push Map 帧
}
```

`ElemKind` 不是事件校验器，而是“元素位置的读取参数”：token 层据此决定 push 哪种容器帧、
是否按固定宽度读 key、以及 MP 的 end 如何按 count 合成。`allow_null` 则是同一个请求上的
可空许可。

`DecodeAction` 的设计约定（`dev-notes/2026-12-04-v0.2-design.md` §2.7）：**状态机一次只
产出一个动作；需要表达“下一个 token 可能是 A 或 B”时，不引入动作集合（`Vec<Action>` /
候选集），而是把有限、语义明确的析取预先命名成一个动作**，由 token 层用格式知识做 O(1)
派发（JSON peek 首字节；MP 看容器帧计数），无回溯。

在这套架构里，`on_event` 的 `UnexpectedToken` / `WrongType` 等错误是**契约防御**：正常
情况下 token 层只产生被请求的事件，不会“喂错”；真正与 wire 不符的错误（非法 tag、数字
越界、语法错误）在 token 层读字节时就报，并且带精确偏移——此时 parser 根本还没收到事件。
所以“期待”不能靠 on_event 事后校验，必须在读取前告诉 token 层。

### 2.2 思路 B（denco 未采用）：自描述 token 层 + 通用事件 + parser 解释

另一种做法是让 token 层**自描述**：它不看 schema，只按字节产出通用事件，由 parser 自己
按 schema 解释。示意事件词表（非本项目实现）：

```text
Null / ObjectBegin { entries } / ObjectEnd
ArrayBegin { count } / ArrayEnd
Key(通用值)                     // 任意 map / struct 的 key，token 层不区分 Tag/Name
Value(通用标量 或 原始 span)      // 数字 / 字符串 / 字节串的规范或原始表示
```

- parser 收到 `ArrayBegin` 后，按自己的 schema 决定它代表 struct（位置字段）、seq、
  enum union 还是嵌套 Vec；收到 `Key` 后自己匹配 tag / 名字。
- 数字按规范类型（例如统一 `i128`/`f64`）或原始 span 交给 parser，parser 再转换成目标
  类型并做范围检查。
- 这种模型类似 serde 的 `Deserializer` + 动态/规范值：token 层完全 schema 无关，
  `on_event` 收到与 schema 不符的通用事件时报错——也就是“期待 map，却 feed 了别的，
  生成器报错”的做法。

如果采用思路 B，`ElemKind`、`...OrNull`、`NeedValue { kind }`、`NeedVariantTag { tag_width }`
这些“期待/读取参数”**都可以不存在**，因为 token 层不需要知道 schema；代价与边界见 §4。

---

## 3. 真实场景对比

以下例子的 wire 字节均由本项目当前实现（MP/JSON 产品机 + derive）真实编码得到。

### 3.1 MP Array 布局：`0x92` 是 struct 还是 seq？

```rust
#[derive(Encode, Decode)]
struct Inner { a: u64, b: bool }

#[derive(Encode, Decode)]
struct Outer { xs: Vec<Inner> }
```

用 `MpFormatConfig::array_default()`（`MpStructLayout::Array`）编码
`Outer { xs: [Inner { a: 1, b: true }, Inner { a: 2, b: false }] }`：

```text
91                  Outer：定长 array（1 个字段）
92                  xs：array（2 个元素）
92 01 c3            Inner#0：array（2 个字段）a=1, b=true
92 02 c2            Inner#1：array（2 个字段）a=2, b=false
```

**思路 A 的走向**：`xs` 的字段形态是 `Vec<用户类型>`。父机不知道 `Inner` 是 struct 还是
enum，于是先创建子机并调用 `child.start()`，得到 `NeedStructBegin { key_width: U16 }`，
再把它映射为：

```rust
DecodeAction::NeedElemOrEnd {
    elem: ElemKind::Struct { key_width: TagWidth::U16 },
    allow_null: false,
}
```

token 层收到后，在元素位置读到 `0x92`，因为 `elem = Struct` 而 push **Struct 帧**、发
`StructBegin { count: Some(2) }`；随后按位置发 `FieldKey::Index(0/1)`，entries 用尽时按
count 合成 `StructEnd`（MP 没有 end tag）。父机把事件路由给子机，子机 Done 后 `finish()`
取回 `Inner`，再推入 `Vec`。

如果该字段换成 `Vec<u64>`，父机返回 `ElemKind::Value(TokenKind::U64)`，token 层直接读
叶子；换成 `Vec<Vec<u64>>` 是 `ElemKind::Seq`，push Seq 帧。**同一位置的不同形状，由
parser 的动作告诉 token 层。**

**思路 B 的走向**：token 层读到 `0x92` 只会发通用的 `ArrayBegin { count: Some(2) }`；
parser 因为 schema 知道这是 `Inner`，按位置消费两个元素（必要时由 token 层泛化地发
位置 key，或 parser 自己数位置）。token 层不需要 `StructBegin`/`SeqBegin` 的区分、也不
需要 `key_width`；`ElemKind` 不需要存在。

**差异的本质**：`0x92` 的字节只说明“这是一个 2 元数组”。A 通过 parser 的动作把它变成
typed 事件（Struct 帧 + 位置 key + count 合成 end）；B 把它留在通用事件层，让 parser
解释。两种方式都能流式读，只是信息（schema 形状）放在不同位置。

### 3.2 MP MapTag + 自由 map：`0x81` 的 key 协议

```rust
#[derive(Encode, Decode)]
struct Foo { v: u64, m: BTreeMap<u64, u64> }
```

用 `MpFormatConfig::map_tag_default()`（`MpStructLayout::MapTag` + `TagWidth::U16`）编码
`Foo { v: 7, m: { 0x1234: 9 } }`：

```text
82                     Foo：map（2 个字段）
cd 40 c9  07           v 的固定宽度 u16 tag + 值 7
cd 2f 78               m 的固定宽度 u16 tag
81                     m：自由 map（1 个 entry）
cd 12 34  09           key = 0x1234（MP uint16），value = 9
```

**思路 A 的走向**：

1. `NeedStructBegin { key_width: U16 }`：token 层按 `MpStructLayout::MapTag` 读固定宽度
   key，发 `FieldKey::Tag(0x40c9)` 等；
2. 命中 `m` 后，parser 返回 `NeedMapBegin`：token 层读 `0x81`，push **Map 帧**、发
   `MapBegin { count: Some(1) }`；
3. parser 返回 `NeedEntryOrEnd { key: TokenKind::U64 }`：token 层把 `cd 12 34` 当作
   **通用 u64 值**读出（4660），发 `TokenEvent::Value { kind: U64, .. }` 作为 key；
   value 的动作再由 parser 给出（这里是 `NeedValue { kind: U64 }`）。

struct 字段 key（固定宽度 tag）与自由 map key（任意值）是**两种不同的 key 协议**；token
层知道 layout，但“这个位置是 struct 还是自由 map”是 schema 信息，只能由 parser 的动作
区分。

**思路 B 的走向**：token 层对两种 map 都只能发 `MapBegin` + 通用 `Key(Value)` 事件；
parser 自己拿 tag 数值/名字去匹配字段，或把通用 key 值放进 `BTreeMap`。token 层不需要
`FieldKey::Tag/Name`、也不需要 `NeedStructBegin { key_width }`。

JSON 版本（`{"v":7,"m":{"4660":9}}`）同理：A 的 `NeedEntryOrEnd { key: U64 }` 让 token
层把 key 字符串 `"4660"` 按十进制解析成 u64（带范围检查）；B 让 token 层发 key 字符串、
parser 自己解析。

### 3.3 类型化叶子与范围检查：`u8` 收到 300

- **A**：`NeedValue { kind: U8 }` 要求按目标类型解码。MP 的 `cd 01 2c`（uint16 300）会
  被 token 层按 u8 解析并报 `MpDecodeKind::OutOfRange`（带偏移）；JSON `{"v":300}` 同样
  由 token 层按 u8 解析十进制并报 `JsonDecodeKind::OutOfRange`。**parser 根本收不到
  `Value` 事件**，错误在 token 层、离字节最近的地方发生。
- **B**：token 层发通用的 `Value(Int(300))`（或原始数字 span），parser 转成 u8 时报
  schema 错误；错误种类、偏移归属、错误信息都要重新设计。u128 的 wire 映射（MP `bin(16)`
  大端 / JSON 十进制文本）在 A 里由 `TokenKind` 在 token 层完成；B 需要 canonical 载体或
  parser 重新解析。

union tag 宽度也是同一类信息。MP 的 `["A",[1,2]]`：

```text
92                     union：2 元 array
cd f6 cc               schema 的 TAG_WIDTH=U16 决定的固定宽度 variant tag
92 01 02               payload：Vec<u64> [1, 2]
```

A 用 `NeedVariantTag { tag_width }` 让 token 层按 schema 的宽度读并校验 tag marker；B 直接
读通用 uint 让 parser 比较 tag 数值。

### 3.4 `Option<map/array>`：null 与空容器的区分

wire 上 `None` 与 `Some(空容器)` 是**不同**的 token：

```text
None                 -> MP 0xc0 / JSON null
Some(空 map)          -> MP 0x80 / JSON {}
Some(空 array)        -> MP 0x90 / JSON []
```

- **A**：解码到该位置时，parser 需要返回一个“允许 null 的读取请求”。目前已有
  `NeedStructBeginOrNull` / `NeedSeqBeginOrNull` / `NeedMapBeginOrNull`：token 层先 probe
  格式显式 null，是则发 `TokenEvent::Null`，否则按对应 begin 继续。`Option<[T; N]>` 复用
  `NeedSeqBeginOrNull`（parser 用 `SeqBegin { count }` 校验长度），不需要新动作；只有
  `Option<map>` 需要独立的 map 版本，因为 `NeedMapBegin` 在 `0xc0`/`null` 上会直接报格式
  错误——在 parser 收到任何事件之前。
  **编码方向不需要新动作**：`None` 写 `WriteValue { kind: Unit, value: Null }`（或在
  `OptionRepr::Absent` 下省略），`Some(空 map)` 写 `WriteMapBegin { count: 0 }`，现有
  `EncodeAction` 已能表达。
- **元素位置的 map**：`Vec<BTreeMap<K, V>>` 的元素形状是自由 map，用
  `ElemKind::Map` 让 token 层读普通 map 头（MP 不受 struct layout 影响）并 push Map 帧；
  解析入口仍由 parser 的 `NeedMapBegin` 语义（`MapBegin` 事件后接 `NeedEntryOrEnd`）驱动。
- **B**：token 层自己就能读到 `null` 或 `ObjectBegin`/`ArrayBegin`，parser 解释成
  None/Some；`...OrNull` 全部消失。

这段也说明：A 里的 `...OrNull` 不是“期待检查器”，而是“这个位置允许 null，先 probe”的
读取许可。

### 3.5 1 字节窗口与无回溯

- **A**：动作在跨 feed 之前就确定了下一段要读什么（例如 MP `0xdc` 是 array16 头，还要读
  2 字节长度；标量数字要看到边界字节）。token 层的跨 feed 状态（容器头解码器、叶子解码
  器、`SkipValue` 状态）与 parser 的动作一一对应，不需要“读错再回退”。1 字节窗口下每个
  动作都可以安全地“未完成 → 继续 feed”。
- **B**：也可以流式（自描述头逐字节读），但通用事件模型要携带更多信息，parser 需要更多
  状态解释；错误定位与断点状态的归属更复杂。

---

## 4. denco 的选择与理由

**denco v0.2 选择的是思路 A：typed token 事件 + schema 定向读取请求**；明确不采用思路 B
的自描述 token 层。

这套选择在代码里的落点：

- `abs_denco::message`：typed 事件/动作/错误/配置（本 crate）；
- `mp_denco`/`json_denco` 的 `message` 模块：token 层——按动作读 typed token、维护容器
  帧与计数、合成 end、报格式错误与偏移；
- `denco_macro`：为每个用户类型生成 schema 状态机（parser 的
  `start/on_event/finish`，generator 的 `next/ack`）；
- format wrapper：把 token 层与 parser/generator 组合成 `TrDecoder` / `TrEncoder`，
  驱动只接触这两层。

选择理由（按重要性）：

1. **零拷贝 typed 解码**：`ValueRef` 只借出目标类型的值（或输入 span / scratch），parser
   直接落到用户类型的槽；没有动态值树，也没有“先解析成通用值再转换”的二次解析。
2. **类型/范围检查在最接近字节处完成**：token 层按 `TokenKind` 精确解析并带偏移报错
   （u8 越界、JSON 十进制、MP `bin(16)`、char 校验等）；parser 只做 schema 语义错误
   （未知/重复/缺失字段、未知 variant、容器计数不符、顺序违规）。错误归属清晰。
3. **MP 的 typed 帧/键语义需要 schema**：Array 布局的 struct 与 seq 共用 array 头；
   MapTag/MapName 的 struct 与自由 map 共用 map 头；`FieldKey::Tag/Name/Index`、按 count
   合成 `StructEnd` 都是 schema/layout 决定的。A 把这些形状作为读取请求交给 token 层；
   B 则要把这些语义下放到 parser，并改用通用 key 事件。
4. **no_std / 无分配 / 性能**：事件是 `Copy` 的小枚举，无动态分发、无临时 Value 树；
   动作即 read-ahead 计划，配合 1 字节窗口与无回溯，适合高吞吐、可取消的异步编解码。
5. **契约清晰**：parser 的 `UnexpectedToken`/`WrongType` 只是防契约破坏（正常 action 流
   不会产生 mismatch）；wire 错误在 token 层报并带偏移。B 的“先 feed 再报错”则要求通用
   事件模型，错误归属与偏移需要重设计。

代价与边界（同样重要）：

- `DecodeAction` 的变体较多（每类 begin/end、若干命名析取各一个），`ElemKind`、
  `...OrNull`、`NeedValue { kind }`、`NeedVariantTag { tag_width }` 都是这套选择的
 必然产物，而不是可有可无的装饰；它们都是“读取请求参数”。
- 新增容器形态可能要求扩动作面。例如 map 作为序列元素（`Vec<BTreeMap<..>>`）需要
  `ElemKind` 能表达 map；这是公共封闭枚举的 breaking 扩展，发版前需要评估。
- 思路 B 仍是有效的替代方向（serde 风格的 Deserializer + 动态/规范值）。如果未来要转向
  它，会改动 `TokenEvent`/`ValueRef`/产品机/derive 生成物，并与 P3 的借用/arena 契约耦合，
  属于架构级变更，不是局部优化。v0.2 的决策记录见
  `dev-notes/2026-12-04-v0.2-design.md` §2.7 与
  `dev-notes/2026-12-05-p2-containers-and-allocator.md` §1。

一句话总结：

> 在 denco 里，`on_event` 的返回值就是“期待”，但这个期待不是用来事后校验事件的，而是
> 用来在读取前选择下一个 token 的解析路径。`ElemKind`/`...OrNull`/`NeedValue { kind }`
> 是这条路径的形状参数；如果换成自描述 token 层，这些参数会消失，但代价是通用事件模型与
> 解析/校验职责的重新划分——那是另一个架构，而不是删掉一个枚举。

---

## 5. 继续阅读

- 原语/错误/配置/双 trait：`src/message/`
- message 层设计与迁移：`dev-notes/2026-12-05-message-layer-public-api.md`
- 主设计与析取动作约定：`dev-notes/2026-12-04-v0.2-design.md` §2.7
- 容器与 Map 协议：`dev-notes/2026-12-05-p2-containers-and-allocator.md`
- token 层实现：`crates/mp_denco/src/message/`、`crates/json_denco/src/message/`
- 生成器：`crates/denco_macro/`

---

## 可选 feature：`type-id`

`type-id`（默认关闭）提供**结构化类型指纹**，用于给线上 DTO 生成跨 crate、跨编译
顺序稳定的 ID；`type-id-murmur3` 把默认的 FNV-1a 32/64/128 切换为 Murmur3
x86_32 / MurmurHash64A / x64_128（同一 workspace 只能选一种哈希）。

```toml
[dependencies]
abs_denco = { path = "../abs_denco", features = ["type-id"] }
denco_macro = { path = "../denco_macro", features = ["type-id"] }
```

两个 crate 的 `type-id` feature 必须同时开启。开启后：

- `abs_denco::type_id` 提供 `TrHasTypeId`（`TYPE_ID_128` / `TYPE_ID_64` /
  `TYPE_ID_32` / `TYPE_NAME`）、`TrTypeId`、`path_id_32/64/128`、
  `TypeIdEntry` / `TypeIdConflict` / `check_unique` / `denco_type_ids!`、
  `TYPE_ID_VERSION` 与 `HASH_ALGORITHM`；
- `#[derive(denco_macro::TrHasTypeId)]` 为具名 struct / enum 生成三宽度 impl；
- 三个宽度各自用原生宽度哈希，互不为截断；规范输入为 **v2**：
  `Vec<u8>` / `&[u8]` / `Box<[u8]>` 归一到 `bytes`，`#[denco(tag)]` /
  `#[denco(tag_width)]` 不参与；
- `type-id` 条件下 `abs_str` 是可选依赖，`abs_str::String<A>` 与 `str` 同 ID。

完整语法、稳定性契约与验收标准见 GitHub issue
[#8](https://github.com/ljsnogard/denco.rs/issues/8) 与
`dev-notes/2026-12-08-type-id-restore.md`。
