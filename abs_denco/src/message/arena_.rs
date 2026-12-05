//! 安全 arena 拷贝 helper：把 token 层借出的值拷贝到调用方提供的 allocator
//! （通常是 arena）并转换成长生命周期 `&'a` 引用，供 P3 借用输出
//! （`&'a str` / `&'a [u8]` / `&'a [T]` / `&'a mut [T]`）使用。
//!
//! 实现只使用稳定安全 API：`Vec<T, A>` → `Vec::into_boxed_slice` →
//! `Box::leak`，**没有 `unsafe`**。
//!
//! # 生命周期与泄漏语义
//!
//! 返回的 `&'a` 引用指向一块由 `alloc` 拥有、永不回收的内存（`Box::leak`
//! 语义）。调用方用 `A: 'a` 把「arena handle 的有效期」与「借用输出的有效期」
//! 绑死：只要输出还活着，arena 就不可能被提前释放，因此不存在悬垂引用。
//! 单个值泄漏一次分配，符合 arena 的「按生命周期批量回收」模型。
//!
//! 本模块是 derive 生成物的内部 helper（`#[doc(hidden)]`），不是稳定的用户 API；
//! 设计见 `denco/.tmp/p3-plan/PLAN.md` §3.1 与 §3.3。

use alloc::{boxed::Box, vec::Vec};
use core::{alloc::Allocator, clone::Clone, str};

/// 把 `text` 拷贝进 `alloc`，返回生命周期为 `'a` 的 `&'a str`。
///
/// 入参是 `&str`，因此内容保证是合法 UTF-8；内部 `from_utf8_mut` 的失败分支
/// 只是防御性兜底（不可能触发），返回空串。
///
/// `A: 'a` 把 allocator 的有效期绑到输出引用上：若 `A = &'a Arena`，则输出只能
/// 活到 arena 被释放之前。
///
/// # Examples
///
/// ```
/// use abs_denco::message::copy_str_in;
/// use std::alloc::Global;
///
/// let text: &'static str = copy_str_in("你好 denco 🚀", Global);
/// assert_eq!(text, "你好 denco 🚀");
/// ```
pub fn copy_str_in<'a, A>(text: &str, alloc: A) -> &'a str
where
    A: Allocator + 'a,
{
    let mut buffer: Vec<u8, A> = Vec::with_capacity_in(text.len(), alloc);
    buffer.extend_from_slice(text.as_bytes());
    let boxed: Box<[u8], A> = buffer.into_boxed_slice();
    let leaked: &'a mut [u8] = Box::leak(boxed);
    match str::from_utf8_mut(leaked) {
        Ok(text) => &*text,
        // 输入是 `&str`，拷贝后仍是合法 UTF-8；此分支仅作防御。
        Err(_) => "",
    }
}

/// 把 `bytes` 拷贝进 `alloc`，返回生命周期为 `'a` 的 `&'a [u8]`。
///
/// 等价于 [`copy_slice_in::<u8, _>`]，单独提供是为了让生成物表达「字节序列」
/// 的意图更直接（与 `TokenKind::Bytes` 对应）。
///
/// # Examples
///
/// ```
/// use abs_denco::message::copy_bytes_in;
/// use std::alloc::Global;
///
/// let bytes: &'static [u8] = copy_bytes_in(&[1u8, 2u8, 3u8], Global);
/// assert_eq!(bytes, &[1u8, 2u8, 3u8]);
/// ```
pub fn copy_bytes_in<'a, A>(bytes: &[u8], alloc: A) -> &'a [u8]
where
    A: Allocator + 'a,
{
    copy_slice_in(bytes, alloc)
}

/// 把 `src` 拷贝进 `alloc`，返回生命周期为 `'a` 的共享切片 `&'a [T]`。
///
/// `T: Clone` 是 `extend_from_slice` 的要求；空切片返回合法的 `&'a []`。
///
/// # Examples
///
/// ```
/// use abs_denco::message::copy_slice_in;
/// use std::alloc::Global;
///
/// let values: &'static [u64] = copy_slice_in(&[3u64, 5u64], Global);
/// assert_eq!(values, &[3u64, 5u64]);
///
/// let empty: &'static [u64] = copy_slice_in(&[], Global);
/// assert_eq!(empty, &[] as &[u64]);
/// ```
pub fn copy_slice_in<'a, T, A>(src: &[T], alloc: A) -> &'a [T]
where
    T: Clone,
    A: Allocator + 'a,
{
    let mut buffer: Vec<T, A> = Vec::with_capacity_in(src.len(), alloc);
    buffer.extend_from_slice(src);
    let boxed: Box<[T], A> = buffer.into_boxed_slice();
    &*Box::leak(boxed)
}

/// 把 `src` 拷贝进 `alloc`，返回生命周期为 `'a` 的可变切片 `&'a mut [T]`。
///
/// 返回的切片是独立分配，不与任何其它借用别名；调用方拿到后可以原地修改
/// （`&'a mut [T]` 字段的语义）。
///
/// # Examples
///
/// ```
/// use abs_denco::message::copy_slice_mut_in;
/// use std::alloc::Global;
///
/// let values: &'static mut [u16] = copy_slice_mut_in(&[1u16, 2u16], Global);
/// values[0] = 9u16;
/// assert_eq!(values, &[9u16, 2u16]);
/// ```
pub fn copy_slice_mut_in<'a, T, A>(src: &[T], alloc: A) -> &'a mut [T]
where
    T: Clone,
    A: Allocator + 'a,
{
    let mut buffer: Vec<T, A> = Vec::with_capacity_in(src.len(), alloc);
    buffer.extend_from_slice(src);
    let boxed: Box<[T], A> = buffer.into_boxed_slice();
    Box::leak(boxed)
}

#[cfg(test)]
mod tests {
    use super::{copy_bytes_in, copy_slice_in, copy_slice_mut_in, copy_str_in};
    use alloc::alloc::Global;

    /// 测试 `copy_str_in` 用 `Global` 拷贝普通 ASCII 与多字节 UTF-8 文本。
    /// Verify `copy_str_in` copies ASCII and multi-byte UTF-8 text via `Global`.
    ///
    /// - 目标 / Goal：返回的 `&'static str` 内容与输入完全一致（含中文与 emoji）。
    ///   / The returned `&'static str` equals the input including CJK and emoji.
    /// - 手段 / Method：分别拷贝纯 ASCII、中文、emoji、混合文本与空串。
    ///   / Copy pure ASCII, CJK, emoji, mixed text and the empty string.
    /// - 判定 / Criteria：所有返回值与对应输入字符串相等。
    ///   / Every returned value equals its input string.
    #[test]
    fn copy_str_global_utf8_() {
        let ascii: &'static str = copy_str_in("hello", Global);
        assert_eq!(ascii, "hello");
        let cjk: &'static str = copy_str_in("你好，denco", Global);
        assert_eq!(cjk, "你好，denco");
        let emoji: &'static str = copy_str_in("🚀🦀", Global);
        assert_eq!(emoji, "🚀🦀");
        let mixed: &'static str = copy_str_in("a你b好c🚀", Global);
        assert_eq!(mixed, "a你b好c🚀");
    }

    /// 测试 `copy_str_in` 处理空串与引用型 allocator。
    /// Verify `copy_str_in` handles the empty string and a reference allocator.
    ///
    /// - 目标 / Goal：空串返回 `""`；`&Global`（blanket `Allocator` impl）同样可用。
    ///   / The empty string yields `""`; `&Global` (blanket `Allocator` impl) works too.
    /// - 手段 / Method：分别以 `Global` 与 `&Global` 拷贝空串和普通文本。
    ///   / Copy the empty string and normal text with `Global` and `&Global`.
    /// - 判定 / Criteria：空串长度为 0；普通文本内容一致。
    ///   / The empty string has length 0; normal text matches.
    #[test]
    fn copy_str_empty_and_ref_alloc_() {
        let empty: &'static str = copy_str_in("", Global);
        assert_eq!(empty, "");
        assert_eq!(empty.len(), 0usize);
        let arena: &'static Global = &Global;
        let text: &'static str = copy_str_in("arena", arena);
        assert_eq!(text, "arena");
        let empty_ref: &'static str = copy_str_in("", arena);
        assert_eq!(empty_ref, "");
    }

    /// 测试 `copy_bytes_in` 与 `copy_slice_in` 的普通值、空值与引用型 allocator。
    /// Verify `copy_bytes_in` / `copy_slice_in` for values, empty slices and a reference allocator.
    ///
    /// - 目标 / Goal：`&'static [u8]` / `&'static [u64]` 内容与输入一致，空切片合法。
    ///   / `&'static [u8]` / `&'static [u64]` match the input, empty slices are valid.
    /// - 手段 / Method：分别拷贝非空字节、非空数字切片、空字节与空切片；再用
    ///   `&Global` 重复一遍。
    ///   / Copy non-empty bytes, a non-empty number slice, empty bytes and an empty
    ///   slice; repeat with `&Global`.
    /// - 判定 / Criteria：内容相等、空切片 `is_empty()` 为真。
    ///   / Contents match and empty slices report `is_empty()`.
    #[test]
    fn copy_bytes_and_slice_() {
        let bytes: &'static [u8] = copy_bytes_in(&[1u8, 2u8, 3u8], Global);
        assert_eq!(bytes, &[1u8, 2u8, 3u8]);
        let empty_bytes: &'static [u8] = copy_bytes_in(&[], Global);
        assert!(empty_bytes.is_empty());
        let values: &'static [u64] = copy_slice_in(&[7u64, 8u64, 9u64], Global);
        assert_eq!(values, &[7u64, 8u64, 9u64]);
        let arena: &'static Global = &Global;
        let empty_values: &'static [u64] = copy_slice_in(&[], arena);
        assert!(empty_values.is_empty());
        let bytes_ref: &'static [u8] = copy_bytes_in(&[4u8, 5u8], arena);
        assert_eq!(bytes_ref, &[4u8, 5u8]);
    }

    /// 测试 `copy_slice_mut_in` 返回独立可变切片且可原地修改。
    /// Verify `copy_slice_mut_in` returns an independent mutable slice that can be modified.
    ///
    /// - 目标 / Goal：返回的 `&'static mut [u16]` 内容与输入一致，且可写入后读回。
    ///   / The returned `&'static mut [u16]` matches the input and is writable.
    /// - 手段 / Method：以 `Global` 拷贝 `[1, 2, 3]`，修改下标 0 与 2 后读回。
    ///   / Copy `[1, 2, 3]` with `Global`, write indices 0 and 2, then read back.
    /// - 判定 / Criteria：修改后的内容等于预期（`[9, 2, 7]`），证明没有与输入别名。
    ///   / The mutated contents equal `[9, 2, 7]`, proving no aliasing with the input.
    #[test]
    fn copy_slice_mut_() {
        let source = [1u16, 2u16, 3u16];
        let arena: &'static Global = &Global;
        let values: &'static mut [u16] = copy_slice_mut_in(&source, Global);
        values[0usize] = 9u16;
        values[2usize] = 7u16;
        assert_eq!(values, &[9u16, 2u16, 7u16]);
        // 输入切片未被修改，说明返回的是独立分配。
        assert_eq!(source, [1u16, 2u16, 3u16]);
        let empty: &'static mut [u32] = copy_slice_mut_in(&[], arena);
        assert!(empty.is_empty());
    }
}
