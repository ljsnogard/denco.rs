# JSON 双层产品机探针结果（阶段 B 预验证）

探针：`.tmp/derive_probe/json_probe/`（不提交）。
运行：`cargo run --offline`；`cargo build --offline` / `cargo clippy --offline` 均无警告。

## 1. 路线

不新增 `json_denco` 公共类型，直接在探针 crate 里：

- 复用现有叶子 codec：`U64Decoder` / `StrDecoder` / `BytesDecoder`；
- 产品机只做 JSON 对象框架：`{`、`,`、`:`、`}`、字段名（用 `StrDecoder`）；
- 复合层手写全 Optional `MaybeSample`（id/name/data）parser。

token 层的做法：持有叶子 decoder 对象；每次 `feed` 调它的 `machine().feed(rx)`，
成功后再 `try_into_output()` 取 owned 输出。对象本身保存跨 feed 的格式状态，
所以不需要自引用 machine。

## 2. 通过

- `{"id":42,"name":"hi","data":[1,2,3]}`：1 字节同步 + 1 字节异步，输出一致；
- `{}`：全 Optional 全 None；
- `{"data":[9],"id":7}`：JSON 对象任意顺序（Any）；
- 未知字段 / 重复字段：parser 语义错误，偏移正确；
- 缺冒号：框架错误；
- u64 溢出：`U64Decoder` 的 `NumberOverflow`，偏移正确；
- 叶子 codec 的 `read`/`sum` 可以按「token 起点 + 本次 feed 前缀」重定位。

## 3. 新发现的实现约束

产品机的 `total` 必须在**所有** Progress 返回路径上累加，包括格式框架自己读
`{`/`,`/`:`/`}` 的 Progress；只累加 active token 的 Progress 会让后续
parser/token 错误偏移少算。JSON 探针用 1 字节窗口暴露过这个 off-by-one
（`{"z":1}` 的 UnknownField 曾报 sum=3，正确是 4）。

## 4. 对阶段 B 的建议

- 第一版可以直接复用叶子 codec，不需要重写 JSON 标量扫描；
- 字段名用 `StrDecoder` 会产生一次 `String<Global>` 分配；后续可以加
  span/专用 name scanner 优化，但不阻塞功能；
- 下一个提交可以把这个探针收敛成 `json_denco/tests/two_layer_.rs`：
  仍用公共 codec，不新增公共 API；先覆盖全 Optional + empty + 1 字节
  sync/async，再补 encode 方向。
