//! 内置叶子类型的 MessagePack `TrEncode` / `TrDecode` wire 字节与往返集成测试。
//!
//! 验证 `abs_denco::message` 为内置叶子提供的 `TrEncode` / `TrDecode` impl
//! 通过 `MpEncoder` / `MpDecoder` 产出的字节与 MessagePack 规范及 derive 字段完全一致，
//! 覆盖全部 17 种 `TokenKind`（含 1 字节流式窗口与自定义 allocator）。

use std::{alloc::Global, string::String as StdString, vec, vec::Vec};

use abs_denco::{
    TrDecode, TrEncode,
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{DecodeCtx, TrDecodeCtx},
};
use abs_str::String as AbsString;
use denco_macro::{Decode, Encode};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

/// 用 1 字节窗口把任意 `T: TrEncode` 编码为 MessagePack 字节。
fn encode_mp_leaf_<T: TrEncode>(value: &T) -> Vec<u8> {
    let config = MpFormatConfig::array_compat();
    let generator = value.encoder_with_ctx(config.message);
    let mut encoder = MpEncoder::new(generator, config);
    let mut machine = <MpEncoder<'_, _> as TrEncoder<T>>::machine(&mut encoder);
    let mut out = Vec::new();
    let mut window = [0u8; 1usize];
    loop {
        match machine.feed(&mut window).expect("MP 叶子编码应当成功") {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&window[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&window[..written]);
                return out;
            }
        }
    }
}

/// 用 1 字节窗口从 MessagePack 字节解码任意 `T: TrDecode`。
fn decode_mp_leaf_<T, C>(wire: &[u8], ctx: C) -> T
where
    T: TrDecode,
    C: TrDecodeCtx<Alloc = T::Alloc>,
{
    let config = MpFormatConfig::array_compat();
    let parser = T::decoder_with_ctx(ctx);
    let mut decoder = MpDecoder::new(parser, config);
    let mut offset = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            let end = (offset + 1usize).min(wire.len());
            let chunk = &wire[offset..end];
            match machine.feed(chunk).expect("MP 叶子解码应当成功") {
                DecodeMachineStatus::Progress { read, .. } => {
                    assert!(read > 0 || offset < wire.len(), "流式解码应当推进");
                    offset += read;
                }
                DecodeMachineStatus::Success { read, sum } => {
                    offset += read;
                    assert_eq!(sum, wire.len(), "应当恰好消费全部输入字节");
                    break;
                }
            }
        }
    }
    assert_eq!(offset, wire.len(), "偏移应当到达输入末尾");
    match decoder.try_into_output() {
        Ok(value) => value,
        Err(_) => panic!("完成后 try_into_output 应当返回 Ok"),
    }
}

/// 构造 `Global` allocator 的默认解码上下文。
fn global_ctx_() -> DecodeCtx<Global, abs_denco::message::ValueProvider<Global>> {
    DecodeCtx::value(MpFormatConfig::array_compat().message, Global)
}

/// 验证 15 种原始标量通过 `TrEncode` / `TrDecode` 的 MP wire 字节与往返。
/// Verify MP wire bytes and round-trip for all 15 primitive scalars via `TrEncode` / `TrDecode`.
///
/// - 目标 / Goal：`u8..=u128`、`i8..=i128`、`f32`/`f64`、`bool`、`char`、`()` 的
///   `TrEncode` 输出与 MessagePack 规范一致，且 1 字节窗口下 `TrDecode` 无损还原。
///   / `TrEncode` outputs canonical MessagePack bytes for all 15 primitive scalars
///   and `TrDecode` round-trips them under a 1-byte streaming window.
/// - 手段 / Method：逐个编码为 MP 字节并断言关键字节序列，再经 `TrDecode` 解回比较。
///   / Encode each scalar, assert canonical MP wire bytes, and decode back via `TrDecode`.
/// - 判定 / Criteria：编码字节与预期完全一致，解码产物与原值相等。
///   / Wire bytes match expectations and decoded outputs equal the original values.
#[test]
fn mp_primitive_scalar_leaves_wire_and_roundtrip_() {
    let w_u8 = encode_mp_leaf_(&0xcc_u8);
    assert_eq!(w_u8, &[0xcc, 0xcc]);
    assert_eq!(decode_mp_leaf_::<u8, _>(&w_u8, global_ctx_()), 0xcc_u8);

    let w_u16 = encode_mp_leaf_(&0x1234_u16);
    assert_eq!(w_u16, &[0xcd, 0x12, 0x34]);
    assert_eq!(decode_mp_leaf_::<u16, _>(&w_u16, global_ctx_()), 0x1234_u16);

    let w_u32 = encode_mp_leaf_(&0x1234_5678_u32);
    assert_eq!(w_u32, &[0xce, 0x12, 0x34, 0x56, 0x78]);
    assert_eq!(
        decode_mp_leaf_::<u32, _>(&w_u32, global_ctx_()),
        0x1234_5678_u32
    );

    let w_u64 = encode_mp_leaf_(&0x0102_0304_0506_0708_u64);
    assert_eq!(w_u64, &[0xcf, 1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(
        decode_mp_leaf_::<u64, _>(&w_u64, global_ctx_()),
        0x0102_0304_0506_0708_u64
    );

    let v_u128 = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10_u128;
    let w_u128 = encode_mp_leaf_(&v_u128);
    assert_eq!(
        w_u128,
        &[
            0xc4, 0x10, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c,
            0x0d, 0x0e, 0x0f, 0x10,
        ]
    );
    assert_eq!(decode_mp_leaf_::<u128, _>(&w_u128, global_ctx_()), v_u128);

    let w_i8 = encode_mp_leaf_(&-40_i8);
    assert_eq!(w_i8, &[0xd0, 0xd8]);
    assert_eq!(decode_mp_leaf_::<i8, _>(&w_i8, global_ctx_()), -40_i8);

    let w_i16 = encode_mp_leaf_(&-300_i16);
    assert_eq!(w_i16, &[0xd1, 0xfe, 0xd4]);
    assert_eq!(decode_mp_leaf_::<i16, _>(&w_i16, global_ctx_()), -300_i16);

    let w_i32 = encode_mp_leaf_(&-70_000_i32);
    assert_eq!(w_i32, &[0xd2, 0xff, 0xfe, 0xee, 0x90]);
    assert_eq!(
        decode_mp_leaf_::<i32, _>(&w_i32, global_ctx_()),
        -70_000_i32
    );

    let v_i64 = -5_000_000_000_i64;
    let w_i64 = encode_mp_leaf_(&v_i64);
    let mut expected_i64 = vec![0xd3];
    expected_i64.extend_from_slice(&v_i64.to_be_bytes());
    assert_eq!(w_i64, expected_i64);
    assert_eq!(decode_mp_leaf_::<i64, _>(&w_i64, global_ctx_()), v_i64);

    let v_i128 = -1_i128;
    let w_i128 = encode_mp_leaf_(&v_i128);
    let mut expected_i128 = vec![0xc4, 0x10];
    expected_i128.extend_from_slice(&v_i128.to_be_bytes());
    assert_eq!(w_i128, expected_i128);
    assert_eq!(decode_mp_leaf_::<i128, _>(&w_i128, global_ctx_()), v_i128);

    let w_f32 = encode_mp_leaf_(&1.5_f32);
    assert_eq!(w_f32, &[0xca, 0x3f, 0xc0, 0x00, 0x00]);
    assert_eq!(
        decode_mp_leaf_::<f32, _>(&w_f32, global_ctx_()).to_bits(),
        1.5_f32.to_bits()
    );

    let w_f64 = encode_mp_leaf_(&-2.25_f64);
    let mut expected_f64 = vec![0xcb];
    expected_f64.extend_from_slice(&(-2.25_f64).to_be_bytes());
    assert_eq!(w_f64, expected_f64);
    assert_eq!(
        decode_mp_leaf_::<f64, _>(&w_f64, global_ctx_()).to_bits(),
        (-2.25_f64).to_bits()
    );

    let w_true = encode_mp_leaf_(&true);
    let w_false = encode_mp_leaf_(&false);
    assert_eq!(w_true, &[0xc3]);
    assert_eq!(w_false, &[0xc2]);
    assert!(decode_mp_leaf_::<bool, _>(&w_true, global_ctx_()));
    assert!(!decode_mp_leaf_::<bool, _>(&w_false, global_ctx_()));

    let w_char = encode_mp_leaf_(&'中');
    assert_eq!(w_char, &[0xa3, 0xe4, 0xb8, 0xad]);
    assert_eq!(decode_mp_leaf_::<char, _>(&w_char, global_ctx_()), '中');

    let w_unit = encode_mp_leaf_(&());
    assert_eq!(w_unit, &[0xc0]);
    decode_mp_leaf_::<(), _>(&w_unit, global_ctx_());
}

/// 验证字符串与字节串叶子在 MP 下的 wire 字节、借用编码与 allocator 解码往返。
/// Verify MP wire bytes, borrowed encoding, and allocator-aware decoding for string and bytes leaves.
///
/// - 目标 / Goal：`&str` / `alloc::string::String` / `abs_str::String<A>` 产生完全相同的
///   MP str 字节；`&[u8]` / `Vec<u8, A>` 产生完全相同的 MP bin 字节；解码支持 `&Global`
///   等显式 allocator。
///   / `&str`, `alloc::string::String`, and `abs_str::String<A>` emit identical MP str bytes;
///   `&[u8]` and `Vec<u8, A>` emit identical MP bin bytes; decoding supports `&Global` allocator.
/// - 手段 / Method：分别用三种字符串类型编码 `"/x"`，用两种字节类型编码 `[0xde, 0xad]`，
///   再解码到 `StdString`、`AbsString<&Global>` 与 `Vec<u8, &Global>`。
///   / Encode `"/x"` via all three string types and `[0xde, 0xad]` via both byte types, then
///   decode into `StdString`, `AbsString<&Global>`, and `Vec<u8, &Global>`.
/// - 判定 / Criteria：wire 字节逐字节相等，解码结果与原值一致。
///   / Wire bytes match byte-for-byte and decoded values equal originals.
#[test]
fn mp_string_and_bytes_leaves_wire_and_roundtrip_() {
    let s_ref: &str = "/x";
    let s_std = StdString::from("/x");
    let s_abs = AbsString::from_str_in("/x", &Global);

    let w_ref = encode_mp_leaf_(&s_ref);
    let w_std = encode_mp_leaf_(&s_std);
    let w_abs = encode_mp_leaf_(&s_abs);
    assert_eq!(w_ref, &[0xa2, b'/', b'x']);
    assert_eq!(w_std, w_ref);
    assert_eq!(w_abs, w_ref);

    assert_eq!(decode_mp_leaf_::<StdString, _>(&w_ref, global_ctx_()), "/x");
    let ref_ctx = DecodeCtx::value(MpFormatConfig::array_compat().message, &Global);
    let decoded_abs = decode_mp_leaf_::<AbsString<&Global>, _>(&w_ref, ref_ctx);
    assert_eq!(decoded_abs.as_str(), "/x");

    let b_ref: &[u8] = &[0xde, 0xad];
    let b_vec: Vec<u8, Global> = vec![0xde, 0xad];
    let w_b_ref = encode_mp_leaf_(&b_ref);
    let w_b_vec = encode_mp_leaf_(&b_vec);
    assert_eq!(w_b_ref, &[0xc4, 0x02, 0xde, 0xad]);
    assert_eq!(w_b_vec, w_b_ref);

    let ref_ctx = DecodeCtx::value(MpFormatConfig::array_compat().message, &Global);
    let decoded_bytes = decode_mp_leaf_::<Vec<u8, &Global>, _>(&w_b_ref, ref_ctx);
    assert_eq!(decoded_bytes.as_slice(), &[0xde, 0xad]);
}

/// 验证内置叶子 `TrEncode` 输出与 `#[derive(Encode)]` 字段完全一致。
/// Verify built-in leaf `TrEncode` bytes match `#[derive(Encode)]` struct fields.
///
/// - 目标 / Goal：在 MP `array_compat` 布局下，`[a, b, c]` 的字段字节等于三个叶子各自
///   `TrEncode` 字节的拼接（加上 `fixarray(3)` 头 `0x93`）。
///   / Under MP `array_compat`, the encoded struct bytes equal `0x93` followed by the
///   concatenation of the three built-in leaf encodings.
/// - 手段 / Method：派生含 `u8` / `u16` / `AbsString<Global>` 的 struct，与逐个调用内置
///   叶子 `TrEncode` 拼出的字节逐字节比较。
///   / Derive a struct with `u8`, `u16`, and `AbsString<Global>` fields and compare its bytes
///   against `0x93` plus each leaf's `TrEncode` bytes.
/// - 判定 / Criteria：两条路径的 wire 字节完全一致，且 derive `Decode` 能正确解回。
///   / Both byte streams are identical and derived `Decode` decodes back to the original struct.
#[test]
fn mp_leaf_matches_derive_field_wire_() {
    #[derive(Debug, PartialEq, Encode, Decode)]
    struct Sample {
        method: u8,
        status: u16,
        loc: abs_str::String<Global>,
    }

    let sample = Sample {
        method: 0x40,
        status: 200,
        loc: abs_str::String::from_str_in("/api", Global),
    };
    let derived_wire = encode_mp_leaf_(&sample);

    let mut manual_wire = vec![0x93u8];
    manual_wire.extend_from_slice(&encode_mp_leaf_(&sample.method));
    manual_wire.extend_from_slice(&encode_mp_leaf_(&sample.status));
    manual_wire.extend_from_slice(&encode_mp_leaf_(&sample.loc));

    assert_eq!(derived_wire, manual_wire);
    let decoded = decode_mp_leaf_::<Sample, _>(&manual_wire, global_ctx_());
    assert_eq!(decoded, sample);
}
