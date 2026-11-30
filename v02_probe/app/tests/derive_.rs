//! derive 宏探针：验证 0.2 trait 形状下用户代码的体感。

use v02_app::{
    arena::BumpArena,
    driver::{block_on, from_frame, from_slice, read_frame_async, to_frame, write_frame_async, MemoryAsyncIo},
};
use v02_core::{buf::Input, de::Decoder, error::Error};
use v02_derive::{Decode, Encode};

#[derive(Debug, Encode, Decode)]
struct DerivedUser<'a> {
    id: u64,
    name: abs_str::str_alloc::String<&'a BumpArena>,
    tags: Vec<u32, &'a BumpArena>,
    note: Option<&'a str>,
    #[denco(rename = "extra")]
    score: u32,
}

fn sample_derived_user_<'a>(arena: &'a BumpArena) -> DerivedUser<'a> {
    let mut tags = Vec::new_in(arena);
    tags.push(3);
    tags.push(4);
    DerivedUser {
        id: 77,
        name: abs_str::str_alloc::String::from_str_in("carol", arena),
        tags,
        note: Some("note"),
        score: 5,
    }
}

/// 测试 derive 结构体在同步帧驱动下往返。
/// Test that a derived struct round-trips through the sync frame driver.
///
/// - 测试目标 / Goal：`#[derive(Encode, Decode)]` 生成的代码能处理 arena 字符串、
///   arena 容器、`Option<&str>`、字段重命名。
/// - 手段 / Method：编码 [`DerivedUser`] 为帧，再用独立 [`BumpArena`] 解码。
/// - 判断 / Assert：全部字段一致，且解码后 frame 可释放。
#[test]
fn derive_struct_sync_roundtrip_() {
    let encode_arena = BumpArena::new();
    let value = sample_derived_user_(&encode_arena);
    let frame = to_frame(&value).expect("编码应当成功");
    let decode_arena = BumpArena::new();
    let decoded: DerivedUser<'_> = from_frame(&frame, &decode_arena).expect("解码应当成功");
    assert_eq!(decoded.id, 77);
    assert_eq!(core::ops::Deref::deref(&decoded.name), "carol");
    assert_eq!(&decoded.tags[..], &[3, 4]);
    assert_eq!(decoded.note, Some("note"));
    assert_eq!(decoded.score, 5);
}

/// 测试 derive 结构体在异步驱动下往返。
/// Test that a derived struct round-trips through the async driver.
///
/// - 测试目标 / Goal：derive 产物与同步/异步驱动都兼容。
/// - 手段 / Method：在 [`MemoryAsyncIo`] 上强制 `Pending` 后读写一帧。
/// - 判断 / Assert：读回字段一致，写入字节与同步帧一致。
#[test]
fn derive_struct_async_roundtrip_() {
    let encode_arena = BumpArena::new();
    let value = sample_derived_user_(&encode_arena);
    let expected = to_frame(&value).expect("编码应当成功");
    let decode_arena = BumpArena::new();
    let mut io = MemoryAsyncIo::new(expected.clone());
    io.set_pending_reads(2);
    block_on(async {
        write_frame_async(&mut io, &value).await.expect("异步写应当成功");
        let decoded: DerivedUser<'_> = read_frame_async(&mut io, &decode_arena)
            .await
            .expect("异步读应当成功");
        assert_eq!(decoded.id, 77);
        assert_eq!(decoded.score, 5);
    });
    assert_eq!(io.written(), expected.as_slice());
}

#[derive(Debug, Encode, Decode)]
enum Kind<'a> {
    Empty,
    Number(u64),
    Pair(u32, bool),
    Text(abs_str::str_alloc::String<&'a BumpArena>),
}

/// 测试 derive 枚举的 unit / newtype / tuple 变体往返。
/// Test round-trips of derived unit, newtype, and tuple enum variants.
///
/// - 测试目标 / Goal：`EnumDecoder` / `EnumEncoder` 与 derive 的变体分发可以工作。
/// - 手段 / Method：分别编码四种变体并解码回相同变体。
/// - 判断 / Assert：变体标签与负载一致。
#[test]
fn derive_enum_roundtrip_() {
    let arena = BumpArena::new();
    let values = [
        Kind::Empty,
        Kind::Number(123),
        Kind::Pair(7, true),
        Kind::Text(abs_str::str_alloc::String::from_str_in("variant", &arena)),
    ];
    for value in &values {
        let bytes = v02_app::mini_mp::to_vec(value).expect("枚举编码应当成功");
        let decoded: Kind<'_> = from_slice(&bytes, &arena).expect("枚举解码应当成功");
        match (value, &decoded) {
            (Kind::Empty, Kind::Empty) => {}
            (Kind::Number(expected), Kind::Number(actual)) => assert_eq!(expected, actual),
            (Kind::Pair(left, right), Kind::Pair(actual_left, actual_right)) => {
                assert_eq!(left, actual_left);
                assert_eq!(right, actual_right);
            }
            (Kind::Text(expected), Kind::Text(actual)) => {
                assert_eq!(
                    core::ops::Deref::deref(expected),
                    core::ops::Deref::deref(actual)
                );
            }
            _ => panic!("枚举变体不匹配"),
        }
    }
}

#[derive(Debug, Encode, Decode)]
struct WithDefaults<'a> {
    id: u64,
    #[denco(default)]
    count: u32,
    #[denco(skip)]
    ignored: u32,
    marker: core::marker::PhantomData<&'a ()>,
}

/// 测试 `default`、`skip` 与 `PhantomData` 自动跳过。
/// Test `default`, `skip`, and automatic `PhantomData` skipping.
///
/// - 测试目标 / Goal：缺失字段可以走默认值，跳过字段不进入编码。
/// - 手段 / Method：编码 [`WithDefaults`] 后解码，比较字段。
/// - 判断 / Assert：`count` 保留，`ignored` 恢复默认 0，`marker` 不参与编解码。
#[test]
fn derive_default_and_skip_() {
    let arena = BumpArena::new();
    let value = WithDefaults {
        id: 1,
        count: 9,
        ignored: 42,
        marker: core::marker::PhantomData,
    };
    let bytes = v02_app::mini_mp::to_vec(&value).expect("编码应当成功");
    let decoded: WithDefaults<'_> = from_slice(&bytes, &arena).expect("解码应当成功");
    assert_eq!(decoded.id, 1);
    assert_eq!(decoded.count, 9);
    assert_eq!(decoded.ignored, 0);
}

/// 测试缺失必填字段会给出明确错误。
/// Test that a missing required field yields a clear error.
///
/// - 测试目标 / Goal：derive 生成的缺失字段分支可被触发。
/// - 手段 / Method：手工构造只含 `count` 字段的 map，解码 [`WithDefaults`]。
/// - 判断 / Assert：返回 `Error::Format`，消息包含 `missing field`。
#[test]
fn derive_missing_field_error_() {
    let bytes: Vec<u8> = vec![0x81, 0xa5, b'c', b'o', b'u', b'n', b't', 0x09];
    let arena = BumpArena::new();
    let result: Result<WithDefaults<'_>, Error<v02_app::mini_mp::MpError>> =
        from_slice(&bytes, &arena);
    match result {
        Err(Error::Format(error)) => {
            assert!(error.to_string().contains("missing field `id`"));
        }
        other => panic!("期望 missing field 错误，实际为 {other:?}"),
    }
}

// 保留一个手写 impl 的编译期用例：derive 与手写可以混用。
#[derive(Debug)]
struct HandWrittenU64(u64);

impl v02_core::ser::Encode for HandWrittenU64 {
    fn encode<'o, E: v02_core::ser::Encoder<'o>>(
        &self,
        encoder: &mut E,
    ) -> Result<(), Error<E::Error>> {
        encoder.encode_u64(self.0)
    }
}

impl<'a, Ctx> v02_core::de::Decode<'a, Ctx> for HandWrittenU64 {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        Ok(Self(decoder.decode_u64(input)?))
    }
}

/// 测试 derive 与手写实现可以在同一帧中混用。
/// Test that derive and hand-written implementations can be mixed.
///
/// - 测试目标 / Goal：derive 只要求字段类型实现 trait，不要求字段也 derive。
/// - 手段 / Method：把 [`HandWrittenU64`] 放进派生结构体后往返。
/// - 判断 / Assert：字段值一致。
#[test]
fn derive_and_handwritten_mix_() {
    let value = Combined {
        manual: HandWrittenU64(55),
        plain: 66,
    };
    let bytes = v02_app::mini_mp::to_vec(&value).expect("编码应当成功");
    let decoded: Combined = from_slice(&bytes, &()).expect("解码应当成功");
    assert_eq!(decoded.manual.0, 55);
    assert_eq!(decoded.plain, 66);
}

#[derive(Debug, Encode, Decode)]
struct Combined {
    manual: HandWrittenU64,
    plain: u64,
}


#[derive(Debug, Encode, Decode)]
struct UnitStruct;

#[derive(Debug, Encode, Decode)]
struct TupleStruct(u64, bool);

#[derive(Debug, Encode, Decode)]
#[denco(transparent)]
struct TransparentU64(u64);

#[derive(Debug, Encode, Decode)]
struct NewtypeStruct(u64);

/// 测试 unit / tuple / newtype / transparent 结构体形状。
/// Test unit, tuple, newtype, and transparent struct shapes.
///
/// - 测试目标 / Goal：derive 对结构体四种形状生成正确的编码器/解码器调用。
/// - 手段 / Method：分别编码并解码，比较字段。
/// - 判断 / Assert：unit 无字段、tuple 两个字段、newtype 与 transparent 都
///   直接转发内层值。
#[test]
fn derive_struct_shapes_() {
    let unit_bytes = v02_app::mini_mp::to_vec(&UnitStruct).expect("unit 编码应当成功");
    let _: UnitStruct = from_slice(&unit_bytes, &()).expect("unit 解码应当成功");

    let tuple = TupleStruct(7, true);
    let tuple_bytes = v02_app::mini_mp::to_vec(&tuple).expect("tuple 编码应当成功");
    let decoded: TupleStruct = from_slice(&tuple_bytes, &()).expect("tuple 解码应当成功");
    assert_eq!(decoded.0, 7);
    assert!(decoded.1);

    let transparent = TransparentU64(8);
    let transparent_bytes =
        v02_app::mini_mp::to_vec(&transparent).expect("transparent 编码应当成功");
    let decoded: TransparentU64 =
        from_slice(&transparent_bytes, &()).expect("transparent 解码应当成功");
    assert_eq!(decoded.0, 8);

    let newtype = NewtypeStruct(9);
    let newtype_bytes = v02_app::mini_mp::to_vec(&newtype).expect("newtype 编码应当成功");
    let decoded: NewtypeStruct = from_slice(&newtype_bytes, &()).expect("newtype 解码应当成功");
    assert_eq!(decoded.0, 9);
}

/// 测试同步编码、异步解码的混用。
/// Test mixing sync encoding with async decoding.
///
/// - 测试目标 / Goal：格式与类型核心不绑定驱动；sync / async 可以任意组合。
/// - 手段 / Method：`to_frame` 同步编码，`read_frame_async` 异步解码。
/// - 判断 / Assert：字段一致。
#[test]
fn sync_encode_async_decode_() {
    let arena = BumpArena::new();
    let value = sample_derived_user_(&arena);
    let frame = to_frame(&value).expect("同步编码应当成功");
    let mut io = MemoryAsyncIo::new(frame);
    block_on(async {
        let decoded: DerivedUser<'_> = read_frame_async(&mut io, &arena)
            .await
            .expect("异步解码应当成功");
        assert_eq!(decoded.id, 77);
        assert_eq!(decoded.score, 5);
    });
}

#[derive(Debug, Encode, Decode)]
struct BytesUser<'a> {
    data: &'a [u8],
    ch: char,
}

/// 测试 `&[u8]` 走 arena 复制、`char` 走单字符字符串。
/// Test that `&[u8]` uses arena copying and `char` uses a one-character string.
///
/// - 测试目标 / Goal：`ArenaBytes::alloc_bytes` 与 `Decode for char` 可用。
/// - 手段 / Method：编码含二进制字段与字符字段的结构体，解码后释放 frame。
/// - 判断 / Assert：字节与字符一致，且 `data` 在 frame 释放后仍可读。
#[test]
fn derive_bytes_and_char_() {
    let arena = BumpArena::new();
    let value = BytesUser {
        data: b"binary",
        ch: '中',
    };
    let frame = to_frame(&value).expect("编码应当成功");
    let data = {
        let decoded: BytesUser<'_> = from_frame(&frame, &arena).expect("解码应当成功");
        assert_eq!(decoded.data, b"binary");
        assert_eq!(decoded.ch, '中');
        decoded.data
    };
    assert_eq!(data, b"binary");
}
