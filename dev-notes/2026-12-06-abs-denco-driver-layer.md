# abs_denco 驱动层（D0）：feature 门控的 sans-io 驱动契约

> **当前结论（2026-12-06 定稿，修正后）**：`abs_denco` 通过**默认关闭**的 optional
> feature 提供五种驱动层（`driver::sync` / `driver::buffex` / `driver::tokio` /
> `driver::smol` / `driver::compio`）。驱动只负责「一条完整消息」的设备搬运与收尾，
> 协议推进仍由 sans-io 状态机完成；默认构建保持 `no_std` + 零依赖边界不变。错误
> 统一为 `DriverError`（EOF 由驱动层合成）。
>
> **公开形状**：每个后端在**设备侧**提供两个扩展 trait（解码 / 编码），方法直接
> 返回 `gen_mcf2` 生成的命名 `*Async`；`*Async` 实现 `TrMayCancel`，调用方用
> `.await` 或 `.may_cancel_with(token).await` 选择取消路径。同步后端直接叫
> `decode` / `encode`，返回 `Result`、不可取消。窗口由调用方提供；buffex 设备自带
> 缓冲；**buffex 不提供 `block_on`**，其测试在 tokio / smol / compio 三个真实
> 执行器下各跑一遍。命名与最终 API 见 §9，定稿讨论见 issue #6。
>
> 本文记录该决策的因果与抽象原理。**2026-12-06 用户对 D0 首版的两条设计决策明确
> 反对，已返工**：
>
> 1. **tokio / smol / compio 必须各自独立实现一套驱动**，不得经
>    `buffex_*_adapt` 适配器——否则 `driver-tokio` 会隐含拉入 `abs_buff`，
>    「按 feature 隔离」就是假的；
> 2. **零 unsafe 的取舍被否决**：为了 0 unsafe 而在每次调用多一次 memcpy 是因噎废食；
>    `driver-buffex` 写侧改为「直接手动提交设备可写段」，省掉那次额外拷贝，安全性由
>    库内部的不变量论证（`// SAFETY:` 注释）承担。
>
> 实现细节见 `abs_denco/src/driver/`；本轮定稿提交 `02108c7`。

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

D0 的目标（用户 2026-12-06 拍板）是让 `abs_denco` 把五种驱动作为**现成的解决
API** 提供，demo/用户只调用。这要求驱动层进入核心 crate，但**不能**破坏
「默认构建是 no_std core、不拉 tokio/smol/compio/buffex」的边界，因此采用
optional feature。

## 2. 为什么不另起 `denco_driver` crate

| 方案 | 问题 |
| --- | --- |
| demo 自写驱动（原 demo 方案） | 被用户否定：驱动应是 denco 用户可依赖的现成能力，不是 demo 私货 |
| 新 crate `denco_driver` | 多一层版本/类型耦合；用户要额外依赖一个只做搬运的 crate；`TrDecoder`/`TrEncoder` 与适配器 version skew 会直接导致 trait 不互通 |
| 各 format crate 各提供一份 | 四份重复实现，且驱动与格式无关 |
| **`abs_denco` + optional feature（采纳）** | 驱动是 sans-io 抽象的消费侧，天然依赖 `de`/`en` 机器 trait；核心 crate 提供可保证类型同源、re-export 完整；默认关闭保证最小面 |

**默认关闭**是硬约束：D0 之前 `abs_denco` 的依赖图是空的，默认构建必须保持
`no_std`、零外部依赖。optional feature 的语义正好表达「同一 crate，可选后端」。

## 3. feature 与依赖边界（定稿后）

| feature | 后端 | 隐含 | nightly |
| --- | --- | --- | --- |
| `nightly` | 驱动层的 nightly-only 实现（`impl_trait_in_assoc_type`） | — | 是 |
| `driver-std` | 同步 `std::io::{Read,Write}` | `std` | 否 |
| `driver-buffex` | 泛型 over `abs_buff` 的 sans-io 异步驱动 | `nightly`、`abs_buff`、`abs_cancel`、`gen_mcf2` | 是 |
| `driver-tokio` | tokio 设备**独立驱动**（不依赖 buffex） | `nightly`、`std`、`tokio`、`abs_cancel/ok_or`、`gen_mcf2` | 是 |
| `driver-smol` | futures-lite 设备**独立驱动**（不依赖 smol 本体 / buffex） | `nightly`、`std`、`futures-lite`、`abs_cancel/ok_or`、`gen_mcf2` | 是 |
| `driver-compio` | compio 设备**独立驱动**（不依赖 buffex） | `nightly`、`std`、`compio`、`abs_cancel/ok_or`、`gen_mcf2` | 是 |
| `driver` | umbrella（五者全开） | `nightly` + 全部 | 是 |

> 2026-12-08 收敛：`#![cfg_attr]` 的条件从「任意 driver-* feature」改为显式
> `nightly` feature；四个异步/内存 driver feature 都隐含它，`driver-std` 不变。
> 仓库根 `rust-toolchain.toml` 默认 nightly，stable 门禁用 `cargo +stable build`。

**feature 真隔离是返工的第一动机**（不是代码量）：复用一个泛型驱动 + 适配器确实
代码更少，但 `driver-tokio` 会传递启用 `driver-buffex`，于是 `abs_buff` 变成
「隐含硬依赖」，用户不可能「只开 tokio 而不拉 abs_buff」。返工后各 runtime 独立
实现，依赖树才真正按 feature 收敛。证据（同一次构建，`--offline`）：

```
$ cargo tree -p abs_denco --no-default-features --features driver-tokio
abs_buff 命中数：0
$ cargo tree -p abs_denco --no-default-features --features driver-smol
abs_buff 命中数：0
$ cargo tree -p abs_denco --no-default-features --features driver-compio
abs_buff 命中数：0
$ cargo tree -p abs_denco --no-default-features --features driver-buffex
abs_buff 命中数：1（对照组：只有显式 driver-buffex 才拉入 abs_buff）
```

其余因果要点：

- **`driver-buffex` 不隐含 `std`**：驱动本身只用 `core` + `abs_buff`（no_std）+
  `abs_cancel`（no_std）；它**不提供执行器**，`block_on` 已删除。
- **`driver-std` 不需要 nightly**；其余四个需要 nightly，来源是 `abs_buff` 的
  nightly features 与 `gen_mcf2` 生成物本身（`impl_trait_in_assoc_type`）。因此
  `abs_denco/src/lib.rs` 的 `#![cfg_attr(...)]` 门控覆盖四个异步后端。
- **umbrella `driver` 不入 default**：它会把 tokio、futures-lite、compio 同时拉进
  依赖图；demo/集成测试图方便才全开，库用户应按需。
- **依赖源用 gitee git**（`buffex.rs` / `cancel_rs`，与仓库其它 dev-deps 同源）：
  同一 git 源 + 同一 rev 保证 trait 实例唯一；代价是 **git 依赖不能发布到
  crates.io**。当前 `abs_denco` 尚未发布，且驱动 feature 默认关闭，因此可接受；
  若将来发布，需要等这些 crate 发版后切换 registry 源（已知限制，不是未决设计）。

## 4. 驱动契约：一条消息、两种错误层、EOF 的归属

**语义**：`decode` 读并解出**恰好一条**完整消息（成功即返回，不多读）；`encode`
写完一个值的全部字节。多消息/流式/长度前缀 framing 属于上层协议，不进驱动。

**五后端各自的实现形态**（定稿后）：

- `sync`：`std::io::{Read,Write}` + **调用方提供的** `&mut [u8]` 窗口；读 →
  `feed`，或 `feed` → `write_all`；编码结束 `flush`，不 close。空窗口在需要进展时
  返回 `Contract`（不再把 0 当作 1）。
- `buffex`：以 `TrBuffRead`/`TrBuffWrite` 泛化；读侧把设备段直接 `feed` 并安全
  `commit(read)`；写侧把设备可写段直接交给 `feed` 并**手动提交** `written`
  （无额外 memcpy，见 §6）。设备自带缓冲，无窗口参数。
- `tokio`：直接对 `tokio::io::{AsyncRead,AsyncWrite}` 设备写循环；窗口由调用方
  提供（`&mut [u8]`）；内部不 spawn。
- `smol`：直接对 `futures_lite::io::{AsyncRead,AsyncWrite}` 设备写循环；窗口由
  调用方提供；不依赖 smol 本体，任意执行器可轮询。
- `compio`：直接对 `compio::io::{AsyncRead,AsyncWrite}` 设备写循环；窗口是调用方
  按值传入的 `B: IoBufMut`，被 future 消费。读侧把未消费尾巴留在调用方缓冲里
  （`copy_within` + 缩短长度），写侧先 `ensure_init` 一次再 `feed`；读侧会忽略
  缓冲的初始长度（`vec![0; N]` / `[u8; N]` 以满长度传入）。内部不 spawn、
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
`tokio`/`smol`/`compio` 独立实现直接用设备 `read` 返回 0 判 EOF，没有这个歧义。

## 5. 取消：`gen_mcf2` 契约与公开 `*Async`

AGENTS #4 要求公开异步方法用 `gen_may_cancel_future` 封装、且不得假定调用者不会
取消。定稿后的取舍：

- **公开面是设备侧扩展 trait 的方法**（`decode_async` / `encode_async`），方法
  **不接收取消令牌**，返回 `gen_mcf2` 生成的命名 `*Async`。生成类型同时实现
  `IntoFuture`（`.await` 不可取消）与 `TrMayCancel`
  （`.may_cancel_with(token).await` 可取消）；调用方自行选择路径。
- **生成 `*Async` 的 async fn 一律私有**：crate 内没有其他调用者，外部也不应直接
  调用；只保证生成类型 `pub` 并 re-export。`*Async::new` 保持 `pub(crate)`，外部
  只能经扩展方法构造。
- **`driver-buffex`**：设备 future（`abs_buff` 的 `read_async`/`write_async`）本身
  实现了 `TrMayCancel`，每个 await 点 `.may_cancel_with(cancel.child_token())`，
  循环头再查 `is_cancelled()` 快速失败。
- **`driver-tokio` / `driver-smol` / `driver-compio`**：runtime 原生 IO future
  **不实现** `TrMayCancel`，内部用 `abs_cancel::ok_or::XtOkOr` 把设备 future 与
  `cancel.child_token().cancellation()` 竞速；不再维护 `driver/cancel_.rs`。
- **E0309 的实现细节**：gen_mcf2 对以值传入的泛型参数不生成 outlives 谓词，而
  `TrMayCancel` impl 需要 `Self: 'lt_fut__`；内部 async fn 用显式 `'a` / `'f`
  约束（按项目风格，lifetime 放在 where 谓词冒号后的第一位）满足。
- **命名**：trait 名不带 runtime 前缀（tokio / smol / compio 都叫
  `XtReadDecode` / `XtWriteEncode`，靠模块 path 区分）；buffex 按基准形状叫
  `XtBuffReadDecode` / `XtBuffWriteEncode`。生成类型保留后端前缀
  （`TokioReadDecodeAsync` 等）。

**取消后不可续**：`decode_async` 消费 decoder（成功才 `try_into_output`），
取消/EOF 时消息不完整、decoder 随 future 释放。这是「一连接一条消息」场景的取舍；
若将来要「可续读」，需要 decoder 状态恢复/机器 clone 语义，属独立议题。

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

**定稿结论：`driver-tokio` / `driver-smol` / `driver-compio` 各自独立实现，不复用
`driver::buffex` + `buffex_*_adapt` 适配器。**

首版采纳适配器复用的理由（一份驱动覆盖多个 runtime、行为天然一致、适配器已有测试）
在工程上并非不合理，但**代价被低估**：`driver-tokio` 传递启用 `driver-buffex`，
`abs_buff` 成为隐含硬依赖，feature 隔离名存实亡（§3 的证据）。用户要求的是
「按需启用某 runtime 时不引入无关 crate」，这条硬约束优先于代码复用。

**承认的维护成本**：

- 三套 runtime 实现要各自跟进 runtime API 变化（tokio 的 `AsyncRead/AsyncWrite`
  / `poll_read` 演进、futures-lite 的 ext trait、compio 的完成式缓冲区所有权与
  `IoBuf/IoBufMut` 变化）；
- 同一语义（分窗、EOF、`Contract`、flush/close）在多个文件里各写一遍，改一处要
  同步检查另外几处；测试也按后端各写一份（目前五后端测试均覆盖往返 / 窗口 /
  EOF / 取消，buffex 另在三个真实执行器下各跑一遍）；
- 行为一致性靠「同一套契约 + 同一组测试用例」保证，而不是靠共享代码；
- 新增 runtime 后端的边际成本从「写一个适配器 + 复用驱动」变成「写一份驱动 + 一份
  测试」。

**可复用边界**：

- **可以共享（与 IO 无关）**：令牌类型 re-export、错误类型与错误构造、文档中的
  契约表格、`gen_mcf2` 的 `*Async` 形状。取消竞速已统一为
  `abs_cancel::ok_or::XtOkOr`，不需要仓库内自维护的竞速模块。
- **不能共享**：驱动主循环（读/写窗口策略、`carry`/段借用方式、EOF 判定、错误
  映射）、收尾语义（flush vs shutdown/close 在各 runtime 的具体 API）、compio 的
  完成式读写所有权处理、buffex 的段视图/手动提交。它们正是各后端差异所在，抽象成
  「统一 IO trait」只会把 runtime 差异重新变成适配器层——即首版方案的问题。

## 8. 命名与遮蔽

- 同步后端叫 `driver::sync` 而不是 `driver::std`：`use abs_denco::driver::std;`
  会在用户模块内遮蔽标准库 `std`（`std::io::...` 解析错误），而 `sync` 也更准确；
- `driver::tokio` / `driver::smol` / `driver::compio` 与 crate 同名，**必然遮蔽**
  extern crate 路径。代码无法两全（模块名必须与后端对应），因此文档与所有示例统一
  用别名：`use abs_denco::driver::tokio as tokio_driver;`（smol/compio 同理）。
- 扩展 trait 名**不带 runtime 前缀**：tokio / smol / compio 都是
  `XtReadDecode` / `XtWriteEncode`，靠模块 path 区分（同时 import 多个时用
  `use ... as _;` 或显式 path）。buffex 按基准形状保留 `XtBuff...`。

## 9. 公开 API 清单（定稿后）

```rust
// 统一错误（五个变体：Machine / Io / Cancelled / UnexpectedEof{sum} / Contract）
pub use abs_denco::driver::DriverError;

// 同步：设备侧扩展；不可取消；窗口由调用方提供
pub mod sync {
    pub trait XtReadDecode: Read {
        fn decode<D, T>(&mut self, decoder: D, window: &mut [u8])
            -> Result<D::Output, DriverError<D::Error, std::io::Error>>;
    }
    pub trait XtWriteEncode: Write {
        fn encode<T, E>(&mut self, encoder: &mut E, window: &mut [u8])
            -> Result<usize, DriverError<E::Error, std::io::Error>>;
    }
}

// 泛型 abs_buff：设备自带缓冲；无执行器（没有 block_on）
pub mod buffex {
    pub use abs_buff::{Demand, SliceBuffRead, SliceBuffWrite, TrBuffRead, TrBuffTryRead,
                       TrBuffTryWrite, TrBuffWrite};
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};
    pub trait XtBuffReadDecode: TrBuffRead<u8> {
        fn decode_async<D, T>(&mut self, decoder: D)
            -> BuffReadDecodeAsync<'_, '_, Self, D, T>;
    }
    pub trait XtBuffWriteEncode: TrBuffWrite<u8> {
        fn encode_async<E, T>(&mut self, encoder: &mut E)
            -> BuffWriteEncodeAsync<'_, '_, Self, E, T>;
    }
    pub use {BuffReadDecodeAsync, BuffReadDecodeFuture,
             BuffWriteEncodeAsync, BuffWriteEncodeFuture};
}

// tokio / smol / compio：同构的独立驱动（compio 需在 runtime 内轮询）
pub mod tokio / pub mod smol / pub mod compio {
    pub use abs_cancel::{CancelledToken, NonCancellableToken, TrCancellationToken, TrMayCancel};
    pub trait XtReadDecode {
        fn decode_async<D, T>(&mut self, decoder: D, window: &mut [u8])
            -> {Backend}ReadDecodeAsync<'_, '_, Self, D, T>;
    }
    pub trait XtWriteEncode {
        fn encode_async<E, T>(&mut self, encoder: &mut E, window: &mut [u8])
            -> {Backend}WriteEncodeAsync<'_, '_, Self, E, T>;
        fn encode_close_async<E, T>(&mut self, encoder: &mut E, window: &mut [u8])
            -> {Backend}WriteEncodeCloseAsync<'_, '_, Self, E, T>;
    }
    // compio 的 `window` 是 `B: IoBufMut`（按值、被 future 消费），不是 `&mut [u8]`。
}

// 调用形状
reader.decode_async(decoder, &mut window).await?;                    // 不可取消
reader.decode_async(decoder, &mut window).may_cancel_with(token).await?; // 可取消
writer.encode_close_async::<_, Record>(&mut encoder, &mut window).await?;
```

已删除（相对首版）：`InitError`、`DriverError::Init`、`DEFAULT_RING_CAP`、
`DEFAULT_WINDOW`、全部 `*_with_window` 变体、`tokio::/compio::adapt`、
`buffered_read`、`buffered_write`、`AllocConfig`、`ReadIoError`、`WriteIoError`、
`AdapterInitError`、`driver/cancel_.rs`、`buffex::block_on`。

## 10. 已知限制与待决项

- **buffex 不提供执行器**：它的 future 必须在真实执行器（tokio / smol / compio）
  里轮询；测试固定用三个 runtime 各跑一遍。demo 里 buffex 优先使用 compio
  （`#[compio::main]`，不使用 `block_on`）。
- **同步后端没有取消令牌**：阻塞 `read` 无法被令牌打断，只能靠设备读超时/信号；
  给参数会造成「以为可取消」的错觉。
- **tokio/smol/compio 的取消竞速依赖 native future 的「drop 即安全」承诺**：
  tokio 的 `read`/`write_all` 是取消安全的；futures-lite 的 future 在 drop 时不
  产生额外清理；compio 的完成式 future drop 会向 runtime 发起取消、缓冲区随操作
  归还。若未来 runtime 改变该语义，需要复核 `XtOkOr` 的使用点。
- **compio 读缓冲的初始长度被忽略**：`vec![0u8; N]` / `[u8; N]` 都按「满容量窗口」
  使用；驱动在开始读前把长度清 0。调用方不应依赖传入缓冲中原有字节。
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

**与 demo 的衔接**：demo 只需 `abs_denco = { path, features = ["driver"] }`，五条
路径直接调用各后端的设备侧扩展 trait（`sync` / `buffex` / `tokio` / `smol` /
`compio`）。`decode_async` 无需 turbofish；`encode_async` 只需一次 `T` 锚点
（如 `encode_async::<_, Record>(...)`，格式 wrapper 的 blanket impl 无法反推 `T`）。
tokio/smol 窗口用调用方 `&mut [u8]`（demo 用 8192），compio 用按值 `Vec<u8>`；
buffex 无窗口参数，demo 在 compio runtime 内轮询。
