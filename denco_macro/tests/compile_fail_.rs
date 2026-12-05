//! derive 宏的 compile-fail UI 快照测试。
//!
//! UI snapshot tests for the compile-time boundaries of the `denco` derive
//! macros: every `tests/ui/*.rs` must fail to compile exactly as recorded in
//! its sibling `.stderr` snapshot.
//!
//! 覆盖当前**有意不支持**的形状：三层及以上嵌套容器、enum payload 的
//! `Option<容器>` 与用户类型元素固定数组（leaf 元素的定长数组 / owned 切片已由
//! C3(c-1) 支持，不再作为 compile-fail 边界）、借用输出字段对 allocator 类型
//! 参数个数的约束。这些边界与 P3-5 正在放开的借用能力无关，因此快照应保持稳定。
//!
//! Covers shapes that are intentionally unsupported today: three-level nested
//! containers, `Option<container>` and user-type-element fixed-array enum
//! payloads (leaf-element arrays / owned slices are supported by C3(c-1) and are
//! no longer compile-fail boundaries), and the allocator type parameter arity
//! required by borrowed output fields.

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
