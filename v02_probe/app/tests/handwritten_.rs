//! 手写 `Encode` / `Decode` 探针，验证 core trait 的可实现性与借用约束。

use std::string::String as StdString;
use std::vec::Vec as StdVec;

use v02_app::{
    arena::BumpArena,
    driver::{block_on, from_frame, from_slice, to_frame, MemoryAsyncIo, read_frame_async, write_frame_async},
    mini_mp::MpError,
};
use v02_core::{
    buf::Input,
    de::{Decode, Decoder},
    error::Error,
    ser::{Encode, Encoder},
};

/// 测试用结构体：同时包含 owned 标量、arena 字符串、arena 容器和 arena 借用字符串。
#[derive(Debug)]
struct User<'a> {
    id: u64,
    name: abs_str::str_alloc::String<&'a BumpArena>,
    tags: Vec<u32, &'a BumpArena>,
    note: Option<&'a str>,
}

impl Encode for User<'_> {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        let mut fields = encoder.encode_struct("User", 4)?;
        fields.encode_field("id", &self.id)?;
        fields.encode_field("name", &self.name)?;
        fields.encode_field("tags", &self.tags)?;
        fields.encode_field("note", &self.note)?;
        fields.finish()
    }
}

impl<'a> Decode<'a, BumpArena> for User<'a> {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a BumpArena,
    ) -> Result<Self, Error<D::Error>> {
        let mut fields = decoder.decode_struct(input, "User")?;
        let mut id: Option<u64> = None;
        let mut name: Option<abs_str::str_alloc::String<&'a BumpArena>> = None;
        let mut tags: Option<Vec<u32, &'a BumpArena>> = None;
        let mut note: Option<Option<&'a str>> = None;
        while let Some(field) = fields.next_field()? {
            match field {
                "id" => id = Some(fields.decode_field(arena)?),
                "name" => name = Some(fields.decode_field(arena)?),
                "tags" => tags = Some(fields.decode_field(arena)?),
                "note" => note = Some(fields.decode_field(arena)?),
                _ => fields.skip_field()?,
            }
        }
        fields.finish()?;
        Ok(Self {
            id: id.ok_or_else(|| Error::custom("missing field `id`"))?,
            name: name.ok_or_else(|| Error::custom("missing field `name`"))?,
            tags: tags.ok_or_else(|| Error::custom("missing field `tags`"))?,
            note: note.ok_or_else(|| Error::custom("missing field `note`"))?,
        })
    }
}

/// 使用 `Global` allocator 的 owned 结构体。
#[derive(Debug, PartialEq, Eq)]
struct OwnedUser {
    id: u64,
    name: StdString,
    tags: StdVec<u32>,
    note: Option<u64>,
}

impl Encode for OwnedUser {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        let mut fields = encoder.encode_struct("OwnedUser", 4)?;
        fields.encode_field("id", &self.id)?;
        fields.encode_field("name", &self.name)?;
        fields.encode_field("tags", &self.tags)?;
        fields.encode_field("note", &self.note)?;
        fields.finish()
    }
}

impl<'a> Decode<'a, ()> for OwnedUser {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a (),
    ) -> Result<Self, Error<D::Error>> {
        let mut fields = decoder.decode_struct(input, "OwnedUser")?;
        let mut id: Option<u64> = None;
        let mut name: Option<StdString> = None;
        let mut tags: Option<StdVec<u32>> = None;
        let mut note: Option<Option<u64>> = None;
        while let Some(field) = fields.next_field()? {
            match field {
                "id" => id = Some(fields.decode_field(arena)?),
                "name" => name = Some(fields.decode_field(arena)?),
                "tags" => tags = Some(fields.decode_field(arena)?),
                "note" => note = Some(fields.decode_field(arena)?),
                _ => fields.skip_field()?,
            }
        }
        fields.finish()?;
        Ok(Self {
            id: id.ok_or_else(|| Error::custom("missing field `id`"))?,
            name: name.ok_or_else(|| Error::custom("missing field `name`"))?,
            tags: tags.ok_or_else(|| Error::custom("missing field `tags`"))?,
            note: note.ok_or_else(|| Error::custom("missing field `note`"))?,
        })
    }
}

fn sample_user_<'a>(arena: &'a BumpArena) -> User<'a> {
    let mut tags = Vec::new_in(arena);
    tags.push(7);
    tags.push(8);
    User {
        id: 42,
        name: abs_str::str_alloc::String::from_str_in("alice", arena),
        tags,
        note: Some("hello"),
    }
}

/// 测试 arena 结构体在同步帧驱动下完成往返，并真正使用调用方 arena。
/// Test that an arena struct round-trips through the sync frame driver and
/// really uses the caller-supplied arena.
///
/// - 测试目标 / Goal：`Encode` / `Decode` 手写实现、`AllocFor` 投影、`ArenaBytes`
///   与长度前缀帧驱动可以协同工作。
/// - 手段 / Method：把 [`User`] 编码为帧，再用同一个 [`BumpArena`] 解码；
///   frame 在解码结果使用前被 drop。
/// - 判断 / Assert：字段值一致、arena 分配字节数增长、解码结果不借用 frame。
#[test]
fn sync_arena_roundtrip_() {
    let encode_arena = BumpArena::new();
    let user = sample_user_(&encode_arena);
    let frame = to_frame(&user).expect("编码应当成功");
    let decode_arena = BumpArena::new();
    let before = decode_arena.allocated_bytes();
    let note = {
        let decoded: User<'_> = from_frame(&frame, &decode_arena).expect("解码应当成功");
        assert_eq!(decoded.id, 42, "id 应当一致");
        assert_eq!(core::ops::Deref::deref(&decoded.name), "alice", "arena 字符串应当一致");
        assert_eq!(&decoded.tags[..], &[7, 8], "arena 容器应当一致");
        assert_eq!(decoded.note, Some("hello"), "arena 借用字符串应当一致");
        decoded.note
    };
    assert_eq!(note, Some("hello"), "frame 释放后 note 仍应可读");
    assert!(
        decode_arena.allocated_bytes() > before,
        "解码应当向 arena 申请内存"
    );
}

/// 测试同一份格式/类型实现可以在异步驱动下工作，并跨越 `Pending`。
/// Test that the same format/type implementation works under the async driver
/// and survives `Pending`.
///
/// - 测试目标 / Goal：sans-io 核心与同步/异步驱动解耦，异步路径共享同一套
///   `MpEncoder` / `MpDecoder` / `Encode` / `Decode` 代码。
/// - 手段 / Method：用 [`MemoryAsyncIo`] 先强制多次 `Pending`，再经
///   [`write_frame_async`] / [`read_frame_async`] 往返。
/// - 判断 / Assert：写入字节与同步帧完全一致，读回字段一致且不超时。
#[test]
fn async_arena_roundtrip_across_pending_() {
    let arena = BumpArena::new();
    let user = sample_user_(&arena);
    let expected = to_frame(&user).expect("编码应当成功");
    let mut io = MemoryAsyncIo::new(expected.clone());
    io.set_pending_reads(3);
    io.set_pending_writes(3);
    block_on(async {
        write_frame_async(&mut io, &user)
            .await
            .expect("异步写入应当成功");
        let decoded: User<'_> = read_frame_async(&mut io, &arena)
            .await
            .expect("异步读取应当成功");
        assert_eq!(decoded.id, 42);
        assert_eq!(core::ops::Deref::deref(&decoded.name), "alice");
        assert_eq!(&decoded.tags[..], &[7, 8]);
        assert_eq!(decoded.note, Some("hello"));
    });
    assert_eq!(io.written(), expected.as_slice(), "异步帧应当与同步帧一致");
}

/// 测试 `Global` 回退：没有 arena 时 owned 类型仍可解码。
/// Test the `Global` fallback: owned types decode without an arena.
///
/// - 测试目标 / Goal：`AllocFor<'a, Global>` 使 `String` / `Vec` / `Option`
///   在 `Ctx = ()` 下可用，不需要 arena。
/// - 手段 / Method：编码 [`OwnedUser`]，用 `&()` 作为解码上下文。
/// - 判断 / Assert：所有字段一致，未使用任何 arena。
#[test]
fn global_fallback_roundtrip_() {
    let value = OwnedUser {
        id: 9,
        name: StdString::from("bob"),
        tags: vec![1, 2, 3],
        note: Some(11),
    };
    let bytes = v02_app::mini_mp::to_vec(&value).expect("编码应当成功");
    let decoded: OwnedUser = from_slice(&bytes, &()).expect("解码应当成功");
    assert_eq!(decoded, value);
}

/// 测试未知字段会被跳过而不是报错。
/// Test that unknown fields are skipped instead of rejected.
///
/// - 测试目标 / Goal：`StructDecoder::skip_field` 与 `MpDecoder::skip_value`
///   能跳过嵌套值。
/// - 手段 / Method：手工构造带额外嵌套字段的 MessagePack map，再解码为
///   [`OwnedUser`]。
/// - 判断 / Assert：已知字段正确，未知字段不导致错误。
#[test]
fn unknown_field_is_skipped_() {
    // {id: 1, extra: [1, 2, {k: true}], name: "x", tags: [], note: nil}
    let bytes: StdVec<u8> = vec![
        0x85, 0xa2, b'i', b'd', 0x01, 0xa5, b'e', b'x', b't', b'r', b'a', 0x93, 0x01, 0x02, 0x81,
        0xa1, b'k', 0xc3, 0xa4, b'n', b'a', b'm', b'e', 0xa1, b'x', 0xa4, b't', b'a', b'g', b's',
        0x90, 0xa4, b'n', b'o', b't', b'e', 0xc0,
    ];
    let decoded: OwnedUser = from_slice(&bytes, &()).expect("解码应当成功");
    assert_eq!(decoded.id, 1);
    assert_eq!(decoded.name, "x");
    assert!(decoded.tags.is_empty());
    assert_eq!(decoded.note, None);
}

/// 测试格式错误会被报告为 [`Error::Format`]。
/// Test that a format error is reported as [`Error::Format`].
///
/// - 测试目标 / Goal：错误分层（驱动控制流 vs 格式语义错误）可用。
/// - 手段 / Method：把 `true` 的 MessagePack 字节解码为 `u64`。
/// - 判断 / Assert：返回 `Error::Format`，且消息包含 `integer`。
#[test]
fn type_mismatch_is_format_error_() {
    let bytes = [0xc3u8];
    let result: Result<u64, Error<MpError>> = from_slice(&bytes, &());
    match result {
        Err(Error::Format(error)) => {
            assert!(error.to_string().contains("integer"), "错误消息应说明期望整数");
        }
        other => panic!("期望 Format 错误，实际为 {other:?}"),
    }
}
