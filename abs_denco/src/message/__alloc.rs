//! allocator 提供者抽象：让同一份 derive 生成的 parser 状态机既能从
//! `Default::default()` 取 allocator（旧入口 `denco_decoder`），也能从调用方显式
//! 传入的 allocator 实例派生（新入口 `denco_decoder_in`）。
//!
//! 本模块保留 `__alloc` 路径供 derive 生成物兼容；公开路径是
//! `abs_denco::message::{AllocProvider, DefaultProvider, ValueProvider}`（由
//! `message` 模块 re-export）。设计见 `denco/.tmp/p3-plan/PLAN.md` §2.2 与
//! `dev-notes/2026-12-01-v0.2-sans-io-and-allocator.md` §8。
//!
//! # 为什么需要 provider
//!
//! 旧入口允许 `A: Allocator + Default`（`bumpalo::Bump` 等 owned bump allocator
//! 不实现 `Clone`），新入口要求 `A: Allocator + Clone` 且**不**要求 `Default`
//! （`&'a Bump` 这类 arena handle 没有 `Default`）。trait 约束是编译期的静态
//! 信息，同一份 `on_event` 代码无法在运行期二选一，因此把「向谁要 allocator 值」
//! 抽成类型参数：旧入口实例化 [`DefaultProvider`]，新入口实例化
//! [`ValueProvider`]。

use core::{alloc::Allocator, clone::Clone, default::Default};

/// 把 allocator 来源抽象成值：parser 每个 allocator 类型参数持有一个 provider。
///
/// 旧入口用 [`DefaultProvider`]（只要求 `A: Default`，**不**要求 `Clone`），
/// 新入口用 [`ValueProvider`]（要求 `A: Clone`，**不**要求 `Default`）。两者共享
/// 同一份 parser 状态机，因此 trait 自身只要求 `Self: Clone`（parser 需要用
/// `provider.clone()` 把同一个 provider 分发给子机与工厂闭包）。
///
/// 该 trait 也是用户类型 codec 入口 [`TrDecodeCtx`](crate::message::TrDecodeCtx)
/// 的 allocator 来源：`TrDecodeCtx::Provider` 通过它同时覆盖 `Default` 与
/// `Clone` 两条路径。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{AllocProvider, DefaultProvider};
/// use std::alloc::Global;
///
/// fn take<P: AllocProvider<Global>>(provider: P) -> Global {
///     provider.alloc()
/// }
///
/// let _: Global = take(DefaultProvider);
/// ```
pub trait AllocProvider<A: Allocator>: Clone {
    /// 产出一个可交给 `Vec::new_in` / `Box::new_in` 等 API 的 allocator 值。
    ///
    /// 每次调用都应返回一个可用副本：parser 可能在同一份输入里多次分配，每次
    /// 分配各取一次（`DefaultProvider` 每次返回 `A::default()`；
    /// `ValueProvider` 每次克隆持有的值）。
    fn alloc(&self) -> A;
}

/// 从 `A: Default` 派生 allocator 值的 provider（旧入口 `denco_decoder` 使用）。
///
/// 零尺寸；不要求 `A: Clone`，因此 `bumpalo::Bump` 这类 owned bump allocator
/// 的既有用法保持不变。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{AllocProvider, DefaultProvider};
/// use std::alloc::Global;
///
/// fn take<P: AllocProvider<Global>>(provider: P) -> Global {
///     provider.alloc()
/// }
///
/// let _: Global = take(DefaultProvider);
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultProvider;

impl<A> AllocProvider<A> for DefaultProvider
where
    A: Allocator + Default,
{
    fn alloc(&self) -> A {
        A::default()
    }
}

/// 持有显式 allocator 实例的 provider（新入口 `denco_decoder_in` 使用）。
///
/// 只要求 `A: Clone`；arena handle（如 `&'a bumpalo::Bump`）只需实现
/// `Allocator + Clone` 即可，无需 `Default`。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{AllocProvider, ValueProvider};
/// use std::alloc::Global;
///
/// fn take<P: AllocProvider<&'static Global>>(provider: P) -> &'static Global {
///     provider.alloc()
/// }
///
/// let _: &'static Global = take(ValueProvider(&Global));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct ValueProvider<A>(
    /// 显式持有的 allocator 值；[`AllocProvider::alloc`] 时克隆它。
    pub A,
);

impl<A> AllocProvider<A> for ValueProvider<A>
where
    A: Allocator + Clone,
{
    fn alloc(&self) -> A {
        self.0.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{AllocProvider, DefaultProvider, ValueProvider};
    use alloc::alloc::Global;
    use alloc::boxed::Box;

    /// 测试 `DefaultProvider` 在只用 `Default` 的 allocator 上可用。
    /// Verify `DefaultProvider` works for a `Default`-only allocator.
    ///
    /// - 目标 / Goal：`DefaultProvider.alloc()` 返回可真正参与分配的 `A::default()`。
    ///   / `DefaultProvider.alloc()` returns an `A::default()` that can allocate.
    /// - 手段 / Method：以 `Global` 为 `A` 取 allocator，并用它 `Box::new_in` 一个值。
    ///   / Sample with `Global` as `A`, then `Box::new_in` a value with it.
    /// - 判定 / Criteria：`Box` 里是写入的值，说明返回的 allocator 可用。
    ///   / The box holds the written value, proving the allocator is usable.
    #[test]
    fn default_provider_yields_default_() {
        let alloc: Global = DefaultProvider.alloc();
        let boxed: Box<u32, Global> = Box::new_in(7u32, alloc);
        assert_eq!(*boxed, 7u32);
    }

    /// 测试 `AllocProvider` 抽象可被泛型函数使用。
    /// Verify the `AllocProvider` abstraction is usable from generic code.
    ///
    /// - 目标 / Goal：泛型函数不感知具体 provider 类型即可多次取值并分配。
    ///   / A generic function can sample and allocate repeatedly without knowing
    ///   the concrete provider type.
    /// - 手段 / Method：对 `P: AllocProvider<Global>` 取两次 allocator 各分配一次。
    ///   / Sample the allocator twice from `P: AllocProvider<Global>` and allocate
    ///   once with each.
    /// - 判定 / Criteria：两次分配都能拿到正确的值。
    ///   / Both allocations yield the expected values.
    #[test]
    fn provider_is_generic_over_allocator_() {
        /// 通过 provider 抽象两次取得 allocator 并各分配一个 `u32`。
        /// Sample the allocator twice through the abstraction, allocating one `u32` each time.
        fn twice<P: AllocProvider<Global>>(provider: P) -> (Box<u32, Global>, Box<u32, Global>) {
            let first = Box::new_in(1u32, provider.alloc());
            let second = Box::new_in(2u32, provider.alloc());
            (first, second)
        }
        let (first, second) = twice(DefaultProvider);
        assert_eq!(*first, 1u32);
        assert_eq!(*second, 2u32);
        let (first, second) = twice(ValueProvider(Global));
        assert_eq!(*first, 1u32);
        assert_eq!(*second, 2u32);
    }

    /// 测试 `ValueProvider` 克隆持有的 allocator 实例（引用型 arena handle）。
    /// Verify `ValueProvider` clones the allocator value it holds (reference arena handle).
    ///
    /// - 目标 / Goal：`ValueProvider(&Global).alloc()` 返回 `&'static Global`，且
    ///   每次返回的引用都指向传入的同一个值。
    ///   / `ValueProvider(&Global).alloc()` returns `&'static Global`, and every
    ///   sample points at the same value that was passed in.
    /// - 手段 / Method：以 `&Global`（blanket `Allocator` impl）构造 provider 并取两次。
    ///   / Build the provider from `&Global` (blanket `Allocator` impl) and sample twice.
    /// - 判定 / Criteria：两次取到的引用都与同一个 `Global` 静态值地址相同。
    ///   / Both samples point at the same address as the same `Global` value.
    #[test]
    fn value_provider_clones_value_() {
        let provider = ValueProvider(&Global);
        let first: &Global = provider.alloc();
        let second: &Global = provider.alloc();
        assert_eq!(first as *const Global, &Global as *const Global);
        assert_eq!(second as *const Global, &Global as *const Global);
    }
}
