# P2 前置设计：ElemKind、通用容器与 allocator

> **当前结论**（2026-12-05 讨论）：
>
> 1. 序列元素形态用独立的 `ElemKind { Value(TokenKind), Struct{key_width}, Seq }`
>    扩展 `DecodeAction::NeedElemOrEnd`（**已拍板，采用该方案**），**不**往
>    `TokenKind` 加 `Mixed/Obj/Enum`；
> 2. 通用 Map/Seq 支持标准库容器：带 Allocator 泛型参数的容器
>    （`Vec<T,A>`、`BTreeMap<K,V,A>`、`HashMap<K,V,S,A>` 等）**以及**数组/切片
>    （`[T; N]`、`&[T]`/`&mut [T]`、`Box<[T],A>`/`Rc<[T],A>`/`Arc<[T],A>`）。
>    **修正**：数组/切片没有 allocator 参数，但 DecoderCtx/Decoder 持有 arena
>    或 Global 可提供存储（数组在栈上，切片借用 arena/Global），不支持它们会让
>    denco 能力残缺；具体所有权路线见 §2.1（数组 = 定长 owned；`&[T]` 编码
>    借用输入；`&[T]`/`&mut [T]` 解码走 P3 arena/placement；`Box<[T],A>` 等
>    owned 切片容器归 P2）；
> 3. `Option<用户类型>` 不需要新 trait：父机在字段位置调用子机 `start()`，把返回
>    的 `NeedStructBegin{key_width}` / `NeedSeqBegin` 改写为对应的 `...OrNull`
>    动作即可；元素位置才需要 `ElemKind` 的 `allow_null`（容器位置 null）；
> 4. allocator 分两步：P2 假设具体 allocator 实现 `Default`，生成代码按用户声明
>    的 `A` 参数化并用 `A::default()` 构造输出；P3 再由 decoder/arena 上下文
>    提供 allocator 实例（arena 投影），不把用户的 `A` 静默替换成框架自有类型。

## 1. ElemKind：序列元素形态扩展

### 1.1 现有设计中最近的部分

现有原语里与「元素位置析取」最接近的是两个东西：

- `DecodeAction::NeedElemOrEnd { kind: TokenKind, allow_null: bool }`（主设计
  §2.7、`2026-12-05-message-layer-public-api.md` §3）：未知长度序列的元素位置，
  元素是**一个 leaf**（`TokenKind`），`allow_null` 支持 `Vec<Option<leaf>>` 的
  显式 null；
- `DecodeAction::NeedStructBeginOrNull { key_width }` /
  `NeedSeqBeginOrNull`：**字段位置**的容器型 `Option<容器>` 析取（先探测格式
  显式 null，再按 begin 继续）。

两者都是「命名、有限、可由格式 lookahead 判定、无回溯」的析取动作，符合主设计
§2.7 的约定。`ElemKind` 是这两者的**元素位置推广**：把「leaf / 显式 null /
结束」扩展为「leaf / 嵌套容器 begin / 显式 null / 结束」。

需要区分两个不同的问题（这是理解 `Option<用户类型>` 与 `Vec<用户类型>` 关系的
关键）：

| 问题 | 说明 | 解决方式 |
|---|---|---|
| **形状发现**：父机不知道子机是 struct 还是 enum | 宏只看到类型路径，看不到子类型定义 | 父机在需要时调用子机 `start()`，按返回的 begin 动作得到形状；**`Option<用户类型>` 与 `Vec<用户类型>` 完全相同**，都不需要 dyn/trait |
| **位置析取面**：目标位置的动作能否表达「容器 begin 或结束/null」 | 字段位置已有 `NeedStructBeginOrNull`/`NeedSeqBeginOrNull`；元素位置只有 leaf 版 `NeedElemOrEnd{TokenKind}` | `Option<用户类型>` 可直接复写为已有 `...OrNull` 动作；`Vec<用户类型>` 需要给元素位置补「容器 begin」形态（即 `ElemKind`，或等价的 begin-or-end 动作） |

也就是说：`Vec<Inner>` 与 `Option<Inner>` 的**形状发现机制一样**；差别只在
「元素位置」缺少一个能携带容器 begin 的析取动作。这是动作面的扩展，不是
schema 信息缺失，更不是能力上做不到。

### 1.2 现有动作为什么不够

`NeedElemOrEnd { kind: TokenKind, allow_null }` 能表达的信息只有：

1. 元素是某个 **leaf** 类型（token 层直接解码该标量）；
2. 元素位置是否接受显式 null（仅 leaf Option 语义）。

对于 `Vec<Inner>`、`Vec<Kind>`（enum）、`Vec<Option<Inner>>`：

- 元素是**嵌套用户类型**，wire 上是独立的 map / array 容器；token 层必须先读
  容器头，并把 `StructBegin{count}` 或 `SeqBegin{count}` 事件交给 parser 的子机，
  不是发一个 `Value`；
- token 层不能从 `TokenKind` 推断该读 map 还是 array：这是 schema/子机形状的
  信息。让 token 层知道 struct/enum 会违反「token 层只读格式、不参与 schema」
  的分层；
- 显式 null 的表示也不同：leaf Option 元素发 `Value{kind, ValueRef::Null}`
  （kind 携带 T 的类型信息）；容器型 `Option<Inner>` 元素应发
  `TokenEvent::Null`（无 kind，与字段位置的容器 Option 一致）。一个
  `allow_null: bool` 无法同时表达两种 null 事件。

因此现有动作**没有地方**携带「元素是嵌套容器、其 begin 形状是什么」的信息，
只能新增动作或扩展动作载荷。

补充：这个形状本身**不需要静态知道**——父机可以从子机 `start()` 取到
（`NeedStructBegin{key_width}` / `NeedSeqBegin`），再填进扩展后的动作载荷，
与 §3 的 `Option<用户类型>` 是同一个模式。`Vec<Inner>` 之所以需要改动作面，
是因为元素位置的析取动作没有容器形态，而不是因为父机拿不到形状。

### 1.3 为什么不给 `TokenKind` 加 `Mixed/Obj/Enum`

- `TokenKind` 是**leaf 值**的语义种类，与 `ValueRef` 载荷一一对应（`NeedValue`
  也用它）；容器不是 leaf，加了会破坏 1:1 对应，要么给 `ValueRef` 加容器
  载荷（违背 ValueRef-only / 借用契约），要么出现永远不用的变体；
- struct/enum 的区分对 token 层没有意义：token 层只需要知道读 map 头还是
  array 头；这个形状由 parser 的子机 `start()` 给出，不需要编码进 leaf 种类；
- 会污染 `NeedValue`、`Option` leaf 路径与 derive 的类型映射。

### 1.4 推荐形状

```rust
/// 未知长度序列的元素形态（固定 arity 仍用 NeedSeqBegin/NeedSeqEnd）。
pub enum ElemKind {
    /// leaf 元素：token 层直接解码该标量。
    Value(TokenKind),
    /// 嵌套 struct：token 层按 layout 读 map 头（MP MapTag/MapName）或 array 头
    /// （MP Array），push Struct 帧，发 StructBegin{count}。
    Struct { key_width: TagWidth },
    /// 嵌套序列 / enum union：读 array 头，push Seq 帧，发 SeqBegin{count}。
    Seq,
}

pub enum DecodeAction {
    // ... 其它动作不变 ...
    NeedElemOrEnd { elem: ElemKind, allow_null: bool },
}
```

`allow_null` 的语义按 `ElemKind` 分流（在文档/测试中明确）：

| `elem` | 正常元素 | `allow_null` 时的显式 null | 容器结束 |
|---|---|---|---|
| `Value(kind)` | token 层解 `kind`，发 `Value{kind, 值}` | `Value{kind, Null}`（沿用旧语义） | 发 `SeqEnd` |
| `Struct{key_width}` | 读容器头，发 `StructBegin{count}`，push struct 帧 | `TokenEvent::Null` | 发 `SeqEnd` |
| `Seq` | 读容器头，发 `SeqBegin{count}`，push seq 帧 | `TokenEvent::Null` | 发 `SeqEnd` |

- MP：`entries >= count` 合成 `SeqEnd`；显式 null 是 `0xc0`；容器头按 layout。
- JSON：peek `]`/`,` 判结束；`null` 判显式 null；`{`/`[` 判 struct/seq begin；
  `StructBegin{count: None}`。
- 空序列：`SeqBegin{count:0}` 后立即 `SeqEnd`，沿用现有路径。

### 1.5 parser / derive 侧如何产生 ElemKind

元素类型的 schema 是静态的，derive 可以按 Rust 类型生成不同的元素处理：

- `Vec<leaf>` / `Vec<Option<leaf>>`：`ElemKind::Value(kind)`，`allow_null` 对应
  元素 Option（**向后兼容旧行为**，现有产品机测试可直接保留）；
- `Vec<Inner>`：进入元素位置时先**惰性创建子机**并调用 `child.start()`，把返回
  的 begin 动作映射为 `ElemKind`：
  - `NeedStructBegin{key_width}` → `ElemKind::Struct{key_width}`；
  - `NeedSeqBegin` → `ElemKind::Seq`（enum union / 嵌套 Vec）；
  - 其它（防御）→ `UnexpectedToken`。
  收到 `StructBegin`/`SeqBegin` 后路由给子机；子机 `Done` 时 `finish()` 取
  `Output` 推入容器，再创建**下一个**子机并返回 `NeedElemOrEnd`。
  子机类型是 RPIT opaque，父类型已对子机类型泛型；父机生成代码知道字段类型
  路径，可以直接再调用 `<Inner>::denco_decoder(&config)` 重新构造，类型参数会被
  统一为同一个 opaque 类型，**不需要工厂 trait、也不需要 dyn**。
- `Vec<Option<Inner>>`：同样的 `ElemKind::{Struct,Seq}` + `allow_null = true`；
  `TokenEvent::Null` 时推入 `None`，容器 begin 时交给子机。
- `Vec<Vec<T>>` / `Vec<Option<Vec<T>>>`：`ElemKind::Seq` 但元素本身不是用户类型，
  需要派生侧生成一个内联 seq 子状态机（或无用户的 `NeedSeqBegin` 组合）；
  属 P2 后段，wire 原语先支持。
- 固定 arity（tuple variant 的 payload）继续用 `NeedSeqBegin`/`NeedSeqEnd`，
  不进 `ElemKind`。

### 1.6 破坏面与迁移

- `DecodeAction::NeedElemOrEnd` 的字段类型从 `TokenKind` 改为 `ElemKind`：
  **breaking**（公共封闭枚举），需要团队确认（AGENTS.md §1）。
- 需要同步：MP/JSON 产品机的 `NeedElemOrEnd` 分支、derive 的元素生成、
  既有手写 parser 测试（`message_mp_`/`message_json_`/`scalar_*` 中构造
  `NeedElemOrEnd{kind,..}` 的位置）。
- `TokenKind`、`ValueRef`、`NeedValue` 不变；leaf 元素语义不变。
- 备选方案：新增独立动作，保留 `NeedElemOrEnd` 给 leaf，例如
  `NeedStructBeginOrEnd { key_width, allow_null }` /
  `NeedSeqBeginOrEnd { allow_null }`（与字段位置 `...OrNull` 命名对称），或
  一个 `NeedElemBeginOrEnd { begin: BeginKind, allow_null }`。语义表与
  `ElemKind` 相同，只是把「元素或结束」拆成多个动作；缺点是元素位置出现多个
  名字相近的析取动作、parser 需按元素类型分派，且公共动作集合变大。
  若 lead 更偏好「不改旧动作」，可采用该方案。
- 不能做成「形状无关的元素位 action，由 token 层 peek 首字节决定读 map 还是
  array」：MP 的 struct layout 是格式级配置（`MpStructLayout::Array` 时嵌套
  struct 也以 array 头开始），与 enum union 的 array 头字节上不可区分；
  token 层必须由 parser 的 begin 形状（`ElemKind`）才知道 push struct 帧还是
  seq 帧、以及 key_width。JSON 的 `{`/`[` 虽可 peek 区分，但 MP 不行，
  不能作为统一方案。

## 2. 通用 Map / Seq 的范围

### 2.1 决策

### 2.1 支持范围

P2 的**实际落地状态**（截至 `0b598ec`；「待做」列给出后续阶段）：

**（A）标准容器**：

| 类别 | 支持列表 | 实现状态 |
|---|---|---|
| 序列 | `Vec<T, A>`、`VecDeque<T, A>`、`LinkedList<T, A>`、`BinaryHeap<T, A>` | 已实现（leaf / 用户类型元素；`A` 用 `Default` 构造） |
| Map | `BTreeMap<K, V>`、`HashMap<K, V, S>` | 已实现（K = String/整数；V = leaf / 用户类型；含 allocator 的 BTree 变体待 P3） |
| Set | `BTreeSet<T>`、`HashSet<T, S>` | 已实现（leaf / 用户类型元素；去重由容器语义完成，不报重复错误） |
| 包装 | `Box<T>`、`Box<T, A>`、`Rc<T>`、`Arc<T>` | 已实现（T = leaf / 用户类型；Rc/Arc 的 allocator 参数待 P3） |

**（B）数组 / 切片**：

| 形态 | 方向 | 存储/所有权 | 阶段 |
|---|---|---|---|
| `[T; N]` | 编码 + 解码 | 栈上 owned，定长 arity；解码要求恰好 N 个元素，不做 allocator 分配（leaf 与用户类型元素均已实现） | P2 已实现 |
| `&'v [T]` | 编码 | 借用用户输入，无分配（生命周期泛型；leaf 与用户类型元素均已实现；`&[u8]` 映射 Bytes，与 `Vec<u8>` 一致） | P2 已实现（编码） |
| `&'v mut [T]` | 编码 | 借用用户输入，无分配（同上） | P2 已实现（编码） |
| `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>` | 编码 + 解码 | owned 切片容器，`A: Allocator + Default`（P2 假设）/ P3 上下文供给（leaf 与用户类型元素均已实现；`T = u8`→Bytes） | P2 已实现 |
| `&'a [T]` | 解码 | 输入 span 零拷贝仅当元素可直接借用（`[u8]` 等）；一般情形由 decoder 的 arena 分配后借出（P3） | P3 |
| `&'a mut [T]` | 解码 | placement / arena（P3） | P3 |

- 数组/切片的元素可以是 leaf，也可以是已派生用户类型；数组是**固定 arity**
  路径：`NeedSeqBegin` + 每个位置由元素 schema 决定 `NeedValue` 或子机 begin，
  不需要 `ElemKind` 的 end 析取；空数组 `N = 0` 直接 `SeqBegin/SeqEnd`。
- 切片解码不能凭空产生 `&'a [T]`：必须由输入 span 或 arena 提供存储。P2 提供
  `Box<[T],A>`/`Rc<[T],A>`/`Arc<[T],A>` 作为 owned 切片产物。
- `std::string::String` 没有 allocator 泛型参数，**不用**；字符串用
  `abs_str::String<A>`（已有 allocator 三级约定）。
- `Cow<'a, T>` 没有 allocator 参数，不列入 P2 容器表。
- `BinaryHeap` 的 wire 是数组；解码后可接受任意顺序，编码按堆内部迭代顺序写出，
  **roundtrip 不保证元素顺序相等**（语义上是集合）。
- 集合重复元素：`HashSet`/`BTreeSet` 天然去重，P2 不把重复视为错误（
  `DuplicatePolicy` 只作用于 struct 字段）。

**feature 门控结论（P2）**：`abs_denco` 的旧 feature（`alloc-collections` /
`rc` / `cow` / `std` / `str_alloc`）是 v0.1 遗留、当前不再控制任何实现；
message 层的 derive 生成物统一通过 `abs_denco::allocator` re-export 引用
`alloc` 容器（无条件可用），std 的 `HashMap`/`HashSet` 直接引用
`::std::collections::*`——**只有使用这些字段的用户 crate 需要 std**。
因此 P2 不为消息层容器新增 feature；P3 若需要 `no_std + hashbrown` 等价实现，
再引入独立 feature（不破坏现有路径）。

**allocator 现状与限制**：

- `Vec<T, A>`、`Box<T, A>`、`VecDeque/LinkedList/BinaryHeap<T, A>`（以及
  `Box<[T], A>`/`Rc<[T], A>`/`Arc<[T], A>`）按用户声明的 `A` 参数化，解码用
  `A::default()` 构造；`Rc<T, A>`/`Arc<T, A>`/`Rc<[T], A>`/`Arc<[T], A>` 的
  自定义 allocator 需要用户 crate 的 nightly `allocator_ext`（P3 收口）。
- `BTreeMap<K, V, A>`/`BTreeSet<T, A>` 的自定义 allocator 仍是 nightly
  `btreemap_alloc`，P2 只支持默认 allocator（P3）。
- `HashMap`/`HashSet` 的 hasher `S` 用 `Default` 构造（默认 `RandomState`）；
  第三个 allocator 参数 P2 未纳入。

### 2.2 Map 的 key 协议（已拍板：方案 2「通用 key」）

**已拍板（2026-12-05）**：采用方案 2「通用 key」。理由：

- 方案 1（受限 key）无法表达 `HashMap<K, V>` 的任意 `K`：JSON 下整数 key 需要
  转字符串策略，且 `FieldRef.name` 是 `&'static str` 的 schema 字段身份，不能
  承载运行时任意字符串 key；
- 方案 2 的 key / value 都用语义 token 表达，JSON 侧把 key 限制为字符串并在
  token 层做整数解析/格式化，MP 侧 key 与 value 都是普通 MP 值。

最终动作形状（公共封闭枚举，新增变体属于 breaking，0.x 接受）：

| 方向 | 原语 | 语义 |
|---|---|---|
| 解码 | `DecodeAction::NeedMapBegin` | 读自由 map 头：JSON `{`、MP `fixmap/map16/map32` |
| 解码 | `DecodeAction::NeedEntryOrEnd { key }` | entry 位置：可能是 map 结束，也可能是下一个 key；`key` 只支持 `String` 与整数 kind |
| 事件 | `TokenEvent::MapBegin { count }` | JSON `None`、MP `Some(len)` |
| 事件 | `TokenEvent::MapEnd` | JSON 由 `}` 合成、MP 由 `entries == count` 合成 |
| 编码 | `EncodeAction::WriteMapBegin { count }` / `WriteMapEnd` | JSON `{` / `}`；MP map 头 / 无字节（仅 ack） |
| 编码 | `WriteEntryBegin { kind, value }` / `WriteEntryEnd` | 写 entry 的 key（`kind/value` 语义 = key）；value 容器随后由 `WriteSeq*` / `WriteStruct*` / `WriteMap*` 写出，最后 `WriteEntryEnd` 收尾 |
| 编码 | `WriteEntry { key_kind, key, value_kind, value }` | 一次写 entry 的 key 与 leaf value |
| ack | `EncodeAck::{MapBegin, MapEnd, EntryBegin, EntryEnd, Entry}` | 与上述编码动作一一对应 |

形状说明：任务最初给的 `WriteEntry { kind, value }` 只有一个 value，无法同时
承载 key 与 leaf value；经 lead 确认补为
`{ key_kind, key, value_kind, value }`，`WriteEntryBegin { kind, value }` 的
`kind/value` 语义固定为 key。

协议约定：

- **key kind 白名单**：`TokenKind::String` + 整数 kind（`U8`..`U128`、
  `I8`..`I128`）。bool / char / float / unit / `Bytes` 作为 key 由 token 层报
  格式错误（JSON 与 MP 一致），derive 侧拒绝这些 `K` 类型。
- **与 struct 布局无关**：MP 下自由 map 永远是普通 MP map
  （`fixmap/map16/map32`），不受 `MpStructLayout::{MapTag, MapName, Array}`
  影响；struct 仍按 layout。
- **JSON**：map 是对象 `{...}`，key 只能是字符串字面量。解码按 key kind 从字符串
  解析（整数走十进制文本 + 目标范围检查；String 直接借用）；编码按 kind 格式化
  （整数写十进制、String 走 JSON 字符串转义）。JSON 不支持整数以外的非 String
  kind。
- **MP**：key 与 value 都是普通 MP 值；key 用现有 leaf codec 读写
  （String/整数），value 可以是 leaf 或容器（由 parser 后续动作决定）；map 头
  `count` 驱动 `MapEnd`，写侧没有 end 标记。
- **解码推进**：parser 返回 `NeedMapBegin` → token 层读头、push Map 帧、发
  `MapBegin{count}`；parser 之后返回 `NeedEntryOrEnd{key}` → token 层先按
  pending 标记推进上一个 entry 的计数（JSON 同时把逗号状态置为「需要逗号」），
  再判结束（JSON peek `}` / MP `entries >= count`）：结束时发 `MapEnd`，否则读
  一个 key leaf 并发 `Value{kind,value}`（JSON 读 `"..."` 后按 kind 解析、并置
  「待吃冒号」）；parser 收到 key 事件后返回 value 动作，token 层照常读取 value
  （JSON 先吃掉 `:`）；value 完成后再回到 `NeedEntryOrEnd`。空 map 在
  `MapBegin` 之后立即 `MapEnd`。
- **编码推进**：`WriteMapBegin{count}` → 每个 entry 用 `WriteEntry`（leaf value）
  或 `WriteEntryBegin` + 容器动作 + `WriteEntryEnd` → `WriteMapEnd`。JSON 的
  逗号/冒号由产品机帧状态处理；MP 的 `WriteMapEnd`/`WriteEntryEnd` 无字节输出，
  仅用于 ack 推进。
- **错误**：新增
  `MpMessageDecodeKind::UnsupportedMapKey` / `JsonMessageDecodeKind::UnsupportedMapKey`
  （不支持 key kind，两格式对称）与
  `MpEncodeKind::UnsupportedMapKey` / `JsonEncodeKind::UnsupportedMapKey`；
  JSON key 解析错误复用 `JsonDecodeKind::{InvalidSyntax, NumberOverflow, OutOfRange}`，
  定位在 key 字符串结束处。`TrMessageError` 不新增变体。
- **`SkipValue` 兼容**：跳过动作不经过 `NeedMapBegin`（未知/重复字段位置由
  `NeedFieldOrEnd` 之后触发），其跨 feed 跳过状态机本来就把嵌套 map 折算为
  `2*count` 个子值，因此含 map 的嵌套值仍能整体跳过（既有 MP/JSON 测试覆盖）。

实现位置与提交：

- `crates/abs_denco/src/message/primitives_.rs`：动作/事件/ack 原语；
- `crates/mp_denco/src/message/{decode_,encode_,error_}.rs`：MP token 层与错误种类；
- `crates/json_denco/src/message/{decode_,encode_,error_}.rs`：JSON token 层与错误种类；
- 测试：`crates/mp_denco/tests/message_mp_.rs`、`crates/json_denco/tests/message_json_.rs`
  （手写 parser/generator，不依赖 derive）；
- 落地提交：`e477a60`（原语 + MP 产品机 + MP 测试）、`74db788`（JSON 产品机 +
  JSON 测试）。

### 2.3 Set 的细节

- wire 使用数组（与 seq 相同），解码元素用 `ElemKind`；
- 重复元素：`HashSet`/`BTreeSet` 天然去重，P2 不报错（保留集合语义）；
  `DuplicatePolicy` 暂不作用于集合元素；
- 编码顺序不确定；`BTreeSet` 有序，`HashSet` 无序（测试对 `HashSet` 只断言
  往返相等，不断言 wire 顺序）。

### 2.4 P2 缺口落地状态（2026-12-05 会话更新）

P2 收尾会话（基线 `a211ed9` 起）已经落地：

- **`Option<map>` 解码析取**：新增 `DecodeAction::NeedMapBeginOrNull`（提交
  `f842fd2`），MP/JSON 产品机先 probe nil/null，是则发 `TokenEvent::Null`，
  否则回退 `NeedMapBegin`。derive 侧（`312f308`）支持
  `Option<BTreeMap/HashMap>`（value = leaf / 用户类型 / 内联序列）；可选 map
  的字段槽直接存内层 map，`Option<[T; N]>` / `Option<Box|Rc|Arc<T>>` /
  `Option<Box|Rc|Arc<[T]>>` 同批落地（复用 `NeedSeqBeginOrNull` 与 leaf-null
  路径）。
- **容器嵌套一层**（P2-⑪ `235daa4`）：`Vec<Vec<T>>`、
  `Vec<Option<Vec<T>>>`、`Option<Vec<Vec<T>>>`、`BTreeMap/HashMap<K, Vec<T>>`。
- **enum payload 容器**（P2-⑮ `b1198ba`）：newtype/tuple variant 元素与
  struct variant 字段支持 `Vec<leaf>` / `Vec<用户类型>`（含元素 Option）、
  自由 map（leaf / 用户类型 value，含可选 None）与 `Box/Rc/Arc<T>` 包装；
  其余组合（数组、借用切片、owned 切片、嵌套内联序列、payload 位置
  `Option<容器>`）显式编译错误。
  **2026-12-05 后续修复**：上述功能在「enum 作为父 struct/容器字段」时曾因
  tuple payload 的 `SeqEnd` 被 `UnionEnd` 误消费而报 `UnexpectedToken`（顶层
  解码不校验残留事件掩盖了问题）；已新增 `TupleEnd` 状态先消费 payload 的
  `SeqEnd` 再请求 union `SeqEnd`，并补嵌套回归测试
  （`crates/denco_macro/tests/nested_enum_payload_.rs`）。
- **map 作为序列元素**（协议层 P2-⑭ `82e64fe`，derive P2-⑯ `ef70014`）：
  `ElemKind::Map` 让 token 层读元素 map 头，parser 内枚举 entry 并累积
  插入；支持 `Vec<BTreeMap/HashMap<K, V>>`（leaf / 用户类型 value）、
  `Vec<Option<map>>`、`Option<Vec<map>>`、外层 `VecDeque`/`LinkedList`。
- **容器嵌套深化**（P2-⑰ `1f9f287`）：`NestedSeq` / `MapNestedSeq` 的内层
  容器种类参数化（`VecDeque`/`LinkedList`/`BTreeSet`/`BinaryHeap`），内层
  元素 `Option`（`Vec<Vec<Option<T>>>` / `Vec<Vec<Option<Inner>>>`）与
  map value 内联序列同构支持。

仍缺口（按交接文档 §4 价值排序推进；**2026-12-06 S4 回填**）：

- ~~嵌套残余组合：三层及以上嵌套、内层显式 allocator~~：内层显式 allocator 已由
  P3-5d 落地（§4.5）；三层及以上嵌套与数组元素容器、`Vec<&'a [T]>`（每元素一份
  借用切片）等由 issue #1 的 S1–S4 落地（递归 schema + 可组合容器子机；见
  [`2026-12-06-recursive-container-schema.md`](2026-12-06-recursive-container-schema.md)）。
- **enum payload 剩余组合**：数组 / 借用切片 / owned 切片已由 batch 7（S2e）支持；
  仍显式拒绝的是 payload 位置的 `Option<容器>`（三态语义未定）、嵌套内联序列 /
  `Vec<map>`、借用容器（`Vec<&'a str>` 等）。
- ~~`BTreeMap<K, V, A>` 等容器 allocator 上下文~~：P3-0/P3-2 的
  `denco_decoder_in(alloc, config)` 已落地（见 §4.5）。
- **`HashMap`/`HashSet` 的 no_std 等价物**：P2 只接 std；hashbrown 适配与
  feature 设计留 P3。
- **重复 key 策略**：map 解码按容器 `insert` 语义（后写覆盖），不应用
  `DuplicatePolicy`（token 层无法在不构造 K 的情况下判重）。

## 3. `Option<用户类型>`：不需要新 trait

### 3.1 修正此前判断

此前交接文档说「derive 看不到子类型定义，无法区分 struct/enum，因此不支持
`Option<用户类型>`」。这不准确：**序列化方向确实由宏生成信息**，而且解码方向
也可以在运行时从子机取得形状，不需要 dyn、不需要 `Option<&dyn T>`、也不需要
额外 shape trait。

### 3.2 解码方案：从子机 `start()` 改写动作（已实现）

字段位置遇到 `Option<Inner>` 时，父机（生成代码）：

1. 构造/取得子机 `child: C`（父类型已对 C 泛型，构造方式同嵌套字段）；
2. 调用 `let begin = child.start();`，按返回值改写为析取动作：

```rust
let action = match child.start() {
    DecodeAction::NeedStructBegin { key_width } =>
        DecodeAction::NeedStructBeginOrNull { key_width },
    DecodeAction::NeedSeqBegin => DecodeAction::NeedSeqBeginOrNull,
    other => other, // 防御；正常用户类型只返回这两种 begin
};
```

3. 返回该动作：token 层探测显式 null（MP nil / JSON null）→ 发
   `TokenEvent::Null`；否则读容器头并发 `StructBegin`/`SeqBegin`；
4. `TokenEvent::Null` → 槽写 `None`（子机可丢弃/留着不用），继续字段循环；
   容器事件 → 路由给子机，子机 `Done` 后 `finish()` → 槽写 `Some(output)`。

关键点：

- `TrMessageDecoder::start(&self)` 是纯函数，调用一次取形状没有副作用；
- 子机形状只影响**动作改写**，不影响 parser 自己的状态枚举；
- `OptionRepr::Absent` 时字段缺席根本不进这条路径；`Null` 时该路径完整覆盖
  `None` 与 `Some` 两种 wire；
- 不需要新的公共 trait/关联 const，公共 API 面不变。

编码方向没有形状问题：`None` 按 Absent 跳过或按 Null 写 `ValueRef::Null`；
`Some` 时 `WriteFieldBegin` + 子 generator 动作 + `WriteFieldEnd`（generator 在
入口处用 `Option<G>` 通过 `value.as_ref().map(|v| v.denco_encoder(config))` 构造）。

### 3.3 与 `Vec<用户类型>` 的统一视角

两者共享同一个模式：

```text
父机拿到子机 child
begin = child.start()                  // 形状发现（纯函数，无副作用）
把 begin 改写为「当前位置的析取动作」：
  字段位置 Option<Inner>：  NeedStructBeginOrNull / NeedSeqBeginOrNull
  元素位置 Vec<Inner>：     NeedElemOrEnd { elem: ElemKind::Struct/Seq, allow_null }
子机 Done 后：
  字段位置：槽写 Some(output)
  元素位置：push 到容器并创建下一个子机（同样 start() 取形状）
```

所以“`Option<用户类型>` 能解决、`Vec<用户类型>` 不能”是描述上的误导：`Vec`
仅多需要一次 §1 的动作面扩展；扩展完成后两者用完全相同的子机生命周期与
形状发现逻辑。`Vec<Option<Inner>>` 则是两者组合（`ElemKind` + 容器 null →
`TokenEvent::Null`）。

### 3.3 残留限制

- 元素位置 `Vec<Option<Inner>>`：除子机动作外还需要 §1 的 `ElemKind`
  （容器位置 null 走 `TokenEvent::Null`），两者组合即可；
- `Option<Option<T>>` 三态（`None` vs `Some(None)`）仍未定，不在 P2；
- `Option<&dyn Trait>` 不是本项目的支持范围：derive 不做 trait object，
  多态按 enum 建模。

## 4. allocator 策略

### 4.1 P2：假设具体 allocator 实现 `Default`

用户已确认：混用多种具体 allocator 时，先假设这些 allocator 都实现 `Default`。
因此 P2 的 owned 输出可以：

- 字段类型是 `Vec<T, A>` / `String<A>` / `BTreeMap<K,V,A>` 时，解码构造
  `A::default()` 的容器（`Vec::new_in(A::default())` 等），生成代码加约束
  `A: Allocator + Default`；
- 一个结构体可以混用多种具体 allocator（`Vec<u8, Global>`、
  `Vec<u8, MyAlloc>`、`String<MyArenaHandle>`），各自 `Default` 构造；
- 这与 v0.1 设计 §2.4 的「decoder 不调用 `A::default()`」相比是**P2 的临时
  放宽**，原因是消息层目前还没有 allocator 上下文；P3 用 arena/上下文供给时
  再收紧。

### 4.2 泛型 `A: Allocator` 的用户类型：参数化，不替换

问题：用户的类型是 `struct Foo<A: Allocator> { data: Vec<u8, A> }`，derive 生成
的解码器应该产出什么类型？

结论：**生成代码必须按用户声明的 `A` 参数化，输出原类型 `Foo<A>`**；不能把
`A` 静默替换成框架自有的 allocator（例如 `Global`），否则类型身份不一致
（`Foo<Global>` ≠ `Foo<MyA>`），也无法表达 arena 借用。

P2 的做法：

- derive 支持**仅 allocator 类泛型参数**的用户类型（其它泛型参数仍拒绝）：
  把 `A: Allocator + Default` 转发到生成的 parser/generator 泛型参数与入口方法：
  ```rust
  impl<A: ::core::alloc::Allocator + ::core::default::Default> Foo<A> {
      pub fn denco_decoder(
          config: &MessageConfig,
      ) -> impl TrMessageDecoder<Output = Foo<A>>;
  }
  ```
  生成物内部用 `A::default()`（或从字段类型推导的 allocator）构造容器；
- 用户可以选择具体实例：`Foo::<Global>::denco_decoder(...)`；
- 框架可以提供**默认 allocator 类型别名**（如 `denco::alloc::DefaultAlloc =
  Global`）方便书写，但别名只是选择，不是静默替换；
- 多个 allocator 参数、混合 arena 句柄在 P3 由上下文/arena 投影处理
  （类似 v0.1 归档设计里的 `TrAllocSource`：从 decoder 的 `&Arena` 取得
  `&'a Arena` 作为容器 allocator）。届时的入口大致是
  `denco_decoder_in(&'a Arena, config) -> impl TrMessageDecoder<Output = Foo<&'a Arena>>`，
  或由 format wrapper 持有 arena 并用 `MpBorrowingDecoder<P, T>`。

### 4.3 框架自己的 Allocator/arena？

- **不新造一个 allocator trait**：直接用 `core::alloc::Allocator` 与标准库
  `Allocator` 实现（`&A`/`&mut A` 的 blanket impl 已可用），避免重复抽象；
- P3 的「框架自有 allocator/arena」体现为**allocator 实例的来源**：format
  wrapper / decoder 上下文持有 arena，derive 入口接收 `&'a Arena`；
  `A = &'a Arena` 直接满足 `A: Allocator`；
- 是否需要 `denco` 自有 arena 类型（bump 等）放在独立的 allocator feature/crate，
  不在 P2 决定；P2 只用 `Global` 与用户 allocator。

### 4.4 实现回填（P2 已落地）

- derive 的 `TypeSchema` 保存按声明顺序的泛型参数（生命周期 + allocator 类
  类型参数）；生成物按原参数化：
  - 解码 `impl<A: <用户声明约束> + Allocator + Default> Foo<A>`，入口 RPIT
    显式 `use<...>` 捕获 `A`；
  - 编码 `impl<A: <用户声明约束> + Allocator> Foo<A>`（编码不需要 `Default`）；
  - 用户类型声明的其它约束原样转发（否则 `Foo<A>` 不满足自身声明）；
    `where` 子句 P2 不支持（明确编译错误，建议把约束写在参数上）。
- 容器构造统一用「allocator 表达式」：无显式 allocator 时用 `Global`（
  `Vec::new_in(Global)` 与 `Vec::new()` 同型），有显式 `A` 时用
  `A::default()`；`Vec<u8, A>` 的 Bytes 解码改用 `new_in + extend_from_slice`
  （标准库只为 `Vec<T, Global>` 实现 `From<&[T]>`/`Default`）。
- owned 切片的累积缓冲不再依赖 `mem::take`（`Vec<T, A>: Default` 不成立），
  改用 `mem::replace` + 新的 `new_in`。
- `Rc/Arc` 自定义 allocator、`BTree*` 自定义 allocator 的 nightly 限制见
  §2.1；P3 由 allocator 上下文供给后一并收口。

### 4.5 P3 入口决策（2026-12-05 会话拍板）

P3（arena/借用与 allocator 上下文）的入口形状已确认，落地留到 P3 阶段：

- **arena / allocator 上下文从 parser 侧进入**：derive 生成
  `denco_decoder_in(...)` 入口（借用输出形如
  `denco_decoder_in(&'a Arena, config)`；显式 allocator 泛型/具体 allocator
  形如 `denco_decoder_in(alloc, config)`）。format wrapper（`MpDecoder` /
  `JsonDecoder`）形状不变，用户把 parser 交给 wrapper。
- **保留 `denco_decoder(config)` 兼容入口**：allocator 泛型类型仍同时生成
  依赖 `A: Default` 的 `denco_decoder` 与依赖 `A: Allocator + Clone` 的
  `denco_decoder_in`（0.x 阶段不删除旧入口）；P3 实现时由调用方选择。
- **零拷贝输入借用暂不做**：P3 第一阶段的 `&'a str` / `&'a [T]` 用 arena 拷贝
  实现（`Vec<T, &'a A>` → `Box<[T], &'a A>` → `Box::leak`，安全 API，无需
  unsafe）；`TrBorrowingMessageDecoder<'buf>`（保存 feed 切片、直接借输入）留
  后续阶段。
- **本轮优先级**：先补齐 P2 剩余缺口（map 作元素、enum payload 容器、嵌套
  深化），再做 P3。

**2026-12-05 落地回填**：该入口已实现（P3-0 `a07da32`、P3-1 `6ce5b1f`、
P3-2 `a823430`、P3-3/4 `9cd7dc7`）：`denco_decoder_in(alloc, config)` 仅对
「恰 1 个 allocator 参数」的类型生成（`A: Allocator + Clone`，不要求 Default），
旧 `denco_decoder` 保留；`&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`
用 arena 拷贝实现（安全 `Box::leak`），零拷贝输入借用仍留后续。详见
`2026-12-01-v0.2-sans-io-and-allocator.md` §8.6。

**2026-12-06 P3-5 回填（内层容器显式 allocator 的结论与残留）**：P3-5 收尾把
借用输出的各个嵌套位置补齐（容器元素/数组元素/包装内部/enum payload，含
`&'a [Inner]`），详见 `2026-12-01-v0.2-sans-io-and-allocator.md` §8.7。与本节
直接相关的结论：

- **内层容器显式 allocator（`Vec<Vec<T, A>>` 等）不构成新的 allocator 抽象**：
  分配点统一经 `AllocatorKind`（`None→Global` / `Param(A)→provider` /
  `Concrete→Default`）投影；同型同 ident 时两次 `provider.alloc()` 天然得到
  同一 arena（`A = &'a Arena` 时的句柄副本），不同型各取各 provider，具体类型
  继续 `Default`。因此「内外层是否共用 handle」无需决策。
- **该能力已落地**（2026-12-06 P3-5d）：`Vec<Vec<T, A>>` / `Vec<Vec<Inner, A>>` /
  `BTreeMap<K, Vec<T, A>>` / `Option<Vec<Vec<T, A>>>` 的内层容器按自己的
  allocator 构造（复用现有 `AllocatorKind`，无新抽象）。实现要点：`WireShape`
  保持 `Copy`，内层 allocator 经 `AnalyzedType.inner_allocator` →
  `FieldSchema.inner_allocator` 透传；`Option` 包装层必须透传（否则内层退化为
  `Global`）；内层累积槽声明带 allocator 类型实参、初始化/取走用
  `new_in`/`replace`（`Vec<T, A>` 无 `Default`，不能用 `mem::take`）。测试见
  `crates/denco_macro/tests/nested_alloc_.rs`。仍拒绝：`Vec<map>` 的 map allocator、
  集合容器的 allocator 参数。
- **2026-12-06 S4 回填**：三层及以上嵌套容器、数组元素容器、`Vec<&'a [T]>` /
  `Vec<&'a [Inner]>`（每元素一份借用切片）、map value 多层嵌套、包装内部借用
  切片已由 issue #1 的 S4 放开（递归 schema + 可组合容器子机，`WireShape`/
  `GEN_FLAGS` 已删除）；`Rc`/`Arc` 与 `BTree*` 的自定义 allocator 依赖 nightly
  `allocator_ext`/`btreemap_alloc`，仍属 P3 后续；`HashMap`/`HashSet` 的 no_std
  等价物不新增（见 `2026-12-05-enum-quality-and-tooling.md` 的 C3 讨论与
  `crates/denco_macro/src/lib.rs` 的 crate 文档）。

## 5. 落地顺序（已完成/待做）

P2 的顺序与状态：

1. ~~确认 §1.6 的 `DecodeAction` breaking 方案~~（已拍板 `ElemKind`）；
2. ~~P2a：`ElemKind` + MP/JSON 产品机 + derive 的 `Vec<leaf>`/`Vec<Inner>`/
   `Vec<Option<Inner>>`~~（`2bcff12` / `be9318a`）；
3. ~~P2b：`Option<用户类型>` + 包装 + 数组 `[T;N]`~~（`dbc3210`、`8e10005`、
   `203aec6`、`ce446ed`）；
4. ~~P2c：Seq/Set 容器 + allocator 参数化 + owned 切片容器~~（P2-⑦ `c28df2d`、
   P2-⑧ `d0eb24c`、P2-⑩ `0b598ec`）；
5. ~~P2d：Map key 协议与 Map 容器 + allocator 泛型用户类型~~（Map 协议
   `e477a60`/`74db788`，derive map `bb3f4f1`；allocator 泛型见 P2-⑦）；
6. **P2 剩余缺口（2026-12-05 会话）**：`NeedMapBeginOrNull` +
   `Option<map/array/包装>`（`f842fd2` / `312f308`）、`ElemKind::Map` 与
   MP/JSON 元素位置（`82e64fe`）、enum payload 容器（`b1198ba`）、map 作
   元素的 derive 状态机（`ef70014`）、容器嵌套深化（`1f9f287`）。随后
   **P3**：arena/借用输出与 allocator 上下文（§4.5）替换 P2 的 `Default`
   假设。嵌套容器一层已由 P2-⑪ `235daa4` 落地；`Vec<enum>` 的 SeqEnd 歧义
   由 `4866b6d` 修复（新增 `SeqUserAwaitNext` 状态）。

已解决/关闭的待定项：

- Map key 协议：已拍板方案 2（通用 `NeedEntryOrEnd` / `WriteEntry`，JSON 整数
  key 十进制），见 §2.2；
- `ElemKind::Struct` 的 `key_width` 来源：直接取子机 `start()` 返回的
  `NeedStructBegin{key_width}`（与 §1.5 一致）；
- Set 重复元素策略：P2 不报错（容器语义去重）；
- feature 门控：P2 不为消息层容器新增 feature（见 §2.1 结论）。

仍待 P3/后续：

- ~~`Vec<Vec<T>>` 等容器嵌套的派生内联子机形态~~：已由 issue #1 的 S1–S4
  实施（递归 schema + 可组合容器子机；`WireShape` 与 `GEN_FLAGS` 删除，任意
  深度 / 位置组合在 S4 放开），原理与迁移记录见
  [`2026-12-06-recursive-container-schema.md`](2026-12-06-recursive-container-schema.md)；
- map value 位置的借用、enum payload 的 `Option<容器>` / 借用容器 / 嵌套序列等
  语义未定项仍拒绝（清单见 `crates/denco_macro/src/lib.rs` crate 文档与 #1）；
- 泛型用户类型除 allocator 外的参数（P5）。

