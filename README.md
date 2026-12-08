# denco

> **同一台 sans-io 状态机，同步与异步共用；新增一种 wire，只需要实现它的 token 层。**

denco 是 Rust 的 JSON / MessagePack 编解码框架。它把「解析状态」从 IO 里剥出来：
derive 给你的类型生成一台**与 IO 无关的状态机**，再由驱动层把它接到阻塞 `std::io`、
内存切片、tokio、smol 或 compio 上——**状态机不换，只换宿主**。同一台状态机由一份
`MessageConfig` 描述 wire：JSON 还是 MessagePack、MapName 还是 Array、enum 用哪种
标签、`None` 写 `null` 还是省略，全部是配置，不是新类型、也不是新实现。

仓库里的 [`denco_demo/`](denco_demo/) 把它跑成了可复现的证据：七种语言的协议对端
× 四种驱动 × 四个 case，112 条 UDS 互操作全部 PASS；加上 stdio 对照与自检共
**118 PASS / 0 FAIL / 1 SKIP**（唯一 SKIP 是 sync 驱动无取消令牌的按设计项，见
[`MATRIX.md`](denco_demo/docs/MATRIX.md)）。

开发中（crate 版本 `0.1.0`，未发布）。核心 `no_std`；tokio / smol / compio / buffex
驱动需要 nightly。

---

## 1. 一台状态机，五种宿主

先看最要紧的：**同一台 decoder，四种同步 / 异步环境**。

```rust
// 四行共享的 decoder_for(cfg) 是同一个类型；四个设备互不兼容：
//   std::fs::File                   std::io::Read（阻塞）
//   buffex::SliceBuffRead<'_, u8>   no_std 内存设备
//   tokio::net::unix::OwnedReadHalf tokio
//   compio::net::UnixStream         compio
file.decode(decoder_for(cfg), &mut win)?;
slices.decode_async(decoder_for(cfg)).await?;
tokio_r.decode_async(decoder_for(cfg), &mut win).await?;
compio_r.decode_async(decoder_for(cfg), vec![0u8; 8192]).await?;
```

（`file` / `slices` / `tokio_r` / `compio_r` 由调用方按各自的库准备好，四个驱动扩展
trait 的 `use` 省略；四行里唯一相同的是 `decoder_for(cfg)`。）

这台状态机从哪来？derive 生成 parser，格式 wrapper 把它包成驱动可用的 `TrDecoder`：

```rust
#[derive(Encode, Decode)]
struct Record {
    id: u64,
    name: String,
    // …其余字段见 denco_demo/src/model.rs
    note: Option<String>,
}

fn decoder_for(cfg: JsonFormatConfig) -> impl TrDecoder<Record, Output = Record> {
    let parser = Record::decoder_with_ctx(DecodeCtx::<Global, _>::default_alloc(cfg.message));
    JsonDecoder::new(parser, cfg) // wrapper 持有解码状态与配置
}
```

为什么这值得单列：

- **没有 per-runtime 的 parser**。`tokio` 版本没有一份「tokio 专用 JSON 解析器」，
  `compio` 也没有；四行共享的 `decoder_for(cfg)` 是同一台状态机。换 runtime 时，
  模型、derive、配置一行不改。
- **设备侧才是差异**。`std::io::Read`、`abs_buff`、`tokio::io::AsyncRead`、
  `compio::io::AsyncRead` 互不兼容，驱动层用四个扩展 trait 把它们各自接到同一台
  状态机上；窗口缓冲属于设备侧契约（`sync`/`tokio` 传 `&mut [u8]`，`buffex`
  由设备借出，`compio` 按值传 `IoBufMut`）。
- **parser 不知道 IO，也不知道窗口**。驱动只做「借窗口 → `feed` → 按
  `Status { read, sum }` 提交/继续」；错误偏移由驱动累计，parser 只处理语义 token。
- **没有 `Clone`、没有隐藏状态**。每处理一条消息重建一次 decoder（按值 move），
  错误偏移不会残留到下一条消息。

| 后端 | 设备 | runtime | 取消 | 收尾 |
| --- | --- | --- | --- | --- |
| `driver::sync` | `std::io::Read` / `Write` | 无 | 无令牌（靠设备超时/信号） | `flush`，不 close |
| `driver::buffex` | `abs_buff::TrBuffRead` / `TrBuffWrite`（no_std） | 任意执行器 | `.may_cancel_with(token)` | 用户对 `TrBuffFlush` 决定 |
| `driver::tokio` | `tokio::io::AsyncRead` / `AsyncWrite` | tokio | 同上 | `encode_close_async` = flush + shutdown |
| `driver::smol` | `futures_lite::io::AsyncRead` / `AsyncWrite` | 任意执行器 | 同上 | 同上（`close`） |
| `driver::compio` | `compio::io::AsyncRead` / `AsyncWrite` | compio | 同上 | 同上（`shutdown`） |

如果没有这一层，同样一条消息通常要写三套东西：同步的 `from_reader`、某个异步
runtime 的流式解码、以及切片/内存设备上的手写解析——三套错误类型、三套偏移语义。
denco 把「状态」抽出来，只留下「设备适配」这一件真正与 runtime 相关的事。

---

## 2. 配置即 wire

换一种 wire，不需要换类型、不需要换 derive、更不需要换驱动——只换一份配置：

```rust
// denco_demo/src/config.rs：case → wire 的唯一映射，编码/解码共用同一份
fn config_for_(case: Case) -> DencoConfig {
    match case {
        Case::JsonNull => DencoConfig::Json(JsonFormatConfig::new(MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate: DuplicatePolicy::Error,
            option_repr: OptionRepr::Null,
        })),
        Case::MpMapName => DencoConfig::Mp(
            MpFormatConfig::map_name_default().with_option_repr(OptionRepr::Null),
        ),
        Case::MpArray => DencoConfig::Mp(MpFormatConfig::array_default()),
        Case::MpEnumH => DencoConfig::Mp(
            MpFormatConfig::map_name_default()
                .with_option_repr(OptionRepr::Null)
                .with_enum_repr(MpEnumRepr::external_name()),
        ),
    }
}
```

| case | wire 形态 |
| --- | --- |
| `json-null` | JSON object；未知字段/重复 key 报错，`None → null` |
| `mp-mapname` | MP struct = str-key map（对齐 `rmp_serde::to_vec_named`） |
| `mp-array` | MP struct = 位置数组（对齐 `rmp_serde::to_vec`） |
| `mp-enum-h` | MP enum = 外部标签 H（unit 裸名 / payload 单 entry map） |

四个分支、同一种用户类型、同一台状态机。`denco_demo` 用七种语言的对端验证了这四
种 wire 的互通性（每种语言只承诺语义，只有 Rust `rmp-serde` 承诺字节一致），
详见 [`MATRIX.md`](denco_demo/docs/MATRIX.md)。

---

## 3. 扩展：新增 CBOR / TOML

新增一种 wire 的成本是**一个 token 层 + 两个产品机 + 一层配置**：derive 生成的
parser / generator、五种驱动、demo 的协议与判据都不需要改。完整的实现指南
（CBOR 的 major type 映射与产品机骨架、TOML 的能力约束与编码顺序摩擦）见：

- [新增一种格式：以 CBOR 与 TOML 为例](docs/adding-a-format.md)

---

## 4. 快速开始

```bash
# 默认构建：不拉任何驱动依赖（workspace 基线与 test target 数不变）
cargo build --workspace
cargo test --workspace

# 跑 demo 的完整互操作矩阵（需要 nightly；先构建 driver feature 与各语言 peer）
denco_demo/scripts/run-all.sh --all-peers
```

单个 Rust 进程调试：

```bash
# 在 denco 仓库根执行
T=$(mktemp -d /tmp/denco-demo-XXXXXX)
.tmp/target-demo/debug/demo_tokio --role server --transport uds \
    --path "$T/uds.sock" --case mp-array
.tmp/target-demo/debug/peer_rmp_serde --role client --transport uds \
    --path "$T/uds.sock" --case mp-array --evidence "$T"
rm -rf "$T"
```

---

## 5. 能力与边界

**能做的**

- JSON 与 MessagePack 的 struct / 容器 / enum；`MapName`、`Array`、`MapTag`、
  `NameArray`、`IndexMin`、H 等布局与表示；
- 未知字段 / 重复 key / 字段顺序 / `Option` 表示全部可配置；
- 同一份用户类型同时产出 JSON 与 MP 的编解码状态机；
- 同步、内存设备、tokio、smol、compio 五种宿主；异步路径逐 await 点可取消；
- 解码可借用输入（零拷贝字符串）或按 allocator 分配（`Global` / arena）。

**明确不做 / 不承诺**

- CBOR / TOML **尚未实现**；§3 链接的扩展指南不是现状；
- 128 位整数、JSON bytes、时间 / ext、NaN / Inf：跨语言不承诺（见 MATRIX §4）；
- 非 Rust 对端只承诺语义（SEMANTIC），不承诺字节一致；
- UDS 协议以 Linux 为准，Windows 命名管道未做；
- tokio / smol / compio / buffex 驱动需要 nightly（`gen_mcf2` 生成物），
  `driver-std` 不需要；
- `MapTag`（FNV 整数 key 的 denco 私有布局）没有库的默认对应，跨语言矩阵未覆盖；
- git 依赖（`abs_buff` / `cancel_rs`）意味着驱动 feature 暂不能发布到 crates.io。

---

## 6. 文档

- [`dev-notes/README.md`](dev-notes/README.md)：设计摘要索引与 GitHub issue 约定
  （设计讨论走 issue，dev-notes 只留稳定结论）；
- [`denco_demo/README.md`](denco_demo/README.md)：demo 的构建、驱动与验收；
- [`denco_demo/docs/PEER_PROTOCOL.md`](denco_demo/docs/PEER_PROTOCOL.md)：对端 CLI、
  UDS 时序、EOF 边界与证据约定；
- [`denco_demo/docs/MATRIX.md`](denco_demo/docs/MATRIX.md)：case × 对端 × 驱动的
  判据矩阵与不兼容项；
- [`docs/adding-a-format.md`](docs/adding-a-format.md)：新增 CBOR / TOML 格式的
  扩展指南（扩展点、token 层映射、产品机骨架与验收路径）。

## License

AGPL-3.0-or-later，见 [`LICENSE`](LICENSE)。
