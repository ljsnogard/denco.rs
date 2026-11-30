//! denco 0.2 sans-io 核心 trait 探针。
//!
//! 本 crate 只用于设计验证，不进入正式 crate 依赖图。

#![allow(dead_code)]
#![feature(allocator_ext, btreemap_alloc)]

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod buf;
pub mod de;
pub mod error;
pub mod impls;
pub mod ser;

pub use buf::{Full, Input, Output};
pub use de::{AllocFor, ArenaBytes, Decode, Decoder, NoArena};
pub use error::{Error, FormatError};
pub use ser::{Encode, Encoder};
