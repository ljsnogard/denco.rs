//! derive 宏的 compile-fail UI 快照测试。
//!
//! UI snapshot tests for the compile-time boundaries of the `denco` derive
//! macros: every `tests/ui/*.rs` must fail to compile exactly as recorded in
//! its sibling `.stderr` snapshot.
//!
//! 覆盖当前**有意不支持**的形状（S3 收口后的支持面）：
//!
//! - 三层及以上嵌套容器（`Vec<Vec<Vec<T>>>`）；
//! - enum payload 的 `Option<容器>`（三态语义未定）与嵌套序列 / map 序列；
//! - 借用输出字段对 allocator 类型参数个数的约束（0 个 / ≥2 个无法表达 arena）。
//!
//! S3 只删除扁平实现、**不开新门禁**：以上边界与 S2 保持一致，ui 快照在 S3
//! 未发生漂移。S4 放开能力时再同步删除/更新对应用例。
//!
//! Covers the shapes that are intentionally unsupported today (S3 support
//! surface): three-or-more-level nested containers, `Option<container>` and
//! nested sequence/map enum payloads, and the allocator type parameter arity
//! required by borrowed output fields. S3 removes the flat implementation
//! without opening new gates, so the snapshots stay unchanged.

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
