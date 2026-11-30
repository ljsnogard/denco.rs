//! bumpalo arena 适配。

use core::{
    alloc::{AllocError, Allocator, Layout},
    fmt,
    ptr::NonNull,
};

use bumpalo::Bump;
use v02_core::de::{ArenaBytes, ArenaError};

/// 基于 bumpalo 的 arena。
///
/// 它直接持有 [`Bump`]，并为自身实现 [`Allocator`]，因此 `&'a BumpArena`
/// 可以作为标准容器的 allocator；`BumpArena` 本身是解码上下文 `Ctx`，
/// `&'a str` / `&'a [u8]` 通过 [`ArenaBytes`] 分配。
pub struct BumpArena {
    inner_: Bump,
}

impl BumpArena {
    /// 创建空 arena。
    pub fn new() -> Self {
        Self { inner_: Bump::new() }
    }

    /// 已向底层分配器申请的字节数（观测用）。
    pub fn allocated_bytes(&self) -> usize {
        self.inner_.allocated_bytes()
    }
}

impl fmt::Debug for BumpArena {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BumpArena")
    }
}

impl Default for BumpArena {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: 所有块由内部 `Bump` 持有，直到 `BumpArena` 析构；`deallocate`
// 是 no-op，符合 `Allocator` 允许延迟释放的约定；`shrink` 返回原块，其
// 长度不小于 `new_layout.size()`。
unsafe impl Allocator for BumpArena {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            let align = layout.align().max(1);
            // SAFETY: align 是 2 的幂且非零，因此该地址满足对齐要求。
            return Ok(NonNull::slice_from_raw_parts(
                unsafe { NonNull::new_unchecked(align as *mut u8) },
                0,
            ));
        }
        self.inner_
            .try_alloc_layout(layout)
            .map(|ptr| NonNull::slice_from_raw_parts(ptr, layout.size()))
            .map_err(|_| AllocError)
    }

    unsafe fn deallocate(&self, _ptr: NonNull<u8>, _layout: Layout) {}

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        _old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        Ok(NonNull::slice_from_raw_parts(ptr, new_layout.size()))
    }
}

impl ArenaBytes for BumpArena {
    fn alloc_bytes<'a>(&'a self, value: &[u8]) -> Result<&'a [u8], ArenaError> {
        Ok(self.inner_.alloc_slice_copy(value))
    }

    fn alloc_str<'a>(&'a self, value: &str) -> Result<&'a str, ArenaError> {
        Ok(self.inner_.alloc_str(value))
    }
}

/// 基于 `bumplist_alloc` 的 arena，验证新的 allocator 设计不绑定 bumpalo。
///
/// `BumpListAlloc` 本身实现了 `Allocator`；本包装同时实现 [`Allocator`] 与
/// [`ArenaBytes`]，以便 `&'a BumpListArena` 作为容器 allocator、`&'a str`
/// 走 arena 复制。
pub struct BumpListArena {
    inner_: bumplist_alloc::BumpListAlloc,
}

impl BumpListArena {
    /// 创建一个 4 KiB 页的 arena。
    ///
    /// # Errors
    ///
    /// 底层分配器初始化失败时返回错误。
    pub fn try_new() -> Result<Self, bumplist_alloc::BumpListAllocError> {
        Ok(Self {
            inner_: bumplist_alloc::BumpListAlloc::new(bumplist_alloc::PageSize::P4K)?,
        })
    }
}

impl fmt::Debug for BumpListArena {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BumpListArena")
    }
}

// SAFETY: 所有块由内部 `BumpListAlloc` 持有；`deallocate` / `shrink` 直接
// 转发给它，保持其安全契约。
unsafe impl Allocator for BumpListArena {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        <bumplist_alloc::BumpListAlloc as Allocator>::allocate(&self.inner_, layout)
            .map_err(|_| AllocError)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: 调用方保证 `ptr` 来自本分配器；本实现直接转发。
        unsafe {
            <bumplist_alloc::BumpListAlloc as Allocator>::deallocate(&self.inner_, ptr, layout);
        }
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: 调用方保证 `ptr` / `old_layout` 的合法性与 `new_layout`
        // 不大于旧布局；本实现直接转发。
        unsafe {
            <bumplist_alloc::BumpListAlloc as Allocator>::shrink(
                &self.inner_,
                ptr,
                old_layout,
                new_layout,
            )
        }
        .map_err(|_| AllocError)
    }
}

impl ArenaBytes for BumpListArena {
    fn alloc_bytes<'a>(&'a self, value: &[u8]) -> Result<&'a [u8], ArenaError> {
        let layout = Layout::for_value(value);
        let block = <Self as Allocator>::allocate(self, layout).map_err(|_| ArenaError)?;
        let ptr = block.as_ptr().cast::<u8>();
        // SAFETY: `allocate` 返回按 `layout` 对齐、长度不小于 `value.len()`
        // 的未初始化块；这里写入一次，之后不再释放，直到 arena 析构。
        unsafe {
            core::ptr::copy_nonoverlapping(value.as_ptr(), ptr, value.len());
            Ok(core::slice::from_raw_parts(ptr, value.len()))
        }
    }

    fn alloc_str<'a>(&'a self, value: &str) -> Result<&'a str, ArenaError> {
        let bytes = self.alloc_bytes(value.as_bytes())?;
        core::str::from_utf8(bytes).map_err(|_| ArenaError)
    }
}
