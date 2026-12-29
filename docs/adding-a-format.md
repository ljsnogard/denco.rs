# 打造一种新格式：denco 扩展指南

> 本文献给想深入欣赏 `denco` 状态机美学的读者，也献给准备为 `denco` 编写 CBOR、BSON、Postcard、TOML 或自定义二进制协议的开发者与 AI 助手。
>
> 当前仓库已内置 `mp_denco`（MessagePack）与 `json_denco`（JSON）；本文以它们为参照，带你完整走一遍：**如何只写最薄的一层代码，就让新格式自动拥有全部 derive 能力、自定义 allocator 支持与五种同步/异步驱动。**
>
> 返回 [README](../README.md)。

---

## 1. 先欣赏这套设计的精妙之处

在多数序列化框架里，写一种新格式之所以令人望而却步，是因为你必须同时与三件事搏斗：
1. **Rust 类型系统**（struct、enum、泛型、嵌套容器、生命周期、自定义 allocator）；
2. **IO 与调度模型**（阻塞读、tokio 异步、io_uring 完成式 IO、取消令牌、半包重入）；
3. **格式本身的字节语法**。

`denco` 做了一次干净利落的**关注点切割**：

```text
  ┌─────────────────────────────────────────────────────────────────────┐
  │  用户类型 + denco-derive derive + 内置叶子 TrEncode / TrDecode       │  ← 一行不用改
  └──────────────────────────────┬──────────────────────────────────────┘
                                 │  TrMessageDecoder (Output)
                                 │  TrMessageEncoder<'v> (Value)
                                 ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │  你的格式 crate（唯一需要新写的部分）                                │
  │   ├─ Token 层：把 &[u8] 切成语义事件，或把语义值写进 &mut [u8]       │
  │   ├─ 产品机：驱动 (DecodeAction ↔ TokenEvent) 与 (EncodeAction ↔ Ack)│
  │   └─ Wrapper：~30 行胶水，打包成 TrDecoder<P::Output> / TrEncoder<G::Value>
  └──────────────────────────────┬──────────────────────────────────────┘
                                 │  TrDecodeMachine::feed(&[u8])
                                 │  TrEncodeMachine::feed(&mut [u8])
                                 ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │  abs_denco::driver (sync / buffex / tokio / smol / compio)          │  ← 一行不用改
  └─────────────────────────────────────────────────────────────────────┘
```

仔细品味中间那条接缝——**你写的产品机是一个纯函数式的字节推进器**：
- **不用管异步**：没有任何 `async`/`await`、没有 `Pin`、没有 `Waker`，每次 `feed` 只看手头这一片连续字节；
- **不用管类型递归**：`Vec<BTreeMap<Key, Option<Inner<A>>, A>>` 这种深层嵌套，在你的格式层眼里只是一连串扁平的 `NeedMapBegin` → `NeedEntryOrEnd` → `NeedStructBeginOrNull` → `NeedValue`；
- **不用管内存分配**：解码出的 `&str` / `&[u8]` 只需在 `on_event` 调用期间借出给 parser，由 parser 按调用方提供的 `Allocator` / arena 拷贝保存；
- **编译期类型安全自动继承**：只要你的编码 wrapper 实现 `impl<'v, G: TrMessageEncoder<'v>> TrEncoder<G::Value>`，驱动层就自动从 `G::Value` 锁定源值类型，错配在编译期即被拦截。

---

## 2. 必须掌握的核心契约（实现前必读）

在写第一行代码之前，把这五条契约刻在脑海里——它们是 `denco` 能在 **1 字节窗口** 与 **零回溯** 下稳定运行的基石：

1. **精确消费与写出计数**
   - `TrDecodeMachine::feed(&mut self, rx: &[u8])` 返回 `DecodeMachineStatus::Progress { read, needed }` 或 `Success { read, sum }`；
   - `read` **绝不能超过 `rx.len()`**；当 `rx` 非空且状态机返回 `Progress` 时，至少要有推进（或消费字节，或进入需要更多字节的状态），否则驱动层会判定 `DriverError::Contract`；
   - 编码侧 `TrEncodeMachine::feed(&mut self, tx: &mut [u8])` 同理，返回 `written <= tx.len()`，且**绝不读取 `tx` 中的未初始化内容**（`buffex` 驱动会直接把设备段的 `MaybeUninit<u8>` 视图交给 `feed`）。
2. **错误偏移契约**
   - `TrDecodeError` 要求报告本次 `feed` 内消费的 `read()` 与累计绝对偏移 `sum()`；
   - `TrEncodeError` 要求报告出错前已写入的有效前缀 `written()`；
   - parser 抛出的 `TrMessageError` 不携带偏移，由你的产品机在包装错误时附加上当前累计偏移。
3. **`TokenEvent` / `ValueRef` / `EncodeValue` 的生命周期契约**
   - `TokenEvent<'k>` 与 `ValueRef<'k>` 借用的字符串/字节切片只在单次 `parser.on_event(event)` 调用期间有效；
   - 编码动作里的叶子值用 `EncodeValue<'v>`：除借用标量/`&str`/`&[u8]`/`Null` 外还有
     `OwnedString(String)` / `OwnedBytes(Vec<u8>)`；format 产品机必须把 owned 数据持有到
     写入完成（可跨 `feed`），不能假设它只活到本次 `next()` 返回；
   - `EncodeAction::Fail(TrMessageError)` 是 generator 侧错误通道，产品机需转换成自己的
     编码错误并保留附件；`EncodeAction` 不再 `Copy`；
   - 因此，解码器只需在自己的 `State` 里保留一份可复用的 scratch 缓冲（处理跨窗口字符串/字节串或转义），调用完 `on_event` 即可清空复用。
4. **动作循环的“零字节状态跃迁”**
   - `EncodeAction::WriteStructEnd` / `WriteFieldEnd` / `WriteEntryEnd` / `WriteMapEnd` 在某些二进制格式（如 MessagePack、CBOR 定长容器）上**不写出任何字节**，只需立刻 `generator.ack(...)` 并继续循环拉取下一个动作；
   - 解码侧同理：长度前缀型格式没有显式结束符，当容器帧的 `remaining == 0` 时，产品机无需读字节，直接合成 `StructEnd` / `SeqEnd` / `MapEnd` 喂给 `parser.on_event`。
5. **17 种封闭 `TokenKind` 与无回溯 `NeedValueOneOf`**
   - 全部叶子类型已收敛在 [`abs_denco::message::TokenKind`](../crates/abs_denco/src/message/primitives_.rs)：`U8..=U128`、`I8..=I128`、`F32`、`F64`、`Bool`、`Char`、`Unit`、`String`、`Bytes`；
   - 编码侧尽量写最小表示（如 MP/CBOR 最小整数），解码侧应接受同类更宽的 wire 表示并做目标类型范围检查；
   - `NeedValueOneOf { kinds: TokenKindMask }` 不做回溯、不缓冲整值：只 **peek 首字节/首字符**，在 `kinds` 中求交；整数族多候选采用「一次宽解码 + 按 `TokenKind` 声明顺序的值域 first-fit」收敛（直接参考 `crates/mp_denco/src/message/one_of_.rs` 或 `crates/json_denco/src/message/one_of_.rs`）。

---

## 3. 你的新格式 Crate 长什么样（标准蓝图）

以新建 `cbor_denco` 为例，直接对照 `crates/mp_denco/src/` 的目录布局，一切都井然有序：

```text
cbor_denco/
├── Cargo.toml                 # 仅依赖 abs_denco（可选 abs_str）
└── src/
    ├── lib.rs                 # #![no_std] + extern crate alloc，导出公共配置/错误/wrapper
    ├── error_.rs              # CborDecodeError / CborEncodeError（实现 TrDecodeError / TrEncodeError）
    └── message/
        ├── mod.rs             # 逐项 re-export，不放业务逻辑
        ├── config_.rs         # CborFormatConfig（包裹 MessageConfig + 本格式特有选项）
        ├── error_.rs          # CborMessageDecodeError（合并 Token 错误 + TrMessageError）
        ├── one_of_.rs         # TokenKindMask 候选规划与整数族值域收敛
        ├── decode_.rs         # CborDecodeState + CborMessageDecoder<'a, P>（核心解码循环）
        ├── encode_.rs         # CborEncodeState<'v> + CborMessageEncoder<'a, 'v, G>（核心编码循环）
        └── wrapper_.rs        # CborDecoder<P> + CborEncoder<'v, G>（~30 行固定胶水）
```

> **给 AI 实现者的阅读捷径**：
> - 做**二进制/长度前缀格式**（CBOR、BSON、Postcard、Protobuf-like、ASN.1 DER）：以 [`crates/mp_denco/src/message/`](../crates/mp_denco/src/message/) 为母本；
> - 做**文本/分隔符格式**（TOML、YAML 子集、S-Expr、CSV）：以 [`crates/json_denco/src/message/`](../crates/json_denco/src/message/) 为母本；
> - 先完整读一遍 [`crates/abs_denco/src/message/primitives_.rs`](../crates/abs_denco/src/message/primitives_.rs) 里的 `DecodeAction`、`EncodeAction`、`EncodeAck`、`TokenEvent`，它们都是**封闭枚举**，Rust 编译器的穷尽 `match` 会帮你检查是否遗漏任何语义分支。
> - v0.3 起还需处理动态协议：`DecodeAction::{NeedAny, NeedAnyElemOrEnd, NeedAnyEntryOrEnd}` 与动态动作下发出的 `TokenEvent::SourceSpan`（仅动态动作发出；typed 路径不发）。动态层 API（`Value`/`Recording`/回溯适配器）由 `abs_denco/dynamic` feature 门控，但协议分支应在格式产品机中无条件实现；不支持动态能力的非自描述格式可用 `TrMessageError::unsupported(...)` 明确拒绝。
> - 语义错误可带 `ErrorAttachment`：产品机包装 `TrMessageError` 时保留其附件，并通过错误类型 `attachment()` 访问器透传。

---

## 4. 实例一：CBOR —— 与 MessagePack 同构的优雅之旅

CBOR（RFC 8949）与 MessagePack 拥有几乎一一对应的自描述二进制模型，因此它是展示 `denco` 扩展能力最赏心悦目的例子。

### 4.1 语义映射表

| CBOR Major Type | Wire 含义 | denco 语义事件 / 动作 |
| --- | --- | --- |
| Major 0 (`0x00..=0x1b`) | 无符号整数 | `Value { kind: U8..=U64 / I8..=I64, .. }`（解码做范围检查） |
| Major 1 (`0x20..=0x3b`) | 负整数 (`-1 - n`) | `Value { kind: I8..=I64, .. }`（无符号目标直接报 `OutOfRange`） |
| Major 2 (`0x40..=0x5f`) | 字节串 | `Value { kind: Bytes, .. }`（`U128`/`I128` 可约定 16 字节大端或 bignum tag） |
| Major 3 (`0x60..=0x7f`) | UTF-8 文本串 | `Value { kind: String / Char, .. }`（`Char` 校验恰好 1 个标量） |
| Major 4 (`0x80..=0x9f`) | 数组 | `SeqBegin { count }` / `SeqEnd`（或 `StructBegin` 当配置为位置数组） |
| Major 5 (`0xa0..=0xbf`) | 映射 | `StructBegin` / `MapBegin`（取决于当前 `DecodeAction`） |
| Major 6 (`0xc0..=0xdb`) | 语义 Tag | 已知 tag 按配置处理，未知 tag 显式报错而非静默跳过 |
| Major 7 (`0xe0..=0xff`) | `false`/`true`/`null`/浮点/break | `Bool` / `Unit` / `Null` / `F32` / `F64` / 不定长容器结束 |

### 4.2 解码产品机骨架

产品机是一个围绕 `self.state_.action_()` 的状态推进循环：

```rust
impl<P: TrMessageDecoder> TrDecodeMachine for CborMessageDecoder<'_, P> {
    type Error = CborMessageDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            match self.state_.action_() {
                DecodeAction::Done => {
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.state_.total_(),
                    });
                }
                DecodeAction::NeedStructBegin { .. } => {
                    // 从 &rx[read..] 流式读取 CBOR map 头（1 字节窗口不足时返回 Progress）
                    let Some((count, used)) = self.read_map_head_(&rx[read..])? else {
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    };
                    read += used;
                    self.state_.push_struct_(count);
                    self.dispatch_(TokenEvent::StructBegin { count })?;
                }
                DecodeAction::NeedValue { kind } => {
                    let Some(used) = self.read_leaf_and_dispatch_(&rx[read..], kind)? else {
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    };
                    read += used;
                }
                DecodeAction::NeedValueOneOf { kinds } => {
                    // 仅 peek 首字节做候选收敛，不消费、不回溯
                    let Some(&first) = rx.get(read) else {
                        return Ok(DecodeMachineStatus::Progress { read, needed: 1 });
                    };
                    self.plan_one_of_(first, kinds)?;
                }
                // 穷尽匹配其余 DecodeAction（NeedSeqBegin / NeedMapBegin / NeedEnumHead /
                // *OrNull / NeedFieldOrEnd / NeedElemOrEnd / NeedEntryOrEnd / SkipValue …）
                _ => { /* 逐项按 CBOR 规则推进 */ }
            }
        }
    }
}
```

### 4.3 编码产品机骨架

编码侧与解码侧完全镜像：向 `generator_.next()` 要动作，把字节写进 `tx`，写完立刻 `generator_.ack(...)`：

```rust
impl<'v, G: TrMessageEncoder<'v>> TrEncodeMachine for CborMessageEncoder<'_, 'v, G> {
    type Error = CborEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let mut written = 0usize;
        loop {
            // 若上一动作有尚未刷完的缓冲字节（如跨 1 字节窗口），先继续刷出
            if !self.flush_pending_(tx, &mut written) {
                return Ok(EncodeMachineStatus::Progress { written, needed: 1 });
            }
            match self.generator_.next() {
                EncodeAction::Done => {
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: self.state_.total_(),
                    });
                }
                EncodeAction::WriteStructBegin { count, .. } => {
                    self.stage_map_head_(count);
                    self.generator_.ack(EncodeAck::StructBegin);
                }
                EncodeAction::WriteStructEnd => {
                    // CBOR 定长 map 无结束字节，直接 ack 推进
                    self.generator_.ack(EncodeAck::StructEnd);
                }
                EncodeAction::WriteValue { kind, value } => {
                    self.stage_leaf_(kind, value)?;
                    self.generator_.ack(EncodeAck::Value);
                }
                // 穷尽匹配其余 EncodeAction …
                _ => { /* 逐项按 CBOR 规则写出 */ }
            }
        }
    }
}
```

### 4.4 固定的 Wrapper 胶水（享受编译期类型安全）

写完产品机后，只需 ~30 行 wrapper 即可同时接入所有 5 种驱动，**编码侧自动锁定 `G::Value`**：

```rust
pub struct CborDecoder<P: TrMessageDecoder> {
    parser_: P,
    state_: CborDecodeState,
    config_: CborFormatConfig,
}

impl<P: TrMessageDecoder> TrDecoder<P::Output> for CborDecoder<P> {
    type Error = CborMessageDecodeError;
    type Machine<'a> = CborMessageDecoder<'a, P> where Self: 'a;
    type Output = P::Output;

    fn machine(&mut self) -> Self::Machine<'_> {
        CborMessageDecoder::new(&mut self.parser_, &mut self.state_, &self.config_)
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let Self { parser_, state_, config_ } = self;
        match parser_.finish() {
            Ok(out) => Ok(out),
            Err(parser_) => Err(Self { parser_, state_, config_ }),
        }
    }
}

pub struct CborEncoder<'v, G: TrMessageEncoder<'v>> {
    generator_: G,
    state_: CborEncodeState<'v>,
    config_: CborFormatConfig,
}

impl<'v, G: TrMessageEncoder<'v>> TrEncoder<G::Value> for CborEncoder<'v, G> {
    type Error = CborEncodeError;
    type Machine<'a> = CborMessageEncoder<'a, 'v, G> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        CborMessageEncoder::new(&mut self.generator_, &mut self.state_, &self.config_)
    }
}
```

### 4.5 CBOR 细节备忘

- **不定长容器（`0x9f` / `0xbf` … `0xff`）**：解码帧的 `remaining` 存成 `Option<usize>`，遇到 `0xff`（break）发 `SeqEnd`/`MapEnd`/`StructEnd`；编码侧默认写定长头即可。
- **负整数边界**：Major 1 表示 `-1 - n`，解析 `i64` 时注意 `n = u64::MAX` 溢出与 `i64::MIN`（`n = 0x7fff_ffff_ffff_ffff`）的边界计算。
- **float16（`0xf9`）**：若要兼容外部 CBOR 编码器，解码 `F32`/`F64` 时顺手支持 IEEE-754 half-precision 展开。

---

## 5. 实例二：TOML —— 当格式与流式模型产生真实张力

不是每种格式都像 CBOR 那样天生为流式而生。TOML 就是一块绝佳的试金石——它能让你看清 `denco` 在遇到**格式自身限制**时，是如何优雅地把取舍留在格式层、而不污染 derive 与驱动的：

| TOML 语言事实 | 在 `denco` 中的正确表达方式 |
| --- | --- |
| 没有 `null` 字面量 | `TomlFormatConfig` 固定或校验 `OptionRepr::Absent`；收到 `ValueRef::Null` / `Null` 时报格式不支持错误；动态动作可返回 `TrMessageError::unsupported` |
| 文档根必须是 Table | 顶层仅接受 `NeedStructBegin` / `NeedMapBegin`；顶层标量或数组直接报 `UnsupportedRoot` |
| 没有原生 `Bytes` | 编码/解码可提供配置（如 Base64 字符串适配），或显式返回 `UnsupportedKind` |
| `[a.b]` 表头与嵌套路径 | token 层维护当前表路径栈，按段展开为 `StructBegin` / `FieldKey::Name` |
| **编码顺序约束**：标量 key 必须在子表 `[sub]` 之前 | denco 的 generator 按结构体字段声明顺序发出动作。格式层可选择：① 明确要求结构体字段把标量写在子表前（纯流式、零缓冲），或 ② 在 `TomlEncodeState` 内使用调用方 allocator 暂存子表片段后延迟输出。**关键是把取舍透明地留在格式层配置与文档里，而不是让核心协议妥协。** |

---

## 6. 给 AI 与开发者的实现与验收清单

如果你正准备动手（或让 AI 协助）为 `denco` 实现一种新格式，按以下清单逐项打勾，能一次做出高质量的格式 crate：

### 阶段 1：最小可运行骨架
- [ ] 创建 `xxx_denco` crate（`#![no_std]` + `extern crate alloc`），声明错误类型并实现 `TrDecodeError` / `TrEncodeError`；
- [ ] 定义 `XxxFormatConfig`（内含 `pub message: MessageConfig`）；
- [ ] 实现 `XxxMessageDecoder` 与 `XxxMessageEncoder` 的基础标量路径（17 种 `TokenKind`）及 `XxxDecoder` / `XxxEncoder` wrapper；
- [ ] 参照 [`crates/mp_denco/tests/leaf_codec_.rs`](../crates/mp_denco/tests/leaf_codec_.rs) 跑通**全部内置叶子**在 **1 字节窗口** 下的编码、解码与往返测试。

### 阶段 2：完整语义原语覆盖
- [ ] 容器：`Struct` / `Seq` / `Map` 的嵌套与 `*OrNull` 析取；
- [ ] 枚举：`EnumBegin` / `EnumEnd`、`WriteEnumHead` / `WriteEnumEnd` 与本格式的 enum 表达策略；
- [ ] 策略：`OrderPolicy`、`UnknownPolicy::Skip`（含跨窗口跳过任意自定界嵌套值）、`DuplicatePolicy`、`OptionRepr`；
- [ ] 无 tag 叶子联合：`NeedValueOneOf`、`ElemKind::ValueOneOf`、`WriteEntryBeginOneOf`（自由 map 自定义 key）；
- [ ] 动态动作：`NeedAny` / `NeedAnyElemOrEnd` / `NeedAnyEntryOrEnd` + `SourceSpan`（或对非自描述格式返回 `Unsupported`）；
- [ ] owned 编码值：`EncodeValue::OwnedString` / `OwnedBytes` 跨 `feed` 持有；`EncodeAction::Fail` 映射到格式编码错误；
- [ ] 错误附件：`Message(TrMessageError)` 透传 `attachment()`（路径/源位置/候选错误）；
- [ ] 负向测试：范围溢出（`OutOfRange`）、非法 tag/语法、截断输入（EOF）、精确错误偏移断言。

### 阶段 3：无缝接入现有生态验证
- [ ] **1 字节窗口铁律**：每组核心往返测试都用 1 字节输入/输出窗口跑一遍，这是检验 sans-io 状态机没有隐式缓冲假设的最佳试金石；
- [ ] **同步 vs 异步一致性**：用 `abs_denco::driver::buffex` / `tokio` 驱动同一个 `XxxDecoder`/`XxxEncoder`，断言产出字节与同步完全一致；
- [ ] **跨语言互操作（可选）**：在 [`crates/denco_demo/src/config.rs`](../crates/denco_demo/src/config.rs) 注册新 case，用现成语言（例如 Python `cbor2` / `tomllib`）写一个遵循 [`PEER_PROTOCOL.md`](../crates/denco_demo/docs/PEER_PROTOCOL.md) 的对端，直接用 `crates/denco_demo/scripts/run-all.sh` 跑通全自动互操作验收。

---

当你完成上述清单，你会看到一件很有成就感的事：你没有写过一行 `async fn`，没有碰过一行过程宏，但整个 `denco` 世界里所有带 `#[derive(Encode, Decode)]` 的复杂数据结构、arena 借用类型、以及 5 种同步/异步 IO 驱动，瞬间全部学会了你的新格式。
