# 嵌套 / mixed TagWidth 探针结果

探针：`.tmp/derive_probe/nested_probe/`（不提交）。
运行：`cargo run --offline`；`cargo clippy --offline` 无警告。

## 类型

```rust
struct Outer { id: u64, kind: Kind, items: Vec<u64>, blobs: Vec<Vec<u8>> }
enum Kind {
    Unit,
    Num(u64),
    Inner { name: String, tags: Vec<String> },
}
```

- Outer `TAG_WIDTH = u16`；Kind（variant tag 与 Inner 字段 tag）`TAG_WIDTH = u32`。
- 同一产品机里同时出现 u16 与 u32 的 key/tag。

## 已通过

- Outer 字段 u16 key；Kind variant tag u32；Inner 字段 u32 key；嵌套 map/array
  的容器栈正确 pop/计数。
- struct 字段是 enum；enum 的 struct variant payload 是嵌套 struct；字段级
  `Vec<u64>` / `Vec<str>` / `Vec<[u8]>`；1 字节 sync/async 往返。
- 动作携带 `key_width`/`tag_width`：宽度错误在 tag marker 处报 `InvalidTag`。
- 字段级 Vec 用 `WriteFieldBegin`/`WriteFieldEnd` + Seq 动作；Struct entries 只
  在 FieldKey 时增加，字段值/子容器不重复计数。

## 结论

- mixed TagWidth 可行，前提是宽度随动作/容器帧传递，而不是 token 层全局配置。
- 嵌套 enum/struct 与字段级 Vec 可行；parser 保持类型专属子状态，token 层只
  维护容器栈和 key 宽度。
- 生成器仍用“预生成动作计划”验证 action/ack 协议；derive 需要 cursor/栈状态机。

## 未覆盖

- JSON enum；enum-in-enum / struct-in-struct 的通用 derive 生成；显式 enum tag
  的产品机路径；tag 碰撞在完整产品机中的多 variant 路径。
- unit 采用 `[tag, nil]`；`[tag]` 未采用。
