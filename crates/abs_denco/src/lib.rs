#![no_std]
// `driver-buffex` / `driver-tokio` / `driver-smol` / `driver-compio` 都隐含
// `nightly` feature：gen_mcf2 生成的可取消 future 用到该 nightly feature。
// 默认构建与 `driver-std` 不需要 nightly。
#![cfg_attr(feature = "nightly", feature(impl_trait_in_assoc_type))]

extern crate alloc;

// 测试与 `std` 类 feature（如 `driver-std`）需要标准库在作用域内可用。
#[cfg(any(feature = "std", test))]
extern crate std;

pub mod de;
pub mod driver;
pub mod en;
pub mod message;

/// 动态层（`Value` / `Recording` / `Extension` / `Layer` / 回溯适配器）；由
/// `dynamic` feature 门控（默认关闭）。
#[cfg(feature = "dynamic")]
pub mod dynamic;

pub use message::adapters;

/// 可选的类型指纹（结构化 TypeId）；由 `type-id` feature 控制。
#[cfg(feature = "type-id")]
pub mod type_id;

pub use message::{
    AdapterDecode, DynamicBudget, ErrorAttachment, ErrorPath, PathSegment, TrDecode, TrDecodeCtx,
    TrEncode, TrEncodeCtx, TrEncodeExt, TrMessageError, TrMessageErrorKind,
};

/// 容器 allocator 相关的稳定路径（`no_std` + `alloc` 环境）。
///
/// derive 生成物需要引用 `Vec`/`Box`/`Rc`/`Arc` 以及 `VecDeque`/`LinkedList`/
/// `BinaryHeap`/`BTreeMap`/`BTreeSet` 来构造 owned 容器，但用户 crate 不一定声明了
/// `extern crate alloc`；通过本模块的 re-export，生成物可以统一写
/// `::abs_denco::allocator::Vec` 等路径。
///
/// 这些 re-export 来自 `alloc`，无条件可用；`HashMap`/`HashSet` 需要 std，
/// 生成物直接引用 `::std::collections::*`，不在本模块导出（见
/// `dev-notes/2026-12-05-p2-containers-and-allocator.md` §2.1 的 feature 结论）。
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
