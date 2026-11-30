//! JSON 探针：验证长度未知容器的 sans-io 状态机与通用驱动。

use v02_app::{
    arena::BumpArena,
    driver::{
        block_on, from_slice_with, read_frame_async_with, to_frame_with, to_vec_with,
        write_frame_async_with, JsonFormat, MemoryAsyncIo,
    },
};
use v02_core::error::Error;
use v02_derive::{Decode, Encode};

#[derive(Debug, Encode, Decode)]
struct JsonUser<'a> {
    id: u64,
    name: abs_str::str_alloc::String<&'a BumpArena>,
    tags: Vec<u32, &'a BumpArena>,
    scores: Vec<u32>,
    note: Option<&'a str>,
}

fn sample_<'a>(arena: &'a BumpArena) -> JsonUser<'a> {
    let mut tags = Vec::new_in(arena);
    tags.push(1);
    tags.push(2);
    JsonUser {
        id: 10,
        name: abs_str::str_alloc::String::from_str_in("json", arena),
        tags,
        scores: vec![3, 4, 5],
        note: None,
    }
}

/// 测试 JSON 无长度前缀的数组/对象往返。
/// Test JSON array/object round-trips without length prefixes.
///
/// - 测试目标 / Goal：`SeqDecoder` 在 `remaining = None` 时通过
///   `seq_has_next` 驱动逗号状态机；JSON 解码器维护容器栈。
/// - 手段 / Method：编码 [`JsonUser`] 为 JSON，再用独立 arena 解码。
/// - 判断 / Assert：所有字段一致，`Option` 的 null 正确解码。
#[test]
fn json_struct_roundtrip_() {
    let encode_arena = BumpArena::new();
    let value = sample_(&encode_arena);
    let bytes = to_vec_with::<JsonFormat, _>(&value).expect("JSON 编码应当成功");
    let text = std::str::from_utf8(&bytes).expect("JSON 应当是 UTF-8");
    assert!(text.starts_with('{'), "结构体应编码为 JSON 对象");
    let decode_arena = BumpArena::new();
    let decoded: JsonUser<'_> =
        from_slice_with::<JsonFormat, JsonUser<'_>, BumpArena>(&bytes, &decode_arena)
            .expect("JSON 解码应当成功");
    assert_eq!(decoded.id, 10);
    assert_eq!(core::ops::Deref::deref(&decoded.name), "json");
    assert_eq!(&decoded.tags[..], &[1, 2]);
    assert_eq!(&decoded.scores[..], &[3, 4, 5]);
    assert_eq!(decoded.note, None);
}

/// 测试 JSON 嵌套未知字段被递归跳过。
/// Test that nested unknown JSON fields are recursively skipped.
///
/// - 测试目标 / Goal：`skip_value` 能处理对象/数组嵌套，不破坏容器栈。
/// - 手段 / Method：在 JSON 对象中插入 `{"extra":{"nested":[1,2,3]}}`。
/// - 判断 / Assert：已知字段正确，解码器最终栈为空（后续值仍可解码）。
#[test]
fn json_unknown_nested_field_skipped_() {
    let text = br#"{
        "extra": {"nested": [1, 2, 3]},
        "id": 11,
        "name": "x",
        "tags": [],
        "scores": [],
        "note": null
    }"#;
    let arena = BumpArena::new();
    let decoded: JsonUser<'_> =
        from_slice_with::<JsonFormat, JsonUser<'_>, BumpArena>(text, &arena)
            .expect("JSON 解码应当成功");
    assert_eq!(decoded.id, 11);
    assert_eq!(core::ops::Deref::deref(&decoded.name), "x");
}

#[derive(Debug, Encode, Decode)]
enum JsonKind {
    Unit,
    Number(u64),
    Pair(u32, bool),
}

/// 测试 JSON 枚举标签数组往返。
/// Test JSON enum tagged-array round-trips.
///
/// - 测试目标 / Goal：unit/newtype/tuple 变体在长度未知的 JSON 数组下可解码。
/// - 手段 / Method：编码三种变体后再解码。
/// - 判断 / Assert：变体与负载一致。
#[test]
fn json_enum_roundtrip_() {
    let values = [JsonKind::Unit, JsonKind::Number(9), JsonKind::Pair(1, true)];
    for value in &values {
        let bytes = to_vec_with::<JsonFormat, _>(value).expect("JSON 枚举编码应当成功");
        let decoded: JsonKind = from_slice_with::<JsonFormat, JsonKind, ()>(&bytes, &())
            .expect("JSON 枚举解码应当成功");
        match (value, &decoded) {
            (JsonKind::Unit, JsonKind::Unit) => {}
            (JsonKind::Number(expected), JsonKind::Number(actual)) => assert_eq!(expected, actual),
            (JsonKind::Pair(left, right), JsonKind::Pair(actual_left, actual_right)) => {
                assert_eq!(left, actual_left);
                assert_eq!(right, actual_right);
            }
            _ => panic!("JSON 枚举变体不匹配"),
        }
    }
}

/// 测试 JSON 帧在异步驱动下往返，并跨越 `Pending`。
/// Test JSON frame round-trips under the async driver and across `Pending`.
///
/// - 测试目标 / Goal：同一套格式/类型核心可以挂到异步驱动上。
/// - 手段 / Method：用 `JsonFormat` 的泛型驱动读写帧，强制多次 `Pending`。
/// - 判断 / Assert：字段一致，写入字节与同步帧一致。
#[test]
fn json_async_frame_roundtrip_() {
    let encode_arena = BumpArena::new();
    let value = sample_(&encode_arena);
    let expected = to_frame_with::<JsonFormat, _>(&value).expect("JSON 帧编码应当成功");
    let decode_arena = BumpArena::new();
    let mut io = MemoryAsyncIo::new(expected.clone());
    io.set_pending_reads(2);
    block_on(async {
        write_frame_async_with::<JsonFormat, _, _>(&mut io, &value)
            .await
            .expect("异步 JSON 写应当成功");
        let decoded: JsonUser<'_> = read_frame_async_with::<JsonFormat, _, _, _>(&mut io, &decode_arena)
            .await
            .expect("异步 JSON 读应当成功");
        assert_eq!(decoded.id, 10);
        assert_eq!(core::ops::Deref::deref(&decoded.name), "json");
    });
    assert_eq!(io.written(), expected.as_slice());
}

/// 测试 JSON 类型不匹配返回格式错误。
/// Test that a JSON type mismatch is reported as a format error.
///
/// - 测试目标 / Goal：错误分层在文本格式下同样成立。
/// - 手段 / Method：把 JSON 字符串 `"1"` 解码为 `u64`。
/// - 判断 / Assert：返回 `Error::Format`。
#[test]
fn json_type_mismatch_() {
    let result: Result<u64, Error<v02_app::mini_json::JsonError>> =
        from_slice_with::<JsonFormat, u64, ()>(b"\"1\"", &());
    assert!(matches!(result, Err(Error::Format(_))));
}
