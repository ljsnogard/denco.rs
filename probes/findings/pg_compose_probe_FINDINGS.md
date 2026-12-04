# parser/generator 组合方式对比探针结果

探针：`probes/pg_compose_probe/`（源码先在 `.tmp/derive_probe/pg_compose_probe/`
迭代，验证后复制入库；无外部依赖，`cargo run --offline` 直接跑）。
日志：`.tmp/derive_probe/pg_compose_probe_run.log`（git 忽略）。

## 目的

在协议级（不含字节层/窗口/IO）比较 §4.1 的两种组合方式，确认 action/ack 序列、
错误偏移是否受组合方式影响，并给出 derive 阶段的组合形状结论。

- 方案 A（`a_.rs`）：每类型一个状态机 + 静态子机组合。
- 方案 B（`b_.rs`）：扁平 state enum + 显式 `Vec` 栈。
- `harness_.rs`：同一组 MP 语义事件脚本驱动两者；错误偏移用「事件序号 + 1」
  模拟绝对偏移。

## 类型图

```text
Outer  (TAG_WIDTH = u16) { id: u64, kind: Kind, items: Vec<u64>, meta: Inner }
Kind   (TAG_WIDTH = u32) { Num(u64), Nested(Inner), Deep(InnerKind) }
Inner  (TAG_WIDTH = u32) { code: u64 }
InnerKind (TAG_WIDTH = u32) { A, B(u64) }
```

覆盖：struct 字段、字段级 `Vec<u64>`、enum 的 leaf/嵌套 struct/嵌套 enum payload、
unit variant、mixed TagWidth、同一 `Inner` 类型出现在两处（enum payload 与 struct
字段）。4 个样本值覆盖上述 variant；`Inner`/`InnerKind`/`Outer/Kind` 的宽度不同。

## 通过项（32 项检查，0 失败）

- 4 个样本：decode / encode 动作序列 A == B，输出 A == B 且等于期望值。
- 样本 #0：decode 23 个动作、encode 23 个动作与手写期望完全一致。
- 6 个错误用例的错误类别与偏移完全一致：

| 用例 | A | B |
| --- | --- | --- |
| 未知 variant tag | `UnknownVariant @ 6` | 同 |
| Inner 未知字段 | `UnknownField @ 8` | 同 |
| Inner 缺字段 | `MissingField @ 8` | 同 |
| Inner count 不匹配 | `CountMismatch @ 7` | 同 |
| id 类型不符 | `WrongType @ 3` | 同 |
| 重复字段 id | `DuplicateField @ 4` | 同 |

## 结论

1. **action/event/ack 协议与组合方式正交**：两种实现的序列完全相同；组合方式
   只影响代码组织。
2. **错误偏移与组合方式无关**：子机不持有偏移，语义错误由产品机按已消费量
   附加绝对偏移；父机只透传子机错误类别。
3. **无递归类型图不需要运行时栈**：B 的 `Vec` 栈只用于区分同一类型（`Inner`）
   的两处复用站点；A 用类型化子机自然区分。栈的收益只在递归类型（本轮不做）。
4. **宽度来源不同**：A 从子机 `TAG_WIDTH` 关联 const 取（mixed TagWidth 自然）；
   B 对整图硬编码宽度。
5. **A 的协议规则（derive 必须遵守）**：
   - 进入嵌套字段/variant：父机创建子机并调用子机 `start()`，把动作直接上抛；
   - 子机 `on_event` 返回 `Done` 是**内部信号**，父机必须拦截、`finish()` 取
     `Output`，然后构造自己的收尾动作（如 `NeedSeqEnd` / `NeedFieldOrEnd`），不能把
     `Done` 上抛给产品机；
   - 编码侧对称：子机 `next()` 返回 `Done` 时，父机切换自己的收尾动作并继续，
     `ack` 按当前活跃子机路由。

## 代码形状

| 项 | A | B |
| --- | --- | --- |
| 实现行数 | 1020 | 694 |
| 机器类型 | 8（4 parser + 4 generator） | 2（1 parser + 1 generator） |
| 状态 enum | 8 个，共 56 变体（decode 26 / encode 30） | 2 个，共 41 状态（decode 20 / encode 21） |
| 堆分配 | 无 | `Vec` 栈（本图 2 处站点） |
| 子类型复用 | 有（机器独立） | 无（整图状态硬编码） |
| per-type derive | **可行** | **不可行**（宏看不到子类型字段表） |

## 决策

选 **A**：per-type derive 只能生成「每类型一个状态机 + 父机组合子机」的形状；
B 需要整图宏或 schema 解释器，与当前 derive 路线冲突。B 探针保留作为历史对照。

## 未覆盖

- 真实字节层（MP token 层 + 产品机）与 1 字节 sync/async：下一阶段接入；
- JSON enum（variant 名字符串 key）的原语形态未定；
- tag 碰撞 rehash、显式 tag、未知字段 Skip / duplicate First/Last；
- 递归类型（Box）与由此产生的运行时栈需求。
