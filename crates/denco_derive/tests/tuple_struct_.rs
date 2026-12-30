//! tuple struct（`struct Pair(T0, T1, ...)`）derive 生成物的端到端测试。
//!
//! 覆盖字段序列 wire 的关键路径：
//!
//! * JSON 数组 / MessagePack 数组的精确字节与 1 字节窗口往返；
//! * `Option<T>` 字段在位置序列中始终占位（`None` 写显式 null，不受
//!   `OptionRepr::Absent` 影响）；
//! * 空 / 单字段 tuple struct；跳过的字段与 `PhantomData` 字段；
//! * 嵌套用户类型（tuple struct 作为具名字段 / `Option` / `Vec` 元素）、
//!   enum、自由 map、容器、字段适配器与泛型委托；
//! * arena 借用输出（`denco_decoder_in`）与自定义 allocator；
//! * JSON 与 MP 三种 struct 布局、真实异步驱动；
//! * 错误路径（MP 计数不符 / JSON 形状错误）。
//!
//! End-to-end tests for the derived tuple-struct codec: exact JSON / MP wire for
//! positional field sequences, `Option` null placeholders, skipped fields,
//! nested user types, adapters, generic delegation, arena borrowing, custom
//! allocators, all three MP struct layouts, the async driver, and error paths.

use core::{alloc::Allocator, marker::PhantomData};
use std::{alloc::Global, collections::BTreeMap, net::IpAddr};

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    adapters::{DisplayFromStr, Hex},
    de::{TrDecodeMachine, TrDecoder},
    en::{TrEncodeMachine, TrEncoder},
    message::{DecodeCtx, MessageConfig, OptionRepr, TrDecode, TrEncode, TrMessageError},
};
use bumpalo::Bump;
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig, MpMessageDecodeKind};

#[allow(dead_code)]
#[path = "../../json_denco/tests/support/mod.rs"]
mod support;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 嵌套用户类型（具名 struct）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Inner {
    id: u32,
    name: String,
}

/// 嵌套 enum：覆盖 unit / tuple / struct 三种 variant。
#[derive(Debug, PartialEq, Encode, Decode)]
enum Color {
    Red,
    Rgb(u8, u8, u8),
    Named { hex: String },
}

/// 精确字节断言用的小 tuple struct：leaf + `Option` 位置 + String + 序列。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Wire(u32, Option<u16>, String, Vec<u32>);

/// 综合 tuple struct：`Option` 叶子 / `Option` 容器 / 嵌套用户类型 / map /
/// enum，并带 `#[denco(skip)]` 与 `PhantomData` 字段。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Sample(
    u32,
    Option<u16>,
    Option<Vec<u32>>,
    Option<Inner>,
    Vec<Inner>,
    BTreeMap<String, u32>,
    Color,
    #[denco(skip)] u16,
    PhantomData<u8>,
);

/// 跳过字段位于中间时，后续字段仍按原声明顺序占 wire 位置。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Skipped(u32, #[denco(skip)] u16, PhantomData<u8>, String);

/// 字段级适配器：`Hex`（Bytes → 字符串）与 `DisplayFromStr`（IpAddr → 字符串）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Adapted(
    #[denco(as = Hex)] Vec<u8>,
    #[denco(as = DisplayFromStr)] IpAddr,
);

/// 泛型委托字段：`B` 的 wire 由 `B::decoder_with_ctx` / `B::encoder_with_ctx`
/// 构造的子机决定。
#[derive(Debug, PartialEq, Encode, Decode)]
struct GenericTuple<B: TrEncode + TrDecode>(u32, B);

/// 作为父类型字段 / 容器元素出现的 tuple struct。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Pair(u32, Option<String>);

/// 具名 struct 包含 tuple struct 字段（单值 / Option / Vec 元素）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Outer {
    pair: Pair,
    opt_pair: Option<Pair>,
    pairs: Vec<Pair>,
}

/// 单字段 tuple struct：按 1 元组编码为单元素序列。
#[derive(Debug, PartialEq, Encode, Decode)]
struct SingleTuple(u16);

/// 无字段 tuple struct：编码为空序列。
#[derive(Debug, PartialEq, Encode, Decode)]
struct EmptyTuple();

/// `Option` 叶子字段的单元素 tuple struct。
#[derive(Debug, PartialEq, Encode, Decode)]
struct SingleOpt(Option<u16>);

/// `Option` 容器字段的单元素 tuple struct。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OptContainer(Option<Vec<u32>>);

/// arena 借用输出：`&'a str` / `Option<&'a str>` / `&'a [u64]` + allocator witness。
#[derive(Encode, Decode)]
struct BorrowTuple<'a, A: Allocator>(&'a str, Option<&'a str>, &'a [u64], PhantomData<A>);

/// 自定义 allocator 容器：`Vec<T, A>` / `Option<Vec<u8, A>>` / `String<A>`。
#[derive(Encode, Decode)]
struct ArenaTuple<A: Allocator>(Vec<u64, A>, Option<Vec<u8, A>>, abs_str::String<A>);

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 1 字节输出窗口的同步编码。
/// Encode with a 1-byte output window in sync mode.
fn encode_1byte_<E, T>(mut encoder: E) -> Vec<u8>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1usize];
        match machine.feed(&mut tx).expect("编码不应失败") {
            abs_denco::en::EncodeMachineStatus::Progress { written, .. } => {
                assert!(written > 0usize, "1 字节窗口下编码必须前进");
                out.extend_from_slice(&tx[..written]);
            }
            abs_denco::en::EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

/// 1 字节输入窗口的同步解码。
/// Decode with a 1-byte input window in sync mode.
fn decode_1byte_<D, T>(mut decoder: D, bytes: &[u8]) -> Result<D::Output, D::Error>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    {
        let mut machine = decoder.machine();
        let mut pos = 0usize;
        loop {
            let end = (pos + 1usize).min(bytes.len());
            match machine.feed(&bytes[pos..end])? {
                abs_denco::de::DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && end < bytes.len() {
                        panic!("输入未耗尽时解码必须前进");
                    }
                    pos += read;
                }
                abs_denco::de::DecodeMachineStatus::Success { .. } => break,
            }
        }
    }
    decoder
        .try_into_output()
        .map_err(|_| panic!("Success 后必须能取走输出"))
}

/// 把 async future 在栈上轮询到就绪。
/// Poll an async future to readiness on the stack.
fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0usize..16384usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 16384 次轮询内仍未就绪");
}

/// JSON 1 字节窗口编码 + `TrDecode` 上下文解码往返（`Alloc = Global`）。
/// JSON 1-byte-window encode plus `TrDecode` context decode round-trip (`Alloc = Global`).
fn json_roundtrip_global_<T>(value: &T, config: JsonFormatConfig) -> Vec<u8>
where
    T: TrEncode + TrDecode<Alloc = Global> + PartialEq + core::fmt::Debug + 'static,
{
    let bytes = encode_1byte_(JsonEncoder::new(
        <T as TrEncode>::encoder_with_ctx(value, config.message),
        config,
    ));
    let parser = T::decoder_with_ctx(DecodeCtx::value(config.message, Global));
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, T>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(&decoded, value);
    bytes
}

/// MP 1 字节窗口编码 + `TrDecode` 上下文解码往返（`Alloc = Global`）。
/// MP 1-byte-window encode plus `TrDecode` context decode round-trip (`Alloc = Global`).
fn mp_roundtrip_global_<T>(value: &T, config: MpFormatConfig) -> Vec<u8>
where
    T: TrEncode + TrDecode<Alloc = Global> + PartialEq + core::fmt::Debug + 'static,
{
    let bytes = encode_1byte_(MpEncoder::new(
        <T as TrEncode>::encoder_with_ctx(value, config.message),
        config,
    ));
    let parser = T::decoder_with_ctx(DecodeCtx::value(config.message, Global));
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, T>(decoder, &bytes).expect("MP 解码不应失败");
    assert_eq!(&decoded, value);
    bytes
}

/// 紧凑 JSON 配置（`OptionRepr::Absent`）。
fn json_config_() -> JsonFormatConfig {
    JsonFormatConfig::compact_default()
}

/// 与默认配置相同、但 `OptionRepr::Null` 的 JSON 配置。
fn json_null_config_() -> JsonFormatConfig {
    JsonFormatConfig::new(MessageConfig {
        option_repr: OptionRepr::Null,
        ..json_config_().message
    })
}

/// MP 三种 struct 布局配置（Array 布局用 `OptionRepr::Null`）。
fn mp_configs_() -> Vec<MpFormatConfig> {
    vec![
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::map_name_default(),
        MpFormatConfig::array_default().with_option_repr(OptionRepr::Null),
    ]
}

/// 构造综合样例（指定颜色与 `Option` 形态）。
fn sample_(color: Color, optional: bool) -> Sample {
    let inner = || Inner {
        id: 5u32,
        name: String::from("n"),
    };
    let mut map = BTreeMap::new();
    map.insert(String::from("a"), 1u32);
    Sample(
        9u32,
        optional.then_some(7u16),
        optional.then_some(vec![1u32, 2u32]),
        optional.then(inner),
        vec![inner()],
        map,
        color,
        0u16,
        PhantomData,
    )
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 下 tuple struct 的精确数组文本与解码往返。
/// Verify the exact JSON array text and decode round-trip of tuple structs.
///
/// - 目标 / Goal：tuple struct 按字段声明顺序写成 JSON 数组；`Option` 的
///   `Some`/`None` 分别是值 / `null`。
///   / Tuple structs write a JSON array in declaration order; `Option` values are
///   the value or `null`.
/// - 手段 / Method：1 字节窗口编码 `Wire` 的 None / Some 两个样例并逐字节比较，
///   再用 `TrDecode` 上下文 1 字节窗口解码。
///   / Encode None/Some `Wire` samples with 1-byte windows, compare bytes, then
///   decode with the `TrDecode` context.
/// - 判定 / Criteria：文本与预期完全一致；解码结果等于原值。
///   / Text matches exactly and decoding returns the original value.
#[test]
fn tuple_json_wire_and_roundtrip_() {
    let config = json_config_();
    let none = Wire(7u32, None, String::from("hi"), vec![1u32, 2u32]);
    let bytes = json_roundtrip_global_(&none, config);
    assert_eq!(bytes.as_slice(), br#"[7,null,"hi",[1,2]]"#);
    let some = Wire(7u32, Some(300u16), String::from("hi"), vec![1u32, 2u32]);
    let bytes = json_roundtrip_global_(&some, config);
    assert_eq!(bytes.as_slice(), br#"[7,300,"hi",[1,2]]"#);
}

/// 验证 MP 下 tuple struct 的精确数组字节与解码往返。
/// Verify the exact MP array bytes and decode round-trip of tuple structs.
///
/// - 目标 / Goal：tuple struct 的 wire 是 MP 数组；`Option<u16>` 的 `Some(300)`
///   写成 uint16、`None` 写成 nil。
///   / The wire is an MP array; `Option<u16>` writes uint16 for `Some(300)` and
///   nil for `None`.
/// - 手段 / Method：用 `map_tag_default()` 以 1 字节窗口编码，逐字节与手算
///   wire 比较，再 1 字节窗口解码。
///   / Encode with `map_tag_default()` through 1-byte windows, compare against
///   hand-built wire, then decode with 1-byte windows.
/// - 判定 / Criteria：字节完全一致；解码结果等于原值。
///   / Bytes match exactly and decoding returns the original value.
#[test]
fn tuple_mp_wire_and_roundtrip_() {
    let config = MpFormatConfig::map_tag_default();
    let none = Wire(7u32, None, String::from("hi"), vec![1u32, 2u32]);
    let bytes = mp_roundtrip_global_(&none, config);
    assert_eq!(
        bytes,
        vec![0x94, 0x07, 0xc0, 0xa2, b'h', b'i', 0x92, 0x01, 0x02]
    );
    let some = Wire(7u32, Some(300u16), String::from("hi"), vec![1u32, 2u32]);
    let bytes = mp_roundtrip_global_(&some, config);
    assert_eq!(
        bytes,
        vec![
            0x94, 0x07, 0xcd, 0x01, 0x2c, 0xa2, b'h', b'i', 0x92, 0x01, 0x02
        ]
    );
}

/// 验证单字段 / 无字段 tuple struct 的数组形状。
/// Verify the array shape of single-field and zero-field tuple structs.
///
/// - 目标 / Goal：`struct W(T)` 是单元素数组（非 serde 的 newtype 透明形状）；
///   `struct E()` 是空数组。
///   / `struct W(T)` is a one-element array (not serde's transparent newtype);
///   `struct E()` is an empty array.
/// - 手段 / Method：JSON 与 MP 各编码一次并解码往返。
///   / Encode and decode each type once in JSON and in MP.
/// - 判定 / Criteria：JSON 为 `[300]` / `[]`；MP 为 fixarray(1) + uint16 /
///   fixarray(0)；往返一致。
///   / JSON is `[300]` / `[]`; MP is fixarray(1) + uint16 / fixarray(0); round-trips.
#[test]
fn tuple_single_and_empty_() {
    let config = json_config_();
    assert_eq!(
        json_roundtrip_global_(&SingleTuple(300u16), config).as_slice(),
        br#"[300]"#
    );
    assert_eq!(
        json_roundtrip_global_(&EmptyTuple(), config).as_slice(),
        b"[]"
    );
    let mp = MpFormatConfig::map_tag_default();
    assert_eq!(
        mp_roundtrip_global_(&SingleTuple(300u16), mp),
        vec![0x91, 0xcd, 0x01, 0x2c]
    );
    assert_eq!(mp_roundtrip_global_(&EmptyTuple(), mp), vec![0x90]);
}

/// 验证 tuple 位置上的 `Option` 始终占位：`None` 写显式 null，解码接受 null。
/// Verify `Option` slots always take a position: `None` writes null and decodes it.
///
/// - 目标 / Goal：`OptionRepr::Absent` 下具名 struct 会省略 `None`，但 tuple
///   struct 的固定位置不能省略；叶子与容器型 `Option` 的 `None` 都写 null，
///   且解码端在两种 `OptionRepr` 下都接受该位置的 null。
///   / Named structs omit `None` under `OptionRepr::Absent`, but fixed tuple
///   positions cannot; both leaf and container `Option::None` write null, and the
///   decoder accepts that null under both `OptionRepr` modes.
/// - 手段 / Method：在 `Absent` 与 `Null` 配置下分别 JSON / MP 往返
///   `SingleOpt` 与 `OptContainer`，并直接解码 `[null]` / `[null]`。
///   / Round-trip `SingleOpt` and `OptContainer` in JSON and MP under both
///   `Absent` and `Null`, and decode `[null]` / `[null]` directly.
/// - 判定 / Criteria：两种配置的字节都是 `[null]`；`Some` 写成值；直接解码
///   `[null]` 得 `None`。
///   / Both configs produce `[null]`; `Some` yields the value; direct `[null]`
///   decoding yields `None`.
#[test]
fn tuple_option_position_semantics_() {
    for config in [json_config_(), json_null_config_()] {
        assert_eq!(
            json_roundtrip_global_(&SingleOpt(None), config).as_slice(),
            br#"[null]"#
        );
        assert_eq!(
            json_roundtrip_global_(&SingleOpt(Some(300u16)), config).as_slice(),
            br#"[300]"#
        );
        assert_eq!(
            json_roundtrip_global_(&OptContainer(None), config).as_slice(),
            br#"[null]"#
        );
        assert_eq!(
            json_roundtrip_global_(&OptContainer(Some(vec![1u32, 2u32])), config).as_slice(),
            br#"[[1,2]]"#
        );
    }
    for config in [
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::map_tag_default().with_option_repr(OptionRepr::Null),
    ] {
        assert_eq!(
            mp_roundtrip_global_(&SingleOpt(None), config),
            vec![0x91, 0xc0]
        );
        assert_eq!(
            mp_roundtrip_global_(&SingleOpt(Some(300u16)), config),
            vec![0x91, 0xcd, 0x01, 0x2c]
        );
        assert_eq!(
            mp_roundtrip_global_(&OptContainer(None), config),
            vec![0x91, 0xc0]
        );
        assert_eq!(
            mp_roundtrip_global_(&OptContainer(Some(vec![1u32, 2u32])), config),
            vec![0x91, 0x92, 0x01, 0x02]
        );
    }
    // 显式解码 `[null]`：`Absent` 配置下也接受。
    let config = json_config_();
    let parser = SingleOpt::denco_decoder(&config.message);
    let decoded = decode_1byte_::<_, SingleOpt>(JsonDecoder::new(parser, config), b"[null]")
        .expect("tuple 位置上的 null 必须被接受");
    assert_eq!(decoded, SingleOpt(None));
}

/// 验证跳过字段 / `PhantomData` 不上 wire，且不破坏后续位置。
/// Verify skipped and `PhantomData` fields stay off-wire without shifting later slots.
///
/// - 目标 / Goal：`#[denco(skip)]` 与 `PhantomData` 字段不占数组位置，解码时
///   填回 `Default::default()`。
///   / Skipped and `PhantomData` fields occupy no array slot and decode back to
///   `Default::default()`.
/// - 手段 / Method：编码 `Skipped(7, 123, PhantomData, "x")`，比较 JSON 字节并
///   解码；同时编码带两个跳过字段的 `Sample`。
///   / Encode `Skipped(7, 123, PhantomData, "x")`, compare JSON bytes and decode;
///   also encode a `Sample` carrying two skipped fields.
/// - 判定 / Criteria：`Skipped` 的 JSON 为 `[7,"x"]`；解码后跳过字段为 0；
///   `Sample` 的 JSON 只有 7 个元素。
///   / `Skipped` JSON is `[7,"x"]` and its skipped field decodes as 0; `Sample`
///   JSON has exactly 7 elements.
#[test]
fn tuple_skipped_and_phantom_fields_() {
    let config = json_config_();
    // 跳过字段的值不参与 wire：带非默认值的样例与带默认值的样例编码字节相同。
    let with_ignored = Skipped(7u32, 123u16, PhantomData, String::from("x"));
    let ignored_bytes = encode_1byte_(JsonEncoder::new(
        with_ignored.denco_encoder(&config.message),
        config,
    ));
    let value = Skipped(7u32, 0u16, PhantomData, String::from("x"));
    let bytes = json_roundtrip_global_(&value, config);
    assert_eq!(bytes.as_slice(), br#"[7,"x"]"#);
    assert_eq!(ignored_bytes.as_slice(), br#"[7,"x"]"#);
    let decoded = {
        let parser = Skipped::denco_decoder(&config.message);
        decode_1byte_::<_, Skipped>(JsonDecoder::new(parser, config), &bytes)
            .expect("跳过字段解码不应失败")
    };
    assert_eq!(decoded.0, 7u32);
    assert_eq!(decoded.1, 0u16);
    assert_eq!(decoded.3, "x");

    let sample = sample_(Color::Red, true);
    let bytes = json_roundtrip_global_(&sample, config);
    assert_eq!(
        bytes.as_slice(),
        br#"[9,7,[1,2],{"id":5,"name":"n"},[{"id":5,"name":"n"}],{"a":1},["Red",null]]"#
    );
}

/// 验证字段适配器与泛型委托在 tuple 字段位置上工作。
/// Verify field adapters and generic delegation work in tuple field positions.
///
/// - 目标 / Goal：`Hex` / `DisplayFromStr` 适配器字段与泛型委托字段 `B` 在
///   tuple struct 中按与具名 struct 相同的方式接入子机。
///   / `Hex` / `DisplayFromStr` adapter fields and a delegated generic `B` wire
///   their child machines just like in named structs.
/// - 手段 / Method：JSON / MP 往返 `Adapted` 与 `GenericTuple<Inner>`，并分别
///   走 `TrDecode` 上下文与旧 inherent 入口解码。
///   / Round-trip `Adapted` and `GenericTuple<Inner>` in JSON and MP, decoding
///   through both the `TrDecode` context and the old inherent entry.
/// - 判定 / Criteria：`Adapted` JSON 为 `["abcd","127.0.0.1"]`；`GenericTuple`
///   JSON 为 `[3,{"id":5,"name":"n"}]`；两种入口结果一致。
///   / `Adapted` JSON is `["abcd","127.0.0.1"]`; `GenericTuple` JSON is
///   `[3,{"id":5,"name":"n"}]`; both entries agree.
#[test]
fn tuple_adapters_and_delegate_() {
    let config = json_config_();
    let adapted = Adapted(vec![0xabu8, 0xcdu8], "127.0.0.1".parse::<IpAddr>().unwrap());
    let bytes = json_roundtrip_global_(&adapted, config);
    assert_eq!(bytes.as_slice(), br#"["abcd","127.0.0.1"]"#);
    let mp = MpFormatConfig::map_tag_default();
    mp_roundtrip_global_(&adapted, mp);

    let wrapped = GenericTuple(
        3u32,
        Inner {
            id: 5u32,
            name: String::from("n"),
        },
    );
    let bytes = json_roundtrip_global_(&wrapped, config);
    assert_eq!(bytes.as_slice(), br#"[3,{"id":5,"name":"n"}]"#);
    mp_roundtrip_global_(&wrapped, mp);

    // 旧 inherent 入口（0 allocator + Global 子机）同样可用。
    let parser = GenericTuple::<Inner>::denco_decoder(&config.message);
    let decoded = decode_1byte_::<_, GenericTuple<Inner>>(JsonDecoder::new(parser, config), &bytes)
        .expect("旧入口解码不应失败");
    assert_eq!(decoded, wrapped);
}

/// 验证 tuple struct 作为具名 struct 字段、`Option` 与 `Vec` 元素。
/// Verify tuple structs as named-struct fields, `Option`s and `Vec` elements.
///
/// - 目标 / Goal：嵌套用户类型组合经子类型 inherent 入口工作，且 tuple 的
///   `Option` 位置仍写 null。
///   / Nested user-type composition works through the child type's inherent
///   entry, and tuple `Option` slots still write null.
/// - 手段 / Method：JSON / MP 往返 `Outer` 的 Some / None 两个样例。
///   / Round-trip two `Outer` samples (with and without `Option::Some`) in JSON
///   and MP.
/// - 判定 / Criteria：JSON 文本与预期一致；MP MapTag 往返一致。
///   / JSON text matches and MP MapTag round-trips.
#[test]
fn tuple_nested_in_named_struct_and_containers_() {
    let config = json_config_();
    let outer = Outer {
        pair: Pair(1u32, Some(String::from("x"))),
        opt_pair: Some(Pair(2u32, None)),
        pairs: vec![Pair(3u32, Some(String::from("y"))), Pair(4u32, None)],
    };
    let bytes = json_roundtrip_global_(&outer, config);
    assert_eq!(
        bytes.as_slice(),
        br#"{"pair":[1,"x"],"opt_pair":[2,null],"pairs":[[3,"y"],[4,null]]}"#
    );
    mp_roundtrip_global_(&outer, MpFormatConfig::map_tag_default());

    let empty = Outer {
        pair: Pair(1u32, None),
        opt_pair: None,
        pairs: Vec::new(),
    };
    let bytes = json_roundtrip_global_(&empty, config);
    assert_eq!(bytes.as_slice(), br#"{"pair":[1,null],"pairs":[]}"#);
    mp_roundtrip_global_(&empty, MpFormatConfig::map_tag_default());
}

/// 验证综合 tuple struct 在 JSON 与 MP 三种 struct 布局下的往返。
/// Verify the comprehensive tuple struct in JSON and all three MP layouts.
///
/// - 目标 / Goal：tuple struct 内嵌命名 struct / enum / map / 容器，在 JSON 与
///   MP `MapTag` / `MapName` / `Array` 三种布局下都能编码并解回原值。
///   / A tuple struct embedding a named struct, enum, map and containers
///   round-trips in JSON and all MP struct layouts.
/// - 手段 / Method：构造 Some / None 两种样例，遍历 JSON 与三种 MP 配置做
///   1 字节窗口往返，并校验 JSON 精确文本。
///   / Build Some/None samples, round-trip them across JSON and all MP configs
///   with 1-byte windows, and check the exact JSON text.
/// - 判定 / Criteria：全部往返等于原值；JSON 文本与预期一致。
///   / Every round-trip equals the input and the JSON text matches.
#[test]
fn tuple_sample_json_and_mp_layouts_() {
    let config = json_config_();
    for color in [Color::Red, Color::Rgb(1u8, 2u8, 3u8)] {
        let sample = sample_(color, true);
        let bytes = json_roundtrip_global_(&sample, config);
        let text = String::from_utf8(bytes.clone()).expect("JSON 必须是 UTF-8");
        assert!(text.ends_with("[\"Red\",null]]") || text.ends_with("[\"Rgb\",[1,2,3]]]"));
        for mp in mp_configs_() {
            mp_roundtrip_global_(&sample, mp);
        }
    }
    let named = sample_(
        Color::Named {
            hex: String::from("ff"),
        },
        false,
    );
    let bytes = json_roundtrip_global_(&named, config);
    assert_eq!(
        bytes.as_slice(),
        br#"[9,null,null,null,[{"id":5,"name":"n"}],{"a":1},["Named",{"hex":"ff"}]]"#
    );
    for mp in mp_configs_() {
        mp_roundtrip_global_(&named, mp);
    }
}

/// 验证 arena 借用输出与 `denco_decoder_in` 对 tuple struct 可用。
/// Verify arena-borrowed output and `denco_decoder_in` work for tuple structs.
///
/// - 目标 / Goal：`&'a str` / `Option<&'a str>` / `&'a [u64]` 字段经
///   `denco_decoder_in(&Bump, ...)` 解码得到 arena 生命周期内的借用值；JSON 与
///   MP 的 1 字节窗口都成立。
///   / Borrowed fields decode into the arena via `denco_decoder_in(&Bump, ...)`
///   in both JSON and MP with 1-byte windows.
/// - 手段 / Method：用 arena handle 编码后 1 字节窗口解码，再比较借用值；
///   `None` 与 `Some` 两个样例都覆盖。
///   / Encode with the arena handle, decode through 1-byte windows, and compare
///   the borrowed values for both `None` and `Some`.
/// - 判定 / Criteria：所有借用字段与原始值一致；JSON 文本为
///   `["hi","x",[7,8]]`；MP 布局可往返。
///   / Borrowed fields equal the originals; JSON text is `["hi","x",[7,8]]`;
///   the MP layout round-trips.
#[test]
fn tuple_borrow_arena_() {
    let bump = Bump::new();
    let json = json_config_();
    let value = BorrowTuple::<&Bump>("hi", Some("x"), &[7u64, 8u64], PhantomData);
    let bytes = encode_1byte_(JsonEncoder::new(value.denco_encoder(&json.message), json));
    assert_eq!(bytes.as_slice(), br#"["hi","x",[7,8]]"#);
    let parser = BorrowTuple::<&Bump>::denco_decoder_in(&bump, &json.message);
    let decoded =
        decode_1byte_::<_, BorrowTuple<'_, &Bump>>(JsonDecoder::new(parser, json), &bytes)
            .expect("JSON 借用解码不应失败");
    assert_eq!(decoded.0, "hi");
    assert_eq!(decoded.1, Some("x"));
    assert_eq!(decoded.2, &[7u64, 8u64]);

    let none = BorrowTuple::<&Bump>("hi", None, &[7u64, 8u64], PhantomData);
    let bytes_none = encode_1byte_(JsonEncoder::new(none.denco_encoder(&json.message), json));
    assert_eq!(bytes_none.as_slice(), br#"["hi",null,[7,8]]"#);
    let parser = BorrowTuple::<&Bump>::denco_decoder_in(&bump, &json.message);
    let decoded_none =
        decode_1byte_::<_, BorrowTuple<'_, &Bump>>(JsonDecoder::new(parser, json), &bytes_none)
            .expect("JSON 借用 None 解码不应失败");
    assert_eq!(decoded_none.1, None);

    let mp = MpFormatConfig::map_tag_default();
    let bytes_mp = encode_1byte_(MpEncoder::new(value.denco_encoder(&mp.message), mp));
    let parser = BorrowTuple::<&Bump>::denco_decoder_in(&bump, &mp.message);
    let decoded_mp =
        decode_1byte_::<_, BorrowTuple<'_, &Bump>>(MpDecoder::new(parser, mp), &bytes_mp)
            .expect("MP 借用解码不应失败");
    assert_eq!(decoded_mp.0, "hi");
    assert_eq!(decoded_mp.1, Some("x"));
    assert_eq!(decoded_mp.2, &[7u64, 8u64]);
}

/// 验证自定义 allocator 容器在 tuple struct 中解码进调用方 arena。
/// Verify custom-allocator containers inside a tuple struct allocate in the arena.
///
/// - 目标 / Goal：`Vec<u64, A>` / `Option<Vec<u8, A>>` / `String<A>` 在 tuple
///   struct 中可用 `A = Global` 或 `A = &Bump`（`denco_decoder_in`）；结果字段
///   一致且 arena 发生分配。
///   / The three allocator-aware fields work with `A = Global` or `A = &Bump` via
///   `denco_decoder_in`; values agree and the arena allocates.
/// - 手段 / Method：构造 Global 样例，JSON 编码；分别用 Global 旧入口与 &Bump
///   新入口 1 字节窗口解码；MP 再往返一次。
///   / Build a Global sample, encode JSON, decode with the old Global entry and
///   the new `&Bump` entry; also round-trip MP.
/// - 判定 / Criteria：JSON 文本为 `[[1,2],[3,4],"t"]`；两条路径字段相等；
///   `Bump::allocated_bytes() > 0`。
///   / JSON text is `[[1,2],[3,4],"t"]`; both paths produce equal fields; the
///   bump allocated bytes are nonzero.
#[test]
fn tuple_allocator_arena_() {
    let config = json_config_();
    let mut nums = Vec::new_in(Global);
    nums.extend_from_slice(&[1u64, 2u64]);
    let mut bytes = Vec::new_in(Global);
    bytes.extend_from_slice(&[3u8, 4u8]);
    let value = ArenaTuple(nums, Some(bytes), abs_str::String::from_str_in("t", Global));
    let wire = encode_1byte_(JsonEncoder::new(
        value.denco_encoder(&config.message),
        config,
    ));
    assert_eq!(wire.as_slice(), br#"[[1,2],[3,4],"t"]"#);

    let parser = ArenaTuple::<Global>::denco_decoder(&config.message);
    let decoded = decode_1byte_::<_, ArenaTuple<Global>>(JsonDecoder::new(parser, config), &wire)
        .expect("旧入口解码不应失败");
    assert_eq!(decoded.0.as_slice(), &[1u64, 2u64]);
    assert_eq!(decoded.1.as_ref().expect("Some").as_slice(), &[3u8, 4u8]);
    let title: &str = decoded.2.as_ref();
    assert_eq!(title, "t");

    let bump = Bump::new();
    let parser = ArenaTuple::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoded_arena =
        decode_1byte_::<_, ArenaTuple<&Bump>>(JsonDecoder::new(parser, config), &wire)
            .expect("arena 入口解码不应失败");
    assert_eq!(decoded_arena.0.as_slice(), &[1u64, 2u64]);
    assert_eq!(
        decoded_arena.1.as_ref().expect("Some").as_slice(),
        &[3u8, 4u8]
    );
    let title: &str = decoded_arena.2.as_ref();
    assert_eq!(title, "t");
    assert!(bump.allocated_bytes() > 0usize);

    let mp = MpFormatConfig::map_tag_default();
    let wire_mp = encode_1byte_(MpEncoder::new(value.denco_encoder(&mp.message), mp));
    let parser = ArenaTuple::<Global>::denco_decoder(&mp.message);
    let decoded_mp = decode_1byte_::<_, ArenaTuple<Global>>(MpDecoder::new(parser, mp), &wire_mp)
        .expect("MP 解码不应失败");
    assert_eq!(decoded_mp.0.as_slice(), &[1u64, 2u64]);
    assert_eq!(decoded_mp.1.as_ref().expect("Some").as_slice(), &[3u8, 4u8]);
}

/// 验证真实异步驱动与同步 1 字节窗口产出相同字节与解码结果。
/// Verify the real async driver matches the sync 1-byte windows.
///
/// - 目标 / Goal：tuple 编码包裹器与解码包裹器同时服务同步与异步驱动。
///   / The tuple encode/decode wrappers serve both sync and async drivers.
/// - 手段 / Method：异步编码 `Wire`（`SliceBuffWrite`），再异步解码
///   （`SliceBuffRead`），与同步期望字节比较。
///   / Asynchronously encode `Wire` into `SliceBuffWrite`, then decode from
///   `SliceBuffRead`, and compare with the sync bytes.
/// - 判定 / Criteria：异步字节等于 `[7,300,"hi",[1,2]]`；异步解码结果等于原值。
///   / Async bytes equal `[7,300,"hi",[1,2]]` and the decoded value matches.
#[test]
fn tuple_async_roundtrip_() {
    let config = json_config_();
    let value = Wire(7u32, Some(300u16), String::from("hi"), vec![1u32, 2u32]);
    let mut buf = [0u8; 256usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
    let sum = block_on_(support::encode_async_::<_, Wire, _, _>(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步编码失败：{error:?}"));
    let bytes = buf[..sum].to_vec();
    assert_eq!(bytes.as_slice(), br#"[7,300,"hi",[1,2]]"#);

    let mut reader = SliceBuffRead::new(&bytes);
    let parser = Wire::denco_decoder(&config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = block_on_(support::decode_async_(
        decoder,
        &mut reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步解码失败：{error:?}"));
    assert_eq!(decoded, value);
}

/// 验证错误路径：MP 计数不符与 JSON 形状错误都返回解码错误。
/// Verify error paths: MP count mismatch and malformed JSON shapes fail cleanly.
///
/// - 目标 / Goal：MP 数组头元素数与 tuple 字段数不符时报 `CountMismatch`；
///   JSON 缺元素 / 多元素 / 类型不符时解码失败，不会静默截断。
///   / MP arrays whose declared length differs from the tuple arity report
///   `CountMismatch`; JSON with missing/extra/mistyped elements fails instead of
///   silently truncating.
/// - 手段 / Method：向 `Wire` 的 MP 解码器喂 fixarray(3) / fixarray(5)，向 JSON
///   解码器喂 `[7]` / `[7,null,"hi",[],1]` / `[7,null,5,[]]`。
///   / Feed fixarray(3)/fixarray(5) to the MP decoder and `[7]` /
///   `[7,null,"hi",[],1]` / `[7,null,5,[]]` to the JSON decoder.
/// - 判定 / Criteria：MP 两个用例的 kind 都是 `Message(CountMismatch)`；三个
///   JSON 用例均返回 `Err`。
///   / Both MP cases report `Message(CountMismatch)` and all three JSON cases
///   return `Err`.
#[test]
fn tuple_schema_errors_() {
    let mp = MpFormatConfig::map_tag_default();
    for header in [0x93u8, 0x95u8] {
        let parser = Wire::denco_decoder(&mp.message);
        let error = decode_1byte_::<_, Wire>(MpDecoder::new(parser, mp), &[header, 0x07, 0xc0])
            .expect_err("MP 元素数不符必须失败");
        assert_eq!(
            error.kind(),
            MpMessageDecodeKind::Message(TrMessageError::CountMismatch)
        );
    }
    let config = json_config_();
    for raw in [
        br#"[7]"#.as_slice(),
        br#"[7,null,"hi",[],1]"#.as_slice(),
        br#"[7,null,5,[]]"#.as_slice(),
    ] {
        let parser = Wire::denco_decoder(&config.message);
        let result = decode_1byte_::<_, Wire>(JsonDecoder::new(parser, config), raw);
        assert!(result.is_err(), "JSON 形状错误必须失败：{:?}", raw);
    }
}
