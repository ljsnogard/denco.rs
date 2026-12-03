# 格式参数位置与解码输出所有权

> **2026-12-04 更新（derive/组合层）**：本文关于字节层、`TrEncoder` /
> `TrDecoder` 形状、输出所有权、同步/异步驱动的结论仍然有效。§8.1.2 的
> 「组合层用 `EncodeValue` / `DecodeValue` + 格式 ctx」与 §8.3 第 5 步的
> derive 建议已被双层状态机方案取代，见 `2026-12-04-derive-sans-io.md`。

**当前结论（2026-12-03 第三轮讨论后；讨论稿，待确认）**：

1. **对象粒度**：`TrEncoder<T>` / `TrDecoder<T>` 是轻量、一次性对象，对应
   「一个 `T` × 一种格式 × 一种输出策略」。同一 `T`、同一格式下可以并存多个
   decoder 类型。重资源（IO 设备、读缓冲、arena）在对象之外，由驱动层持有。
2. **取结果**：保留 `try_into_output(self) -> Result<Output, Self>`，不做
   `take_output(&mut self)`。
3. **IO 的两种 feed 模式必须拆开**：
   * **流式模式**（ring / abs_buff 段 / 普通 socket）：输入切片是短命的，状态机
     不能保存它；输出只能走 Global 或 arena。trait 上**没有**输入 lifetime，
     `feed(&[u8])`。
   * **零拷贝模式**（mmap / 驱动方稳定缓存 / 整条消息）：输入切片可以活到
     `'buf`，输出可以借用它；单独一个 `TrBorrowingDecoder<'buf, T>`，`feed(&'buf [u8])`。
4. **单 lifetime 足够，不需要双 `'de`/`'alloc`**：流式 trait 不带 lifetime；零拷贝
   trait 只带一个 `'buf`；arena 的 lifetime 放在 decoder 类型上；混合输出把两个
   lifetime 放在 `Output` 类型里，trait 上仍只需一个 `'out` 输出窗口。
5. **`Output` 的 bound 是 `Borrow<T>`，不是 `BorrowMut<T>`**：零拷贝的 `&'buf str`
   不满足 `BorrowMut<str>`（实测 E0277）。
6. **不给 `TrEncoder` / `TrDecoder` 增加 `F: TrFormat`**：格式由具体类型 + 所属
   crate 自证；`TrFormat` marker 已在 2026-12-04 删除，format-layer 由具体
   encoder/decoder 持有。

**修订记录**：第一轮基于「decoder 可复用」建议 `take_output(&mut self)` 和自由
泛型 `F`；第二轮澄清轻量一次性对象后废弃了这两条；第三轮讨论进一步发现「单 `'de` 同时
承担 feed 与输出」会把 ring 场景卡死（E0621/E0499），因此改为「通用 trait + 零拷贝
trait」两个入口。旧结论均已在正文标注废弃原因。

> **2026-12-04 更新**：`TrFormat` 空 marker 已从 `abs_denco` 删除。格式由具体
> crate 的 encoder/decoder 类型自证；format-layer 采用每个格式 crate 自己的
> `FormatCtx`（模型 A），不在 `abs_denco` 抽通用 token trait。本节中「`TrFormat`
> 保留给格式层」的旧结论仅作历史记录。

---

## 一、对象粒度

### 1.1 三个维度

```text
TrDecoder<T> 的具体类型 = T × 格式（json/messagepack）× 输出策略（owned/借用/arena）
```

以 `T = str`、JSON 为例：

* `OwnedStrDecoder`：输出 `String`；
* `BorrowedStrDecoder<'buf>`：输入缓存稳定时输出 `&'buf str`，零拷贝；
* `ArenaStrDecoder<'alloc>`：把正文拷进外部 arena，输出 `&'alloc str`。

解析算法可以完全一样，但输出写到哪里不同，因此是不同类型；`Output` 作为关联类型
把策略固定在类型层面，泛型驱动只认 `D: TrDecoder<str>`（或 `D: TrBorrowingDecoder<'buf, str>`）。

### 1.2 重资源在对象外

decoder 只持有状态机阶段、计数、对外部缓存/arena 的借用、以及可选的顶层输出槽。
IO 设备、可复用读缓冲、arena 由驱动层/调用方持有；每解一条消息构造一个新 decoder。

### 1.3 一次性带来的好处

* `try_into_output(self)` 可以安全移走 owned `T` / 借用句柄 / 顶层槽值；
* 「第二次取走」在类型上不存在；
* 不需要 `Pending/Ready/Taken` 运行期状态；
* 驱动按值接收 decoder，循环时由调用方提供工厂/闭包。

只有 decoder 自身承载跨消息重状态（内置整条流的增量 parser）时才需要 `&mut self`；
那是另一个对象，不属于本文的 `TrDecoder`。

---

## 二、三种 IO 场景

### 2.1 场景 1：ring buffer（abs_buff / buffex）

**特征**：`read_async` 借出的段是短命的，段 drop 后槽位会被复用；解码器不能保存
输入切片。**输出**：Global（`String`/`Vec`）或外部 arena。

**结论**：通用 trait 必须 `feed(&[u8])`（任意寿命），不能要求 `&'de`。arena 的
lifetime 放在 decoder 类型上：

```rust
struct ArenaStrDecoder<'alloc> { arena_: &'alloc Arena, out_: Option<&'alloc str> }

impl<'alloc> TrDecoder<str> for ArenaStrDecoder<'alloc> {
    type Output = &'alloc str;
    ...
}
```

通用驱动 `fn stream<D: TrDecoder<str>>(decoder: D, ring: &mut Ring)` 里，
`ring.next_seg_()` 的短借用直接喂给 `feed`，不需要任何稳定缓冲（实测通过）。

### 2.2 场景 2：驱动方自带稳定缓冲（mmap / 栈 / 整条消息）

**特征**：编码字节放在一块由驱动方持有、在解码期间不被覆盖的内存里；解码结果可以
借用它，并在缓存寿命内使用（之后由调用方决定是否搬走）。**输出**：
`&'buf str` / `&'buf [u8]`，与缓存同寿。

**结论**：单独一个零拷贝 trait：

```rust
pub trait TrBorrowingDecodeMachine<'buf> {
    fn feed(&mut self, rx: &'buf [u8]) -> DecodeStatus;
}

pub trait TrBorrowingDecoder<'buf, T: ?Sized> {
    type Machine<'a>: TrBorrowingDecodeMachine<'buf> where Self: 'a;
    type Output: 'buf + Borrow<T>;
    fn machine(&mut self) -> Self::Machine<'_>;
    fn try_into_output(self) -> Result<Self::Output, Self>;
}
```

注意：

* 栈上缓冲只能在本栈帧内使用输出；要跨函数返回就必须搬走。
* mmap 场景要保证 `munmap`/覆盖发生在输出 drop 之后。
* 零拷贝模式不能配「每次循环复用的局部读缓冲」（实测 E0597）。

### 2.3 场景 3：输入与解码内存同属一个 arena

**特征**：驱动方持有 arena；IO 收到的字节写入 arena，解码的字符串/容器也从这个
arena 分配。**输出**：`&'alloc ...`，可能直接指向 arena 里的输入字节。

**结论**：只需要一个 `'alloc`。两种实现都成立：

* 输入先拷入 arena，解析时 `feed(&[u8])`，输出 `&'alloc`（通用 trait）；
* 输入字节本来就在 arena 且稳定，零拷贝 `feed(&'alloc [u8])`，输出也 `&'alloc`
  （零拷贝 trait，`'buf = 'alloc`）。

额外约束：**arena 不能移动已分配的字节**（chunked bump / mmap 可以，会 realloc 的
`Vec` 不行）；并且 arena 的重置/复用必须发生在所有借用它的输出 drop 之后。
「同 arena」只保证内存有效，不保证输入区域不被后续写入覆盖。

### 2.4 三种场景对照

| 场景 | 输入切片寿命 | 输出策略 | 需要的 trait |
| --- | --- | --- | --- |
| 1. ring / socket | 短命，随段归还 | Global / arena | `TrDecoder<T>`（无 lifetime，`feed(&[u8])`） |
| 2. mmap / 稳定缓存 | 与缓存同寿 | 借用输入 | `TrBorrowingDecoder<'buf, T>`（`feed(&'buf [u8])`） |
| 3. 同 arena | 与 arena 同寿或拷入 | arena | 通用 trait 或零拷贝 trait，单 `'alloc` |

**「目前的设计能完全支持吗？」** 不能靠一个 `TrDecoder<'de, T>` +
`TrDecodeMachine<'de>::feed(&'de [u8])` 同时支持三种：

* 场景 2、3 可以；
* 场景 1 不行——ring 的段借用来自 `&mut Ring`，generic 驱动里喂给 `&'de [u8]`
  会报 E0621（`explicit lifetime required in the type of ring`）/E0499；
  除非先把段拷进一块稳定缓冲再喂，但这多了一次无谓拷贝，且把 ring 驱动和稳定
  缓冲绑死。

所以拆成两个入口：通用（无 lifetime）+ 零拷贝（单 `'buf`）。

---

## 三、单 `'de` 还是双 `'de`/`'alloc`

### 3.1 先厘清 lifetime 到底在约束什么

输出可能借用两种外部内存：

* `'buf`：输入缓存（场景 2/3）；
* `'alloc`：arena（场景 1/3）。

但**同一个 `Output` 类型通常只借用其中一种**。只有混合输出（例如 JSON 字符串：
无转义时借用输入、有转义时借用 arena）才同时涉及两者。

### 3.2 结论

* **通用 trait**：不带 lifetime。输出是 owned 或 `&'alloc`（`'alloc` 来自 decoder
  类型），`feed(&[u8])`。
* **零拷贝 trait**：只带一个 `'buf`（输入缓存寿命）。arena 如果参与，要么
  `'alloc = 'buf`（同 arena），要么把 `'alloc` 放在 decoder 类型上。
* **混合输出**：`Output` 类型带两个 lifetime（如 `StrOut<'buf, 'alloc>`），
  trait 仍只需一个输出窗口 `'out`，约束 `'buf: 'out`、`'alloc: 'out` 即可
  （`StrOut<'buf, 'alloc>: 'out` 由协变推出）。**不需要**把双 lifetime 写进 trait。
* 只有 trait 的**方法签名本身**同时出现两个独立借用时，才值得用方法级 lifetime；
  当前 decode 流程没有这种需求。

一句话：**不是单 `'de` vs 双 `'de`/`'alloc`，而是「流式 trait 零 lifetime + 零拷贝
trait 一个 `'buf` + arena 的 `'alloc` 在类型上」**。

### 3.3 `Output: BorrowMut<T>` → `Borrow<T>`

零拷贝输出 `&'buf str` 只实现 `Borrow<str>`；`BorrowMut<str>` 不满足（E0277）。
`Borrow<T>` 同时覆盖 `T`、`&T`、`&mut T`，是三种策略都能用的最小 bound。

### 3.4 命名，以及第二个 machine trait 是否是认真设计

`TrSliceDecoder` 这个名字**不准确**：流式和零拷贝两边喂给 `feed` 的都是
`&[u8]`，「Slice」描述的是输入表示，不是两者的差异。真正差异是**输入窗口的寿命
契约**。建议：

* `TrBorrowingDecoder<'buf, T>` / `TrBorrowingDecodeMachine<'buf>`：状态机可以
  保存 `feed` 得到的借用，输出也可以借用它。名字描述契约，不承诺某个实现一定
  零拷贝（实现仍可选择拷贝）。
* 若要更精确，可用 `TrInputBorrowingDecoder`；`TrSliceDecoder` 容易让人以为
  非零拷贝模式不喂切片，故不采用。

**第二个 machine trait 是拆分的必然结果，不是随手新增**。原因是 `feed` 的签名
本身就是契约所在：

```rust
// 流式：机器不得保存切片
fn feed(&mut self, rx: &[u8]) -> DecodeMachineStatus;

// 零拷贝：机器可以把切片保存到 'buf
fn feed(&mut self, rx: &'buf [u8]) -> DecodeMachineStatus;
```

两者无法用同一个签名表达：

* 只保留 `&[u8]` → 零拷贝机器无法把切片存到 `'buf`，做不了零拷贝；
* 只保留 `&'buf [u8]` → 所有驱动都必须提供活到 `'buf` 的稳定切片，ring 场景
  直接报 E0621/E0499（§6.6）。

因此 trait 的配对是 `(TrDecoder, TrDecodeMachine)` 与
`(TrBorrowingDecoder, TrBorrowingDecodeMachine)`。另一个看似更简单的替代方案是
「零拷贝 decoder 也实现 `TrDecoder<T>`，机器从 decoder 持有的整块输入里读」，
但这样 `feed` 就变成冗余/可能与输入不一致的接口，驱动契约反而不清晰，故不采用。

---

## 四、推荐的 trait 形状

```rust
// ---- 流式：ring / socket / arena / Global ----
pub trait TrDecodeMachine {
    fn feed(&mut self, rx: &[u8]) -> DecodeStatus;
    fn status(&mut self) -> DecodeStatus { self.feed(&[]) }
}

pub trait TrDecoder<T: ?Sized> {
    type Machine<'a>: TrDecodeMachine where Self: 'a;
    type Output: Borrow<T>;

    fn machine(&mut self) -> Self::Machine<'_>;
    fn try_into_output(self) -> Result<Self::Output, Self>;
}

// ---- 零拷贝：mmap / 驱动方稳定缓存 ----
pub trait TrBorrowingDecodeMachine<'buf> {
    fn feed(&mut self, rx: &'buf [u8]) -> DecodeStatus;
    fn status(&mut self) -> DecodeStatus { self.feed(&[]) }
}

pub trait TrBorrowingDecoder<'buf, T: ?Sized> {
    type Machine<'a>: TrBorrowingDecodeMachine<'buf> where Self: 'a;
    type Output: 'buf + Borrow<T>;

    fn machine(&mut self) -> Self::Machine<'_>;
    fn try_into_output(self) -> Result<Self::Output, Self>;
}
```

`TrEncoder` 侧保持现状（值由调用方借用，不涉及输出所有权），也不加 `F`。

---

## 五、`TrFormat` 参数：不加

格式由具体类型 + 所属 crate 自证：`json_denco::JsonStrDecoder` 与
`mp_denco::MpStrDecoder` 已经是不同类型。`TrDecoder<T>` 再加 `F: TrFormat` 只是把
类型名里的信息重复一遍，却让 derive 状态机和所有用户 API 多一个参数。

`TrFormat` marker 已删除；format-layer 不再用空 marker 表示，而是每个格式
crate 自己的具体 `FormatCtx`。

若将来真的出现「同一具体类型服务多种格式」的需求，再加自由泛型参数；不要 GAT
（`Format<'a>` 没有真实借用，`for<'a> ... = F` 还会强加 `E: 'static`，E0597；
关联类型/GAT 的多格式 impl 会 E0119）。探针证据见 §6.7。

---

## 六、探针清单（每个文件探索什么）

源码在 `denco/.tmp/fmt_param_probe/`（`.tmp` 被 gitignore，故此处保留目的、核心
签名与结果）。编译：`rustc --edition 2024 <file>.rs -o out/<file>`。

### 6.1 `lightweight_decoders.rs`：同 T/同格式的三种输出策略

**探索什么**：`T = str` 下 owned / 借用输入 / 借用 arena 三种 decoder 能否共用
一个 `TrDecoder<'de, str>`（当时的单 `'de` 形状）并由同一泛型函数驱动。

```rust
struct OwnedStrDecoder;            // Output = String
struct BorrowedStrDecoder<'de>;    // Output = &'de str
struct ArenaStrDecoder<'alloc>;    // Output = &'alloc str（impl 要求 'alloc: 'de）
```

**结果**：编译运行通过。证明同一 `T`/格式下多 decoder 类型与统一 trait 兼容。
（注：当前设计已把单 `'de` 形状改成「通用 trait + 零拷贝 trait」，见 §四。）

### 6.2 `borrowed_stream_fail.rs`：零拷贝 + 局部读缓冲

**探索什么**：借用型机器的 `feed(&'de [u8])` 能否吃局部 `[u8; 8]` 读缓冲。

**结果**：E0597 `buf does not live long enough`。零拷贝必须配稳定缓存。

### 6.3 `borrow_bound.rs`：`BorrowMut` 拒绝共享借用

**探索什么**：`&'static str` 是否满足 `BorrowMut<str>`。

**结果**：E0277 不满足；`Borrow<str>` 通过。故 bound 改为 `Borrow<T>`。

### 6.4 `q1_take_output.rs`：外部 arena + `&mut self` 取走（历史方案）

**探索什么**：可复用 decoder 路线下，`take_output(&mut self) -> Option<&'alloc mut str>`
能否两次取走返回 `None`、decoder 能否复用、输出能否活过 decoder。

**结果**：通过。但该路线不符合轻量一次性对象定位，仅作对照。

### 6.5 `q1_owned_fail.rs`：decoder 自持 arena 的反例

**探索什么**：decoder 自持 arena、`Output = &'alloc mut str`、
`take_output(&mut self) -> Option<&'alloc mut str>`。

**结果**：`lifetime may not live long enough`。明确不支持。

### 6.6 场景探针

* `ring_stream_fail.rs`：**单 `'de` 设计 + ring 短命段**。探索
  `TrDecodeMachine<'de>::feed(&'de [u8])` 在通用 ring 驱动里能否工作。
  **E0621**（`explicit lifetime required in the type of ring`）+ E0499。
* `ring_stream_ok.rs`：**无 lifetime 通用 trait + ring**。探索
  `TrDecoder<T>` + `feed(&[u8])` + `Output = String`。**通过并运行**。
* `slice_zero_copy.rs`：**场景 2**。探索 `TrBorrowingDecoder<'buf, str>`，输出
  `&'buf str`，并断言 `output.as_ptr() == cache.as_ptr()`（真零拷贝）。**通过并运行**。
* `arena_same_lifetime.rs`：**场景 3**。探索输入字节与输出共用 `'arena` 的
  零拷贝 decoder。**通过并运行**。
* `common_trait_arena.rs`：**通用 trait + arena 输出**。探索
  `impl<'alloc> TrDecoder<str> for ArenaDecoder<'alloc> { type Output = &'alloc str; }`
  且通用驱动 `D: TrDecoder<str>` 签名里不出现 arena lifetime。**通过并运行**。
* `hybrid_single_out.rs`：**混合输出**。探索 `StrOut<'buf, 'alloc>` 配
  `trait HybridDecoder<'out> { type Output: 'out; }`，验证 `'buf:'out`、
  `'alloc:'out` 足以让两个 lifetime 的输出满足单窗口 `'out`。**通过并运行**。

### 6.7 格式参数探针（技术备查，当前决定不加 F）

* `free_ok.rs`：自由泛型 `TrEncoder<F, T>` 的单格式/多格式/容器传递/推断。**通过**。
* `free_ambiguous.rs`：同一类型多格式 impl 时省略 F。**E0283**。
* `free_dyn.rs`：`&dyn TrEncoder<Mp, u64>`。E0038，原因是 `Machine<'a>` GAT。
* `free_borrowed.rs`：借用配置的 encoder 满足 `E: TrEncoder<Mp, T>`。**通过**。
* `assoc_ok.rs`：普通关联类型的投影/等式约束/容器 F。**通过**。
* `assoc_multi.rs`：同一类型两种格式。**E0119**。
* `gat_basic.rs`：GAT 的 `for<'a> ... = Mp`。`'static` encoder 可用；借用 encoder
  **E0597**（`for<'a>` 推出 `E: 'static`）；`for<'a> E::Format<'a> = Mp` 不被支持。
* `gat_dyn.rs`：含 `Format<'a>` GAT 的 dyn。**E0038**。

---

## 七、后果与待确认

**后果**：

* 解码入口分两套 trait：`TrDecoder<T>`（流式，无 lifetime）与
  `TrBorrowingDecoder<'buf, T>`（零拷贝）。驱动也分三种
  （`BufRead` 同步、`TrBuffRead` 异步、稳定切片零拷贝）。
* `Output: 'static + BorrowMut<T>` → `Borrow<T>`；`'static` 约束取消。
* arena 的 lifetime 放在 decoder 类型上，不进入通用 trait。
* 不新增 `F` 参数。
* 代码按 `abs_denco/src/en/` 与 `abs_denco/src/de/` 拆分，`codec.rs` 删除；
  每个目录用 `mod.rs` 逐项导出，不存放实际逻辑。

**待确认**：

1. 0.2 是否同时提供 `TrBorrowingDecoder`？如果零拷贝暂不做，只保留 `TrDecoder<T>`
   即可，ring / arena / Global 三种输出都能用。
2. 零拷贝 trait 的 `'buf` 是否需要同时覆盖 arena（同 arena 场景）？当前方案用
   `'buf = 'alloc` 统一，够用。
3. 混合输出（同一 `Output` 可能借用输入或 arena）是否真实需要？若需要，
   `Output` 类型带双 lifetime、trait 只带单 `'out`（§6.6 已验证）。
4. `TrFormat` 是否完全从 encoder/decoder trait 移除，只保留在格式层。

## 八、在格式 crate 落地的就绪评估（第四轮）

**结论**：驱动边界已经够用，但还不足以直接铺满所有基本类型。建议先做一个
MessagePack 纵向切片（scalars + str + bytes + array/map + 一条错误路径 + 一条
零拷贝路径），验证后再铺开。铺开前需要先定三件事。

### 8.1 三个阻塞项

1. **错误模型**：`EncodeMachineStatus` 没有失败变体，`DecodeMachineStatus::Failure`
   只有 `read`/`sum`、没有错误种类。JSON 的 `NaN`/`Infinity`、数字溢出、非法
   UTF-8、类型不匹配、深度超限都无法表达。需要给 machine trait 加关联
   `Error`（`Failure { error, .. }`）或让 `feed` 返回 `Result<Status, Error>`；
   在此之前格式 crate 只能把错误压成偏移量，后面必然返工。
2. **组合层**：`TrEncoder<T>` / `TrDecoder<T>` 是面向驱动的“单值对象”，不是
   类型级 trait。`Vec<T>` / `BTreeMap<K,V>` 的机器需要从 `&T` 构造元素
   encoder/decoder，但 trait 只有 `machine()`，没有构造/工厂接口。可以写死
   `JsonVecU64Encoder` 这样的单态实现，但组合数会爆炸，而且每个格式 crate
   会各自发明元素 trait。要么在 `abs_denco` 补回 `2026-12-01` 指南里的
   `EncodeValue`/`DecodeValue` + `FormatEncode`/`FormatDecode` + ctx 层，
   要么明确“组合层由各格式 crate 自己拥有”（后者会导致跨格式分叉）。
3. **`T` 与 allocator 约定**：`TrDecoder<str>` + `Output = String` 可行，
   `TrDecoder<[u8]>` + `Output = Vec<u8>` 可行；但 `TrDecoder<Vec<u8>>` 的
   `Output` 不能是 `&[u8]`（不满足 `Borrow<Vec<u8>>`）。若同一逻辑类型要同时
   支持 owned / 借用 / arena 输出，`T` 应取“所有输出都能 Borrow 的视图类型”
   （`str`、`[u8]`、`[T]`）；`Vec<T, &A>` 通过 `Borrow<[T]>` 仍然可用。map 没有
   对应的 unsized 视图，只能让 `T = BTreeMap<K,V,A>`（allocator 进 T）。
   这个约定必须写进文档，否则第一批 impl 会各写各的。

### 8.2 不阻塞、但会影响第一批实现

* **JSON 零拷贝字符串**：有转义时无法产出 `&'buf str`。零拷贝 JSON `str`
   decoder 需要在“遇到转义报错 / 回退 arena / hybrid `Output`（双 lifetime）”
  之间做选择；MessagePack 的 str 是原始 UTF-8，没有这个问题。
* **配置**：命名/位置结构体、pretty、深度/长度上限、未知字段策略。基本类型
  阶段主要是深度/长度上限；配置放在具体 encoder/decoder 类型里即可。
* **driver 公开化**：`abs_denco` 现在的三个驱动在 `#[cfg(test)]` 的
  `example_` 里，格式 crate 测试要么复制一份，要么把驱动提到公共模块。
* **`TrFormat`**：目前是空 marker，组合层不做的话它没有实际作用。

### 8.3 建议顺序

1. 先定错误模型（§8.1.1）和 `T`/Output/allocator 约定（§8.1.3）。
2. 决定组合层归属（§8.1.2）——推荐补回共享的类型级/格式层，而不是让
   `json_denco` / `mp_denco` 各自发明。
3. 在 `mp_denco` 做纵向切片：`u64`/`i64`/`f64`/`bool`/`str`/`[u8]`、
   `Vec<u64>`、`BTreeMap<String, u64>`，加一条解码错误路径和一条零拷贝 str 路径；
   用本地 driver 测试。
4. 再做 JSON：转义、`NaN` 错误、命名/位置模式；JSON 是错误模型和 hybrid 输出的
   压力测试。
5. 最后做 derive/struct；derive 依赖 `T` 约定与类型级 trait。

## 九、错误模型与输出 handle（第五轮，修订 2）

### 9.1 错误的来源分层

| 来源 | 例子 | 应该由谁产生/持有 |
| --- | --- | --- |
| IO / 设备 | `fill_buf` 失败、`Drained`、取消 | 驱动 |
| 格式 / 协议 | JSON `NaN`、非法转义、数字溢出、类型不匹配 | 状态机（格式层） |
| 契约破坏 | `read > 窗口`、零进度、未完成就取结果 | 驱动 |
| 配置 / 用法 | 深度超限、不支持的字段模式 | 状态机或调用方 |

`TrEncoder` / `TrDecoder` 只是状态机的资源提供者，本身不“遇到”错误；错误由
`feed` 推进时产生。但失败偏移是**所有格式都需要**的通用信息，因此不能只交给
驱动去猜，必须成为状态机错误类型的硬约束。

### 9.2 `TrDecodeError`：失败偏移是通用契约

```rust
/// 解码状态机失败时必须提供的定位信息。
pub trait TrDecodeError: core::error::Error {
    /// 失败判定发生前，本次 `feed` 已从 `rx` 消费的字节数。
    /// 失败所在的字节不计入，因此它同时是 `rx` 中非法输入的偏移量。
    fn read(&self) -> usize;

    /// 自解码开始到失败判定为止累计消费的字节数，包含本次的 `read`。
    fn sum(&self) -> usize;
}

pub trait TrDecodeMachine {
    type Error: TrDecodeError;

    /// 成功：`rx` 的前缀被消费；失败：机器状态作废，驱动丢弃 decoder。
    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error>;
}

pub enum DecodeMachineStatus {
    Progress { read: usize, needed: usize },
    Success { read: usize, sum: usize },
}
```

`TrBorrowingDecodeMachine<'buf>` 的 `Error` 同样约束为 `TrDecodeError`：

```rust
pub trait TrBorrowingDecodeMachine<'buf> {
    type Error: TrDecodeError;
    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error>;
}
```

约定：

* 失败时机器**不消费**导致失败的那个字节；`read` 指向它，驱动可以安全地提交
  `rx[..read]`、报告 `sum`（= 之前累计 + `read`）；
* EOF 也算失败：`read` = 已收到的前缀长度，`sum` 含义相同；
* `DecodeMachineStatus` 不再有 `Failure` 变体，`Result::Err` 承担失败；
* 每个格式的错误类型（`JsonError` / `MpError`）实现 `TrDecodeError`，携带这两个
  字段；也可以在 `abs_denco` 提供共享包装：

```rust
pub struct DecodeError<TyKind> {
    pub kind: TyKind,
    pub read: usize,
    pub sum: usize,
}

impl<TyKind: core::error::Error> TrDecodeError for DecodeError<TyKind> { ... }
```

各格式既可以复用 `DecodeError<JsonErrorKind>`，也可以自定义错误类型实现该 trait。
测试用的 infallible 解码器可以提供一个 `impl TrDecodeError for core::convert::Infallible`
（`read`/`sum` 返回 0），避免为 mock 写样板。

### 9.3 `type Error` 在 encoder/decoder 上只是类型投影

```rust
pub trait TrDecoder<T: ?Sized> {
    type Error: TrDecodeError;
    type Machine<'a>: TrDecodeMachine<Error = Self::Error> where Self: 'a;
    type Output: Borrow<T>;

    fn machine(&mut self) -> Self::Machine<'_>;
    fn try_into_output(self) -> Result<Self::Output, Self>;
}
```

它不持有错误实例，只为驱动提供可命名的错误类型。原因是机器是 `D::Machine<'_>`，
其错误类型 `<D::Machine<'_> as TrDecodeMachine>::Error` 里的 `'_` 是函数内部的
借用生命周期，写不进驱动返回类型；decoder 上的 `type Error` + `Machine<'a>:
TrDecodeMachine<Error = Self::Error>` 把这个投影固定下来。encoder 侧同理。

### 9.4 编码侧是否对称？

解码的 `read`/`sum` 是硬需求。编码侧同样可能出现“写了一半才发现错误”（例如
JSON 字符串含非法字符、`NaN`），驱动的输出偏移也有诊断/截断价值。建议对称定义：

```rust
pub trait TrEncodeError: core::error::Error {
    /// 失败判定前，本次 `feed` 已写入 `tx` 的字节数。
    fn written(&self) -> usize;
    /// 自编码开始到失败判定为止累计写入的字节数，包含本次的 `written`。
    fn sum(&self) -> usize;
}

pub trait TrEncodeMachine {
    type Error: TrEncodeError;
    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error>;
}
```

`Infallible` 同样可以补一个 `TrEncodeError` 实现。若认为编码错误极少、暂时不需要
输出偏移，也可以先只给解码加约束，编码的 `Error` 不设 `TrEncodeError` bound；
但两边形状会不对称，后续补 bound 是 breaking change。

### 9.5 上一版为什么被否决

* `type Error` + `take_error` + `Failure` 状态：错误实例住在被动对象里，机器要写回
  对象私有槽，耦合且不可测；
* 错误挂在机器上但用 `Failure` 状态 + 侧信道：等价于把 `Result` 拆成两半，驱动要
  做 `drop(machine)` → `take_error()` 的额外步骤；
* 错误挂在 `TrFormat` / ctx 上：需要额外的格式上下文参数；格式机器本身已经知道
  自己的格式，没有必要再引入一层；
* 只让驱动记录偏移：失败偏移由机器最清楚，交给驱动推断会在异步段/短读场景下
  失真，故改为 `TrDecodeError` 硬约束。

### 9.6 `Output: Borrow<T>` 就是 handle 的 bound

`Borrow<T>` 不要求 `Output = T`，也不强制 copy/move `T`。它接受：

* `Output = T`（owned 标量）；
* `Output = &'alloc mut T`（placement 写入 arena 后的可变句柄）；
* `Output = bumpalo::boxed::Box<'alloc, T>`（bumpalo 的 Box 已实现
  `Borrow<T>` / `BorrowMut<T>`，见 bumpalo `src/boxed.rs`）；
* `Output = Box<T, A>`、`Output = String`（`T = str`）、`Output = Vec<u8>`（`T = [u8]`）。

驱动拿到的是 handle 本身，`T` 留在 arena/堆上，不需要再搬一次。只有“泛型代码需要
可变访问”时才需要 `BorrowMut<T>`；具体 handle 类型在调用点已知，直接用它的
`&mut *handle` 即可，所以 trait 上保留 `Borrow<T>`（也用它容纳共享零拷贝
`&'buf str`）。外部 handle 若没实现 `Borrow<T>`，在本地 newtype 上补一个 impl。

### 9.7 第一阶段 probe 的范围

* 位置：`json_denco/tests/probe_.rs`（集成测试，删掉即可，不污染公开 API）。
* 类型：`u64`、`str`（owned + 借用两种 decoder）、`[u8]`（JSON 里按数字数组处理）、
  写死的 `JsonVecU64Encoder/Decoder`。
* 驱动：本地 encode-to-Vec + decode-from-slice + 零拷贝 decode；`feed` 返回
  `Result`，`Err` 时直接上报；解码错误通过 `read()` / `sum()` 报告精确偏移。
* 测试：四类往返；错误路径（数字溢出、未闭合字符串）；零拷贝指针相等。
* 明确不做：JSON 转义完整性、`\uXXXX`、嵌套容器、derive。
