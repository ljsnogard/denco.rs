# abs_denco 驱动层（D0）：feature 门控的 sans-io 驱动契约

> **当前结论**：`abs_denco` 通过**默认关闭**的 optional feature 提供四种驱动层
> （`driver::sync` / `driver::buffex` / `driver::tokio` / `driver::compio`）。
> 驱动只负责「一条完整消息」的设备搬运与收尾，协议推进仍由 sans-io 状态机完成；
> 默认构建保持 `no_std` + 零依赖边界不变。错误统一为 `DriverError`（EOF 由驱动层
> 合成），异步取消统一走 `gen_mcf2` 契约，实现零 unsafe。本文记录该决策的因果与
> 抽象原理；实现细节见 `abs_denco/src/driver/`。

---

## 1. 背景：驱动层是 sans-io 抽象的「消费侧」

denco v0.2 的核心取舍是 **sans-io**：状态机不接触 IO，只暴露
`TrDecoder`/`TrDecodeMachine` 与 `TrEncoder`/`TrEncodeMachine`；格式层
（JSON/MessagePack）只负责把 token 写进 `feed` 的输入、或从 `feed` 的输出缓冲里
读出字节。真正「借缓冲 → `feed` → 按状态提交/继续 → 收尾」的循环此前只存在于
测试 support（`json_denco/tests/support/mod.rs` 等），没有公共实现。

这带来两个后果：

1. **每个用户都要重写驱动**（约 170 行异步驱动 + 每种 runtime 的 glue + 1 字节窗口
   回归），且必须自己处理取消、EOF、错误偏移与适配器收尾；
2. 测试 support 里的驱动含 4 处 `unsafe`（`MaybeUninit → &mut [u8]` 的手动提交），
   不适合原样提升为公共 API。

D0 的目标（用户 2026-12-06 拍板）是让 `abs_denco` 把四种驱动作为**现成的解决 API**
提供，demo/用户只调用。这要求驱动层进入核心 crate，但**不能**破坏
「默认构建是 no_std core、不拉 tokio/compio/buffex」的边界，因此采用 optional
feature。

## 2. 为什么不另起 `denco_driver` crate

| 方案 | 问题 |
| --- | --- |
| demo 自写驱动（原 demo 方案） | 被用户否定：驱动应是 denco 用户可依赖的现成能力，不是 demo 私货 |
| 新 crate `denco_driver` | 多一层版本/类型耦合；用户要额外依赖一个只做搬运的 crate；`TrDecoder`/`TrEncoder` 与适配器 version skew 会直接导致 trait 不互通 |
| 各 format crate 各提供一份 | 四份重复实现，且驱动与格式无关 |
| **`abs_denco` + optional feature（采纳）** | 驱动是 sans-io 抽象的消费侧，天然依赖 `de`/`en` 机器 trait；核心 crate 提供可保证类型同源、re-export 完整；默认关闭保证最小面 |

**默认关闭**是硬约束：D0 之前 `abs_denco` 的依赖图是空的，默认构建必须保持
`no_std`、零外部依赖。optional feature 的语义正好表达「同一 crate，可选后端」。

## 3. feature 与依赖边界

| feature | 后端 | 隐含 | nightly |
| --- | --- | --- | --- |
| `driver-std` | 同步 `std::io::{Read,Write}` | `std` | 否 |
| `driver-buffex` | 泛型 over `abs_buff` 的 sans-io 异步驱动 + `block_on` | `abs_buff`、`abs_cancel`、`gen_mcf2` | 是 |
| `driver-tokio` | tokio 设备便捷层 | `driver-buffex`、`std`、`tokio`、`buffex_tokio_adapt` | 是 |
| `driver-compio` | compio 设备便捷层 | `driver-buffex`、`std`、`compio`、`buffex_compio_adapt` | 是 |
| `driver` | umbrella（四者全开） | 全部 | 是 |

因果要点：

- **`driver-buffex` 不隐含 `std`**：驱动本身只用 `core` + `abs_buff`（no_std）+
  `abs_cancel`（no_std）；`block_on` 用 `core::task::Waker::noop`，也不需要 std。
  这样内嵌/无 std 场景可以只开泛型后端。
- **`driver-std` 不需要 nightly**：同步驱动只用 `std::io`。其余三个需要 nightly，
  来源是 `abs_buff` 的 nightly features（`impl_trait_in_assoc_type` 等）与
  `gen_mcf2` 生成物本身；这不是 abs_denco 能消掉的成本，必须在文档写明。
- **umbrella `driver` 不入 default**：它会把 tokio 与 compio 两个 runtime 同时拉进
  依赖图；demo/集成测试图方便才全开，库用户应按需。
- **依赖源用 gitee git**（`buffex.rs` / `cancel_rs`，与仓库其它 dev-deps 同源）：
  同一 git 源 + 同一 rev 保证 `abs_buff`/适配器只有**一个实例**（trait 实例不互通
  是硬伤）；代价是 **git 依赖不能发布到 crates.io**。当前 `abs_denco` 尚未发布，
  且驱动 feature 默认关闭，因此可接受；若将来发布，需要等 buffex/cancel 系列发版
  后切换 registry 源，或让驱动层留在仓库内使用（这是已知限制，不是未决设计）。

## 4. 驱动契约：一条消息、两种错误层、EOF 的归属

**语义**：`decode` 读并解出**恰好一条**完整消息（成功即返回，不多读）；`encode`
写完一个值的全部字节。多消息/流式/长度前缀 framing 属于上层协议，不进驱动。

**统一算法**（四种后端一致）：

- `machine.status()` 取首状态；`needed_count()` 为 `Some(n>0)` 时向设备要
  `Demand::no_more_than(n)`，`Some(0)`/`None` 时按设备上限；
- 解码：对借出的每个连续段 `feed`，按 `read_count()` **精确提交**；拿到数据却零
  消费 → `Contract`；
- 编码：状态机先写进本地小窗口，再 `TrSegmMut::move_items_from(&[u8])` 拷进设备段
  （见 §6）。

**错误形状**：`DriverError<TyMachineErr, TyIoErr>` 共六个变体：

| 变体 | 归属 | 理由 |
| --- | --- | --- |
| `Machine` | 状态机/格式层 | 原样携带 `read()/written()/sum()` 偏移，驱动不改写 |
| `Io` | 设备/适配器 | 原样携带设备错误（含 tag），不擦除设备语义 |
| `Cancelled` | 驱动层 | 只有驱动知道「令牌触发」与「消息不完整」 |
| `UnexpectedEof { sum }` | 驱动层 | 机器没有 end-of-input 信号（见下） |
| `Contract` | 驱动层 | read 超过段长、窗口满却零进展等驱动/机器 bug |
| `Init(InitError)` | 便捷层 | 构造适配器失败（容量非法 / 不在 compio runtime 内） |

**EOF 为什么由驱动层合成，而不是改 machine trait**：
`TrDecodeMachine::feed` 的输入没有「输入结束」语义，机器无法自行产生
`UnexpectedEof`；三个候选是：

1. 给 `TrDecodeMachine` 加 `end()/finish_input()` → 改跨 crate 公共 trait，所有
   机器实现（含 derive 生成物）都要改，成本与破坏面最大；
2. 由每个 format crate 提供公开的错误构造器，驱动合成格式错误 → 驱动必须知道
   格式类型，破坏「格式无关」；
3. **驱动层引入 `DriverError::UnexpectedEof { sum }`（采纳）**：不改任何既有 trait/
   错误类型，`sum` 记录 EOF 前状态机已消费字节数；代价是错误类型多一层（用户需要
   从驱动错误里区分 EOF，可用 `is_unexpected_eof()`）。

**取消与 EOF 的标签歧义**：`abs_buff` 的设备错误把「适配器取消」也映射成
`ReadErrTag::Closing`（与真实 EOF 同标签），因此驱动在收到终止类标签时用
`cancel.is_cancelled()` 二次判定：令牌已取消 → `Cancelled`，否则才是
`UnexpectedEof`。这是已知限制（长期可在 buffex 侧区分 tag），当前用启发式并写进
文档。

## 5. 取消：`gen_mcf2` 契约与 E0309

AGENTS #4 要求公开异步方法用 `gen_may_cancel_future` 封装、且不得假定调用者不会
取消。实现取舍：

- **公开面是普通 `fn`，返回 `impl Future`**，取消令牌是**入参**。原因：若直接公开
  宏生成的 `{Prefix}Async`/`{Prefix}Future` 类型，四种后端 × 两方向 × 多套泛型会
  产生大量公开类型；而「令牌入参 + `.await`」对用户是最短路径，也隐藏生成细节。
- **内部 async fn 用宏生成可取消 future**：每个 await 点
  `.may_cancel_with(cancel.child_token())`，循环头再查 `cancel.is_cancelled()`
  快速失败（设备 future 即使不支持取消，也会在下一轮被令牌截断）；令牌按值传递，
  `child_token()` 便宜。
- **tokio/compio 便捷层不重复套宏**：它们的 `async move` 块里只有「泛型驱动的可取消
  future」与「`flush/close` 的 `may_cancel_with`」两类 await，没有新的不可取消
  await 点；取消沿 future drop/令牌传播。
- **E0309 的实现细节**：gen_mcf2 对「以值传入的泛型参数」不生成 outlives 谓词，
  而 `TrMayCancel` impl 需要 `Self: 'lt_fut__`，因此内部 async fn 增加
  `PhantomData<(&'a D, &'a T)>`（编码侧 `PhantomData<&'a T>`）见证参数由公开入口
  传入，使 `D/T: 'a` 可由字段 WF 推出。这是宏的已知限制的规避，不进入公开签名；
  宏未来修正后可移除。

**取消后不可续**：`decode` 消费 decoder（成功才 `try_into_output`），取消/EOF 时
消息不完整、decoder 随 future 释放。这是「一连接一条消息」场景的取舍；若将来要
「可续读」，需要 decoder 状态恢复/机器 clone 语义，属独立议题。

## 6. 零 unsafe 的取舍：一次额外 memcpy 换掉手动提交

现有测试 support 的编码驱动用 `MaybeUninit<u8> → &mut [u8]` 的 unsafe 手动提交
（4 处）以避免拷贝。公共驱动**不沿用它**，而是：

- 解码：`SegmRef::into_manual_commit()` + `commit(read)`（`u8: Copy` 有安全
  `commit`），安全；
- 编码：状态机先写进栈上小窗口（1 KiB），再用
  `TrSegmMut::move_items_from(&[u8])` 拷进设备段（一次 memcpy）。

理由：驱动是核心 crate 的公共面，unsafe 的审计/维护成本远高于一次 memcpy；而且
`MaybeUninit` 提交把「状态机写多少/设备是否初始化」的不变量交给调用方，未来状态机
窗口策略变化时容易退化成 UB。代价是大消息多一次拷贝；如果未来确有大消息
benchmark 证明瓶颈在此，可在内部提供零拷贝路径（仍需 AGENTS #7 的安全论证），
但不必作为默认公共路径。

## 7. tokio/compio 为什么走 buffex 适配器，而不是各写一套

候选：直接对 tokio/compio 的 `AsyncRead/AsyncWrite` 各写一份轮询式驱动（依赖少、
易读） vs 复用 `driver::buffex` + `buffex_*_adapt` 适配器（采纳）。

采纳理由：

1. 仓库的 sans-io 抽象已收敛在 `abs_buff`：背压、段借用、flush/close 语义都有适配器
   实现与测试；再写一套等于绕开既有抽象；
2. **一份驱动覆盖两种 runtime**（以及未来的 smol/iroh 适配器），行为天然一致
   （同一套分窗/取消/EOF/错误偏移代码）；
3. 适配器提供「设备 ↔ 环」的零拷贝搬运与显式收尾语义，驱动只需面对
   `TrBuffRead/TrBuffWrite`；
4. `.tmp/demo-plan` 的探针已验证该路径（tokio/compio + denco 状态机 UDS 往返）。

代价与规避：feature 依赖膨胀（传递拉入 `buffex`/`abs_art*`/`mm_ptr` 等）→ optional
feature + 文档说明；compio 适配器构造即 spawn 后台泵、`!Send`、绑定线程 → 便捷层
在函数内部构造并映射 `InitError::NotInRuntime`，文档要求 `#[compio::main]` 使用；
tokio 适配器按需驱动、不 spawn → 便捷层显式 flush/close 保证数据送达。

两种 runtime 的 spawn 语义差异被**收尾 API 的命名**消化：`encode` = flush（可继续
写），`encode_close` = flush + shutdown（对端读到 EOF）。`sync`/`buffex` 不自动决定
收尾，因为它们不知道上层协议是否还有下一条消息。

## 8. 命名与遮蔽

- 同步后端叫 `driver::sync` 而不是 `driver::std`：`use abs_denco::driver::std;`
  会在用户模块内遮蔽标准库 `std`（`std::io::...` 解析错误），而 `sync` 也更准确；
- `driver::tokio` / `driver::compio` 与 crate 同名，**必然遮蔽** extern crate 路径。
  代码无法两全（模块名必须与后端对应），因此文档与所有示例统一用别名：
  `use abs_denco::driver::tokio as tokio_driver;`（compio 同理）。S3 测试首版曾因
  `tokio::io` 解析到驱动模块而失败，证明该提示必要。

## 9. 已知限制与待决项

- **`block_on` 只适用于「每次 poll 都立即就绪」的 future**（noop waker，16384 次
  轮询上限后 panic）：为 `SliceBuffRead/Write` 等内存设备服务；真实 IO 用运行时
  `block_on`。这是有意为之的错误用法快速失败。
- **同步后端没有取消令牌**：阻塞 `read` 无法被令牌打断，只能靠设备读超时/信号；
  给参数会造成「以为可取消」的错觉。
- **EOF 归属**：当前由驱动层合成 `UnexpectedEof{sum}`。待决：未来是否给
  `TrDecodeMachine` 增加 `end()` 收尾 API（会简化错误类型、但改跨 crate trait）。
- **取消/EOF 标签歧义**：依赖 `cancel.is_cancelled()` 启发式；长期可在 buffex 侧
  为取消提供独立标签。
- **git 依赖不可发布**：若 `abs_denco` 要上 crates.io，需要 buffex/cancel 系列先发版
  或让驱动 feature 留在仓库内（见 §3）。
- **未做**：sink 路径、零拷贝输入借用、span 路径、`Output = &'a mut T` placement、
  长度前缀/多消息 framing、runtime 内并发（驱动 future 非 `Send`）、超时封装。
  这些要么属于消息层/借用阶段（P3+），要么属于上层协议或调用方的编排选择。
- **docs.rs 与 compio**：`all-features = true` 会在 docs.rs 上启用 compio（依赖
  io_uring/平台判断），需在发布前验证；不可用时可改为显式 feature 列表。

---

**与 demo 的衔接**：demo 只需 `abs_denco = { path, features = ["driver"] }`，四条路径
直接调用 `driver::sync::{decode,encode}`、`driver::tokio::{decode,encode_close}`、
`driver::compio::{decode,encode_close}`、`driver::buffex::{block_on,decode,encode}`；
原先 demo 计划里自写的约 170 行异步驱动 + 130 行同步驱动 + 25 行 block_on + 四个
runtime glue 不再需要，用户类型只需在编码调用点给一次 `T` 锚点
（`encode::<Record, _, _, _>`，格式 wrapper 的 blanket impl 无法反推 `T`）、解码则
无需 turbofish。
