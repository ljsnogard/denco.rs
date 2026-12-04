#![no_std]

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod de;
pub mod en;
pub mod message;

/// 容器 allocator 相关的稳定路径（`no_std` + `alloc` 环境）。
///
/// derive 生成物需要引用 `Vec`/`Box`/`Rc`/`Arc` 来构造 owned 容器，但用户 crate
/// 不一定声明了 `extern crate alloc`；通过本模块的 re-export，生成物可以统一写
/// `::abs_denco::allocator::Vec` 等路径。
pub mod allocator {
    pub use alloc::{
        alloc::Global,
        boxed::Box,
        collections::{BTreeMap, BTreeSet, BinaryHeap, LinkedList, VecDeque},
        rc::Rc,
        sync::Arc,
        vec::Vec,
    };
}
