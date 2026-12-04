# enum + Field Tag 探针结果

探针：`.tmp/derive_probe/enum_probe/`（不提交）。
运行：`cargo run --offline`；`cargo clippy --offline` 无警告。

## 1. 采用的 wire 形态

```text
enum payload = [variant_tag, payload]
variant_tag  = 固定宽度 uint（u16: 0xcd + 2B；u32: 0xce + 4B）
unit         = [variant_tag, nil]
newtype      = [variant_tag, value]
tuple        = [variant_tag, [field0, field1, ...]]
struct       = [variant_tag, {field_tag: value, ...}]
Vec<T>       = [variant_tag, [elem0, elem1, ...]]
```

- `variant_tag = truncate(FNV-1a32(variant_name), TAG_WIDTH)`；冲突时
  `FNV-1a32(name || 0x1F || salt_be32)`，salt 从 1 递增。
- struct variant 的字段 tag 用同一套 FNV/rehash；字段 tag 和 variant tag 是
  两个独立作用域。
- `f999` / `f1194` 在 u16 下原始 tag 都是 11782；rehash 后 `f1194` 得到 2680，
  探针断言两者不同。u32 下完整 FNV 不同，不 rehash。

## 2. 已通过

- 10 个 variant：unit、两个碰撞 unit、newtype(u64)、newtype(str)、
  tuple(u64, str)、struct { id: u64, name: str }、Vec<u64>、Vec<str>、
  Vec<[u8]>。
- 每个 variant 的编码/解码在 1 字节同步 + 1 字节异步驱动下一致，往返相等。
- wire 形状：外层 `0x92`；unit `0xc0`；pair 嵌套 `0x92`；record 嵌套
  `0x82` + 两个字段 tag；Vec 用 array header。
- 错误路径：未知 variant tag、u16/u32 宽度不匹配、外层 array count != 2。
- Field Tag 作为 variant tag 和 struct variant 字段 tag 都工作；固定宽度 key
  让宽度不匹配在 token 层直接暴露。

## 3. 为了支持 enum，原语需要扩展

解码：

```rust
enum TokenEvent {
    SeqBegin { count: usize },
    SeqEnd,
    StructBegin { count: usize },
    StructEnd,
    VariantTag(u32),
    FieldKey(FieldKey),
    Value { kind: TokenKind, value: Value },
}

enum DecodeAction {
    NeedSeqBegin,
    NeedSeqEnd,
    NeedStructBegin,
    NeedStructEnd,
    NeedVariantTag,
    NeedFieldOrEnd,
    NeedValue { kind: TokenKind },
    Done,
}
```

编码：

```rust
enum EncodeAction<'v> {
    WriteSeqBegin { count: usize },
    WriteSeqEnd,
    WriteVariantTag { tag: u32 },
    WriteStructBegin { count: usize },
    WriteStructEnd,
    WriteField { field: FieldRef, kind: TokenKind, value: ValueRef<'v> },
    WriteValue { kind: TokenKind, value: ValueRef<'v> },
    Done,
}

enum EncodeAck {
    SeqBegin, SeqEnd, VariantTag, StructBegin, StructEnd, Field, Value,
}
```

token 层需要：

- 容器栈：每帧记录 `Seq/Struct`、count、entries；
- `NeedVariantTag` 与 `NeedFieldOrEnd` 都读固定宽度 tag，但发出不同事件
  （`VariantTag` vs `FieldKey`）；
- `NeedSeqBegin`/`NeedStructBegin` 压栈；`NeedSeqEnd`/`NeedStructEnd` 弹栈；
  MP 无 end tag，所以结束动作写 0 字节；
- 当前帧是 Seq 时，元素/子容器开始时 entries++；是 Struct 时，FieldKey 时
  entries++，字段值不重复计数；
- 外层 enum 是 `Seq(2)`：VariantTag 是第 1 个元素，payload 是第 2 个元素。

## 4. 结论

**在当前探针范围内可行**：`[variant_tag, payload]` + 固定宽度 FNV tag +
序列事件可以表达 unit/newtype/tuple/struct variant 和 Vec<T>；Field Tag 的
“名字 → FNV tag → wire key”机制可以直接复用到 variant tag 和 struct variant
字段 tag。

## 5. 仍未覆盖 / 需要决策

1. **混合 TagWidth**：同一 enum 的 variant tag 与字段 tag 用同一宽度；如果
   struct 包含 enum 且两者 TagWidth 不同，token 层需要按容器帧切换 key 宽度。
   当前探针只有一个 enum 的宽度，未测嵌套混合宽度。
2. **字段级嵌套容器**：struct variant 的字段目前只放基本 u64/str/[u8]；如果
   字段是 `Vec<T>`，`WriteField { value }` 不够，需要 field begin/end 或
   “field value 是 seq” 的动作。
3. **嵌套 enum / 嵌套用户类型**：探针只解析顶层 enum；嵌套 enum 需要 parser
   子机/栈与 token 层容器栈配合，原语可能够，但未验证。
4. **tuple variant 的嵌套字段**：tuple 元素目前是基本类型；嵌套容器同样需要
   seq 元素级组合。
5. **JSON enum**：未做；JSON 大概率用 variant 名字符串作为 key，需要另一套
   token 层动作（或同名 `VariantKey` 的字符串形态）。
6. **unit payload 形态**：用 `[tag, nil]` 保持固定 2 元；也可以 `[tag]` 只写
   1 元。当前选 nil 是为了统一 arity。
7. **generator 形状**：探针用“预生成动作计划”验证 action/ack 协议；derive
   生成器需要真正的 cursor/栈状态机来产生嵌套动作。
