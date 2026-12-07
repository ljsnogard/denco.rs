# denco_macro

`denco_macro` 提供两个格式无关的派生宏（以及 `type-id` 下可选的
`TrHasTypeId`）：

- `#[derive(Encode)]`：生成私有 `__DencoEncode{Type}`（实现
  `abs_denco::message::TrMessageEncoder`）与 inherent 入口
  `denco_encoder(&MessageConfig) -> impl TrMessageEncoder<'_>`；
- `#[derive(Decode)]`：生成私有 `__DencoDecode{Type}`（实现
  `abs_denco::message::TrMessageDecoder`）与 inherent 入口
  `denco_decoder(&MessageConfig) -> impl TrMessageDecoder<Output = Self>`；
- 开启 `denco_macro/type-id` 后额外提供
  `#[derive(TrHasTypeId)]`（显式选择，不随前两个 derive 附带）。

生成物只依赖 `abs_denco::message` 的语义动作/事件，不出现 JSON / MessagePack
类型；具体格式由 format crate 的 wrapper（`MpDecoder`/`MpEncoder`/`JsonDecoder`/
`JsonEncoder`）与驱动决定。设计背景见 `dev-notes/2026-12-05-derive-user-entry.md`
与 `dev-notes/2026-12-04-derive-sans-io.md`。

## 依赖

```toml
[dependencies]
abs_denco = { path = "../abs_denco" }
abs_str = { git = "https://gitee.com/lino_snsalias/abs_str-rs.git", default-features = false, features = ["str_alloc"] }
denco_macro = { path = "../denco_macro" }
json_denco = { path = "../json_denco" }   # 或 mp_denco
```

生成代码引用 `::abs_denco`，因此 `abs_denco` 必须以这个名字作为直接依赖。

## 基本用法

```rust
use abs_str::String;
use core::alloc::Global;
use denco_macro::{Decode, Encode};

#[derive(Debug, PartialEq, Encode, Decode)]
struct Sample {
    id: u64,
    name: String<Global>,
    tags: Vec<u64>,
}

let config = mp_denco::message::MpFormatConfig::map_tag_default().message;
let sample = Sample { /* ... */ };

let generator = sample.denco_encoder(&config);
let parser = Sample::denco_decoder(&config);
// generator / parser 交给 mp_denco::message::{MpEncoder, MpDecoder} 与驱动。
```

## 支持的类型

- 标量：`u8`..`u128`、`i8`..`i128`、`f32`/`f64`、`bool`、`char`、`()`、
  `abs_str::String<A>`（字段类型的路径末段必须是 `String`，类型别名不支持）；
- `Option<leaf>` / `Option<用户类型>`（容器型 Option 用 `...OrNull` 析取）；
- 序列：`Vec<T>`（`T = u8` 时映射 Bytes）、`Vec<Option<T>>`、
  `Vec<用户类型>` / `Vec<Option<用户类型>>`，以及 `VecDeque`/`LinkedList`/
  `BinaryHeap`/`BTreeSet`/`HashSet`（leaf 或用户类型元素）；
- 自由 map：`BTreeMap<K, V>` / `HashMap<K, V>`（K = String 或整数，V = leaf 或
  用户类型）；
- 数组/切片：`[T; N]`（leaf / 用户类型）、`&[T]` / `&mut [T]`（只编码）、
  `Box<[T], A>` / `Rc<[T], A>` / `Arc<[T], A>`（leaf / 用户类型）；
- 包装：`Box<T>` / `Box<T, A>` / `Rc<T>` / `Arc<T>`（leaf / 用户类型）；
- 嵌套容器一层：`Vec<Vec<T>>`、`Vec<Option<Vec<T>>>`、`Option<Vec<Vec<T>>>`、
  `BTreeMap/HashMap<K, Vec<T>>`；
- 嵌套用户类型（struct 字段与 enum payload，静态子机组合、无 `dyn`）；
- allocator 投影：`Vec<T, A>`、`String<A>`、`Box<T, A>`、owned 切片 allocator
  与 allocator 泛型用户类型 `Foo<A: Allocator + Default>`（解码侧补
  `Default`，编码侧只需 `Allocator`；`where` 子句暂不支持）。

## 属性

类型级：`#[denco(tag_width = "u16"|"u32")]`（默认 u16）、
`#[denco(decoder = "...")]` / `#[denco(encoder = "...")]`（入口改名）。

字段/variant 级：`rename`、`alias`（可重复）、`tag`（显式 tag）、`default`、
`skip`。详见 crate 文档。

## 当前限制

- enum payload / tuple struct 的容器型元素（`Vec`/数组/切片/map/包装）暂不支持；
- 更深嵌套容器、内层非 `Vec`、内层元素 `Option`、`Option<map/array>`、
  map 作为序列元素暂不支持（详见
  `dev-notes/2026-12-05-p2-containers-and-allocator.md` §2.4）；
- `&[T]` / `&mut [T]` 解码与 arena/借用输出属 P3；
- Rc/Arc 与 BTree* 的自定义 allocator 受 nightly `allocator_ext`/
  `btreemap_alloc` 限制（P3 收口）；
- `HashMap`/`HashSet` 生成物直接引用 `::std::collections`，使用它们的 crate
  需要 std；
- 字段类型识别基于路径末段（类型别名、`std::string::String` 不支持，字符串
  必须用 `abs_str::String<A>`）。


## 类型 ID（`type-id` feature）

`denco_macro/type-id` 与 `abs_denco/type-id` 必须同时开启。开启后可以用
**显式** derive 给具名 struct / enum 生成结构化类型指纹：

```rust
use abs_denco::type_id::TrHasTypeId;
use denco_macro::{Decode, Encode, TrHasTypeId as TrHasTypeIdDerive};

#[derive(Encode, Decode, TrHasTypeIdDerive)]
struct User {
    id: u64,
    name: String,
}

let wire_id = User::TYPE_ID_64;
let full = User::TYPE_ID_128;
```

- 三个宽度（`TYPE_ID_128` / `TYPE_ID_64` / `TYPE_ID_32`）各自用原生宽度哈希，
  不是 128 位值的截断；`TYPE_NAME` 为 `module_path!()::Type`。
- 默认 FNV-1a 32/64/128；把 `abs_denco` 的 feature 换成 `type-id-murmur3`
  可切换为 Murmur3 x86_32 / MurmurHash64A / x64_128。哈希算法是线上兼容性契约
  的一部分，同一 workspace 只能选一种。
- 指纹只描述类型 schema：`#[denco(rename)]` 参与；`#[denco(skip)]`、`PhantomData`
  witness 不参与；`#[denco(default)]` / `#[denco(alias)]` 不影响；
  `#[denco(tag)]` / `#[denco(tag_width)]` **不参与**（它们只在 format 级布局下生效）。
- `Vec<u8>` / `&[u8]` / `Box<[u8]>` 是 `bytes`；`VecDeque<u8>` 等仍是 `seq<u8>`；
  `abs_str::String<A>` 与 `str` 同 ID。
- 递归类型、手写 codec 类型或需要固定线上 ID 的类型**不要派生**，直接手写
  `impl abs_denco::type_id::TrHasTypeId`；递归可用
  `path_id_32` / `path_id_64` / `path_id_128` 打断。
- 完整规范与稳定性契约见 `abs_denco` 的
  [#8](https://github.com/ljsnogard/denco.rs/issues/8) 与
  `dev-notes/2026-12-08-type-id-restore.md`。
