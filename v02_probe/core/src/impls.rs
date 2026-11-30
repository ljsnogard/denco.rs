//! 预留的扩展实现模块。
//!
//! 当前探针把基础类型的 `Encode` / `Decode` 实现放在 [`crate::ser`] 与
//! [`crate::de`] 中；后续若增加 allocator map 容器，可集中到此模块。
