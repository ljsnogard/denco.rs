# 格式层 probe 提示词复核：哪些目标已经过期

**结论（2026-12-04）**：这份提示词的核心方向（先定义格式层边界，再逐项 probe
1–7）仍然成立；但它基于 `c9fc0ad` 的设计状态已经过期。当前代码已完成基础类型
拆分、命名统一、allocator 参数化、Encoder/Decoder 与 Machine 的职责修正，以及
真实类型的同步/异步驱动验证。因此提示词里的基线、测试数量、状态所有权描述、
TokenBuf 前提和「两种字符串策略」问题都需要改写。

---

## 1. 必须先修正的设计点：decoder 的三种输出所有权

原 3.3 写成「decoder 拥有输出目标」，这不完整。正确模型是：decoder 必然
不自持 arena，但输出目标有三种持有方式，同一格式/同一 `T` 可以并存多个
decoder：

| 模式 | 输出目标的持有者 | 当前代码 | 输出 |
| --- | --- | --- | --- |
| 1. decoder 自持 | decoder | `StrDecoder<Global>` | `String<Global>` |
| 2. arena + handle | 调用方 arena 持有缓冲区，decoder 只持 handle | `StrDecoder<&'a Arena>` | `String<&'a Arena>` |
| 3. 零拷贝 | 谁也不持有新目标 | `BorrowingStrDecoder<'buf>` | `&'buf str` |

模式 2 的 `String<&'a Arena>` / `Vec<u8, &'a Arena>` 就是「arena 给出的
handle」；decoder 和输出都不拥有 arena。未来 `Box<'alloc, T>`、`&'alloc mut T`
也只是另一种 handle 形态。

当前覆盖情况：

- `str`：模式 1/2/3 都有（`StrDecoder<A>` 的 `A` 决定 1 还是 2，
  `BorrowingStrDecoder` 是 3）；
- `[u8]` / `[u64]`：模式 1/2 有；模式 3 的 `BorrowingBytesDecoder` /
  `BorrowingVecU64Decoder` 尚未实现；
- 同一 `T` 多 decoder：`str` 已有 owned/borrowing 两种类型；`[u8]` /
  `[u64]` 目前只有 allocator 泛型变体。

这意味着格式层边界必须写成：

> 格式层只决定 token 的字节表示，不持有输出目标、不做 arena/handle 选择；
> 输出目标由具体 decoder 按上述三种模式准备，machine 只借用它。

## 2. 提示词逐段复核

### 2.1 仓库与基线

| 提示词 | 现在的判断 |
| --- | --- |
| 基线 `c9fc0ad` | **过期**。该提交在拆分、allocator、Machine 职责修正之前；从它切分支会丢掉当前工作。应以当前 HEAD 为基线。 |
| 从 `feat/v0.2-basic-types-probe` 切 `feat/format-layer-probe` | 分支命名可以保留，但必须从当前 HEAD 切，不能从 `c9fc0ad`。 |
| 先读 `json_denco/src/{en,de,...}.rs` | **路径过期**。现在是 `src/en/`、`src/de/` 目录，每个基础类型一个文件。 |
| 先读旧调研与 format-param 文档 | 仍然有效；但必须补读 `2026-12-04-split-and-allocator.md`，否则会把旧的 `feed`/所有权模型带回来。 |

### 2.2 「当前设计状态（不要推翻）」

| 提示词假设 | 现在的判断 |
| --- | --- |
| encoder/decoder 轻量一次性对象；重资源（IO、缓冲、arena）都在对象外 | **部分过期**。IO、ring、arena 本身在对象外；但 decoder 可以自持输出目标（模式 1），也可以持有 arena handle（模式 2）。「缓冲都在对象外」不成立。 |
| 状态由 encoder/decoder 持有，`machine()` 返回 `&mut State` | **需要改写**。状态确实在 encoder/decoder，但 machine 不是单纯的 `&mut State`；machine 借用输出目标与状态，并实现全部 `feed` 推进。 |
| 机器不拥有整值缓冲 | 仍然成立，且应加强为：machine 不拥有输出目标，只借用。 |
| 容器父状态只持有 index/stage/子状态机 | **措辞过期**。父 decoder 持有 index/stage/子状态（`...DecodeState`），每次 `feed` 构造子 machine 视图推进；不是长期持有一个子 machine 对象。 |
| JSON 5 个测试、MP 4 个测试、1 字节驱动 | **过期**。当前 JSON 10 个 basic + 4 个 sansio，MP 7 + 4；1 字节路径仍在 basic 测试里覆盖。 |
| `abs_buff` 依赖当前未使用 | **过期**。`json_denco` / `mp_denco` 的 dev-dependency 已被 `tests/sansio_.rs` 使用。 |

### 2.3 目标 1：格式层边界

仍然有效，而且应当作为下一步的第一件事。但边界表必须新增三行：

1. **输出所有权**：格式层不持有 `String`/`Vec`/arena handle；
2. **machine 职责**：格式层不实现 `feed`，只提供 token 级操作；
3. **同步/异步**：格式层不知道驱动是 `BufRead` 还是 `TrBuffRead`。

原来的「不拥有输出缓冲或 decoder 的输出存储」要改写为「不拥有输出目标、不持有
arena handle、不决定三种输出模式」；因为「decoder 的输出存储」这个词预设了
decoder 一定拥有存储。

### 2.4 目标 2：1–7 项哪些已不再是从零 probe

| 项 | 现在的判断 |
| --- | --- |
| 1. itoa/ryu/zmij + TokenBuf | **部分已答**：当前 JSON/MP `u64` 直接逐位写，不需要数字 token 缓冲；TokenBuf 对整数不是必需。仍需 probe 的是 `f64`/转义字符串是否需要格式层暂存，以及暂存归 encoder 还是格式层。 |
| 2. Formatter 分离（Compact/Pretty） | 仍然有效。当前没有格式对象；需要验证「具体 encoder 持有 formatter，machine 借用它」这条最小注入路径。 |
| 3. ESCAPE 表 + 连续片段直写 | 仍然有效。但提示词预设 TokenBuf；实际上无转义片段可以直接写 `tx`，转义序列也可以直接写，TokenBuf 不是必然。probe 应先验证「无 TokenBuf 的直写」是否足够。 |
| 4. Borrowed/Copied 字符串 | **已部分完成**：owned（模式 1/2）与 borrowing（模式 3）已经存在。真正未定的是模式 2 的 `Box`/`&mut T` handle 形态，以及 hybrid `Cow`/双 lifetime。问题应从「能否表达两种策略」改为「三种所有权模式 + hybrid 如何共存」。 |
| 5. memchr/SWAR 跨窗口扫描 | 仍然有效，且是当前最大缺口：owned JSON `str` 只接受 ASCII，borrowing 版本要求整段字符串在一次 `feed`。需要 probe 跨窗口 `Escape` 状态与 `read`/`sum`。 |
| 6. 整数溢出转 f64 / ParserNumber | 仍然有效。当前只有 `U64Decoder`，`TrDecoder<u64>` 无法表达「同一个数字 token 产出 u64 或 f64」；需要 probe「按 decoder 类型选择表示」还是「单一 Number decoder 输出枚举」。 |
| 7. Position（line/column） | 仍然有效。当前错误只有 `read`/`sum`，位置信息未进入错误或 decoder 状态；需要 probe 最小扩展，且不能假设可以直接改 `TrDecodeError`。 |

### 2.5 约束与交付物

| 提示词 | 现在的判断 |
| --- | --- |
| 「不改公共 trait；不改 json/mp 公共 API」 | 作为**本轮 probe 约束**可以保留；但不能把它当成设计边界。三种 decoder 模式、格式层注入方式、Position 都可能最终需要公共 API 变化。probe 用 `.tmp` 本地类型验证即可。 |
| 「不为了性能做优化/基准」 | 仍然成立。同步/异步的运行时代价已单独验证；格式层 probe 只回答可表达性。 |
| 交付物 dev-note + probe + 最终回复 | 仍然成立；dev-note 需按上面的边界修正，并明确「当前代码已覆盖/未覆盖」。 |
| 本轮不覆盖 8–14 | 仍然基本成立；但「TokenBuf 生命周期最终定案」可以从 TODO 里降级：先确认 TokenBuf 是否真的需要。 |

## 3. 建议的下一轮修订版任务

1. 从当前 HEAD 切 `feat/format-layer-probe`，不要用 `c9fc0ad`。
2. 先写格式层边界表，但必须包含：
   - 三种 decoder 输出所有权；
   - machine 借用目标/状态并实现 `feed`；
   - 格式层不碰 IO/驱动/Progress/arena 选择；
   - 同步/异步只影响驱动。
3. 目标 2 改为：
   - 1：确认整数不需要 TokenBuf；只 probe `f64`/转义字符串的暂存位置；
   - 2：formatter 注入路径（具体 encoder 持有，machine 借用）；
   - 3：无 TokenBuf 的 ESCAPE 直写；
   - 4：三种字符串输出模式 + hybrid 的最小表达；
   - 5：跨窗口字符串扫描；
   - 6：数字表示选择（u64 vs f64 vs Number 枚举）；
   - 7：Position 放 decoder 状态还是错误扩展。
4. 不预设「TokenBuf 一定存在」；先证明它必要，再讨论生命周期。
5. 保持 probe 不改公共 API，但把「可能需要改公共 API」的点单独列成待拍板清单。

## 4. 需要用户拍板的最小问题

1. 模式 2 的 handle 是否统一用 allocator 容器（`String<&Arena>` /
   `Vec<_, &Arena>`），还是也要支持 `Box<'alloc, T>` / `&'alloc mut T` 这类
   非容器 handle？
2. `[u8]` / `[u64]` 是否本轮就补模式 3 的 borrowing decoder，还是留到
   format-layer probe 之后？
3. 格式层的注入方式：具体 encoder/decoder 持有 formatter 对象并由 machine
   借用，是否作为唯一方案？
4. `TrDecodeError` 的 Position 是扩展 trait 方法，还是让具体错误类型额外
   提供 `line()`/`column()`，驱动按具体类型取？
