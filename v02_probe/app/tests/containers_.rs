//! 标准容器、长值与同步 I/O 驱动探针。

#![feature(allocator_ext, btreemap_alloc)]

use std::collections::BTreeMap;

use v02_app::{
    arena::BumpArena,
    driver::{
        from_frame, from_slice, read_frame_sync, to_frame, write_frame_sync, JsonFormat,
    },
};
use v02_derive::{Decode, Encode};

#[derive(Debug, Encode, Decode)]
struct Maps<'a> {
    arena_map: BTreeMap<u32, u32, &'a BumpArena>,
    global_map: BTreeMap<u32, u32>,
}

/// 测试 `BTreeMap` 的 arena / Global 双形态。
/// Test `BTreeMap` in both arena and `Global` forms.
///
/// - 测试目标 / Goal：`AllocFor` 能同时服务 `BTreeMap<K, V, &'a Ctx>` 与
///   `BTreeMap<K, V, Global>`；`AllocatorClone` 约束由 `&Ctx` 满足。
/// - 手段 / Method：构造两种 map，MessagePack 帧往返。
/// - 判断 / Assert：所有键值一致。
#[test]
fn btreemap_arena_and_global_() {
    let encode_arena = BumpArena::new();
    let mut arena_map = BTreeMap::new_in(&encode_arena);
    arena_map.insert(1, 10);
    arena_map.insert(2, 20);
    let mut global_map = BTreeMap::new();
    global_map.insert(3, 30);
    let value = Maps {
        arena_map,
        global_map,
    };
    let frame = to_frame(&value).expect("编码应当成功");
    let decode_arena = BumpArena::new();
    let decoded: Maps<'_> = from_frame(&frame, &decode_arena).expect("解码应当成功");
    assert_eq!(decoded.arena_map.get(&1), Some(&10));
    assert_eq!(decoded.arena_map.get(&2), Some(&20));
    assert_eq!(decoded.global_map.get(&3), Some(&30));
}

/// 测试 `BTreeMap` 在 JSON 长度未知对象下解码。
/// Test `BTreeMap` decoding from length-less JSON objects.
///
/// - 测试目标 / Goal：映射的 `map_has_next` / 键分隔符与 `AllocFor` 协同。
/// - 手段 / Method：编码为 JSON 对象，再用带 arena 的 JSON 解码器读回。
/// - 判断 / Assert：键值一致。
#[test]
fn btreemap_json_() {
    let arena = BumpArena::new();
    let mut map = BTreeMap::new_in(&arena);
    map.insert(7, 70);
    let bytes = v02_app::driver::to_vec_with::<JsonFormat, _>(&map).expect("JSON 编码应当成功");
    let decoded: BTreeMap<u32, u32, &BumpArena> =
        v02_app::driver::from_slice_with::<JsonFormat, _, _>(&bytes, &arena)
            .expect("JSON 解码应当成功");
    assert_eq!(decoded.get(&7), Some(&70));
}

/// 测试大于初始输出缓冲的值会触发扩容重试。
/// Test that values larger than the initial output buffer trigger growth and
/// retry.
///
/// - 测试目标 / Goal：`OutputFull` 控制流可用；编码是纯函数，重试不会重复字节。
/// - 手段 / Method：编码 5000 字节字符串（初始缓冲仅 256 字节）。
/// - 判断 / Assert：帧长度与往返内容一致。
#[test]
fn large_value_grows_output_buffer_() {
    let value = "x".repeat(5000);
    let frame = to_frame(&value).expect("大值编码应当成功");
    let decoded: std::string::String = from_slice(&frame[4..], &()).expect("大值解码应当成功");
    assert_eq!(decoded, value);
}

/// 测试同步 `std::io::Read` / `Write` 驱动。
/// Test the sync `std::io::Read` / `Write` driver.
///
/// - 测试目标 / Goal：同一核心可以接同步字节流，不依赖 async 运行时。
/// - 手段 / Method：`Cursor` 作为读写端，`write_frame_sync` / `read_frame_sync`。
/// - 判断 / Assert：读回值一致。
#[test]
fn sync_io_driver_roundtrip_() {
    let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
    write_frame_sync(&mut cursor, &12345_u64).expect("同步写应当成功");
    cursor.set_position(0);
    let decoded: u64 = read_frame_sync(&mut cursor, &()).expect("同步读应当成功");
    assert_eq!(decoded, 12345);
}


#[derive(Debug, Encode, Decode)]
struct Boxed<'a> {
    arena_box: Box<u64, &'a BumpArena>,
    global_box: Box<u64>,
    global_string: abs_str::str_alloc::String<std::alloc::Global>,
}

/// 测试 `Box<T, A>` 与 `abs_str::String<Global>` 的 allocator 形态。
/// Test the allocator forms of `Box<T, A>` and `abs_str::String<Global>`.
///
/// - 测试目标 / Goal：`Box<T, A>` 编码转发、解码 `Box::new_in`；Global 字符串
///   在没有 arena 依赖时可用。
/// - 手段 / Method：构造 arena Box、Global Box 与 Global 字符串，MP 往返。
/// - 判断 / Assert：内容一致。
#[test]
fn box_and_global_string_() {
    let encode_arena = BumpArena::new();
    let value = Boxed {
        arena_box: Box::new_in(5, &encode_arena),
        global_box: Box::new(6),
        global_string: abs_str::str_alloc::String::from_str_in("global", std::alloc::Global),
    };
    let frame = to_frame(&value).expect("编码应当成功");
    let decode_arena = BumpArena::new();
    let decoded: Boxed<'_> = from_frame(&frame, &decode_arena).expect("解码应当成功");
    assert_eq!(*decoded.arena_box, 5);
    assert_eq!(*decoded.global_box, 6);
    assert_eq!(core::ops::Deref::deref(&decoded.global_string), "global");
}

/// 测试 `NoArena` 作为显式无 arena 上下文。
/// Test `NoArena` as the explicit arena-less context.
///
/// - 测试目标 / Goal：`NoArena` 对 Global 容器可用，语义比 `()` 清晰。
/// - 手段 / Method：编码 `String` 后用 `NoArena` 解码。
/// - 判断 / Assert：owned 字符串可解码。
#[test]
fn no_arena_owned_fallback_() {
    let bytes = v02_app::mini_mp::to_vec("plain").expect("编码应当成功");
    let text: std::string::String =
        from_slice(&bytes, &v02_core::de::NoArena).expect("解码应当成功");
    assert_eq!(text, "plain");
}
