//! JSON 动态层（`abs_denco/dynamic` feature）端到端测试。
//!
//! 本文件由 `[[test]] required-features = ["dynamic"]` 门控运行，覆盖：
//!
//! * `Value<A>` 的 JSON 往返：嵌套数组/对象、顺序、`null`、canonical 数字种类、
//!   1 字节窗口、重复 key 策略（`First`/`Last`/`Error`）与自定义 allocator；
//! * `Recording<A>` 的 JSON 往返：保留顺序与重复 key，并记录每个节点的
//!   `SourceSpan`（根/容器/标量/map key）；
//! * typed 子机从 `Recording` 重放（`replay_into`）：struct（含 `Option` 字段）、
//!   map、enum（unit / newtype）、seq、leaf，以及失败时错误附件保留记录节点的
//!   原始起始偏移；
//! * `JsonFormatConfig` 实现 `DecodeAny`。
//!
//! `NeedAny*` 与 `SourceSpan` 的协议级逐事件断言见 `tests/dynamic_protocol_.rs`。

use std::{
    alloc::{AllocError, Allocator, Global, Layout},
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    vec::Vec,
};

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    dynamic::{DecodeAny, Recording, RecordingNode, SourceSpan, Value, replay_into, string_in},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{
        DecodeAction, DecodeCtx, DuplicatePolicy, ElemKind, FieldKey, MessageConfig, OptionRepr,
        OrderPolicy, TagWidth, TokenEvent, TokenKind, TrDecode, TrEncodeExt, TrMessageDecoder,
        TrMessageEncoder, TrMessageError, UnknownPolicy, ValueRef,
    },
};
use denco_derive::{Decode, Encode};
use json_denco::{
    JsonDecodeKind, JsonEncodeError,
    message::{
        JsonDecoder, JsonEncoder, JsonFormatConfig, JsonMessageDecodeError, JsonMessageDecodeKind,
    },
};

/// JSON 忽略 key 宽度；测试统一用固定占位值。
const JSON_TAG_WIDTH: TagWidth = TagWidth::U16;

/// 紧凑 JSON 的默认配置（任意字段顺序、未知/重复报错、`Option` 缺省省略）。
fn compact_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// 指定重复 key 策略的配置（其余策略与紧凑默认一致）。
fn duplicate_config_(duplicate: DuplicatePolicy) -> JsonFormatConfig {
    JsonFormatConfig::new(MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate,
        option_repr: OptionRepr::Null,
    })
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 以固定大小窗口把包装后的 JSON 编码器驱动到完成。
fn drive_encode_<'v, G>(
    mut encoder: JsonEncoder<'v, G>,
    window: usize,
) -> Result<Vec<u8>, JsonEncodeError>
where
    G: TrMessageEncoder<'v>,
{
    assert!(window > 0usize, "窗口必须至少 1 字节");
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    let mut tx = vec![0u8; window];
    loop {
        match machine.feed(&mut tx) {
            Ok(EncodeMachineStatus::Progress { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
                return Ok(out);
            }
            Err(error) => return Err(error),
        }
    }
}

/// 以固定大小窗口把包装后的 JSON 解码器驱动到完成。
fn drive_decode_<P: TrMessageDecoder>(
    mut decoder: JsonDecoder<P>,
    input: &[u8],
    window: usize,
) -> Result<P::Output, JsonMessageDecodeError> {
    assert!(window > 0usize, "窗口必须至少 1 字节");
    let outcome: Result<(), JsonMessageDecodeError> = {
        let mut machine = decoder.machine();
        let mut offset = 0usize;
        loop {
            if offset >= input.len() {
                break Err(JsonMessageDecodeError::new(
                    JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
                    0usize,
                    offset,
                ));
            }
            let end = (offset + window).min(input.len());
            match machine.feed(&input[offset..end]) {
                Ok(DecodeMachineStatus::Progress { read, .. }) => {
                    assert!(read > 0usize, "输入未耗尽时必须推进");
                    assert!(read <= end - offset, "read 不应超过窗口");
                    offset += read;
                }
                Ok(DecodeMachineStatus::Success { .. }) => break Ok(()),
                Err(error) => {
                    let read = error.read();
                    assert!(read <= end - offset, "错误 read 不应超过窗口");
                    break Err(error);
                }
            }
        }
    };
    outcome?;
    decoder.try_into_output().map_err(|_| {
        JsonMessageDecodeError::new(
            JsonMessageDecodeKind::Token(JsonDecodeKind::UnexpectedEof),
            0usize,
            input.len(),
        )
    })
}

/// 编码 `Value<A>`（`A: Allocator`）。
fn encode_value_<A: Allocator>(
    value: &Value<A>,
    window: usize,
) -> Result<Vec<u8>, JsonEncodeError> {
    let config = compact_config_();
    let generator = value.encoder_with_ctx(config.message);
    drive_encode_(JsonEncoder::new(generator, config), window)
}

/// 编码 `Recording<A>`（`A: Allocator`）。
fn encode_recording_<A: Allocator>(
    recording: &Recording<A>,
    config: JsonFormatConfig,
    window: usize,
) -> Result<Vec<u8>, JsonEncodeError> {
    let generator = recording.encoder_with_ctx(config.message);
    drive_encode_(JsonEncoder::new(generator, config), window)
}

/// 用 `Global` 解码 `Value<Global>`。
fn decode_value_(
    input: &[u8],
    config: JsonFormatConfig,
    window: usize,
) -> Result<Value<Global>, JsonMessageDecodeError> {
    let ctx = DecodeCtx::value(config.message, Global);
    let parser = Value::<Global>::decoder_with_ctx(ctx);
    drive_decode_(JsonDecoder::new(parser, config), input, window)
}

/// 用指定 allocator 解码 `Value<A>`。
fn decode_value_with_alloc_<A: Allocator + Clone>(
    input: &[u8],
    config: JsonFormatConfig,
    alloc: A,
    window: usize,
) -> Result<Value<A>, JsonMessageDecodeError> {
    let ctx = DecodeCtx::value(config.message, alloc);
    let parser = Value::<A>::decoder_with_ctx(ctx);
    drive_decode_(JsonDecoder::new(parser, config), input, window)
}

/// 用 `Global` 解码 `Recording<Global>`（保留重复 key 与源位置）。
fn decode_recording_(
    input: &[u8],
    window: usize,
) -> Result<Recording<Global>, JsonMessageDecodeError> {
    let config = compact_config_();
    let ctx = DecodeCtx::value(config.message, Global);
    let parser = Recording::<Global>::decoder_with_ctx(ctx);
    drive_decode_(JsonDecoder::new(parser, config), input, window)
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：Value 的 JSON 往返
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证嵌套 `Value` 在 1 字节与整块窗口下的 JSON 往返与 canonical 数字种类。
/// Verify nested `Value` JSON round-trips and canonical number kinds under
/// 1-byte and full windows.
///
/// - 目标 / Goal：含嵌套序列/对象、顺序、`null`、`U64`/`I64`/`U128`/`I128`/`F64`、
///   字符串转义的 `Value` 编码为紧凑 JSON，并能无损解回相等 `Value`；1 字节窗口
///   与整块窗口输出/结果一致。
///   / A nested `Value` with sequences/objects, order, `null`, all canonical
///   integer kinds, `F64` and escaped strings encodes to compact JSON and
///   decodes back equal, identically for 1-byte and full windows.
/// - 手段 / Method：构造嵌套 `Value`，以多种窗口编码并断言精确 JSON 文本；再以
///   多种窗口解码并比较 `Value` 相等。
///   / Build the nested `Value`, encode under several windows asserting the
///   exact JSON text, then decode under several windows and compare values.
/// - 判定 / Criteria：编码字节等于预期 JSON；解出的 `Value` 与原值逐变体相等。
///   / Encoded bytes equal the expected JSON and decoded `Value` equals the
///   original variant-for-variant.
#[test]
fn value_json_roundtrip_one_byte_window_() {
    let value = Value::<Global>::Map(vec![
        (
            Value::String(string_in("array", Global)),
            Value::Seq(vec![
                Value::Null,
                Value::Bool(true),
                Value::U64(0u64),
                Value::I64(-7i64),
                Value::U128(u128::MAX),
                Value::I128(i128::MIN),
                Value::F64(-2.25f64),
            ]),
        ),
        (
            Value::String(string_in("nested", Global)),
            Value::Map(vec![(
                Value::String(string_in("k", Global)),
                Value::String(string_in("v\n\"", Global)),
            )]),
        ),
    ]);
    let expected_wire = r#"{"array":[null,true,0,-7,340282366920938463463374607431768211455,-170141183460469231731687303715884105728,-2.25],"nested":{"k":"v\n\""}}"#;

    let full = encode_value_(&value, 256usize).expect("整块窗口编码 Value 不应失败");
    assert_eq!(
        String::from_utf8_lossy(&full),
        expected_wire,
        "Value 编码的 JSON 文本不符"
    );
    for window in [1usize, 3usize, 17usize] {
        let encoded = encode_value_(&value, window).expect("流式窗口编码 Value 不应失败");
        assert_eq!(encoded, full, "窗口 {window} 的输出与整块窗口不一致");
    }

    for window in [1usize, 3usize, full.len()] {
        let decoded = decode_value_(&full, compact_config_(), window)
            .unwrap_or_else(|error| panic!("窗口 {window} 解码 Value 失败：{error}"));
        assert_eq!(decoded, value, "窗口 {window} 解出的 Value 与原值不符");
    }
}

/// 验证 `Value` 的非 canonical 变体在 JSON 往返中的已知差异（宽度收敛/容器化）。
/// Verify known differences of non-canonical `Value` variants across JSON
/// round-trips (width convergence / containerization).
///
/// - 目标 / Goal：JSON 无整数宽度/char/bytes 标记：`U8`/`U16`… 收敛为 `U64`/`I64`，
///   `F32` 收敛为 `F64`，`Char` 收敛为单字符 `String`，`Bytes` 编码为数字数组并解为
///   `Seq<U64>`；这些差异被显式记录而非静默。
///   / JSON has no width/char/bytes markers: narrow integers converge to
///   `U64`/`I64`, `F32` to `F64`, `Char` to a one-char `String`, and `Bytes`
///   encodes as a number array decoding to `Seq<U64>`; these divergences are
///   recorded explicitly.
/// - 手段 / Method：逐个编码非 canonical 变体并解码，断言 wire 文本与解码结果。
///   / Encode each non-canonical variant, decode it back, and assert wire and
///   decoded value.
/// - 判定 / Criteria：编码文本是预期 JSON；解码结果是指定的 canonical 值。
///   / Encoded text is the expected JSON and decoded result is the specified
///   canonical value.
#[test]
fn value_noncanonical_kinds_record_known_differences_() {
    let cases: [(Value<Global>, &str, Value<Global>); 5usize] = [
        (Value::U8(200u8), "200", Value::U64(200u64)),
        (Value::I8(-5i8), "-5", Value::I64(-5i64)),
        (Value::F32(1.5f32), "1.5", Value::F64(1.5f64)),
        (
            Value::Char('中'),
            "\"中\"",
            Value::String(string_in("中", Global)),
        ),
        (
            Value::Bytes(vec![1u8, 2u8, 3u8]),
            "[1,2,3]",
            Value::Seq(vec![Value::U64(1u64), Value::U64(2u64), Value::U64(3u64)]),
        ),
    ];
    for (original, expected_wire, expected_decoded) in cases {
        let wire = encode_value_(&original, 1usize).expect("非 canonical Value 编码不应失败");
        assert_eq!(
            String::from_utf8_lossy(&wire),
            expected_wire,
            "非 canonical 变体的 wire 不符：{original:?}"
        );
        // 顶层数字需要尾部空白作为数字结束边界。
        let mut bounded = wire.to_vec();
        bounded.push(b' ');
        let decoded = decode_value_(&bounded, compact_config_(), 1usize)
            .unwrap_or_else(|error| panic!("解码 {original:?} 失败：{error}"));
        assert_eq!(
            decoded, expected_decoded,
            "非 canonical 变体的解码结果不符：{original:?}"
        );
    }
}

/// 验证 `Value` 解码的重复 key 策略（`First`/`Last`/`Error`）。
/// Verify the duplicate-key policies (`First`/`Last`/`Error`) of `Value`
/// decoding.
///
/// - 目标 / Goal：同一份带重复 key 的 JSON `{"a":1,"a":2}` 在 `First` 下保留首次
///   出现、在 `Last` 下保留首次出现位置但取最后一次的值、在默认 `Error` 下报
///   `DuplicateField`；`Value` 编码自身可写出重复 key。
///   / The same JSON with duplicate keys keeps the first entry under `First`,
///   keeps the first position with the last value under `Last`, and reports
///   `DuplicateField` under the default `Error`; `Value` encoding itself emits
///   duplicate keys.
/// - 手段 / Method：编码含重复 key 的 `Value` 并断言 wire，再用三种配置分别解码
///   并断言输出或错误。
///   / Encode a `Value` with duplicate keys and assert the wire; decode it under
///   the three policies asserting output or error.
/// - 判定 / Criteria：wire 为 `{"a":1,"a":2}`；`First` 得 `[("a",1)]`、`Last` 得
///   `[("a",2)]`、`Error` 得 `JsonMessageDecodeKind::Message(DuplicateField)`。
///   / Wire is `{"a":1,"a":2}`; `First` yields one entry with 1, `Last` yields
///   one entry with 2, and `Error` yields `Message(DuplicateField)`.
#[test]
fn value_duplicate_key_policies_() {
    let value = Value::<Global>::Map(vec![
        (Value::String(string_in("a", Global)), Value::U64(1u64)),
        (Value::String(string_in("a", Global)), Value::U64(2u64)),
    ]);
    let wire = encode_value_(&value, 1usize).expect("重复 key 的 Value 编码不应失败");
    assert_eq!(String::from_utf8_lossy(&wire), r#"{"a":1,"a":2}"#);

    let first = decode_value_(&wire, duplicate_config_(DuplicatePolicy::First), 1usize)
        .expect("First 策略解码应当成功");
    assert_eq!(
        first,
        Value::<Global>::Map(vec![(
            Value::String(string_in("a", Global)),
            Value::U64(1u64),
        )]),
        "First 策略应保留首次出现的 entry"
    );

    let last = decode_value_(&wire, duplicate_config_(DuplicatePolicy::Last), 1usize)
        .expect("Last 策略解码应当成功");
    assert_eq!(
        last,
        Value::<Global>::Map(vec![(
            Value::String(string_in("a", Global)),
            Value::U64(2u64),
        )]),
        "Last 策略应保留首次出现位置但取最后一次的值"
    );

    let error =
        decode_value_(&wire, compact_config_(), 1usize).expect_err("默认策略必须拒绝重复 key");
    assert_eq!(
        error.kind(),
        JsonMessageDecodeKind::Message(TrMessageError::DuplicateField)
    );
}

/// 验证 `Value<A>` 使用自定义 allocator 解码与重新编码。
/// Verify `Value<A>` decoding and re-encoding with a custom allocator.
///
/// - 目标 / Goal：用 `CountingAlloc` 解码 `{"s":"hi","n":[1,2,3],"b":true}` 时
///   输出 `Value<CountingAlloc>` 语义正确、确实通过该 allocator 分配，且可再编码
///   回同一紧凑 JSON。
///   / Decoding with `CountingAlloc` yields a semantically correct
///   `Value<CountingAlloc>` that actually allocates through the custom allocator
///   and re-encodes to the same compact JSON.
/// - 手段 / Method：构造 `DecodeCtx::value(config, alloc.clone())`，1 字节窗口
///   解码，检查字段与分配计数，再以 1 字节窗口编码。
///   / Build `DecodeCtx::value(config, alloc.clone())`, decode under a 1-byte
///   window, inspect fields and allocation count, then encode under 1-byte window.
/// - 判定 / Criteria：字段值正确；分配计数 > 0；重编码结果字节等于输入 wire。
///   / Fields are correct; allocation count > 0; re-encoded bytes equal the
///   input wire.
#[test]
fn value_custom_allocator_roundtrip_() {
    #[derive(Clone, Default)]
    struct CountingAlloc {
        allocs_: Arc<AtomicUsize>,
    }

    impl CountingAlloc {
        fn new_() -> Self {
            Self::default()
        }

        fn count_(&self) -> usize {
            self.allocs_.load(Ordering::Relaxed)
        }
    }

    // SAFETY: `allocate` 直接转发到 `Global`，并在成功后只增加一个原子计数；
    // `deallocate` 把调用方保证合法的块原样交回 `Global`。
    unsafe impl Allocator for CountingAlloc {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            let block = Global.allocate(layout)?;
            self.allocs_.fetch_add(1, Ordering::Relaxed);
            Ok(block)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            // SAFETY: 由 `Allocator` 契约保证 `ptr` 来自本分配器且尚未释放。
            unsafe { Global.deallocate(ptr, layout) }
        }
    }

    let input = br#"{"s":"hi","n":[1,2,3],"b":true}"#;
    let alloc = CountingAlloc::new_();
    let value = decode_value_with_alloc_(input, compact_config_(), alloc.clone(), 1usize)
        .expect("自定义 allocator 解码 Value 不应失败");
    assert_eq!(value.get("s").and_then(|item| item.as_str()), Some("hi"));
    assert_eq!(value.get("b").and_then(|item| item.as_bool()), Some(true));
    let seq = value
        .get("n")
        .and_then(|item| item.as_seq())
        .expect("n 应为数组");
    let numbers: Vec<u64> = seq
        .iter()
        .map(|item| item.as_u64().expect("数组元素应为 U64"))
        .collect();
    assert_eq!(numbers, vec![1u64, 2u64, 3u64]);
    assert!(
        alloc.count_() > 0usize,
        "Value 解码应通过自定义 allocator 分配"
    );

    let wire = encode_value_(&value, 1usize).expect("自定义 allocator 的 Value 编码不应失败");
    assert_eq!(wire.as_slice(), input, "重编码 wire 应与输入一致");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：Recording 往返与 SourceSpan
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `Recording` 保留对象顺序与重复 key 的 JSON 往返。
/// Verify `Recording` JSON round-trips preserve key order and duplicates.
///
/// - 目标 / Goal：`Recording` 捕获 `{"a":[1,true,null],"b":{},"a":2}` 后重编码
///   得到逐字节相同的 JSON（保序、重复 key 与空对象都保留）；1 字节窗口与整块
///   窗口一致。
///   / Capturing the input as `Recording` and re-encoding reproduces the exact
///   JSON (order, duplicate keys and empty object preserved), identically for
///   both windows.
/// - 手段 / Method：以 1 字节与整块窗口解码为 `Recording`，比较语义相等后分别
///   重编码并断言字节。
///   / Decode into `Recording` under both windows, compare semantic equality,
///   then re-encode under both and assert bytes.
/// - 判定 / Criteria：两种窗口得到的 `Recording` 相等；重编码字节等于输入。
///   / Both recordings are equal and the re-encoded bytes equal the input.
#[test]
fn recording_json_roundtrip_preserves_duplicates_and_order_() {
    let wire = br#"{"a":[1,2,null],"b":{},"a":true}"#;
    let full = decode_recording_(wire, wire.len()).expect("整块窗口 Recording 解码不应失败");
    let by_byte = decode_recording_(wire, 1usize).expect("1 字节窗口 Recording 解码不应失败");
    assert_eq!(full, by_byte, "两种窗口的 Recording 语义应相同");

    for window in [1usize, wire.len()] {
        let encoded =
            encode_recording_(&full, compact_config_(), window).expect("Recording 重编码不应失败");
        assert_eq!(
            encoded.as_slice(),
            wire,
            "窗口 {window} 的 Recording 重编码未保留顺序/重复 key"
        );
    }
}

/// 验证 `Recording` 节点捕获的 `SourceSpan`（根、容器、标量、map key）。
/// Verify the `SourceSpan`s captured on `Recording` nodes (root, containers,
/// scalars, map keys).
///
/// - 目标 / Goal：输入 `{"a":[1,true,null],"b":{}}` 的根 map span 为 `(0,26)`；
///   动态 map key 带 `[key_start, key_end)` span；容器 span 的 `end` 更新为结束
///   `]`/`}` 之后的偏移；标量/`null` 带 `[start, end)` span。
///   / For `{"a":[1,true,null],"b":{}}`, the root map span is `(0,26)`, dynamic
///   map keys carry `[start, end)` spans, container spans end after `]`/`}`,
///   and scalars/null carry `[start, end)` spans.
/// - 手段 / Method：用 1 字节窗口与整块窗口解码为 `Recording`，逐节点匹配并断言
///   span。
///   / Decode into `Recording` under both windows and match every node to assert
///   its span.
/// - 判定 / Criteria：根、key、序列/空对象、标量与 null 的 span 全部等于手算
///   偏移；两种窗口结果一致。
///   / Root, key, sequence/empty-object, scalar and null spans all equal the
///   hand-computed offsets; both windows agree.
#[test]
fn recording_captures_source_spans_() {
    fn assert_spans_(recording: &Recording<Global>) {
        let RecordingNode::Map { entries, span } = recording.root() else {
            panic!("根节点应为 Map：{:?}", recording.root());
        };
        assert_eq!(
            *span,
            Some(SourceSpan::new(0usize, 26usize)),
            "根 map span 应覆盖完整输入"
        );
        assert_eq!(entries.len(), 2usize, "根 map 应有 2 个 entry");
        let (key0, value0) = &entries[0];
        match key0 {
            RecordingNode::String { value, span } => {
                assert_eq!(value.as_str(), "a");
                assert_eq!(
                    *span,
                    Some(SourceSpan::new(1usize, 4usize)),
                    "key \"a\" span"
                );
            }
            other => panic!("key0 应为 String：{other:?}"),
        }
        let RecordingNode::Seq { items, span } = value0 else {
            panic!("value0 应为 Seq：{value0:?}");
        };
        assert_eq!(*span, Some(SourceSpan::new(5usize, 18usize)), "数组 span");
        assert_eq!(items.len(), 3usize);
        match &items[0] {
            RecordingNode::U64 { value, span } => {
                assert_eq!(*value, 1u64);
                assert_eq!(*span, Some(SourceSpan::new(6usize, 7usize)), "标量 1 span");
            }
            other => panic!("items[0] 应为 U64：{other:?}"),
        }
        match &items[1] {
            RecordingNode::Bool { value, span } => {
                assert!(*value);
                assert_eq!(*span, Some(SourceSpan::new(8usize, 12usize)), "true span");
            }
            other => panic!("items[1] 应为 Bool：{other:?}"),
        }
        assert!(items[2].is_null(), "items[2] 应为 Null");
        assert_eq!(
            items[2].span(),
            Some(SourceSpan::new(13usize, 17usize)),
            "null span"
        );

        let (key1, value1) = &entries[1];
        match key1 {
            RecordingNode::String { value, span } => {
                assert_eq!(value.as_str(), "b");
                assert_eq!(
                    *span,
                    Some(SourceSpan::new(19usize, 22usize)),
                    "key \"b\" span"
                );
            }
            other => panic!("key1 应为 String：{other:?}"),
        }
        match value1 {
            RecordingNode::Map { entries, span } => {
                assert!(entries.is_empty(), "空对象不应有 entry");
                assert_eq!(
                    *span,
                    Some(SourceSpan::new(23usize, 25usize)),
                    "空对象 span"
                );
            }
            other => panic!("value1 应为 Map：{other:?}"),
        }
    }

    let wire = br#"{"a":[1,true,null],"b":{}}"#;
    let full = decode_recording_(wire, wire.len()).expect("整块窗口 Recording 解码不应失败");
    let by_byte = decode_recording_(wire, 1usize).expect("1 字节窗口 Recording 解码不应失败");
    assert_spans_(&full);
    assert_spans_(&by_byte);
    assert_eq!(full, by_byte, "两种窗口的 Recording 语义应相同");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试：typed 子机从 Recording 重放
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 叶子 typed 子机：读取 `u64`。
struct U64Parser {
    value_: Option<u64>,
}

impl U64Parser {
    fn new_() -> Self {
        U64Parser { value_: None }
    }
}

impl TrMessageDecoder for U64Parser {
    type Output = u64;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::U64,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::U64,
                value: ValueRef::U64(value),
            } => {
                self.value_ = Some(value);
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<u64, Self> {
        match self.value_ {
            Some(value) => Ok(value),
            None => Err(self),
        }
    }
}

/// 序列 typed 子机：读取 `Vec<u64>`。
struct VecU64Parser {
    values_: Vec<u64>,
    done_: bool,
}

impl VecU64Parser {
    fn new_() -> Self {
        VecU64Parser {
            values_: Vec::new(),
            done_: false,
        }
    }

    fn elem_action_() -> DecodeAction {
        DecodeAction::NeedElemOrEnd {
            elem: ElemKind::Value(TokenKind::U64),
            allow_null: false,
        }
    }
}

impl TrMessageDecoder for VecU64Parser {
    type Output = Vec<u64>;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedSeqBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::SeqBegin { .. } => Ok(Self::elem_action_()),
            TokenEvent::Value {
                kind: TokenKind::U64,
                value: ValueRef::U64(value),
            } => {
                self.values_.push(value);
                Ok(Self::elem_action_())
            }
            TokenEvent::SeqEnd => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<Vec<u64>, Self> {
        if self.done_ {
            Ok(self.values_)
        } else {
            Err(self)
        }
    }
}

/// enum typed 子机（JSON array2）：`["Unit",null]` / `["Num",<u64>]`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TypedEnum {
    Unit,
    Num(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnumState {
    Start,
    Variant,
    UnitPayload,
    NumPayload,
    End,
    Done,
}

/// enum typed parser：验证 `NeedEnumHead` / `NeedVariantTag` / payload / `NeedEnumEnd`
/// 的完整重放协议。
struct EnumParser {
    state_: EnumState,
    value_: Option<TypedEnum>,
}

impl EnumParser {
    fn new_() -> Self {
        EnumParser {
            state_: EnumState::Start,
            value_: None,
        }
    }
}

impl TrMessageDecoder for EnumParser {
    type Output = TypedEnum;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedEnumHead
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (EnumState::Start, TokenEvent::EnumBegin { .. }) => {
                self.state_ = EnumState::Variant;
                Ok(DecodeAction::NeedVariantTag {
                    tag_width: JSON_TAG_WIDTH,
                })
            }
            (EnumState::Variant, TokenEvent::VariantName("Unit")) => {
                self.state_ = EnumState::UnitPayload;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::Unit,
                })
            }
            (EnumState::Variant, TokenEvent::VariantName("Num")) => {
                self.state_ = EnumState::NumPayload;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (EnumState::Variant, TokenEvent::VariantName(_)) => Err(TrMessageError::UnknownVariant),
            (
                EnumState::UnitPayload,
                TokenEvent::Value {
                    value: ValueRef::Null,
                    ..
                },
            ) => {
                self.value_ = Some(TypedEnum::Unit);
                self.state_ = EnumState::End;
                Ok(DecodeAction::NeedEnumEnd)
            }
            (
                EnumState::NumPayload,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.value_ = Some(TypedEnum::Num(value));
                self.state_ = EnumState::End;
                Ok(DecodeAction::NeedEnumEnd)
            }
            (EnumState::End, TokenEvent::EnumEnd) => {
                self.state_ = EnumState::Done;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<TypedEnum, Self> {
        match (self.state_, self.value_) {
            (EnumState::Done, Some(value)) => Ok(value),
            _ => Err(self),
        }
    }
}

/// struct typed 子机：字段 `id: u64`、`name: String`、可选 `opt: Option<u64>`。
#[derive(Clone, Debug, PartialEq, Eq)]
struct TypedStruct {
    id_: u64,
    name_: String,
    opt_: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StructState {
    Start,
    Fields,
    Id,
    Name,
    Opt,
    Done,
}

struct StructParser {
    state_: StructState,
    id_: Option<u64>,
    name_: Option<String>,
    opt_: Option<u64>,
}

impl StructParser {
    fn new_() -> Self {
        StructParser {
            state_: StructState::Start,
            id_: None,
            name_: None,
            opt_: None,
        }
    }
}

impl TrMessageDecoder for StructParser {
    type Output = TypedStruct;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedStructBegin {
            key_width: JSON_TAG_WIDTH,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match (self.state_, event) {
            (StructState::Start, TokenEvent::StructBegin { .. }) => {
                self.state_ = StructState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (StructState::Fields, TokenEvent::FieldKey(FieldKey::Name("id"))) => {
                self.state_ = StructState::Id;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (StructState::Fields, TokenEvent::FieldKey(FieldKey::Name("name"))) => {
                self.state_ = StructState::Name;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::String,
                })
            }
            (StructState::Fields, TokenEvent::FieldKey(FieldKey::Name("opt"))) => {
                self.state_ = StructState::Opt;
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            (StructState::Fields, TokenEvent::StructEnd) => {
                if self.id_.is_none() || self.name_.is_none() {
                    return Err(TrMessageError::MissingField);
                }
                self.state_ = StructState::Done;
                Ok(DecodeAction::Done)
            }
            (
                StructState::Id,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.id_ = Some(value);
                self.state_ = StructState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                StructState::Name,
                TokenEvent::Value {
                    kind: TokenKind::String,
                    value: ValueRef::String(text),
                },
            ) => {
                self.name_ = Some(text.to_owned());
                self.state_ = StructState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                StructState::Opt,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::Null,
                },
            ) => {
                self.opt_ = None;
                self.state_ = StructState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (
                StructState::Opt,
                TokenEvent::Value {
                    kind: TokenKind::U64,
                    value: ValueRef::U64(value),
                },
            ) => {
                self.opt_ = Some(value);
                self.state_ = StructState::Fields;
                Ok(DecodeAction::NeedFieldOrEnd)
            }
            (_, TokenEvent::FieldKey(_)) => Err(TrMessageError::UnknownField),
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<TypedStruct, Self> {
        match (self.state_, self.id_, self.name_) {
            (StructState::Done, Some(id_), Some(name_)) => Ok(TypedStruct {
                id_,
                name_,
                opt_: self.opt_,
            }),
            (state_, id_, name_) => Err(StructParser {
                state_,
                id_,
                name_,
                opt_: self.opt_,
            }),
        }
    }
}

/// map typed 子机：`String` key + `u64` value（JSON 动态 map key 恒为 String）。
struct MapStrU64Parser {
    entries_: Vec<(String, u64)>,
    key_: Option<String>,
    done_: bool,
}

impl MapStrU64Parser {
    fn new_() -> Self {
        MapStrU64Parser {
            entries_: Vec::new(),
            key_: None,
            done_: false,
        }
    }

    fn entry_action_() -> DecodeAction {
        DecodeAction::NeedEntryOrEnd {
            key: ElemKind::Value(TokenKind::String),
        }
    }
}

impl TrMessageDecoder for MapStrU64Parser {
    type Output = Vec<(String, u64)>;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedMapBegin
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::MapBegin { .. } => Ok(Self::entry_action_()),
            TokenEvent::Value {
                kind: TokenKind::String,
                value: ValueRef::String(text),
            } if self.key_.is_none() => {
                self.key_ = Some(text.to_owned());
                Ok(DecodeAction::NeedValue {
                    kind: TokenKind::U64,
                })
            }
            TokenEvent::Value {
                kind: TokenKind::U64,
                value: ValueRef::U64(value),
            } => {
                let key = self.key_.take().ok_or(TrMessageError::UnexpectedToken)?;
                self.entries_.push((key, value));
                Ok(Self::entry_action_())
            }
            TokenEvent::MapEnd => {
                self.done_ = true;
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<Vec<(String, u64)>, Self> {
        if self.done_ {
            Ok(self.entries_)
        } else {
            Err(self)
        }
    }
}

/// 字节串 typed 子机：请求 `NeedValue { kind: Bytes }`。
///
/// 用于验证 JSON 动态捕获把 `Bytes` 记录成整数 `Seq` 后，重放给 typed 子机时按
/// `0..=255` 收敛为 `Bytes`。
struct BytesParser {
    data_: Option<Vec<u8>>,
}

impl BytesParser {
    fn new_() -> Self {
        BytesParser { data_: None }
    }
}

impl TrMessageDecoder for BytesParser {
    type Output = Vec<u8>;
    const TAG_WIDTH: TagWidth = JSON_TAG_WIDTH;

    fn start(&self) -> DecodeAction {
        DecodeAction::NeedValue {
            kind: TokenKind::Bytes,
        }
    }

    fn on_event(&mut self, event: TokenEvent<'_>) -> Result<DecodeAction, TrMessageError> {
        match event {
            TokenEvent::Value {
                kind: TokenKind::Bytes,
                value: ValueRef::Bytes(data),
            } => {
                self.data_ = Some(data.to_vec());
                Ok(DecodeAction::Done)
            }
            _ => Err(TrMessageError::WrongType),
        }
    }

    fn finish(self) -> Result<Vec<u8>, Self> {
        match self.data_ {
            Some(data) => Ok(data),
            None => Err(self),
        }
    }
}

/// 验证 `Recording` 重放到 typed 子机：struct（含 `Option` 字段）、seq、map、enum、leaf。
/// Verify replaying a `Recording` into typed sub-machines: struct (with an
/// `Option` field), seq, map, enum and leaf.
///
/// - 目标 / Goal：JSON 动态捕获的 `Recording` 可原样重放给结构体（含显式 null 的
///   `Option` 字段与 `Some`）、`Vec<u64>`、`String -> u64` map、unit / newtype
///   enum 与叶子 `u64`，输出与输入一致。
///   / A JSON-captured `Recording` replays into a struct (including an explicit
///   null `Option` and a `Some`), `Vec<u64>`, a `String -> u64` map, unit/newtype
///   enums and a leaf `u64`, matching the input.
/// - 手段 / Method：先用 JSON 1 字节窗口解码为 `Recording`，再逐个调用
///   `replay_into` 并断言输出。
///   / Decode each input into a `Recording` under a 1-byte window, then call
///   `replay_into` for each typed parser and assert the output.
/// - 判定 / Criteria：每个 typed 输出都等于预期；`opt:null` 重放为 `None`、
///   `opt:3` 重放为 `Some(3)`，`["Unit",null]` 重放为 `Unit`。
///   / Every typed output matches; `opt:null` yields `None`, `opt:3` yields
///   `Some(3)`, and `["Unit",null]` yields `Unit`.
#[test]
fn replay_into_typed_struct_map_enum_seq_leaf_() {
    // struct（opt 显式 null → None）
    let recording = decode_recording_(br#"{"id":7,"name":"hi","opt":null}"#, 1usize)
        .expect("Recording 捕获 struct 不应失败");
    let output: TypedStruct =
        replay_into(StructParser::new_(), &recording).expect("重放 struct（opt=null）应当成功");
    assert_eq!(
        output,
        TypedStruct {
            id_: 7u64,
            name_: "hi".to_owned(),
            opt_: None,
        }
    );

    // struct（opt 有值 → Some）
    let recording = decode_recording_(br#"{"name":"yo","id":9,"opt":3}"#, 1usize)
        .expect("Recording 捕获 struct 不应失败");
    let output: TypedStruct =
        replay_into(StructParser::new_(), &recording).expect("重放 struct（opt=3）应当成功");
    assert_eq!(
        output,
        TypedStruct {
            id_: 9u64,
            name_: "yo".to_owned(),
            opt_: Some(3u64),
        }
    );

    // seq
    let recording = decode_recording_(b"[1,2,3]", 1usize).expect("Recording 捕获 seq 不应失败");
    let output: Vec<u64> =
        replay_into(VecU64Parser::new_(), &recording).expect("重放 seq 应当成功");
    assert_eq!(output, vec![1u64, 2u64, 3u64]);

    // map（JSON 动态 key 为 String）
    let recording =
        decode_recording_(br#"{"a":10,"b":20}"#, 1usize).expect("Recording 捕获 map 不应失败");
    let output: Vec<(String, u64)> =
        replay_into(MapStrU64Parser::new_(), &recording).expect("重放 map 应当成功");
    assert_eq!(
        output,
        vec![("a".to_owned(), 10u64), ("b".to_owned(), 20u64)]
    );

    // enum：newtype 与 unit
    let recording =
        decode_recording_(br#"["Num",42]"#, 1usize).expect("Recording 捕获 enum 不应失败");
    let output: TypedEnum =
        replay_into(EnumParser::new_(), &recording).expect("重放 newtype enum 应当成功");
    assert_eq!(output, TypedEnum::Num(42u64));

    let recording =
        decode_recording_(br#"["Unit",null]"#, 1usize).expect("Recording 捕获 unit enum 不应失败");
    let output: TypedEnum =
        replay_into(EnumParser::new_(), &recording).expect("重放 unit enum 应当成功");
    assert_eq!(output, TypedEnum::Unit);

    // leaf（顶层数字需要尾部空白作为结束边界）
    let recording = decode_recording_(b"7 ", 1usize).expect("Recording 捕获 leaf 不应失败");
    let output: u64 = replay_into(U64Parser::new_(), &recording).expect("重放 leaf 应当成功");
    assert_eq!(output, 7u64);
}

/// 验证重放失败时错误附件保留记录节点的原始起始偏移。
/// Verify replay failures attach the original starting offset of the recorded
/// node.
///
/// - 目标 / Goal：struct 字段类型不符时错误为 `WrongType` 且附件 offset 指向
///   出错值在原始 JSON 中的起始偏移（`"oops"` 的 6）；enum payload 类型不符时
///   offset 为 `"bad"` 的 7；map value 类型不符时为 `"bad"` 的 5；缺字段为
///   `MissingField` 且 offset 指向根节点 0。
///   / A struct field type mismatch reports `WrongType` with offset at the
///   offending value's original start (6 for `"oops"`); enum payload mismatch
///   offsets to 7 for `"bad"`; map value mismatch offsets to 5; a missing field
///   reports `MissingField` with offset 0 at the root.
/// - 手段 / Method：JSON 1 字节窗口捕获 `Recording`，用对应 typed parser 重放并
///   断言错误的语义种类与 `attachment().offset()`。
///   / Capture each input as a `Recording` under a 1-byte window, replay into the
///   matching typed parser, and assert error kind and `attachment().offset()`.
/// - 判定 / Criteria：错误种类只按语义种类相等；附件 offset 精确等于原始 JSON
///   中的字节偏移。
///   / Error kinds match by semantic kind and attachment offsets equal the byte
///   offsets in the original JSON.
#[test]
fn replay_error_keeps_original_source_offset_attachment_() {
    // struct 字段 "id" 期望 u64 却收到 "oops"（原始偏移 6）。
    let recording =
        decode_recording_(br#"{"id":"oops","name":"hi"}"#, 1usize).expect("Recording 捕获不应失败");
    let error = replay_into::<TypedStruct, _, _>(StructParser::new_(), &recording)
        .expect_err("类型不符必须重放失败");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(
        error
            .attachment()
            .and_then(|attachment| attachment.offset()),
        Some(6usize),
        "struct 字段错误应保留原字符串起始偏移 6"
    );

    // enum payload 期望 u64 却收到 "bad"（原始偏移 7）。
    let recording = decode_recording_(br#"["Num","bad"]"#, 1usize).expect("Recording 捕获不应失败");
    let error = replay_into::<TypedEnum, _, _>(EnumParser::new_(), &recording)
        .expect_err("payload 类型不符必须重放失败");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(
        error
            .attachment()
            .and_then(|attachment| attachment.offset()),
        Some(7usize),
        "enum payload 错误应保留原字符串起始偏移 7"
    );

    // map value 期望 u64 却收到 "bad"（原始偏移 5）。
    let recording = decode_recording_(br#"{"a":"bad"}"#, 1usize).expect("Recording 捕获不应失败");
    let error = replay_into::<Vec<(String, u64)>, _, _>(MapStrU64Parser::new_(), &recording)
        .expect_err("map value 类型不符必须重放失败");
    assert_eq!(error, TrMessageError::WrongType);
    assert_eq!(
        error
            .attachment()
            .and_then(|attachment| attachment.offset()),
        Some(5usize),
        "map value 错误应保留原字符串起始偏移 5"
    );

    // struct 缺必填字段 "name"：错误为 MissingField，附件 offset 指向根节点 0。
    let recording = decode_recording_(br#"{"id":7}"#, 1usize).expect("Recording 捕获不应失败");
    let error = replay_into::<TypedStruct, _, _>(StructParser::new_(), &recording)
        .expect_err("缺必填字段必须重放失败");
    assert_eq!(error, TrMessageError::MissingField);
    assert_eq!(
        error
            .attachment()
            .and_then(|attachment| attachment.offset()),
        Some(0usize),
        "缺字段错误的附件应指向根节点起始偏移 0"
    );
}

/// 验证 JSON 整数数组 Recording 重放给 typed `Bytes` 子机时收敛为字节串。
/// Verify replaying a JSON integer-array Recording into a typed `Bytes`
/// sub-machine converges to a byte string.
///
/// - 目标 / Goal：`[1,2,3]` 动态捕获为整数 `Seq` 后，重放给请求
///   `NeedValue { kind: Bytes }` 的 typed 子机时按 `0..=255` 收敛为
///   `Bytes([1,2,3])`；`[1,300]` 超出字节范围、`[1,"x"]` 含非整数，均以
///   `WrongType` 失败且附件 offset 指向根节点 0。
///   / After capturing `[1,2,3]` as an integer sequence, replaying into a typed
///   `NeedValue { kind: Bytes }` sub-machine converges to `Bytes([1,2,3])` by
///   the `0..=255` range; `[1,300]` (out of range) and `[1,"x"]` (non-integer)
///   fail with `WrongType` attached to the root offset 0.
/// - 手段 / Method：1 字节窗口捕获 `Recording` 后分别重放到 `BytesParser`，
///   断言输出或错误种类与附件。
///   / Capture each input as a `Recording` under a 1-byte window, replay into
///   `BytesParser`, and assert output or error kind/attachment.
/// - 判定 / Criteria：合法数组重放为 `[1,2,3]`；非法数组报 `WrongType` 且
///   `attachment().offset() == Some(0)`。
///   / The legal array replays to `[1,2,3]`; illegal arrays report `WrongType`
///   with `attachment().offset() == Some(0)`.
#[test]
fn replay_typed_bytes_converges_from_json_integer_array_() {
    let recording = decode_recording_(b"[1,2,3]", 1usize).expect("Recording 捕获数组不应失败");
    let output: Vec<u8> =
        replay_into(BytesParser::new_(), &recording).expect("整数数组重放为 Bytes 应当成功");
    assert_eq!(output, vec![1u8, 2u8, 3u8]);

    for input in [&b"[1,300]"[..], &b"[1,\"x\"]"[..]] {
        let recording =
            decode_recording_(input, 1usize).expect("Recording 捕获非法字节数组不应失败");
        let error = replay_into::<Vec<u8>, _, _>(BytesParser::new_(), &recording)
            .expect_err("非法字节数组重放必须失败");
        assert_eq!(
            error,
            TrMessageError::WrongType,
            "输入 {:?} 的错误种类不符",
            String::from_utf8_lossy(input)
        );
        assert_eq!(
            error
                .attachment()
                .and_then(|attachment| attachment.offset()),
            Some(0usize),
            "输入 {:?} 的错误附件应指向根节点偏移 0",
            String::from_utf8_lossy(input)
        );
    }
}

/// 验证 `JsonFormatConfig` 在 `dynamic` feature 下实现 `DecodeAny`。
/// Verify `JsonFormatConfig` implements `DecodeAny` under the `dynamic` feature.
///
/// - 目标 / Goal：`JsonFormatConfig` 满足 `abs_denco::dynamic::DecodeAny` 标记，
///   可在要求 `DecodeAny` 的泛型上下文中使用。
///   / `JsonFormatConfig` satisfies the `DecodeAny` marker and can be used in
///   generic contexts requiring `DecodeAny`.
/// - 手段 / Method：通过泛型函数 `assert_decode_any_::<JsonFormatConfig>()` 做
///   编译期断言。
///   / Assert at compile time through the generic helper
///   `assert_decode_any_::<JsonFormatConfig>()`.
/// - 判定 / Criteria：编译通过即满足标记约束。
///   / Compilation succeeds, proving the marker bound.
#[test]
fn json_format_config_implements_decode_any_() {
    fn assert_decode_any_<T: DecodeAny>() {}
    assert_decode_any_::<JsonFormatConfig>();
}

/// 派生结构体直接把 `Value<Global>` / `Recording<Global>` / `Vec<Value<Global>>`
/// 作为字段类型时的 JSON 1 字节窗口往返。
/// JSON round-trip of a derived struct with `Value<Global>`, `Recording<Global>`
/// and `Vec<Value<Global>>` fields under a 1-byte window.
///
/// - 目标 / Goal：`Value<A>` / `Recording<A>` 作为普通用户类型字段，父机只转发
///   动态动作（`NeedAny*`/`SourceSpan`）与事件，不展开 schema；`Vec<Value<Global>>`
///   通过 typed 序列帧 + `NeedAny` 元素投影完成往返。
///   / `Value<A>` / `Recording<A>` act as ordinary user-typed fields whose parent
///   only forwards dynamic actions/events; `Vec<Value<Global>>` round-trips through a
///   typed sequence frame with `NeedAny` element projection.
/// - 手段 / Method：构造含 map/seq 的 `Value` 与对应 `Recording`，编码到 JSON（1 字节
///   窗口）后用 `TrDecode` 解码并比较。
///   / Build a `Value` (map/seq) and its `Recording`, encode to JSON with a 1-byte
///   window, decode through `TrDecode`, and compare.
/// - 判定 / Criteria：编解码成功且解码结果与原值相等（含 `Vec<Value<Global>>`）。
///   / Encode/decode succeed and the decoded struct equals the original.
#[test]
fn derived_struct_with_dynamic_value_and_recording_fields_() {
    #[derive(Clone, Debug, PartialEq, Encode, Decode)]
    struct DynamicFields {
        id_: u64,
        payload_: Value<Global>,
        recorded_: Recording<Global>,
        items_: Vec<Value<Global>>,
    }

    let config = compact_config_();
    let payload = Value::Map(vec![
        (
            Value::String(string_in("key", Global)),
            Value::Seq(vec![Value::U64(1u64), Value::Bool(true)]),
        ),
        (
            Value::String(string_in("nested", Global)),
            Value::Map(vec![(
                Value::String(string_in("text", Global)),
                Value::String(string_in("hello", Global)),
            )]),
        ),
    ]);
    let recorded = Recording::from_value(&payload);
    let items = vec![
        Value::Null,
        Value::U64(7u64),
        Value::Seq(vec![Value::I64(-1i64)]),
    ];
    let original = DynamicFields {
        id_: 42u64,
        payload_: payload,
        recorded_: recorded,
        items_: items,
    };

    let generator = original.encoder_with_ctx(config.message);
    let encoded = drive_encode_(JsonEncoder::new(generator, config), 1usize)
        .expect("动态字段结构编码应当成功");
    let parser = DynamicFields::decoder_with_ctx(DecodeCtx::value(config.message, Global));
    let decoded: DynamicFields = drive_decode_(JsonDecoder::new(parser, config), &encoded, 1usize)
        .expect("动态字段结构解码应当成功");
    assert_eq!(decoded, original);
}

/// allocator 泛型派生结构体内嵌 `Value<A>` / `Vec<Value<A>, A>` 字段的往返。
/// Round-trip of an allocator-generic derived struct embedding `Value<A>` and
/// `Vec<Value<A>, A>` fields.
///
/// - 目标 / Goal：1 个 allocator 参数的派生类型把 `Value<A>` 作为字段与容器元素时，
///   父机经隐藏 provider 入口构造 `Value` 子机，并把 `NeedAny*` 动作原样转发。
///   / A derived type with one allocator parameter constructs `Value` sub-machines
///   through the hidden provider entry and forwards `NeedAny*` actions unchanged.
/// - 手段 / Method：以 `&'static Global` 为 `A` 构造 `AllocFields`，在 1 字节窗口下
///   编码后通过 `TrDecode` 解码并比较。
///   / Build `AllocFields` with `A = &'static Global`, encode with a 1-byte window,
///   decode through `TrDecode`, and compare.
/// - 判定 / Criteria：编码/解码成功且解码结果与原值相等。
///   / Encode/decode succeed and the decoded value equals the original.
#[test]
fn derived_allocator_generic_struct_with_value_fields_() {
    #[derive(Clone, Debug, Encode, Decode)]
    struct AllocFields<A: Allocator> {
        payload_: Value<A>,
        items_: Vec<Value<A>, A>,
    }

    type Arena = &'static Global;
    let config = compact_config_();
    let alloc: Arena = &Global;
    let mut entries: Vec<(Value<Arena>, Value<Arena>), Arena> = Vec::new_in(alloc);
    entries.push((Value::String(string_in("k", alloc)), Value::U64(9u64)));
    let mut items_: Vec<Value<Arena>, Arena> = Vec::new_in(alloc);
    items_.push(Value::Null);
    items_.push(Value::String(string_in("item", alloc)));
    let original = AllocFields::<Arena> {
        payload_: Value::Map(entries),
        items_,
    };

    let generator = original.encoder_with_ctx(config.message);
    let encoded = drive_encode_(JsonEncoder::new(generator, config), 1usize)
        .expect("allocator 泛型动态字段编码应当成功");
    let parser = AllocFields::<Arena>::decoder_with_ctx(DecodeCtx::value(config.message, alloc));
    let decoded: AllocFields<Arena> =
        drive_decode_(JsonDecoder::new(parser, config), &encoded, 1usize)
            .expect("allocator 泛型动态字段解码应当成功");
    assert_eq!(decoded.payload_, original.payload_);
    assert_eq!(decoded.items_.as_slice(), original.items_.as_slice());
}
