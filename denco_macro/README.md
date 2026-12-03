# denco_macro

`denco_macro` 提供两个派生宏：

- `#[derive(Encode)]`：生成 `abs_denco::en::TrEncodable` 实现；
- `#[derive(Decode)]`：生成 `abs_denco::de::TrDecodable` 实现。

生成物是**格式无关**的用户类型层 Encoder/Decoder 对象：它们只依赖
`TrEncodeCtx` / `TrDecodeCtx`，不出现 JSON / MessagePack 类型。具体格式由调用方
传入的上下文决定：

| 格式 | 编码上下文 | 解码上下文 | 结构体表示 |
| --- | --- | --- | --- |
| JSON | `json_denco::en::JsonEncodeCtx` | `json_denco::de::JsonDecodeCtx` | 命名对象 |
| MessagePack | `mp_denco::en::MpEncodeCtx` | `mp_denco::de::MpDecodeCtx` | 位置 array（第一版） |

## 依赖

使用者的 `Cargo.toml` 需要：

```toml
[dependencies]
abs_denco = { path = "../abs_denco" }
abs_str = { git = "https://gitee.com/lino_snsalias/abs_str-rs.git", default-features = false, features = ["str_alloc"] }
denco_macro = { path = "../denco_macro" }
json_denco = { path = "../json_denco" }   # 或 mp_denco
```

生成代码引用 `::abs_denco`，所以 `abs_denco` 必须以这个名字作为直接依赖。

## 基本用法

```rust
use abs_str::String;
use denco_macro::{Decode, Encode};
use std::alloc::Global;

#[derive(Debug, PartialEq, Eq, Encode, Decode)]
struct Sample {
    id: u64,
    name: String<Global>,
    data: Vec<u8, Global>,
}

let sample = Sample {
    id: 42,
    name: String::from_str_in("hello", Global),
    data: vec![1, 2, 3],
};

let encoder = Sample::encode(&sample, json_denco::en::JsonEncodeCtx::new());
let decoder = Sample::decode(json_denco::de::JsonDecodeCtx::new());
```

`encoder` 实现 `abs_denco::en::TrEncoder<Sample>`，`decoder` 实现
`abs_denco::de::TrDecoder<Sample, Output = Sample>`；同步 / 异步驱动都只接触
这两个基础 trait。

## 当前支持的字段类型

派生宏不解析字段类型，字段类型必须能被对应格式上下文提供：

| 字段类型 | 编码子对象 | 解码子对象 |
| --- | --- | --- |
| `u64` | 现有 `U64Encoder` | 现有 `U64Decoder` |
| `abs_str::String<Global>` | 薄包装 `StringEncoder` | 薄包装 `StringDecoder` |
| `Vec<u8, Global>` | 薄包装 `VecBytesEncoder` | 薄包装 `VecBytesDecoder` |

`Vec<u8>` 默认 allocator 就是 `Global`，可以照常写 `Vec<u8>`；字符串不能用标准库
`String`，必须用 `abs_str::String<Global>`。字段类型集合写在
`TrEncodeCtx` / `TrDecodeCtx` 的 where 子句里；新增字段类型需要同时扩展
`abs_denco` 的 trait 与格式 crate 的工厂。

## 生成代码的组织

派生宏在用户类型所在模块生成：

- `#[doc(hidden)] pub struct __DencoEncode{Type}` / `__DencoDecode{Type}`；
- 对应的 `...Machine` 与 `...Stage`；
- `impl TrEncoder<Type>`、`impl TrEncodable`、`impl TrDecoder<Type>`、
  `impl TrDecodable`。

状态机按 `Begin -> Head(i) -> Value(i) -> ... -> End -> Done` 推进，每个字段一个
子对象槽；没有递归 Visitor，也没有运行时分配。字段子对象在字段开始时懒创建、
字段完成后立即 drop，可以跨多次 `feed` 存活。

## 已知限制

- 只支持具名字段结构体，至少一个字段；不支持 enum、tuple struct、unit struct。
- 不支持泛型、生命周期或 const 参数。
- 不支持 `Option`、`map`、未知字段跳过、按名乱序匹配、`#[denco(...)]` 属性。
- 只做 owned 输出（`Global`）；arena / borrowing 需要后续的 allocator 投影。
- 嵌套用户类型尚未接入；`TrEncodeCtx::sub_ctx` 已预留。
- MP 只做位置 array 模式；命名 map 模式等待 MP format 层补 map 头。
- JSON 字段名只按 UTF-8 原始字节写出，不做完整转义；空白跳过、`\uXXXX` 未做。
- 子解码器在 `Success` 后仍无法取走输出时，生成代码会 `panic!`（内部契约破坏）。
