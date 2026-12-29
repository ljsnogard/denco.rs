//! MP 动态层集成测试：`Value` / `Recording` 往返、typed 重放与 `SourceSpan`。
//!
//! 仅在 `--features dynamic` 下编译运行（`required-features = ["dynamic"]`）。
//! 覆盖 issue #29 中 MP 侧的验收面：
//!
//! * `Value<A>` 的 MP 往返（全部可 canonical 往返的标量 kind、嵌套 seq/map 保序、
//!   null、1 字节窗口、自定义 allocator）；已知差异（`Char`、非规范整数宽度、
//!   `U128`/`I128` 经 `bin16` 变 `Bytes`）单独断言；
//! * `Value` 的重复 key 策略（`Error` / `First` / `Last`）与 `Recording` 的重复
//!   key 原样保留；
//! * `Recording<A>` 捕获的逐节点 `SourceSpan`（1 字节窗口跨 feed 的绝对偏移）、
//!   MP 重编码、`Value <-> Recording` 互转、自定义 allocator；
//! * `Recording` 重放给派生 typed 子机（struct / map / enum / Option / seq / leaf），
//!   以及重放失败时错误附件保留记录节点原始偏移；
//! * `MpFormatConfig: abs_denco::dynamic::DecodeAny` 能力标记。
//!
//! MP dynamic-layer integration tests; only built with `--features dynamic`.

use core::{
    alloc::{AllocError, Allocator, Layout},
    ptr::NonNull,
};
use std::{
    alloc::Global,
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use abs_denco::{
    TrDecode, TrEncodeExt,
    de::{DecodeMachineStatus, TrDecodeError, TrDecodeMachine, TrDecoder},
    dynamic::{
        DecodeAny, Recording, RecordingNode, SourceSpan, Value, bytes_in, replay_into, string_in,
    },
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{
        DecodeCtx, DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, TrMessageDecoder,
        TrMessageError, UnknownPolicy,
    },
};
use denco_derive::{Decode, Encode};
use mp_denco::{
    MpDecodeKind, MpEncodeError,
    message::{
        MpDecoder, MpEncoder, MpFormatConfig, MpMessageDecodeError, MpMessageDecodeKind,
        MpStructLayout,
    },
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 配置与驱动辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 默认 MP 格式配置（MapTag 布局、重复 key 报错）。
fn config_() -> MpFormatConfig {
    MpFormatConfig::map_tag_default()
}

/// 构造指定重复 key 策略的 MP 配置（其余字段与默认 MapTag 相同）。
fn dup_config_(duplicate: DuplicatePolicy) -> MpFormatConfig {
    MpFormatConfig::new(
        MpStructLayout::MapTag,
        MessageConfig {
            order: OrderPolicy::Any,
            unknown: UnknownPolicy::Error,
            duplicate,
            option_repr: OptionRepr::Absent,
        },
    )
}

/// 用给定输出窗口编码任意 `TrEncode` 值（`Value` / `Recording` / 派生类型）。
fn encode_mp_<T: TrEncodeExt>(
    value: &T,
    config: MpFormatConfig,
    window: usize,
) -> Result<Vec<u8>, MpEncodeError> {
    let mut out = Vec::new();
    let mut encoder = MpEncoder::new(value.encoder_with_ctx(config.message), config);
    let mut machine = encoder.machine();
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

/// 用给定输入窗口驱动任意 parser，读到 `Success` 后取输出。
fn decode_mp_<P: TrMessageDecoder>(
    parser: P,
    input: &[u8],
    config: MpFormatConfig,
    window: usize,
) -> Result<P::Output, MpMessageDecodeError> {
    let mut decoder = MpDecoder::new(parser, config);
    let mut offset = 0usize;
    {
        let mut machine = decoder.machine();
        loop {
            let end = (offset + window).min(input.len());
            let chunk = &input[offset..end];
            match machine.feed(chunk) {
                Ok(DecodeMachineStatus::Progress { read, .. }) => {
                    offset += read;
                    assert!(
                        read > 0 || offset < input.len(),
                        "输入耗尽但仍需要更多字节（window={window}）"
                    );
                }
                Ok(DecodeMachineStatus::Success { read, .. }) => {
                    offset += read;
                    assert_eq!(offset, input.len(), "应当恰好消费全部输入字节");
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }
    decoder.try_into_output().map_err(|_| {
        MpMessageDecodeError::new(
            MpMessageDecodeKind::Token(MpDecodeKind::InvalidTag),
            0usize,
            0usize,
        )
    })
}

/// 解码 MP 字节为 `Value<A>`（给定 allocator 与窗口）。
fn decode_value_<A: Allocator + Clone>(
    input: &[u8],
    config: MpFormatConfig,
    alloc: A,
    window: usize,
) -> Result<Value<A>, MpMessageDecodeError> {
    let parser = Value::<A>::decoder_with_ctx(DecodeCtx::value(config.message, alloc));
    decode_mp_(parser, input, config, window)
}

/// 捕获 MP 字节为 `Recording<A>`（给定 allocator 与窗口）。
fn capture_recording_<A: Allocator + Clone>(
    input: &[u8],
    config: MpFormatConfig,
    alloc: A,
    window: usize,
) -> Result<Recording<A>, MpMessageDecodeError> {
    let parser = Recording::<A>::decoder_with_ctx(DecodeCtx::value(config.message, alloc));
    decode_mp_(parser, input, config, window)
}

/// 构造 `Global` 字符串动态值。
fn s_(text: &str) -> Value<Global> {
    Value::String(string_in(text, Global))
}

/// 构造 `Global` 字节串动态值。
fn b_(data: &[u8]) -> Value<Global> {
    Value::Bytes(bytes_in(data, Global))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 自定义 allocator（与 `basic_.rs` 的计数分配器同形）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 测试用计数分配器：转发到 `Global` 并统计分配次数。
///
/// A counting allocator for tests: forwards to `Global` and counts allocations.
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Value 往返
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `Value` 的全部可 canonical 往返标量 kind 经 MP 往返保持不变。
/// Verify every canonically round-trippable `Value` scalar kind survives an MP
/// round-trip unchanged.
///
/// - 目标 / Goal：bool、各宽度整数（取与 wire tag 宽度一致的值域）、f32/f64、
///   字符串（含空串与长串）、字节串与 null 经动态编码/动态解码后与输入相等。
///   / bool, integers of each wire width, f32/f64, strings (empty and long), byte
///   strings and null compare equal after dynamic encode/decode.
/// - 手段 / Method：对每个样本以 1 字节与整块输出窗口编码、以 1 字节与整块输入
///   窗口解码，比较字节与值。
///   / Encode with 1-byte/bulk output windows and decode with 1-byte/bulk input
///   windows, comparing bytes and values.
/// - 判定 / Criteria：所有窗口的编码字节一致，解码值等于原值。
///   / Encoded bytes agree across windows and decoded values equal the inputs.
#[test]
fn value_scalar_kinds_mp_roundtrip_() {
    let cases = vec![
        Value::Null,
        Value::Bool(true),
        Value::Bool(false),
        Value::U8(200u8),
        Value::U16(300u16),
        Value::U32(70_000u32),
        Value::U64(0x1_2345_6789u64),
        Value::I8(-33i8),
        Value::I16(-129i16),
        Value::I32(-70_000i32),
        Value::I64(-4_294_967_296i64),
        Value::F32(1.5f32),
        Value::F64(2.25f64),
        s_("hello"),
        s_(""),
        s_(&"x".repeat(40usize)),
        b_(&[1u8, 2u8, 3u8]),
    ];
    let config = config_();
    for value in cases {
        let bulk_bytes = encode_mp_(&value, config, 64usize)
            .unwrap_or_else(|error| panic!("{value:?} 编码失败：{error}"));
        for window in [1usize, 64usize] {
            let bytes = encode_mp_(&value, config, window)
                .unwrap_or_else(|error| panic!("{value:?} window={window} 编码失败：{error}"));
            assert_eq!(
                bytes, bulk_bytes,
                "{value:?} window={window} 编码字节不一致"
            );
            let decoded = decode_value_(&bytes, config, Global, window)
                .unwrap_or_else(|error| panic!("{value:?} window={window} 解码失败：{error}"));
            assert_eq!(decoded, value, "{value:?} window={window} 往返结果不符");
        }
    }
}

/// 验证 MP 动态通道的已知差异：Char、非规范整数宽度与 128 位整数。
/// Verify the documented MP dynamic-channel differences: Char, non-canonical
/// integer widths, and 128-bit integers.
///
/// - 目标 / Goal：`Value::Char` 走字符串 wire 后解为 `Value::String`；非规范宽度
///   整数（如 `U16(5)`）走最小表示后收敛到更窄 kind；`U128`/`I128` 走 `bin16`
///   后解为 `Value::Bytes`。
///   / `Value::Char` becomes `Value::String`; non-canonical integer widths (e.g.
///   `U16(5)`) converge to a narrower kind; `U128`/`I128` (bin16) become
///   `Value::Bytes`.
/// - 手段 / Method：分别编码、解码并比较 wire 与解码值。
///   / Encode and decode each case, comparing wire and decoded values.
/// - 判定 / Criteria：结果与 `value_.rs` 记录的已知差异一致。
///   / Results match the known differences documented in `value_.rs`.
#[test]
fn value_known_differences_mp_dynamic_() {
    let config = config_();

    // Char 在 MP 上写 fixstr(1)，动态解码得到 String。
    let char_wire =
        encode_mp_(&Value::<Global>::Char('a'), config, 1usize).expect("Char 编码不应失败");
    assert_eq!(char_wire, vec![0xa1u8, b'a']);
    let char_decoded =
        decode_value_(&char_wire, config, Global, 1usize).expect("Char wire 应可解码为 String");
    assert_eq!(char_decoded, s_("a"));

    // 非规范宽度整数收敛到 wire 最小表示对应的 kind。
    let u16_wire =
        encode_mp_(&Value::<Global>::U16(5u16), config, 1usize).expect("U16(5) 编码不应失败");
    assert_eq!(u16_wire, vec![0x05u8]);
    let u16_decoded = decode_value_(&u16_wire, config, Global, 1usize).expect("fixint 应可解码");
    assert_eq!(u16_decoded, Value::U8(5u8));

    // U128 / I128 写 bin8(16)，动态解码得到 Bytes。
    let u128_wire =
        encode_mp_(&Value::<Global>::U128(u128::MAX), config, 1usize).expect("U128 编码不应失败");
    let mut expected_u128 = vec![0xc4u8, 0x10u8];
    expected_u128.extend_from_slice(&[0xffu8; 16usize]);
    assert_eq!(u128_wire, expected_u128);
    let u128_decoded = decode_value_(&u128_wire, config, Global, 1usize).expect("bin16 应可解码");
    assert_eq!(u128_decoded, b_(&[0xffu8; 16usize]));

    let i128_wire =
        encode_mp_(&Value::<Global>::I128(-1i128), config, 1usize).expect("I128 编码不应失败");
    let mut expected_i128 = vec![0xc4u8, 0x10u8];
    expected_i128.extend_from_slice(&[0xffu8; 16usize]);
    assert_eq!(i128_wire, expected_i128);
    let i128_decoded = decode_value_(&i128_wire, config, Global, 1usize).expect("bin16 应可解码");
    assert_eq!(i128_decoded, b_(&[0xffu8; 16usize]));
}

/// 验证嵌套 seq/map 的顺序、空容器与 null 经 MP 往返保持。
/// Verify nested seq/map ordering, empty containers and null survive an MP
/// round-trip.
///
/// - 目标 / Goal：保序 map 的 entry 顺序与嵌套 seq/map 结构在往返后完全一致；
///   空 seq 与显式 null 保留。
///   / Ordered map entry order and nested seq/map structure are preserved; an
///   empty seq and explicit null survive.
/// - 手段 / Method：构造两层嵌套 map/seq（含空 seq 与 null），以 1 字节与整块
///   窗口编码/解码。
///   / Build two-level nested map/seq (with empty seq and null), encode/decode
///   with 1-byte and bulk windows.
/// - 判定 / Criteria：解码值与原值相等（`Value` 的 `PartialEq` 包含顺序）。
///   / Decoded values equal the original (order included in `Value` equality).
#[test]
fn value_nested_seq_map_order_roundtrip_() {
    let value = Value::Map(vec![
        (
            s_("users"),
            Value::Seq(vec![
                Value::Map(vec![
                    (s_("name"), s_("alice")),
                    (s_("age"), Value::U8(30u8)),
                ]),
                Value::Map(vec![(s_("name"), s_("bob")), (s_("age"), Value::U8(25u8))]),
            ]),
        ),
        (
            s_("meta"),
            Value::Map(vec![
                (s_("ok"), Value::Bool(true)),
                (s_("empty"), Value::Seq(Vec::new())),
            ]),
        ),
        (s_("nil"), Value::Null),
    ]);
    let config = config_();
    for window in [1usize, 64usize] {
        let bytes = encode_mp_(&value, config, window)
            .unwrap_or_else(|error| panic!("window={window} 嵌套编码失败：{error}"));
        let decoded = decode_value_(&bytes, config, Global, window)
            .unwrap_or_else(|error| panic!("window={window} 嵌套解码失败：{error}"));
        assert_eq!(decoded, value, "window={window} 嵌套往返结果不符");
    }
}

/// 验证 `Value` 的重复 key 策略（Error / First / Last）与 `Recording` 原样保留。
/// Verify `Value` duplicate-key policies (Error / First / Last) and that
/// `Recording` keeps duplicates verbatim.
///
/// - 目标 / Goal：同一 wire `{"dup": 1, "dup": 2}` 下，`Error` 报
///   `DuplicateField`；`First` 保留首次 entry；`Last` 保留首次位置并替换为最后
///   值；`Recording` 捕获两个 entry 并可在重编码后还原原 wire。
///   / For wire `{"dup": 1, "dup": 2}`, `Error` reports `DuplicateField`, `First`
///   keeps the first entry, `Last` keeps the first position with the last value,
///   and `Recording` retains both entries and re-encodes the original wire.
/// - 手段 / Method：手拼重复 key wire，分别按三种策略解码 `Value`，并用默认
///   配置捕获 `Recording` 后重编码。
///   / Hand-build duplicate-key wire, decode `Value` under three policies, and
///   capture/re-encode a `Recording` under the default config.
/// - 判定 / Criteria：错误种类/保留 entry/重编码字节均符合预期。
///   / Error kind, retained entries and re-encoded bytes all match expectations.
#[test]
fn value_duplicate_key_policies_and_recording_() {
    let wire = vec![
        0x82u8, 0xa3u8, b'd', b'u', b'p', 0x01u8, 0xa3u8, b'd', b'u', b'p', 0x02u8,
    ];
    let config = config_();

    let error = decode_value_(&wire, config, Global, 1usize)
        .expect_err("默认 DuplicatePolicy::Error 应报重复 key");
    assert_eq!(
        error.kind(),
        MpMessageDecodeKind::Message(TrMessageError::DuplicateField)
    );
    // 重复键在第二个 entry 的 value 完成后交付时才发现，定位到输入末尾。
    assert_eq!(error.sum(), wire.len(), "错误定位在第二个 entry 完成处");

    let first = decode_value_(&wire, dup_config_(DuplicatePolicy::First), Global, 1usize)
        .expect("First 策略应成功");
    assert_eq!(first, Value::Map(vec![(s_("dup"), Value::U8(1u8))]));

    let last = decode_value_(&wire, dup_config_(DuplicatePolicy::Last), Global, 1usize)
        .expect("Last 策略应成功");
    assert_eq!(last, Value::Map(vec![(s_("dup"), Value::U8(2u8))]));

    // Recording 不受重复策略影响：原样保留两个 entry，重编码还原原 wire。
    for window in [1usize, 64usize] {
        let recording = capture_recording_(&wire, config, Global, window)
            .unwrap_or_else(|error| panic!("window={window} Recording 捕获失败：{error}"));
        let RecordingNode::Map { entries, .. } = recording.root() else {
            panic!("记录根应为 map");
        };
        assert_eq!(entries.len(), 2usize, "Recording 必须保留重复 key");
        assert_eq!(
            entries[0usize].0.span(),
            Some(SourceSpan::new(1usize, 5usize)),
            "第一个重复 key 的 span"
        );
        assert_eq!(
            entries[0usize].1.span(),
            Some(SourceSpan::new(5usize, 6usize)),
            "第一个 value 的 span"
        );
        assert_eq!(
            entries[1usize].0.span(),
            Some(SourceSpan::new(6usize, 10usize)),
            "第二个重复 key 的 span"
        );
        assert_eq!(
            entries[1usize].1.span(),
            Some(SourceSpan::new(10usize, 11usize)),
            "第二个 value 的 span"
        );
        for (key_node, value_node) in entries.iter().cloned() {
            let RecordingNode::String { value, .. } = key_node else {
                panic!("key 应为字符串节点");
            };
            assert_eq!(value.as_str(), "dup");
            let RecordingNode::U8 { .. } = value_node else {
                panic!("value 应为 u8 节点");
            };
        }
        let reencoded = encode_mp_(&recording, config, window)
            .unwrap_or_else(|error| panic!("window={window} Recording 重编码失败：{error}"));
        assert_eq!(reencoded, wire, "window={window} 重编码应还原重复 key wire");
    }
}

/// 验证 `Recording` 捕获的逐节点 `SourceSpan` 与自定义 allocator 往返。
/// Verify per-node `SourceSpan`s captured by `Recording` and the custom-allocator
/// round-trip.
///
/// - 目标 / Goal：`{"a": [1, 2], "b": null}` 的每个节点（map/seq/标量/key/nil）
///   都带正确的绝对累计 span；1 字节窗口跨 feed 结果与整块一致；`Recording`
///   重编码还原原 wire；`Value <-> Recording` 互转正确；自定义 allocator 捕获
///   与重编码同样成功。
///   / Every node (map/seq/scalars/key/nil) of `{"a": [1, 2], "b": null}` carries
///   the correct absolute span; 1-byte window matches bulk; re-encoding restores
///   the wire; `Value <-> Recording` conversions work; custom allocator capture
///   and re-encoding succeed.
/// - 手段 / Method：用 `Recording<Global>` 与 `Recording<CountingAlloc>` 分别以
///   1 字节与整块窗口捕获同一段 wire，断言 span、值树、互转与重编码结果。
///   / Capture the same wire with `Recording<Global>` and
///   `Recording<CountingAlloc>` under 1-byte/bulk windows and assert spans,
///   value tree, conversions and re-encoding.
/// - 判定 / Criteria：span 序列/节点 span 与手算偏移一致；重编码字节等于原
///   wire；自定义 allocator 有实际分配。
///   / Spans match hand-computed offsets, re-encoded bytes equal the wire, and the
///   custom allocator performs allocations.
#[test]
fn recording_spans_reencode_and_custom_allocator_mp_() {
    // 0x82 | 0xa1 'a' | 0x92 0x01 0x02 | 0xa1 'b' | 0xc0
    let wire = vec![
        0x82u8, 0xa1u8, b'a', 0x92u8, 0x01u8, 0x02u8, 0xa1u8, b'b', 0xc0u8,
    ];
    let config = config_();
    let expected_value = Value::Map(vec![
        (s_("a"), Value::Seq(vec![Value::U8(1u8), Value::U8(2u8)])),
        (s_("b"), Value::Null),
    ]);

    for window in [1usize, 64usize] {
        let recording = capture_recording_(&wire, config, Global, window)
            .unwrap_or_else(|error| panic!("window={window} Recording 捕获失败：{error}"));
        assert_eq!(
            recording.root().span(),
            Some(SourceSpan::new(0usize, 9usize))
        );
        let RecordingNode::Map { entries, .. } = recording.root() else {
            panic!("记录根应为 map");
        };
        assert_eq!(entries.len(), 2usize);
        // key "a" -> [1, 2]
        assert_eq!(
            entries[0usize].0.span(),
            Some(SourceSpan::new(1usize, 3usize))
        );
        assert_eq!(
            entries[0usize].1.span(),
            Some(SourceSpan::new(3usize, 6usize))
        );
        let RecordingNode::Seq { items, .. } = &entries[0usize].1 else {
            panic!("首个 entry 的 value 应为 seq");
        };
        assert_eq!(items.len(), 2usize);
        assert_eq!(items[0usize].span(), Some(SourceSpan::new(4usize, 5usize)));
        assert_eq!(items[1usize].span(), Some(SourceSpan::new(5usize, 6usize)));
        // key "b" -> null
        assert_eq!(
            entries[1usize].0.span(),
            Some(SourceSpan::new(6usize, 8usize))
        );
        assert_eq!(
            entries[1usize].1.span(),
            Some(SourceSpan::new(8usize, 9usize))
        );

        // 重编码还原 wire；Value 互转一致。
        let reencoded = encode_mp_(&recording, config, window)
            .unwrap_or_else(|error| panic!("window={window} Recording 重编码失败：{error}"));
        assert_eq!(reencoded, wire, "window={window} 重编码应还原 wire");
        assert_eq!(recording.to_value(), expected_value);
        let from_value = Recording::from_value(&expected_value);
        assert_eq!(from_value.root().span(), None, "from_value 不携带 span");
        assert_eq!(from_value.to_value(), expected_value);
    }

    // 自定义 allocator 捕获、值转换与重编码。
    let alloc = CountingAlloc::new_();
    let mut seq_items = Vec::new_in(alloc.clone());
    seq_items.push(Value::U8(1u8));
    seq_items.push(Value::U8(2u8));
    let mut entries = Vec::new_in(alloc.clone());
    entries.push((
        Value::String(string_in("a", alloc.clone())),
        Value::Seq(seq_items),
    ));
    entries.push((Value::String(string_in("b", alloc.clone())), Value::Null));
    let expected_alloc_value = Value::Map(entries);
    for window in [1usize, 64usize] {
        let recording = capture_recording_(&wire, config, alloc.clone(), window)
            .unwrap_or_else(|error| panic!("window={window} 自定义 allocator 捕获失败：{error}"));
        assert_eq!(
            recording.root().span(),
            Some(SourceSpan::new(0usize, 9usize))
        );
        let converted = recording.to_value_in(alloc.clone());
        assert_eq!(
            converted, expected_alloc_value,
            "window={window} 值转换不符"
        );
        let reencoded = encode_mp_(&recording, config, window)
            .unwrap_or_else(|error| panic!("window={window} 自定义 allocator 重编码失败：{error}"));
        assert_eq!(reencoded, wire, "window={window} 重编码应还原 wire");
    }
    assert!(
        alloc.count_() > 0usize,
        "Recording 捕获必须通过自定义 allocator 分配"
    );
}

/// 验证 `Value<CountingAlloc>` 的 MP 往返使用自定义 allocator。
/// Verify the MP round-trip of `Value<CountingAlloc>` uses the custom allocator.
///
/// - 目标 / Goal：带 allocator 泛型的 `Value` 嵌套结构（字符串/字节串/seq/map）
///   在 1 字节窗口下往返一致，且解码确实通过传入的 allocator 分配。
///   / A nested `Value` with allocator-generic strings/bytes/seq/map round-trips
///   under a 1-byte window and decoding allocates through the supplied allocator.
/// - 手段 / Method：用 `CountingAlloc` 构造嵌套值，编码后在两种窗口下解码并比较；
///   检查分配计数。
///   / Build a nested value with `CountingAlloc`, encode, decode under two
///   windows, compare, and check the allocation count.
/// - 判定 / Criteria：往返相等；分配计数大于 0。
///   / Round-trip values are equal and the allocation count is non-zero.
#[test]
fn value_custom_allocator_mp_roundtrip_() {
    let alloc = CountingAlloc::new_();
    let mut seq_items = Vec::new_in(alloc.clone());
    seq_items.push(Value::String(string_in("denco", alloc.clone())));
    seq_items.push(Value::Bytes(bytes_in(&[1u8, 2u8], alloc.clone())));
    let mut entries = Vec::new_in(alloc.clone());
    entries.push((
        Value::String(string_in("items", alloc.clone())),
        Value::Seq(seq_items),
    ));
    entries.push((
        Value::String(string_in("ok", alloc.clone())),
        Value::Bool(true),
    ));
    let value = Value::Map(entries);
    let config = config_();

    let bytes = encode_mp_(&value, config, 1usize).expect("自定义 allocator 编码不应失败");
    for window in [1usize, 64usize] {
        let decoded = decode_value_(&bytes, config, alloc.clone(), window)
            .unwrap_or_else(|error| panic!("window={window} 自定义 allocator 解码失败：{error}"));
        assert_eq!(decoded, value, "window={window} 自定义 allocator 往返不符");
    }
    assert!(
        alloc.count_() > 0usize,
        "Value 解码必须通过自定义 allocator 分配"
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// typed 子机 Recording 重放
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 叶子记录：标量字段（u16 / String / bool）覆盖 leaf 子机。
/// Leaf record: scalar fields covering leaf sub-machines.
#[derive(Debug, PartialEq, Encode, Decode)]
struct LeafRecord {
    port_: u16,
    name_: String,
    active_: bool,
}

/// 枚举记录：unit / newtype / struct-variant 三种形状。
/// Enum record: unit / newtype / struct-variant shapes.
#[derive(Debug, PartialEq, Encode, Decode)]
enum ShapeRecord {
    Unit,
    Num(u32),
    Named { width_: u16, height_: u16 },
}

/// 综合记录：struct / map / enum / Option / seq / leaf 全覆盖。
/// Composite record covering struct / map / enum / Option / seq / leaf.
#[derive(Debug, PartialEq, Encode, Decode)]
struct DocRecord {
    id_: u16,
    title_: String,
    tags_: Vec<u16>,
    maybe_: Option<u32>,
    leaf_: LeafRecord,
    shape_: ShapeRecord,
    scores_: BTreeMap<String, u32>,
}

/// 单字段记录：用于构造「捕获成功、typed 重放类型不符」的错误偏移用例。
/// Single-field record for the capture-succeeds / replay-type-mismatch offset case.
#[derive(Debug, PartialEq, Encode, Decode)]
struct TinyRecord {
    port_: u16,
}

/// 验证 Recording 捕获后重放给 typed 子机（struct/map/enum/Option/seq/leaf）。
/// Verify a captured `Recording` replays into a typed sub-machine covering
/// struct/map/enum/Option/seq/leaf.
///
/// - 目标 / Goal：`DocRecord` 的完整 wire 被 `Recording` 捕获（带 span）后，
///   重放给全新 `DocRecord` parser 得到相等值；覆盖 Some/None、unit/newtype/
///   struct variant、嵌套 struct、seq、BTreeMap 与叶子标量。
///   / The complete `DocRecord` wire is captured (with spans) and replayed into a
///   fresh `DocRecord` parser with equal output, covering Some/None, all enum
///   variant shapes, nested struct, seq, BTreeMap and leaf scalars.
/// - 手段 / Method：对三种样本分别以 1 字节与整块窗口编码 → 捕获 Recording →
///   `replay_into` 重放，并比较输出。
///   / For three samples: encode (1-byte/bulk), capture a `Recording`, replay with
///   `replay_into`, and compare outputs.
/// - 判定 / Criteria：重放输出等于原值；捕获的根 span 覆盖整段 wire；两种窗口
///   一致。
///   / Replayed output equals the original, the captured root span covers the
///   whole wire, and both windows agree.
#[test]
fn recording_replays_into_typed_submachine_mp_() {
    let base_leaf = || LeafRecord {
        port_: 8080u16,
        name_: String::from("leaf"),
        active_: true,
    };
    let samples = vec![
        DocRecord {
            id_: 7u16,
            title_: String::from("denco"),
            tags_: vec![1u16, 2u16, 3u16],
            maybe_: Some(9u32),
            leaf_: base_leaf(),
            shape_: ShapeRecord::Named {
                width_: 640u16,
                height_: 480u16,
            },
            scores_: BTreeMap::from([(String::from("a"), 1u32), (String::from("b"), 2u32)]),
        },
        DocRecord {
            id_: 8u16,
            title_: String::from("no-option"),
            tags_: Vec::new(),
            maybe_: None,
            leaf_: LeafRecord {
                port_: 0u16,
                name_: String::from(""),
                active_: false,
            },
            shape_: ShapeRecord::Unit,
            scores_: BTreeMap::new(),
        },
        DocRecord {
            id_: 9u16,
            title_: String::from("num"),
            tags_: vec![42u16],
            maybe_: Some(0u32),
            leaf_: base_leaf(),
            shape_: ShapeRecord::Num(123u32),
            scores_: BTreeMap::from([(String::from("only"), 7u32)]),
        },
    ];
    let config = config_();
    for sample in samples {
        for window in [1usize, 64usize] {
            let wire = encode_mp_(&sample, config, window)
                .unwrap_or_else(|error| panic!("window={window} typed 编码失败：{error}"));
            let recording = capture_recording_(&wire, config, Global, window)
                .unwrap_or_else(|error| panic!("window={window} Recording 捕获失败：{error}"));
            assert_eq!(
                recording.root().span(),
                Some(SourceSpan::new(0usize, wire.len())),
                "window={window} 根 span 应覆盖整段 wire"
            );
            let parser = DocRecord::decoder_with_ctx(DecodeCtx::value(config.message, Global));
            let replayed: DocRecord = replay_into(parser, &recording)
                .unwrap_or_else(|error| panic!("window={window} 重放失败：{error}"));
            assert_eq!(replayed, sample, "window={window} 重放结果不符");
        }
    }
}

/// 验证 typed 重放失败时错误附件保留记录节点的原始偏移。
/// Verify a failed typed replay keeps the recorded node's original offset in the
/// error attachment.
///
/// - 目标 / Goal：动态捕获不校验 schema，把 `u16` 字段位置记录成字符串后，
///   重放给 `TinyRecord` 报 `WrongType`，附件 `offset` 等于原值在 wire 中的
///   起始累计偏移。
///   / Dynamic capture records a string where `TinyRecord::port` expects `u16`;
///   replay reports `WrongType` with attachment offset equal to the value's
///   original cumulative start offset in the wire.
/// - 手段 / Method：编码 `TinyRecord { port_: 1 }` 得到合法 wire，把最后一个值
///   字节替换成 fixstr `"x"`；捕获 Recording 并检查值节点 span；重放并读取
///   错误附件。
///   / Encode `TinyRecord { port_: 1 }`, replace the final value byte with fixstr
///   `"x"`, capture and inspect the value node span, then replay and read the
///   error attachment.
/// - 判定 / Criteria：捕获节点的 span 为 `[value_start, value_start + 2)`；重放
///   错误为 `WrongType` 且 `attachment().offset() == Some(value_start)`。
///   / The captured span is `[value_start, value_start + 2)`; replay reports
///   `WrongType` with `attachment().offset() == Some(value_start)`.
#[test]
fn recording_replay_error_keeps_original_offset_() {
    let config = config_();
    let valid =
        encode_mp_(&TinyRecord { port_: 1u16 }, config, 64usize).expect("TinyRecord 编码不应失败");
    let value_start = valid.len() - 1usize;
    assert_eq!(valid.last(), Some(&0x01u8), "u16(1) 的最小表示为 fixint 1");

    let mut wrong_wire = valid[..value_start].to_vec();
    wrong_wire.extend_from_slice(&[0xa1u8, b'x']);
    let recording = capture_recording_(&wrong_wire, config, Global, 64usize)
        .expect("动态捕获不校验 schema，应成功记录错误类型值");
    let RecordingNode::Map { entries, .. } = recording.root() else {
        panic!("记录根应为 struct map");
    };
    let (_, value_node) = &entries[0usize];
    assert_eq!(
        value_node.span(),
        Some(SourceSpan::new(value_start, value_start + 2usize)),
        "记录节点 span 应为原字符串值区间"
    );

    let parser = TinyRecord::decoder_with_ctx(DecodeCtx::value(config.message, Global));
    let replayed: Result<TinyRecord, TrMessageError> = replay_into(parser, &recording);
    let error = replayed.expect_err("字符串不能重放为 u16 字段");
    assert_eq!(error, TrMessageError::WrongType);
    let attachment = error.attachment().expect("重放失败应附原偏移");
    assert_eq!(attachment.offset(), Some(value_start));
}

/// 验证动态动作路径下 `NeedAny*` 与 `SourceSpan` 经 `Recording` 完整可观测。
/// Verify `NeedAny*` and `SourceSpan` on the dynamic path are fully observable
/// through a `Recording`.
///
/// - 目标 / Goal：数组 `[1, "hi"]` 的捕获走 `NeedAny` / `NeedAnyElemOrEnd`；
///   `Recording` 根节点 span 为 `[0, 5)`，两个元素 span 分别为 `[1, 2)` 与
///   `[2, 5)`；同一 wire 用 `Value` 解码得到相同语义树（`Value` 不保留 span）。
///   / Capturing `[1, "hi"]` uses `NeedAny` / `NeedAnyElemOrEnd`; the Recording
///   root span is `[0, 5)` and element spans are `[1, 2)` / `[2, 5)`; decoding the
///   same wire as `Value` yields the same semantic tree (without spans).
/// - 手段 / Method：以 1 字节与整块窗口分别捕获 `Recording` 并解码 `Value`。
///   / Capture a `Recording` and decode a `Value` under 1-byte/bulk windows.
/// - 判定 / Criteria：span 与值树均等于手算期望；两种窗口一致。
///   / Spans and value trees equal the hand-computed expectations under both
///   windows.
#[test]
fn need_any_source_span_through_recording_mp_() {
    // 0x92 | 0x01 | 0xa2 'h' 'i'
    let wire = vec![0x92u8, 0x01u8, 0xa2u8, b'h', b'i'];
    let config = config_();
    let expected_value = Value::Seq(vec![Value::U8(1u8), s_("hi")]);
    for window in [1usize, 64usize] {
        let recording = capture_recording_(&wire, config, Global, window)
            .unwrap_or_else(|error| panic!("window={window} 动态捕获失败：{error}"));
        assert_eq!(
            recording.root().span(),
            Some(SourceSpan::new(0usize, 5usize)),
            "window={window} 根数组 span"
        );
        let RecordingNode::Seq { items, .. } = recording.root() else {
            panic!("记录根应为 seq");
        };
        assert_eq!(items.len(), 2usize);
        assert_eq!(items[0usize].span(), Some(SourceSpan::new(1usize, 2usize)));
        assert_eq!(items[1usize].span(), Some(SourceSpan::new(2usize, 5usize)));
        assert_eq!(recording.to_value(), expected_value);

        let decoded = decode_value_(&wire, config, Global, window)
            .unwrap_or_else(|error| panic!("window={window} Value 解码失败：{error}"));
        assert_eq!(decoded, expected_value);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 能力标记
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `MpFormatConfig` 实现 `abs_denco::dynamic::DecodeAny`。
/// Verify `MpFormatConfig` implements `abs_denco::dynamic::DecodeAny`.
///
/// - 目标 / Goal：MP 格式配置在 `dynamic` feature 下满足 `DecodeAny` 能力约束，
///   可用于要求自描述格式的泛型动态 API。
///   / Under the `dynamic` feature the MP config satisfies the `DecodeAny`
///   capability bound usable by generic self-describing dynamic APIs.
/// - 手段 / Method：用泛型函数 `assert_decode_any_::<T>()` 对 `MpFormatConfig`
///   做编译期检查。
///   / Use a generic `assert_decode_any_::<T>()` helper as a compile-time check
///   for `MpFormatConfig`.
/// - 判定 / Criteria：编译通过即满足约束（运行期无额外断言）。
///   / Compilation succeeding is the criterion (no runtime assertions).
#[test]
fn mp_format_config_implements_decode_any_() {
    fn assert_decode_any_<T: DecodeAny>() {}
    assert_decode_any_::<MpFormatConfig>();
}
