# 字节级双层状态机探针结果（阶段 A）

探针：`.tmp/derive_probe/byte_probe/`（不提交）。
运行：`cargo run --offline`；`cargo build --offline` / `cargo clippy --offline` 均无警告。

## 1. 已通过

同一个产品机类型接真实 `abs_denco` + `abs_buff` 驱动：

- 同步：`std::io::BufReader::with_capacity(1)` / `std::io::Write`；
- 异步：`abs_buff::SliceBuffRead` / `SliceBuffWrite` + noop waker；
- 1 字节窗口下，同步/异步的编码字节与解码输出完全一致。

覆盖：

| 场景 | 结果 |
| --- | --- |
| Array + NullPlaceholder（全 None / 部分 Some / 全 Some） | 通过，sync/async 1 字节一致 |
| MapName + Absent（空容器 / 部分 / 全 Some） | 通过 |
| MapTag u16 / u32 读写 | 通过，wire 长度 23/27（framed）、22/26（MP） |
| count = Exact / Range / Ignore | 通过；Exact 错误偏移 = count 字节之后 |
| allow_empty = false + 空容器 | 通过（按容器结束时 entries==0 判定） |
| Fixed / Any 顺序 | 通过；Fixed 允许跳过 Absent 字段 |
| 未知字段 / 重复字段 | 通过（Error） |
| MapName + Null（显式 null） | 通过 |
| MP 风格：有 count、无 end tag | 通过（Array/MapName/MapTag u16/u32） |

产品机形状已验证可用：

- `ToyDecodeMachine<'a, P>` / `ToyEncodeMachine<'a, 'v, G>`；
- decoder/encoder 对象持有 parser/generator + 持久状态 + config；
- `machine()` 借用它们，`feed` 是唯一推进入口；
- `try_into_output` 检查 `Step::Done` 后取出 parser 结果；
- 复合层只吃/吐 `TokenEvent` / `DecodeAction` / `EncodeAction` / `EncodeAck`；
- 没有字段类型 → 子 codec 的 GAT 投影，没有新增 ctx 闭集约束；
- `TAG_WIDTH` 已是 parser 关联 const，token 层按它读写 MapTag；
- `FieldRef { index, name, tag }` 已验证让 token 层按 layout 选 key。

## 2. 已确认的决策（2026-12-04）

| 决策 | 结论 |
| --- | --- |
| 编码 key | `WriteField { field: FieldRef }`（index/name/tag），token 层按 layout 选 |
| NeedFieldOrEnd / NeedStructEnd | `NeedFieldOrEnd` = key-or-end；保留 `NeedStructEnd`，第一版生成物不构造 |
| Fixed 顺序 | 声明顺序子序列：允许跳过 Absent，只拒绝逆序 |
| TAG_WIDTH | parser 关联 const `TAG_WIDTH: TagWidth`；产品机/token 层读它，格式用同一 const 实例化 |
| count 默认 | JSON 无 count（Ignore）；MP Array = Exact；MP Map = Range |
| allow_empty | 容器真正结束时按 `entries == 0` 检查，不看 header count |

## 3. 实现约定（不是公共 API）

- token 层错误：`err.read` 相对当前 token 起点，产品机用
  `rebase_(feed 内前缀 read, total + read)`；
- parser/语义错误：直接用本次 feed 已消费量 `read` 与 `total + read` 构造，
  不能再 rebase 一次（count 错误在 1 字节窗口下暴露过 read > window 的 bug）。
- `FieldKey::Name(&str)` 借用 token 层本次解析出的名字缓冲；事件不跨 feed 保存。
- `NeedFieldOrEnd` 下 token 层必须按首字节派发 key/end；只按 layout 固定读
  name/tag 会让空 map 失败。

## 4. 仍未定

- 原语/用户类型层 trait 正式名字；
- `StructBegin { count }` 用 Option 还是两种事件；
- `NeedStructEnd` 将来是否真的用于「字段耗尽」严格校验（会牺牲错误精度）；
- SkipValue / Null 槽类型 / HolePolicy 默认值 / enum+嵌套；
- 公开类型路径（产品机、parser trait 放在哪个 crate/模块）。
