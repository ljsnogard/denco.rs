# abs_denco 驱动层（D0）：feature 门控的 sans-io 驱动契约

> **当前结论**：`abs_denco` 通过**默认关闭**的 optional feature 提供四种驱动层
> （`driver::sync` / `driver::buffex` / `driver::tokio` / `driver::compio`）。
> 驱动只负责「一条完整消息」的设备搬运与收尾，协议推进仍由 sans-io 状态机完成；
> 默认构建保持 `no_std` + 零依赖边界不变。错误统一为 `DriverError`（EOF 由驱动层
> 合成），异步取消统一遵守 `gen_mcf2` 契约。
>
> 本文记录该决策的因果与抽象原理。**2026-12-06 用户对 D0 首版的两条设计决策明确
> 反对，已返工**（本文件已按返工后的结论重写）：
>
> 1. **tokio / compio 必须各自独立实现一套驱动**，不得经
>    `buffex_tokio_adapt` / `buffex_compio_adapt` 适配器——否则
>    `driver-tokio` / `driver-compio` 会隐含拉入 `abs_buff`，「按 feature 隔离」
>    就是假的；
> 2. **零 unsafe 的取舍被否决**：为了 0 unsafe 而在每次调用多一次 memcpy 是因噎废食；
>    `driver-buffex` 写侧改为「直接手动提交设备可写段」，省掉那次额外拷贝，安全性由
>    库内部的不变量论证（`// SAFETY:` 注释）承担。
>
> 实现细节见 `abs_denco/src/driver/`；两轮返工提交说明见
> `.tmp/commit-d0-rework-cp1.txt` / `.tmp/commit-d0-rework-cp2.txt`。

---

## 1. 背景：驱动层是 sans-io 抽象的「消费侧」

denco v0.2 的核心取舍是 **sans-io**：状态机不接触 IO，只暴露
`TrDecoder`/`TrDecodeMachine` 与 `TrEncoder`/`TrEncodeMachine`；格式层
（JSON/MessagePack）只负责把 token 写进 `feed` 的输入、或从 `feed` 的输出缓冲里
读出字节。真正「借缓冲 → `feed` → 按状态提交/继续 → 收尾」的循环此前只存在于
测试 support（`json_denco/tests/support/mod.rs` 等），没有公共实现。

这带来两个后果：

1. **每个用户都要重写驱动**（约 170 行异步驱动 + 每种 runtime 的 glue + 1 字节窗口
   回归），且必须自己处理取消、EOF、错误偏移与设备收尾；
2. 测试 support 里的驱动含 4 处 `unsafe`（`MaybeUninit → &mut [u8]` 的手动提交）。
   首版因此选择在公共驱动里绕开 unsafe、用额外一次 memcpy 换零 unsafe；**返工后
   改为由库内部承担并论证这处 unsafe**（见 §6），因为「每次调用多一次 memcpy」是
   硬代价，而 unsafe 只是一项可论证的编译器契约。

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

## 3. feature 与依赖边界（返工后）

| feature | 后端 | 隐含 | nightly |
| --- | --- | --- | --- |
| `driver-std` | 同步 `std::io::{Read,Write}` | `std` | 否 |
| `driver-buffex` | 泛型 over `abs_buff` 的 sans-io 异步驱动 + `block_on` | `abs_buff`、`abs_cancel`、`gen_mcf2` | 是 |
| `driver-tokio` | tokio 设备**独立驱动**（不依赖 buffex） | `std`、`tokio`、`abs_cancel`、`gen_mcf2` | 是 |
| `driver-compio` | compio 设备**独立驱动**（不依赖 buffex） | `std`、`compio`、`abs_cancel`、`gen_mcf2` | 是 |
| `driver` | umbrella（四者全开） | 全部 | 是 |

**feature 真隔离是返工的第一动机**（不是代码量）：复用一个泛型驱动 + 适配器确实
代码更少，但 `driver-tokio` 会传递启用 `driver-buffex`，于是 `abs_buff` 变成
「隐含硬依赖」，用户不可能「只开 tokio 而不拉 abs_buff」。返工后各 runtime 独立
实现，依赖树才真正按 feature 收敛。证据（同一次构建，`--offline`）：

```
$ cargo tree -p abs_denco --no-default-features --features driver-tokio
abs_denco
├── abs_cancel
├── gen_mcf2 (proc-macro)
└── tokio
abs_buff 命中数：0（normal/build/dev 全边均为 0）

$ cargo tree -p abs_denco --no-default-features --features driver-compio
abs_denco
├── abs_cancel
├── compio
└── gen_mcf2 (proc-macro)
abs_buff 命中数：0

$ cargo tree -p abs_denco --no-default-features --features driver-buffex
abs_buff 命中数：1（对照组：只有显式 driver-buffex 才拉入 abs_buff）
```

其余因果要点：

- **`driver-buffex` 不隐含 `std`**：驱动本身只用 `core` + `abs_buff`（no_std）+
  `abs_cancel`（no_std）；`block_on` 用 `core::task::Waker::noop`，也不需要 std。
- **`driver-std` 不需要 nightly**；其余三个需要 nightly，来源是 `abs_buff` 的
  nightly features 与 `gen_mcf2` 生成物本身（`impl_trait_in_assoc_type`）。因此
  `abs_denco/src/lib.rs` 的 `#![cfg_attr(...)]` 门控覆盖 `driver-buffex` /
  `driver-tokio` / `driver-compio` 三者。
- **umbrella `driver` 不入 default**：它会把 tokio 与 compio 两个 runtime 同时拉进
  依赖图；demo/集成测试图方便才全开，库用户应按需。
- **依赖源用 gitee git**（`buffex.rs` / `cancel_rs`，与仓库其它 dev-deps 同源）：
  同一 git 源 + 同一 rev 保证 trait 实例唯一；代价是 **git 依赖不能发布到
  crates.io**。当前 `abs_denco` 尚未发布，且驱动 feature 默认关闭，因此可接受；
  若将来发布，需要等这些 crate 发版后切换 registry 源（已知限制，不是未决设计）。

## 4. 驱动契约：一条消息、两种错误层、EOF 的归属

**语义**：`decode` 读并解出**恰好一条**完整消息（成功即返回，不多读）；`encode`
写完一个值的全部字节。多消息/流式/长度前缀 framing 属于上层协议，不进驱动。

**四后端各自的实现形态**（返工后）：

- `sync`：`std::io::{Read,Write}` + 本地窗口（默认 8192，可 `*_with_window`）；
  读 → `feed`，或 `feed` → `write_all`；编码结束 `flush`，不 close。设备 API 就是
  `&mut [u8]`，本地窗口是必需的、也只有这一次拷贝。
- `buffex`：以 `TrBuffRead`/`TrBuffWrite` 泛化；读侧把设备段直接 `feed` 并安全
  `commit(read)`；写侧把设备可写段直接交给 `feed` 并**手动提交** `written`
  （无额外 memcpy，见 §6）。
- `tokio`：直接对 `tokio::io::{AsyncRead,AsyncWrite}` 设备写循环；本地窗口
  （`DEFAULT_WINDOW`，可 `*_with_window`）；内部不 spawn。
- `compio`：直接对 `compio::io::{AsyncRead,AsyncWrite}` 设备写循环；完成式
  `read` 只能写缓冲区**开头**，因此读侧用自有 `Vec` 窗口 + `carry` 未消费尾巴；
  写侧用 `write_all(buf.slice(..written))` + `IntoInner` 归还窗口；内部不 spawn、
  不要求设备 `'static`；必须在 compio runtime 内轮询。

**错误形状**：`DriverError<TyMachineErr, TyIoErr>` 共五个变体：

| 变体 | 归属 | 理由 |
| --- | --- | --- |
| `Machine` | 状态机/格式层 | 原样携带 `read()/written()/sum()` 偏移，驱动不改写 |
| `Io` | 设备/适配器 | 原样携带设备错误（含 tag），不擦除设备语义 |
| `Cancelled` | 驱动层 | 只有驱动知道「令牌触发」与「消息不完整」 |
| `UnexpectedEof { sum }` | 驱动层 | 机器没有 end-of-input 信号（见下） |
| `Contract` | 驱动层 | read 超过段长、有可写段却零进展等驱动/机器 bug |

**`InitError` / `DriverError::Init` 为什么加过又移除**：首版 tokio/compio 复用
buffex 适配器，便捷入口要在函数内部构造环形缓冲，容量非法或「不在 compio
runtime 内」时无法塞进设备错误类型，于是引入了 `InitError`。返工后各后端独立
实现、不再构造适配器，这两类失败不再存在（compio 不在 runtime 内由 compio 自己
panic/报错），因此**整体删除** `InitError` 与 `DriverError::Init`：错误类型只剩
「状态机 / 设备 / 取消 / EOF / 契约」五种，公共 API 更收敛。

**EOF 为什么由驱动层合成，而不是改 machine trait**：
`TrDecodeMachine::feed` 的输入没有「输入结束」语义，机器无法自行产生
`UnexpectedEof`；三个候选是：

1. 给 `TrDecodeMachine` 加 `end()/finish_input()` → 改跨 crate 公共 trait，所有
   机器实现（含 derive 生成物）都要改，成本与破坏面最大；
2. 由每个 format crate 提供公开的错误构造器，驱动合成格式错误 → 驱动必须知道
   格式类型，破坏「格式无关」；
3. **驱动层引入 `DriverError::UnexpectedEof { sum }`（采纳）**：不改任何既有 trait/
   错误类型，`sum` 记录 EOF 前状态机已消费字节数；代价是错误类型多一个变体（用户
   可用 `is_unexpected_eof()` 区分）。

**取消与 EOF 的标签歧义**：`abs_buff` 的设备错误把「适配器取消」也映射成
`ReadErrTag::Closing`（与真实 EOF 同标签），因此 `driver-buffex` 在收到终止类标签
时用 `cancel.is_cancelled()` 二次判定：令牌已取消 → `Cancelled`，否则才是
`UnexpectedEof`。这是泛型驱动侧的已知限制（长期可在 buffex 侧区分 tag）；
`tokio`/`compio` 独立实现直接用设备 `read` 返回 0 判 EOF，没有这个歧义。

## 5. 取消：`gen_mcf2` 契约与 E0309

AGENTS #4 要求公开异步方法用 `gen_may_cancel_future` 封装、且不得假定调用者不会
取消。实现取舍：

- **公开面是普通 `fn`，返回 `impl Future`**，取消令牌是**入参**。原因：若直接公开
  宏生成的 `{Prefix}Async`/`{Prefix}Future` 类型，四种后端 × 两方向 × 多套泛型会
  产生大量公开类型；而「令牌入参 + `.await`」对用户是最短路径，也隐藏生成细节。
- **内部 async fn 用宏生成可取消 future**，令牌按值传递，`child_token()` 便宜。
- **`driver-buffex`**：设备 future（`abs_buff` 的 `read_async`/`write_async`）本身
  实现了 `TrMayCancel`，每个 await 点 `.may_cancel_with(cancel.child_token())`，
  循环头再查 `is_cancelled()` 快速失败。
- **`driver-tokio` / `driver-compio`**：runtime 原生 IO future **不实现**
  `TrMayCancel`，无法直接 `.may_cancel_with(...)`。因此新增 `driver/cancel_.rs`：
  用 `core::future::poll_fn` 在**安全代码**内把「设备 future」与令牌的
  `cancellation()` future 竞速（每个 poll 先查取消），令牌先就绪就丢弃设备 future
  并返回 `Cancelled`。这达到与 `may_cancel_with` 相同的「每个 await 点可取消」
  效果，且不需要 unsafe。两个 runtime 对「丢弃未完成 IO future」的安全性：
  tokio 的 `AsyncReadExt::read` 等是取消安全的；compio 的完成式 future 在 `drop`
  时向 runtime 发起取消，缓冲区由 runtime 持有到操作真正结束，不会出现「缓冲区
  被释放、内核仍在写」的悬垂。
- **E0309 的实现细节**：gen_mcf2 对「以值传入的泛型参数」不生成 outlives 谓词，
  而 `TrMayCancel` impl 需要 `Self: 'lt_fut__`，因此内部 async fn 增加
  `PhantomData<...>` 见证参数（`'a` 绑定）并在 where 里给 `T/W: 'a`，由公开入口
  传入。这是宏的已知限制的规避，不进入公开签名；宏未来修正后可移除。

**取消后不可续**：`decode` 消费 decoder（成功才 `try_into_output`），取消/EOF 时
消息不完整、decoder 随 future 释放。这是「一连接一条消息」场景的取舍；若将来要
「可续读」，需要 decoder 状态恢复/机器 clone 语义，属独立议题。

## 6. unsafe 取舍：手动提交设备段，去掉每调用一次 memcpy

**首版决策（已否决）**：为公共面「零 unsafe」，`driver-buffex` 写侧先把状态机输出
写进 1 KiB 栈上窗口，再 `TrSegmMut::move_items_from(&[u8])` 安全拷进设备段。
理由当时是「公共面审计成本 > 一次 memcpy」。

**用户否决的理由（采纳）**：

1. unsafe 只是编译器标记，不是不可触碰的禁区；库作者完全有能力把不变量讲清楚并
   写进 `// SAFETY:` 注释（AGENTS #7 要求的正是「论证」而不是「禁止」）；
2. 多出来的 memcpy 是**每次调用都发生的硬代价**：消息越大越明显，且它不带来任何
   语义收益——只是为了少写一处可论证的 unsafe 就让所有用户为它付费，属于因噎废食；
3. 测试 support（`json_denco/tests/support/mod.rs` 等）早已证明该写法可行，公共
   驱动只是把它「带论证地」提升。

**返工后的落点（`abs_denco/src/driver/buffex_.rs` 写侧）**：直接把
`TrSegmMut::first_segm_mut()` 借出的设备可写段（`&mut [MaybeUninit<u8>]`）按布局
等价转成 `&mut [u8]` 交给 `TrEncodeMachine::feed`，再按状态机报告的 `written`
用 `ManualCommitSegmMut::commit_unchecked(written)` 手动提交。正常路径**没有**
「machine → 本地窗口 → 设备段」的中间拷贝；`unsafe` 共 4 处（1 处指针视图转换 +
3 处提交：成功、错误前缀、契约失败时提交 0），每处都有中文 `// SAFETY:` 论证。

**不变量论证清单**（对应代码注释）：

1. **布局/对齐**：`MaybeUninit<u8>` 与 `u8` 同布局同对齐，指针范围来自有效可变
   切片，`cast::<u8>()` 不改变地址与长度；
2. **无别名**：`manual` 按值消费了段视图（`into_manual_commit`），在提交或丢弃前
   没有任何其他句柄能访问这些槽位；
3. **未初始化字节不外露**：`feed` 的输出缓冲契约只允许写、不读取；`written` 为
   `feed` 报告的有效前缀，`commit_unchecked` 只提交 `[0, written)`，其余槽位保持
   `MaybeUninit` 未初始化状态，设备不会把它们当 `u8` 读取；
4. **`written <= 段长`**：`feed` 前记录 `segm_len = manual.len()`，`feed` 后若
   `written > segm_len` 立即判 `Contract` 并只提交 0（不推进设备写位置）；
5. **段视图与提交配对、只提交一次**：`commit_unchecked(self, ...)` 按值消费
   `manual`，类型系统保证每个段视图最多提交一次；提交后返回的 `SegmMut` 立即
   drop，通过 `TrReclaim` 把提交量回写父段；未提交则整段 drop，同样按 0 上报；
6. **错误/取消路径回滚**：`feed` 返回错误时只提交 `err.written()` 的有效前缀
   （让对端能定位错误），其余不提交；取消发生在 await 期间时，本轮的段视图随
   future/`x` drop，未提交槽位保持未初始化，不会 double-commit（见 §5 与
   `driver_buffex_::write_cancel_commits_valid_prefix_` 测试）。
7. **读侧保持安全**：解码直接 `&manual[..]` 交给 `feed`，再用
   `ManualCommitSegmRef::commit(read)`（`u8: Copy` 的安全提交）按 `read_count()`
   精确提交，不需要 unsafe。

**性能证据**（`.tmp/d0rework/perf-bench`，同机同构建相对数字，**非性能承诺**；
payload = 1 MiB、200 次取平均、release）：

```
encode: direct(manual commit)    241 µs/op   ~4146 MiB/s
encode: window + memcpy          427 µs/op   ~2343 MiB/s   → 1.77x direct
encode(公共 API buffex::encode)  234 µs/op
decode: direct(no copy)          238 µs/op
decode(假设窗口+memcpy)         2056 µs/op   → 8.6x（含每段分配/清零，仅示意）
decode(公共 API buffex::decode)  227 µs/op
```

结论：大 payload 的正常写路径省掉那次 memcpy 后约快 1.8 倍（差异随 payload 增大而
增大）；解码实现本来就没有额外拷贝，保持原样。`sync`/`tokio`/`compio` 无法去除
的是「设备 API 要求 `&mut [u8]` / 自有缓冲区」的那一次窗口拷贝——那是设备契约的
成本，不是 machine→窗口→设备的二次拷贝。

## 7. 为什么每个 runtime 独立实现，以及维护成本 / 可复用边界

**返工结论：`driver-tokio` / `driver-compio` 各自独立实现，不复用
`driver::buffex` + `buffex_*_adapt` 适配器。**

首版采纳适配器复用的理由（一份驱动覆盖两种 runtime、行为天然一致、适配器已有测试）
在工程上并非不合理，但**代价被低估**：`driver-tokio` 传递启用 `driver-buffex`，
`abs_buff` 成为隐含硬依赖，feature 隔离名存实亡（§3 的证据）。用户要求的是
「按需启用某 runtime 时不引入无关 crate」，这条硬约束优先于代码复用。

**承认的维护成本**：

- 两套 runtime 实现要各自跟进 runtime API 变化（tokio 的 `AsyncRead/AsyncWrite`
  / `poll_read` 演进、compio 的完成式缓冲区所有权与 `IoBuf/IoBufMut` 变化）；
- 同一语义（分窗、EOF、`Contract`、flush/close）在多个文件里各写一遍，改一处要
  同步检查另外几处；测试也要按后端各写一份（目前四后端测试均覆盖往返 / 窗口 /
  EOF / 取消）；
- 行为一致性靠「同一套契约 + 同一组测试用例」保证，而不是靠共享代码；
- 新增 runtime 后端的边际成本从「写一个适配器 + 复用驱动」变成「写一份驱动 + 一份
  测试」。

**可复用边界**：

- **可以共享（与 IO 无关）**：取消竞速样板（`driver/cancel_.rs`，纯 `poll_fn`）、
  令牌类型 re-export、错误类型与错误构造、`block_on`（只服务 buffex 的内存设备）、
  文档中的契约表格。这些不含设备读写语义，共享不会重新引入依赖耦合。
- **不能共享**：驱动主循环（读/写窗口策略、`carry`/段借用方式、EOF 判定、错误
  映射）、收尾语义（flush vs shutdown 在各 runtime 的具体 API）、compio 的完成式
  读写所有权处理、buffex 的段视图/手动提交。它们正是各后端差异所在，抽象成
  「统一 IO trait」只会把 runtime 差异重新变成适配器层——即首版方案的问题。

## 8. 命名与遮蔽

- 同步后端叫 `driver::sync` 而不是 `driver::std`：`use abs_denco::driver::std;`
  会在用户模块内遮蔽标准库 `std`（`std::io::...` 解析错误），而 `sync` 也更准确；
- `driver::tokio` / `driver::compio` 与 crate 同名，**必然遮蔽** extern crate 路径。
  代码无法两全（模块名必须与后端对应），因此文档与所有示例统一用别名：
  `use abs_denco::driver::tokio as tokio_driver;`（compio 同理）。S3 测试首版曾因
  `tokio::io` 解析到驱动模块而失败，证明该提示必要。

## 9. 公开 API 清单（返工后）

```rust
// 统一错误（五个变体：Machine / Io / Cancelled / UnexpectedEof{sum} / Contract）
pub use abs_denco::driver::DriverError;

// 同步
pub mod sync {
    pub const DEFAULT_WINDOW: usize;
    pub fn decode(..) -> Result<D::Output, DriverError<D::Error, std::io::Error>>;
    pub fn decode_with_window(.., window: usize) -> ...;
    pub fn encode(..) -> Result<usize, ...>;
    pub fn encode_with_window(.., window: usize) -> ...;
}

// 泛型 abs_buff（no_std；写侧手动提交设备段）
pub mod buffex {
    pub use abs_buff::{Demand, SliceBuffRead, SliceBuffWrite, TrBuffRead, TrBuffTryRead,
                       TrBuffTryWrite, TrBuffWrite};
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};
    pub fn block_on(future) -> F::Output;
    pub fn decode(decoder, &mut reader, cancel) -> impl Future<...>;
    pub fn encode::<T, ..>(&mut encoder, &mut writer, cancel) -> impl Future<Result<usize, ..>>;
}

// tokio / compio：同构的独立驱动（compio 需在 runtime 内轮询）
pub mod tokio / pub mod compio {
    pub const DEFAULT_WINDOW: usize;
    pub use abs_cancel::{CancelledToken, NonCancellableToken};
    pub fn decode(decoder, reader, cancel) -> impl Future<...>;
    pub fn decode_with_window(decoder, reader, window, cancel) -> impl Future<...>;
    pub fn encode::<T, ..>(&mut encoder, writer, cancel) -> impl Future<Result<usize, ..>>;
    pub fn encode_with_window::<T, ..>(&mut encoder, writer, window, cancel) -> ...;
    pub fn encode_close::<T, ..>(&mut encoder, writer, cancel) -> ...;   // flush + shutdown
    pub fn encode_close_with_window::<T, ..>(&mut encoder, writer, window, cancel) -> ...;
}
```

已删除（相对首版）：`InitError`、`DriverError::Init`、`DEFAULT_RING_CAP`
（改名 `DEFAULT_WINDOW`）、`tokio::/compio::adapt`、`buffered_read`、
`buffered_write`、`AllocConfig`、`ReadIoError`、`WriteIoError`、
`AdapterInitError`（它们只在「复用 buffex 适配器」方案下有意义）。

## 10. 已知限制与待决项

- **`block_on` 只适用于「每次 poll 都立即就绪」的 future**（noop waker，16384 次
  轮询上限后 panic）：为 `SliceBuffRead/Write` 等内存设备服务；真实 IO 用运行时
  `block_on`。这是有意为之的错误用法快速失败。
- **同步后端没有取消令牌**：阻塞 `read` 无法被令牌打断，只能靠设备读超时/信号；
  给参数会造成「以为可取消」的错觉。
- **tokio/compio 的取消竞速依赖 native future 的「drop 即安全」承诺**：tokio 的
  `read`/`write_all` 是取消安全的；compio 的完成式 future drop 会向 runtime 发起
  取消、缓冲区随操作归还。若未来 runtime 改变该语义，`driver/cancel_.rs` 需要复核。
- **EOF 归属**：当前由驱动层合成 `UnexpectedEof{sum}`。待决：未来是否给
  `TrDecodeMachine` 增加 `end()` 收尾 API（会简化错误类型、但改跨 crate trait）。
- **取消/EOF 标签歧义**（仅 `driver-buffex`）：依赖 `cancel.is_cancelled()` 启发式；
  长期可在 buffex 侧为取消提供独立标签。
- **git 依赖不可发布**：若 `abs_denco` 要上 crates.io，需要 buffex/cancel 系列先
  发版或让驱动 feature 留在仓库内（见 §3）。
- **每 runtime 一套实现的维护成本**：见 §7；新增后端无适配器捷径。
- **未做**：sink 路径、零拷贝输入借用、span 路径、`Output = &'a mut T` placement、
  长度前缀/多消息 framing、runtime 内并发（驱动 future 非 `Send`）、超时封装。
- **docs.rs 与 compio**：`all-features = true` 会在 docs.rs 上启用 compio（依赖
  io_uring/平台判断），需在发布前验证；不可用时可改为显式 feature 列表。

---

**与 demo 的衔接**：demo 只需 `abs_denco = { path, features = ["driver"] }`，四条路径
直接调用 `driver::sync::{decode,encode}`、`driver::tokio::{decode,encode_close}`、
`driver::compio::{decode,encode_close}`、`driver::buffex::{block_on,decode,encode}`；
`decode` 无需 turbofish；`encode` 只需一次 `T` 锚点
（`encode::<Record, _, _, _>(...)`，格式 wrapper 的 blanket impl 无法反推 `T`）。
窗口用默认值即可，需要 1 字节回归路径时用 `*_with_window(..., 1)`。
