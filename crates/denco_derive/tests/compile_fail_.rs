//! derive 宏的 compile-fail UI 快照测试。
//!
//! UI snapshot tests for the compile-time boundaries of the `denco` derive
//! macros: every `tests/ui/*.rs` must fail to compile exactly as recorded in
//! its sibling `.stderr` snapshot.
//!
//! 覆盖当前**有意不支持**的形状（S4 收口后的支持面）：
//!
//! - enum payload 的 `Option<容器>`（三态语义未定）与嵌套序列 / map 序列 /
//!   借用容器（payload 的借用容器属语义未定项，S4 保持拒绝）；
//! - map value 位置的借用输出（语义未定，S4 保持拒绝）；
//! - 包装容器内部只放开借用切片（`Box<&'a [T]>`）；`Box<Vec<T>>` 等嵌套容器
//!   仍按「语义未定」拒绝；
//! - 已知用户类型元素位置的接线边界：`Vec<Vec<Vec<Inner>>>` 这类「三层以上
//!   容器里的用户类型元素」尚未接线（机器递归本身具备，属后续阶段）；
//! - 借用输出字段对 allocator 类型参数个数的约束（0 个 / ≥2 个无法表达 arena）；
//! - 泛型委托的**非直接位置**（#17 方案 B）：`Option<B>` / `Vec<B>` 等需要
//!   null / 元素形态信息的位置仍拒绝；必填直接字段 / payload 已支持委托；
//! - 泛型委托的 allocator 边界：≥2 个 allocator 参数时无法确定子机 allocator；
//! - `PhantomData<T>` 字段自动跳过，不能与 `#[denco(default)]` 同用。
//! - tuple struct 字段按位置编码，不能写 `rename` / `alias` / `tag` /
//!   `#[denco(default)]`；unit struct 与 `#[denco(untagged)]` 标在 struct 上
//!   也按错误处理。
//! - v0.3 适配器属性：`#[denco(as = ...)]` 的适配器缺少 `TrEncode` / `TrDecode`
//!   impl 时在字段级与类型级都必须编译失败；`as` 不能与 `encode_as` /
//!   `decode_as` 同时使用。
//!
//! S4 放开「任意深度 / 位置组合」（三层及以上嵌套容器、数组元素容器、
//! `Vec<&'a [T]>` / `Box<&'a [T]>` 等）后，删除了旧的 `three_level_nesting_`
//! 用例，并新增上述剩余边界的快照。
//!
//! Covers the shapes that are intentionally unsupported after S4: enum-payload
//! `Option<container>` / nested sequences / borrowed containers, borrowed map
//! values, nested containers inside wrappers, unwired deep user-typed elements,
//! the allocator type parameter arity required by borrowed output fields,
//! non-direct generic delegate positions, the allocator bound of generic
//! delegation (#17 plan B boundaries), and `PhantomData<T>` fields (auto-skipped,
//! so `#[denco(default)]` on them is rejected). Tuple struct field attributes
//! (`rename` / `alias` / `tag` / `default`), unit structs and `#[denco(untagged)]`
//! on structs are rejected as well. v0.3 adapter attributes are also covered:
//! adapters missing `TrEncode` / `TrDecode` impls (field-level and type-level) and
//! `as` conflicting with `encode_as` / `decode_as`.

/// 验证 derive 在不支持的类型形状上给出稳定、可读的编译错误。
/// Verify that derive reports stable, readable compile errors for unsupported
/// shapes.
///
/// - 测试目标 / Goal：`tests/ui/*.rs` 全部按记录的 `.stderr` 快照编译失败。
///   / Every `tests/ui/*.rs` fails to compile exactly as its snapshot records.
/// - 测试手段 / Method：`trybuild::TestCases::compile_fail` 逐个编译 ui 文件，
///   逐字节比对编译器 stderr（错误文本与 span 位置都参与比较）。
///   / `trybuild::TestCases::compile_fail` compiles each UI file and compares the
///   compiler stderr byte-for-byte, including messages and span locations.
/// - 判定标准 / Criteria：所有用例都匹配快照即通过；错误文本或位置漂移即失败
///   （升级工具链后运行 `TRYBUILD=overwrite` 重新生成基线并 review diff）。
///   / All cases must match; any message or span drift fails. Regenerate the
///   baseline with `TRYBUILD=overwrite` after a toolchain upgrade and review.
#[test]
fn compile_fail_ui_() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
