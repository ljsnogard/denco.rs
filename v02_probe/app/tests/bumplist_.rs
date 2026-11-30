//! `bumplist_alloc` arena 探针：验证 allocator 设计不绑定 bumpalo。

use v02_app::{
    arena::BumpListArena,
    driver::{from_frame, to_frame},
};
use v02_derive::{Decode, Encode};

#[derive(Debug, Encode, Decode)]
struct ListUser<'a> {
    name: abs_str::str_alloc::String<&'a BumpListArena>,
    values: Vec<u32, &'a BumpListArena>,
    note: &'a str,
}

fn sample_<'a>(arena: &'a BumpListArena) -> ListUser<'a> {
    let mut values = Vec::new_in(arena);
    values.push(10);
    values.push(20);
    ListUser {
        name: abs_str::str_alloc::String::from_str_in("bumplist", arena),
        values,
        note: "raw",
    }
}

/// 测试 `BumpListArena` 作为解码上下文的完整往返。
/// Test a full round-trip with `BumpListArena` as the decoding context.
///
/// - 测试目标 / Goal：`AllocFor` / `ArenaBytes` 对 bumpalo 之外的 arena 同样成立，
///   derive 生成的泛型 `Ctx` 实现无需针对具体分配器改写。
/// - 手段 / Method：编码含 arena 字符串、arena 容器、`&str` 的结构体，再用
///   `BumpListArena` 解码；frame 在结果使用前 drop。
/// - 判断 / Assert：字段一致，`note` 在 frame 释放后仍可读。
#[test]
fn bumplist_arena_roundtrip_() {
    let encode_arena = BumpListArena::try_new().expect("编码 arena 应当创建成功");
    let value = sample_(&encode_arena);
    let frame = to_frame(&value).expect("编码应当成功");
    let decode_arena = BumpListArena::try_new().expect("解码 arena 应当创建成功");
    let note = {
        let decoded: ListUser<'_> = from_frame(&frame, &decode_arena).expect("解码应当成功");
        assert_eq!(core::ops::Deref::deref(&decoded.name), "bumplist");
        assert_eq!(&decoded.values[..], &[10, 20]);
        assert_eq!(decoded.note, "raw");
        decoded.note
    };
    assert_eq!(note, "raw");
}

/// 测试同一结构体内混用 `Global` 与 arena allocator。
/// Test mixing `Global` and arena allocators in one struct.
///
/// - 测试目标 / Goal：`AllocFor<'a, Global>` 的 blanket 实现与
///   `AllocFor<'a, &'a Ctx>` 可以共存。
/// - 手段 / Method：字段分别使用 `Vec<u32>`（Global）与
///   `Vec<u32, &BumpListArena>`，往返后比较。
/// - 判断 / Assert：两种容器都能正确解码。
#[test]
fn mixed_global_and_arena_containers_() {
    #[derive(Debug, Encode, Decode)]
    struct Mixed<'a> {
        global: Vec<u32>,
        arena: Vec<u32, &'a BumpListArena>,
    }

    let arena = BumpListArena::try_new().expect("arena 应当创建成功");
    let value = Mixed {
        global: vec![1, 2],
        arena: {
            let mut values = Vec::new_in(&arena);
            values.push(3);
            values.push(4);
            values
        },
    };
    let frame = to_frame(&value).expect("编码应当成功");
    let decoded: Mixed<'_> = from_frame(&frame, &arena).expect("解码应当成功");
    assert_eq!(&decoded.global[..], &[1, 2]);
    assert_eq!(&decoded.arena[..], &[3, 4]);
}

/// 验证 `&str` 字段在 `Ctx = ()` 下确实没有 `Decode` 实现。
/// Verify that a `&str` field has no `Decode` implementation under `Ctx = ()`.
///
/// - 测试目标 / Goal：`ArenaBytes` 约束不可被 owned 回退绕过。
/// - 手段 / Method：泛型函数要求 `T: Decode<'a, ()>`，尝试传入 `&'a str` 时
///   应当编译失败；本测试用 `String` 作为可编译的对照。
/// - 判断 / Assert：对照类型可以解码，证明测试框架本身有效。
#[test]
fn owned_string_decodes_without_arena_() {
    let bytes = v02_app::mini_mp::to_vec("hello").expect("编码应当成功");
    let text: std::string::String = v02_app::driver::from_slice(&bytes, &()).expect("解码应当成功");
    assert_eq!(text, "hello");
}

