# dev-notes/experiments

本目录保存 v0.3 及后续设计的**可复现最小实验**，作为实现参考和决策证据；它们不是
正式 crate，不参与 workspace 构建，也不承诺稳定 API。正式 crate 源码统一位于仓库
根目录的 `crates/` 下。

每个实验使用独立的 Cargo workspace（manifest 内写入空 `[workspace]`），按需通过
相对路径依赖 `crates/` 中的正式 crate。运行前请在本仓库内使用仓库的 nightly
toolchain；依赖可用离线缓存时加 `--offline`。

## 已有实验

- [`v03-probe`](v03-probe/README.md)：v0.3 目标类型参数化 trait、字段/容器适配器、
  allocator 策略、JSON 1 字节窗口与记录值重放/重试。

## 运行方式

```text
cd dev-notes/experiments/v03-probe
cargo run --offline --bin v03-probe
```

具体命令、预期结果和“故意失败”的负向探针见各实验的 README。实验目录中的
`target/` 与 `Cargo.lock` 由仓库 `.gitignore` 忽略，不提交。
