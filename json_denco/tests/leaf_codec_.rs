//! 内置叶子类型的 JSON `TrEncode` / `TrDecode` wire 字节与往返集成测试。
//!
//! 验证 `abs_denco::message` 为内置叶子提供的 `TrEncode` / `TrDecode` impl
//! 通过 `JsonEncoder` / `JsonDecoder` 产出的字节与 JSON 规范及 derive 字段完全一致，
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
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};

/// 用 1 字节窗口把任意 `T: TrEncode` 编码为 JSON 字节。
fn encode_json_leaf_<T: TrEncode>(value: &T) -> Vec<u8> {
    let config = JsonFormatConfig::compact_default();
    let generator = value.encoder_with_ctx(config.message);
    let mut encoder = JsonEncoder::new(generator, config);
    let mut machine = <JsonEncoder<'_, _> as TrEncoder<T>>::machine(&mut encoder);
    let mut out = Vec::new();
    let mut window = [0u8; 1usize];
    loop {
        match machine.feed(&mut window).expect("JSON 叶子编码应当成功") {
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

/// 用 1 字节窗口从 JSON 字节解码任意 `T: TrDecode`（末尾补空白作为顶层数字分隔边界）。
fn decode_json_leaf_<T, C>(wire: &[u8], ctx: C) -> T
where
    T: TrDecode,
    C: TrDecodeCtx<Alloc = T::Alloc>,
{
    let config = JsonFormatConfig::compact_default();
    let parser = T::decoder_with_ctx(ctx);
    let mut decoder = JsonDecoder::new(parser, config);
    // 顶层 JSON 数字需要分隔符（空白或闭合符）才能判定数字结束，与 `scalar_json_.rs` 一致。
    let mut bounded = Vec::with_capacity(wire.len() + 1usize);
    bounded.extend_from_slice(wire);
    bounded.push(b' ');
    let mut offset = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            let end = (offset + 1usize).min(bounded.len());
            let chunk = &bounded[offset..end];
            match machine.feed(chunk).expect("JSON 叶子解码应当成功") {
                DecodeMachineStatus::Progress { read, .. } => {
                    assert!(read > 0, "流式解码应当推进");
                    offset += read;
                }
                DecodeMachineStatus::Success { read, sum } => {
                    offset += read;
                    assert_eq!(sum, wire.len(), "应当恰好消费全部有效输入字节");
                    break;
                }
            }
        }
    }
    assert_eq!(offset, wire.len(), "偏移应当恰好停在值末尾");
    match decoder.try_into_output() {
        Ok(value) => value,
        Err(_) => panic!("完成后 try_into_output 应当返回 Ok"),
    }
}

/// 构造 `Global` allocator 的默认解码上下文。
fn global_ctx_() -> DecodeCtx<Global, abs_denco::message::ValueProvider<Global>> {
    DecodeCtx::value(JsonFormatConfig::compact_default().message, Global)
}

/// 验证 15 种原始标量通过 `TrEncode` / `TrDecode` 的 JSON wire 文本与往返。
/// Verify JSON wire text and round-trip for all 15 primitive scalars via `TrEncode` / `TrDecode`.
///
/// - 目标 / Goal：`u8..=u128`、`i8..=i128`、`f32`/`f64`、`bool`、`char`、`()` 的
///   `TrEncode` 输出与 JSON 规范一致，且 1 字节窗口下 `TrDecode` 无损还原。
///   / `TrEncode` outputs canonical JSON text for all 15 primitive scalars and
///   `TrDecode` round-trips them under a 1-byte streaming window.
/// - 手段 / Method：逐个编码为 JSON 字节并断言文本内容，再经 `TrDecode` 解回比较。
///   / Encode each scalar, assert JSON bytes, and decode back via `TrDecode`.
/// - 判定 / Criteria：编码文本与预期完全一致，解码产物与原值相等。
///   / JSON wire bytes match expectations and decoded values equal originals.
#[test]
fn json_primitive_scalar_leaves_wire_and_roundtrip_() {
    let w_u8 = encode_json_leaf_(&200_u8);
    assert_eq!(w_u8, b"200");
    assert_eq!(decode_json_leaf_::<u8, _>(&w_u8, global_ctx_()), 200_u8);

    let w_u16 = encode_json_leaf_(&65_535_u16);
    assert_eq!(w_u16, b"65535");
    assert_eq!(
        decode_json_leaf_::<u16, _>(&w_u16, global_ctx_()),
        65_535_u16
    );

    let w_u32 = encode_json_leaf_(&70_000_u32);
    assert_eq!(w_u32, b"70000");
    assert_eq!(
        decode_json_leaf_::<u32, _>(&w_u32, global_ctx_()),
        70_000_u32
    );

    let w_u64 = encode_json_leaf_(&123_456_789_012_u64);
    assert_eq!(w_u64, b"123456789012");
    assert_eq!(
        decode_json_leaf_::<u64, _>(&w_u64, global_ctx_()),
        123_456_789_012_u64
    );

    let w_u128 = encode_json_leaf_(&u128::MAX);
    assert_eq!(w_u128, b"340282366920938463463374607431768211455");
    assert_eq!(
        decode_json_leaf_::<u128, _>(&w_u128, global_ctx_()),
        u128::MAX
    );

    let w_i8 = encode_json_leaf_(&-40_i8);
    assert_eq!(w_i8, b"-40");
    assert_eq!(decode_json_leaf_::<i8, _>(&w_i8, global_ctx_()), -40_i8);

    let w_i16 = encode_json_leaf_(&-300_i16);
    assert_eq!(w_i16, b"-300");
    assert_eq!(decode_json_leaf_::<i16, _>(&w_i16, global_ctx_()), -300_i16);

    let w_i32 = encode_json_leaf_(&-70_000_i32);
    assert_eq!(w_i32, b"-70000");
    assert_eq!(
        decode_json_leaf_::<i32, _>(&w_i32, global_ctx_()),
        -70_000_i32
    );

    let w_i64 = encode_json_leaf_(&-5_000_000_000_i64);
    assert_eq!(w_i64, b"-5000000000");
    assert_eq!(
        decode_json_leaf_::<i64, _>(&w_i64, global_ctx_()),
        -5_000_000_000_i64
    );

    let w_i128 = encode_json_leaf_(&i128::MIN);
    assert_eq!(w_i128, b"-170141183460469231731687303715884105728");
    assert_eq!(
        decode_json_leaf_::<i128, _>(&w_i128, global_ctx_()),
        i128::MIN
    );

    let w_f32 = encode_json_leaf_(&1.5_f32);
    assert_eq!(w_f32, b"1.5");
    assert_eq!(decode_json_leaf_::<f32, _>(&w_f32, global_ctx_()), 1.5_f32);

    let w_f64 = encode_json_leaf_(&-2.25_f64);
    assert_eq!(w_f64, b"-2.25");
    assert_eq!(
        decode_json_leaf_::<f64, _>(&w_f64, global_ctx_()),
        -2.25_f64
    );

    let w_true = encode_json_leaf_(&true);
    let w_false = encode_json_leaf_(&false);
    assert_eq!(w_true, b"true");
    assert_eq!(w_false, b"false");
    assert!(decode_json_leaf_::<bool, _>(&w_true, global_ctx_()));
    assert!(!decode_json_leaf_::<bool, _>(&w_false, global_ctx_()));

    let w_char = encode_json_leaf_(&'中');
    assert_eq!(w_char, "\"中\"".as_bytes());
    assert_eq!(decode_json_leaf_::<char, _>(&w_char, global_ctx_()), '中');

    let w_unit = encode_json_leaf_(&());
    assert_eq!(w_unit, b"null");
    decode_json_leaf_::<(), _>(&w_unit, global_ctx_());
}

/// 验证字符串与字节串叶子在 JSON 下的 wire 字节、借用编码与 allocator 解码往返。
/// Verify JSON wire bytes, borrowed encoding, and allocator-aware decoding for string and bytes leaves.
///
/// - 目标 / Goal：`&str` / `alloc::string::String` / `abs_str::String<A>` 产生完全相同的
///   JSON 字符串字节；`&[u8]` / `Vec<u8, A>` 产生完全相同的 JSON 数字数组字节；解码支持
///   `&Global` 等显式 allocator。
///   / `&str`, `alloc::string::String`, and `abs_str::String<A>` emit identical JSON strings;
///   `&[u8]` and `Vec<u8, A>` emit identical JSON byte arrays; decoding supports `&Global`.
/// - 手段 / Method：分别编码 `"/x"` 与 `[1, 255]`，断言 JSON 字节并解码还原。
///   / Encode `"/x"` and `[1, 255]`, assert JSON bytes, and decode back into owned/allocator types.
/// - 判定 / Criteria：wire 字节逐字节相等，解码结果与原值一致。
///   / Wire bytes match byte-for-byte and decoded values equal originals.
#[test]
fn json_string_and_bytes_leaves_wire_and_roundtrip_() {
    let s_ref: &str = "/x";
    let s_std = StdString::from("/x");
    let s_abs = AbsString::from_str_in("/x", &Global);

    let w_ref = encode_json_leaf_(&s_ref);
    let w_std = encode_json_leaf_(&s_std);
    let w_abs = encode_json_leaf_(&s_abs);
    assert_eq!(w_ref, b"\"/x\"");
    assert_eq!(w_std, w_ref);
    assert_eq!(w_abs, w_ref);

    assert_eq!(
        decode_json_leaf_::<StdString, _>(&w_ref, global_ctx_()),
        "/x"
    );
    let ref_ctx = DecodeCtx::value(JsonFormatConfig::compact_default().message, &Global);
    let decoded_abs = decode_json_leaf_::<AbsString<&Global>, _>(&w_ref, ref_ctx);
    assert_eq!(decoded_abs.as_str(), "/x");

    let b_ref: &[u8] = &[1u8, 255u8];
    let b_vec: Vec<u8, Global> = vec![1u8, 255u8];
    let w_b_ref = encode_json_leaf_(&b_ref);
    let w_b_vec = encode_json_leaf_(&b_vec);
    assert_eq!(w_b_ref, b"[1,255]");
    assert_eq!(w_b_vec, w_b_ref);

    let ref_ctx = DecodeCtx::value(JsonFormatConfig::compact_default().message, &Global);
    let decoded_bytes = decode_json_leaf_::<Vec<u8, &Global>, _>(&w_b_ref, ref_ctx);
    assert_eq!(decoded_bytes.as_slice(), &[1u8, 255u8]);
}

/// 验证内置叶子 `TrEncode` 输出与 `#[derive(Encode)]` 的 JSON 字段值完全一致。
/// Verify built-in leaf `TrEncode` output matches `#[derive(Encode)]` JSON field values.
///
/// - 目标 / Goal：在紧凑 JSON 下，`{"status":<u16>,"loc":<str>,"raw":<bytes>}` 中各字段值
///   的字节与内置叶子 `TrEncode` 的输出完全一致。
///   / Under compact JSON, each field's value bytes in a derived struct match the corresponding
///   built-in leaf `TrEncode` output.
/// - 手段 / Method：派生含 `u16` / `AbsString<Global>` / `Vec<u8, Global>` 的 struct，与手工
///   拼装内置叶子 `TrEncode` 输出的 JSON 逐字节比较，并用 derive `Decode` 解回。
///   / Compare derived struct JSON bytes against manually assembled leaf encodings and decode back.
/// - 判定 / Criteria：JSON 字节完全一致，解码产物与原结构体相等。
///   / JSON bytes are identical and decoded struct equals the original.
#[test]
fn json_leaf_matches_derive_field_wire_() {
    #[derive(Debug, PartialEq, Encode, Decode)]
    struct Sample {
        status: u16,
        loc: abs_str::String<Global>,
        raw: Vec<u8, Global>,
    }

    let sample = Sample {
        status: 200,
        loc: abs_str::String::from_str_in("/api", Global),
        raw: vec![0x01, 0x02],
    };
    let derived_wire = encode_json_leaf_(&sample);

    let mut manual_wire = Vec::new();
    manual_wire.extend_from_slice(b"{\"status\":");
    manual_wire.extend_from_slice(&encode_json_leaf_(&sample.status));
    manual_wire.extend_from_slice(b",\"loc\":");
    manual_wire.extend_from_slice(&encode_json_leaf_(&sample.loc));
    manual_wire.extend_from_slice(b",\"raw\":");
    manual_wire.extend_from_slice(&encode_json_leaf_(&sample.raw));
    manual_wire.push(b'}');

    assert_eq!(derived_wire, manual_wire);
    let decoded = decode_json_leaf_::<Sample, _>(&manual_wire, global_ctx_());
    assert_eq!(decoded, sample);
}
