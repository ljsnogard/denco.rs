# 探索探针历史存档（临时）

本目录保存双层状态机探索阶段的探针源码，目的是让设计结论可追溯；**不是生产
代码，也不是 workspace member**。探索（阶段 D/E）完成后应整体删除。

## 内容

| 目录 | 覆盖 |
| --- | --- |
| `byte_probe/` | 阶段 A：玩具字节格式、Array/MapName/MapTag、count、1 字节 sync/async |
| `json_probe/` | 阶段 B 预验证：JSON 叶子 codec 复用、对象框架、1 字节 sync/async |
| `enum_probe/` | enum `[variant_tag, payload]`、Field Tag 复用、variant tag 碰撞 rehash、Vec<T> |
| `nested_probe/` | mixed TagWidth、struct 字段是 enum、struct variant 嵌套、字段级 Vec<T> |
| `pg_compose_probe/` | parser/generator 组合方式对比：每类型状态机 vs 扁平 state enum；协议级 action/ack 与错误偏移对比 |
| `pg_probe/` | P1–P3 + NeedElemOrEnd：真实 MP 字节层的 A 风格 parser/generator（无预生成计划）、泛型产品机、1 字节 sync/async、多字节容器头回归、enum `[variant_tag, payload]`、嵌套 struct/enum 与 mixed TagWidth、未知长度 Vec 的析取动作 |
| `json_enum_probe/` | P4 + NeedElemOrEnd：JSON enum `["variant_name", payload]`、`VariantName` 事件与 `WriteVariantTag{tag,width,name}`、未知长度数组、JSON token 层 1 字节 sync/async |
| `findings/` | 上述探针的结论记录 |
| `one_off/` | 早期单文件探针（事件级/配置级/tag 碰撞/GAT 失败等），历史参考 |

## 运行

每个 crate 自带 `[workspace]`，独立构建：

```bash
cd probes/nested_probe
cargo run --offline
```

`target/`、`Cargo.lock` 按仓库 `.gitignore` 忽略；不要把构建产物提交。

## 维护约定

- 新探针优先放 `.tmp/derive_probe/` 迭代；验证出结论后，把**有保留价值**的
  源码复制到本目录并提交，作为历史记录。
- 探索结束后删除整个 `probes/`；设计结论已进入 `dev-notes/`，源码历史由 git
  保留。
- 不要把本目录加入根 workspace，也不要让正式测试依赖它。
