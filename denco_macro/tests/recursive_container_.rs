//! S2 CP2/CP3（batch 1 `leaf_seq` / batch 2 `user_seq`）：`Vec<leaf>` /
//! `Vec<User>`（含元素位置 `Option`）的可组合容器子机端到端测试。
//!
//! 本文件验证 `wire_::GEN_FLAGS.leaf_seq_` / `user_seq_` 打开后，
//! `WireShape::VecLeaf` / `WireShape::VecUser` 形态的字段改走
//! `dec_machine_` / `enc_machine_` 生成的可组合容器子机，并且
//! **wire 与旧扁平内联实现逐字节一致**（同一断言在 CP1 基线与 S1 的扁平路径上
//! 也成立）：
//!
//! - 覆盖 `Vec` / `VecDeque` / `LinkedList` / `BTreeSet` × `Global` / allocator 参数；
//! - 覆盖 `Vec<Option<leaf>>` 的元素位置显式 null（JSON `null` / MP nil）；
//! - 覆盖字段位置 `Option<Vec<leaf>>` 的 `or_null()` 适配器（JSON `null`）；
//! - 覆盖 JSON 与 MP 的 MapTag / MapName / Array 三种 struct 布局；
//! - 覆盖整块与 1 字节窗口两种驱动；
//! - `Vec<u8>` 仍是 Bytes 单值（不是序列子机），行为与 wire 不变。
//!
//! 这些用例与 `GEN_FLAGS.leaf_seq_ = false` 时的旧扁平路径保持同一组期望值，
//! 因此也是「双路径等价」的对照测试（按批次可回退）。

use core::marker::PhantomData;
use std::{
    alloc::Allocator, collections::BTreeSet, collections::LinkedList, collections::VecDeque,
};

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    allocator::Global,
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy},
};
use abs_str::String as AbsString;
use bumpalo::Bump;
use denco_macro::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

#[path = "../../json_denco/tests/support/mod.rs"]
mod support;

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（整块 / 1 字节窗口）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 整块输出的同步编码。
/// Encode with the full output buffer in sync mode.
///
/// - 目标 / Goal：一次 `feed` 用完整输出缓冲跑完 generator。
///   / Run the generator to completion with one full output buffer.
/// - 手段 / Method：用远大于期望输出的缓冲循环 `feed` 直到 `Success`。
///   / Loop `feed` with a buffer much larger than the expected output until
///   `Success`.
/// - 判定 / Criteria：把每次写出的字节拼起来即为完整编码。
///   / Concatenating every written slice yields the complete encoding.
fn encode_all_<E, T>(encoder: &mut E) -> Vec<u8>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 256usize];
        match machine.feed(&mut tx).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

/// 1 字节输出窗口的同步编码。
/// Encode with a 1-byte output window in sync mode.
///
/// - 目标 / Goal：generator 在最小输出窗口下逐字节推进并产出完整字节。
///   / The generator advances byte by byte under the smallest window and yields
///   the full bytes.
/// - 手段 / Method：循环 `feed([0u8; 1])`，把写出的字节拼到 `Vec`。
///   / Loop `feed([0u8; 1])` and append written bytes.
/// - 判定 / Criteria：以 `Success` 结束且每步都有进展。
///   / Terminates with `Success` and every step makes progress.
fn encode_1byte_<E, T>(encoder: &mut E) -> Vec<u8>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1usize];
        match machine.feed(&mut tx).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                assert!(written > 0usize, "1 字节窗口下编码必须前进");
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

/// 整块输入的同步解码。
/// Decode with the full input in sync mode.
///
/// - 目标 / Goal：一次喂入完整输入即可解出输出。
///   / Feeding the complete input once yields the output.
/// - 手段 / Method：`feed(bytes)` 直到 `Success`，再 `try_into_output`。
///   / `feed(bytes)` until `Success`, then `try_into_output`.
/// - 判定 / Criteria：解码成功且输出可取走。
///   / Decoding succeeds and the output can be taken.
fn decode_all_<D, T>(mut decoder: D, bytes: &[u8]) -> Result<D::Output, D::Error>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    {
        let mut machine = decoder.machine();
        let mut pos = 0usize;
        loop {
            match machine.feed(&bytes[pos..])? {
                DecodeMachineStatus::Progress { read, .. } => pos += read,
                DecodeMachineStatus::Success { .. } => break,
            }
        }
    }
    decoder
        .try_into_output()
        .map_err(|_| panic!("Success 后必须能取走输出"))
}

/// 1 字节输入窗口的同步解码。
/// Decode with a 1-byte input window in sync mode.
///
/// - 目标 / Goal：parser 在最小输入窗口下完成解码并交还输出。
///   / The parser completes decoding under the smallest input window.
/// - 手段 / Method：每次只喂 1 字节，循环到 `Success` 后 `try_into_output`。
///   / Feed one byte at a time until `Success`, then `try_into_output`.
/// - 判定 / Criteria：解码成功且输出可取走；未耗尽输入时每步必须前进。
///   / Decoding succeeds; with input remaining every step makes progress.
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
                DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && end < bytes.len() {
                        panic!("输入未耗尽时解码必须前进");
                    }
                    pos += read;
                }
                DecodeMachineStatus::Success { .. } => break,
            }
        }
    }
    decoder
        .try_into_output()
        .map_err(|_| panic!("Success 后必须能取走输出"))
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 被测类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Vec<leaf>` / `Vec<Option<leaf>>` 的 Global allocator 形状。
///
/// 覆盖全部批次 1 序列容器种类：`Vec` / `VecDeque` / `LinkedList` / `BTreeSet` /
/// 元素位置 `Option` / 字段位置 `Option<Vec<...>>` / `Vec<u8>`（Bytes 单值）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct LeafSeqLegacy {
    /// `Vec<u64>`：最基础的叶子序列。
    u64s: Vec<u64>,
    /// `Vec<String>`：std `String` 叶子序列。
    strings: Vec<String>,
    /// `Vec<Option<u64>>`：元素位置显式 null。
    option_u64s: Vec<Option<u64>>,
    /// `VecDeque<u64>`：非 `Vec` 的序列容器。
    deque_u64s: VecDeque<u64>,
    /// `LinkedList<u64>`：非连续序列容器。
    list_u64s: LinkedList<u64>,
    /// `BTreeSet<u64>`：集合容器（元素是 leaf）。
    btree_u64s: BTreeSet<u64>,
    /// `Vec<u8>`：wire 上是 **Bytes 单值**，不是序列子机。
    bytes: Vec<u8>,
    /// `Option<Vec<u64>>`：字段位置容器 Option（`or_null()` 适配器）。
    maybe_seq: Option<Vec<u64>>,
}

/// `Vec<leaf, A>` / `Vec<String<A>, A>` 的 allocator 参数形状（`A = &'a Bump`）。
///
/// 只能经新入口 `denco_decoder_in(alloc, config)` 解码（`&Bump` 没有 `Default`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct LeafSeqArena<A: Allocator> {
    /// `Vec<u64, A>`：外层容器用 arena。
    nums: Vec<u64, A>,
    /// `Vec<abs_str::String<A>, A>`：元素 leaf 自身也用 arena。
    ///
    /// 注意：这里必须写完整路径 `abs_str::String`（宏把类型别名视为普通用户
    /// 类型，文档已注明「类型别名在宏看来不是 String」）。
    names: Vec<abs_str::String<A>, A>,
    /// `Vec<Option<abs_str::String<A>>, A>`：元素位置 Option + allocator。
    maybe_names: Vec<Option<abs_str::String<A>>, A>,
    /// `Option<Vec<u64, A>>`：字段位置容器 Option + allocator。
    maybe_nums: Option<Vec<u64, A>>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试辅助
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 完整样本值。
fn sample_() -> LeafSeqLegacy {
    LeafSeqLegacy {
        u64s: vec![1u64, 2],
        strings: vec!["a".to_string(), "b".to_string()],
        option_u64s: vec![Some(1u64), None],
        deque_u64s: VecDeque::from([3u64, 4]),
        list_u64s: LinkedList::from([5u64]),
        btree_u64s: BTreeSet::from([6u64, 7]),
        bytes: vec![8u8, 9],
        maybe_seq: Some(vec![10u64]),
    }
}

/// 期望的紧凑 JSON（声明顺序；`bytes` 在 JSON 上是数字数组）。
fn sample_json_() -> &'static [u8] {
    br#"{"u64s":[1,2],"strings":["a","b"],"option_u64s":[1,null],"deque_u64s":[3,4],"list_u64s":[5],"btree_u64s":[6,7],"bytes":[8,9],"maybe_seq":[10]}"#
}

/// 用 arena handle 构造 `LeafSeqArena` 值（`Vec::new_in` + `from_str_in`）。
fn arena_value_(arena: &Bump) -> LeafSeqArena<&Bump> {
    let mut nums = Vec::new_in(arena);
    nums.extend([1u64, 2]);
    let mut names = Vec::new_in(arena);
    names.push(AbsString::from_str_in("x", arena));
    let mut maybe_names = Vec::new_in(arena);
    maybe_names.push(Some(AbsString::from_str_in("y", arena)));
    maybe_names.push(None);
    let mut maybe_nums = Vec::new_in(arena);
    maybe_nums.extend([3u64]);
    LeafSeqArena {
        nums,
        names,
        maybe_names,
        maybe_nums: Some(maybe_nums),
    }
}

/// `OptionRepr::Null` 的消息配置（用于字段位置 `Option<Vec<...>>` 为 None）。
fn null_repr_config_() -> MessageConfig {
    MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Null,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 整块窗口的 `Vec<leaf>` 编解码往返与精确 wire。
/// Verify JSON full-block `Vec<leaf>` round-trip and exact wire.
///
/// - 目标 / Goal：`LeafSeqLegacy` 的全部叶子序列字段经容器子机编码后的 JSON 与
///   既有扁平实现的 wire 完全一致，并能解回原值。
///   / The JSON wire of every leaf-sequence field of `LeafSeqLegacy`, produced
///   through the container submachines, equals the existing flat-impl wire and
///   decodes back.
/// - 手段 / Method：JSON 整块编码 → 与期望字面量逐字节比较；再整块解码断言值。
///   / Encode in one block, compare byte-wise with the expected literal, then
///   decode in one block and assert the value.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；解码值等于样本值。
///   / Bytes equal the compact JSON literal; the decoded value equals the sample.
#[test]
fn json_leaf_seq_whole_block_() {
    let sample = sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, LeafSeqLegacy>(&mut encoder);
    assert_eq!(bytes.as_slice(), sample_json_());
    let decoder = JsonDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_all_::<_, LeafSeqLegacy>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 JSON 1 字节窗口的 `Vec<leaf>` 往返（与整块 wire 一致）。
/// Verify JSON 1-byte-window `Vec<leaf>` round-trip (wire equals full block).
///
/// - 目标 / Goal：子机在最小输入/输出窗口下行为与整块一致。
///   / Submachines behave identically under the smallest windows.
/// - 手段 / Method：1 字节窗口编码与解码 `LeafSeqLegacy`。
///   / Encode and decode `LeafSeqLegacy` with 1-byte windows.
/// - 判定 / Criteria：编码字节等于整块 wire；解码值等于样本值。
///   / Encoded bytes equal the full-block wire; decoded value equals the sample.
#[test]
fn json_leaf_seq_1byte_() {
    let sample = sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, LeafSeqLegacy>(&mut encoder);
    assert_eq!(bytes.as_slice(), sample_json_());
    let decoder = JsonDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP MapTag 布局（u16 key）的整块与 1 字节窗口往返。
/// Verify MP MapTag layout full-block and 1-byte-window round-trips.
///
/// - 目标 / Goal：`Vec<leaf>` 在 MP MapTag 布局下与旧 wire 一致。
///   / `Vec<leaf>` matches the old wire under MP MapTag layout.
/// - 手段 / Method：分别用整块与 1 字节窗口编码，再解码；两次编码字节必须相等。
///   / Encode with full-block and 1-byte windows, decode, and require both
///   encodings to be byte-identical.
/// - 判定 / Criteria：两种窗口的编码字节一致；解码值等于样本值。
///   / Both window encodings are identical; decoded values equal the sample.
#[test]
fn mp_map_tag_leaf_seq_() {
    let sample = sample_();
    let config = MpFormatConfig::map_tag_default();
    let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
    let whole = encode_all_::<_, LeafSeqLegacy>(&mut encoder);
    let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
    let one_byte = encode_1byte_::<_, LeafSeqLegacy>(&mut encoder);
    assert_eq!(whole, one_byte, "整块与 1 字节窗口的 MP wire 必须一致");
    let decoder = MpDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &whole).expect("MP 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP MapName 布局的往返。
/// Verify the MP MapName layout round-trip.
///
/// - 目标 / Goal：字段名 key 的 MP 布局与 `Vec<leaf>` 子机兼容。
///   / The name-keyed MP layout is compatible with `Vec<leaf>` submachines.
/// - 手段 / Method：`MpFormatConfig::map_name_compat()` 1 字节窗口编码 + 解码。
///   / Encode/decode with `MpFormatConfig::map_name_compat()` and a 1-byte
///   window.
/// - 判定 / Criteria：解码值等于样本值；重编码字节等于首轮编码。
///   / The decoded value equals the sample and re-encoding equals the first
///   encoding.
#[test]
fn mp_map_name_leaf_seq_() {
    let sample = sample_();
    let config = MpFormatConfig::map_name_compat();
    let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, LeafSeqLegacy>(&mut encoder);
    let decoder = MpDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &bytes).expect("MP 解码不应失败");
    assert_eq!(decoded, sample);
    let mut encoder = MpEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, LeafSeqLegacy>(&mut encoder);
    assert_eq!(again, bytes, "重编码字节必须一致");
}

/// 验证 MP Array 布局（位置 key + nil 占位）的往返。
/// Verify the MP Array layout (positional keys + nil placeholders) round-trip.
///
/// - 目标 / Goal：`Option<Vec<...>>` 字段在 Array 布局下用 nil 占位且可解回。
///   / `Option<Vec<...>>` fields use nil placeholders in the Array layout and
///   decode back.
/// - 手段 / Method：1 字节窗口编码 → 解码；与样本值比较。
///   / Encode with a 1-byte window, decode, compare with the sample.
/// - 判定 / Criteria：解码值等于样本值；`maybe_seq = None` 时也能往返。
///   / The decoded value equals the sample; `maybe_seq = None` also round-trips.
#[test]
fn mp_array_leaf_seq_() {
    let sample = sample_();
    let config = MpFormatConfig::array_compat();
    let bytes = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_1byte_::<_, LeafSeqLegacy>(&mut encoder)
    };
    let decoder = MpDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &bytes).expect("MP 解码不应失败");
    assert_eq!(decoded, sample);
    // 字段位置 Option 为 None：Array 布局用 nil 占位，round-trip 仍成立。
    let mut sample_none = sample_();
    sample_none.maybe_seq = None;
    let bytes = {
        let mut encoder = MpEncoder::new(sample_none.denco_encoder(&config.message), config);
        encode_1byte_::<_, LeafSeqLegacy>(&mut encoder)
    };
    let decoder = MpDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &bytes).expect("MP 解码不应失败");
    assert_eq!(decoded, sample_none);
}

/// 验证 JSON 字段位置 `Option<Vec<u64>>` 显式 null（`or_null()` 适配器）。
/// Verify JSON field-position `Option<Vec<u64>>` explicit null (`or_null()` adapter).
///
/// - 目标 / Goal：字段位置容器 Option 用 `NeedSeqBeginOrNull` 与
///   `TokenEvent::Null`，产出的 wire 是 JSON `null`。
///   / Field-position container Option uses `NeedSeqBeginOrNull` +
///   `TokenEvent::Null`, producing JSON `null`.
/// - 手段 / Method：`OptionRepr::Null` 配置下把 `maybe_seq` 设为 `None`，
///   1 字节窗口编解码。
///   / With `OptionRepr::Null`, set `maybe_seq = None` and round-trip with a
///   1-byte window.
/// - 判定 / Criteria：wire 含 `"maybe_seq":null`；解码回 `None`。
///   / The wire contains `"maybe_seq":null`; decoding returns `None`.
#[test]
fn json_option_vec_field_null_() {
    let mut sample = sample_();
    sample.maybe_seq = None;
    let config = JsonFormatConfig::new(null_repr_config_());
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, LeafSeqLegacy>(&mut encoder);
    let text = String::from_utf8(bytes.clone()).expect("JSON 应是 UTF-8");
    assert!(
        text.contains("\"maybe_seq\":null"),
        "字段位置 Option<Vec<u64>> 的 None 应写 null：{text}"
    );
    let decoder = JsonDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证空序列 / 单元素 / 全 null 的边界形态。
/// Verify empty / single-element / all-null boundary shapes.
///
/// - 目标 / Goal：`count == 0`、单元素与「全 None」的元素位置 Option 正确收尾。
///   / `count == 0`, single elements, and all-`None` element-position Options
///   finalize correctly.
/// - 手段 / Method：构造所有序列为空、`option_u64s` 全 `None` 的样本，
///   JSON 1 字节窗口往返。
///   / Build a sample with empty sequences and all-`None` `option_u64s`, then
///   round-trip with a 1-byte JSON window.
/// - 判定 / Criteria：解码值等于样本值（空容器与 null 序列都能正确收尾）。
///   / The decoded value equals the sample (empty containers and null-only
///   sequences finalize correctly).
#[test]
fn json_leaf_seq_empty_and_single_() {
    let sample = LeafSeqLegacy {
        u64s: Vec::new(),
        strings: Vec::new(),
        option_u64s: vec![None, None],
        deque_u64s: VecDeque::from([42u64]),
        list_u64s: LinkedList::new(),
        btree_u64s: BTreeSet::new(),
        bytes: Vec::new(),
        maybe_seq: Some(Vec::new()),
    };
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, LeafSeqLegacy>(&mut encoder);
    let decoder = JsonDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 `Vec<u8>` 仍是 Bytes 单值而非序列子机。
/// Verify `Vec<u8>` remains a single Bytes value rather than a sequence submachine.
///
/// - 目标 / Goal：`WireShape::Leaf(Bytes)` 不走 batch 1 的序列子机，wire 不变。
///   / `WireShape::Leaf(Bytes)` does not use the batch-1 sequence submachine and
///   its wire is unchanged.
/// - 手段 / Method：JSON 上 `Vec<u8>` 编码为数字数组、MP 上编码为 bin；分别往返。
///   / Encode `Vec<u8>` as a number array in JSON and as bin in MP, and round-trip
///   both.
/// - 判定 / Criteria：JSON 字节含 `"bytes":[8,9]`；两种格式解码值都等于样本值。
///   / The JSON bytes contain `"bytes":[8,9]`; both formats decode back to the
///   sample.
#[test]
fn json_vec_u8_stays_bytes_value_() {
    let sample = sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, LeafSeqLegacy>(&mut encoder);
    assert_eq!(bytes.as_slice(), sample_json_());
    assert!(
        String::from_utf8(bytes.clone())
            .expect("JSON 应是 UTF-8")
            .contains("\"bytes\":[8,9]"),
        "Vec<u8> 在 JSON 上应仍是数字数组（Bytes 单值）"
    );
    let decoder = JsonDecoder::new(LeafSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(decoded.bytes, sample.bytes);

    let mp_config = MpFormatConfig::map_tag_default();
    let mut encoder = MpEncoder::new(sample.denco_encoder(&mp_config.message), mp_config);
    let mp_bytes = encode_1byte_::<_, LeafSeqLegacy>(&mut encoder);
    let decoder = MpDecoder::new(LeafSeqLegacy::denco_decoder(&mp_config.message), mp_config);
    let decoded = decode_1byte_::<_, LeafSeqLegacy>(decoder, &mp_bytes).expect("MP 解码不应失败");
    assert_eq!(decoded.bytes, sample.bytes);
}

/// 验证 allocator 参数形状 `Vec<T, A>` / `Vec<String<A>, A>` 的往返。
/// Verify allocator-parameter shapes `Vec<T, A>` / `Vec<String<A>, A>`.
///
/// - 目标 / Goal：`A = &'a Bump` 的 `Vec<leaf, A>` / `Vec<Option<leaf>, A>` 经
///   容器子机分配进 arena，且 wire 与 Global 形状一致（JSON）。
///   / `Vec<leaf, A>` / `Vec<Option<leaf>, A>` with `A = &'a Bump` allocate into
///   the arena through the submachines, and the JSON wire matches the Global
///   shape.
/// - 手段 / Method：`denco_decoder_in(&bump, config)` 1 字节窗口解码；values
///   断言；`Bump::allocated_bytes()` 增长；再用 `denco_encoder` 重编码。
///   / Decode with `denco_decoder_in(&bump, config)` and a 1-byte window; assert
///   values, arena growth, then re-encode.
/// - 判定 / Criteria：解码值正确、arena 有分配、重编码字节等于输入。
///   / Values are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_leaf_seq_arena_allocator_() {
    let bump = Bump::new();
    // 输入含字段位置 `Option<Vec<...>>` 的显式 null，因此用 `OptionRepr::Null`。
    let config = JsonFormatConfig::new(null_repr_config_());
    let bytes = br#"{"nums":[1,2,3],"names":["x","y"],"maybe_names":[null,"z"],"maybe_nums":null}"#;
    let parser = LeafSeqArena::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded: LeafSeqArena<&Bump> =
        decode_1byte_::<_, LeafSeqArena<&Bump>>(decoder, bytes).expect("arena JSON 解码不应失败");
    assert_eq!(decoded.nums.as_slice(), &[1u64, 2, 3]);
    assert_eq!(
        decoded
            .names
            .iter()
            .map(AsRef::<str>::as_ref)
            .collect::<Vec<&str>>(),
        vec!["x", "y"]
    );
    assert_eq!(
        decoded
            .maybe_names
            .iter()
            .map(|name| name.as_ref().map(AsRef::<str>::as_ref))
            .collect::<Vec<Option<&str>>>(),
        vec![None, Some("z")]
    );
    assert_eq!(decoded.maybe_nums, None);
    assert!(
        bump.allocated_bytes() > 0usize,
        "arena 应有分配（序列缓冲与字符串）"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, LeafSeqArena<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "arena 形状重编码字节应一致");
}

/// 验证 allocator 参数形状在 MP 上的往返（MapTag 布局）。
/// Verify allocator-parameter shapes round-trip over MP (MapTag layout).
///
/// - 目标 / Goal：`A = &'a Bump` 的叶子序列在 MP wire 上与 Global 形状一致。
///   / Leaf sequences with `A = &'a Bump` match the Global wire over MP.
/// - 手段 / Method：1 字节窗口 MP 编码 → 再用 `denco_decoder_in` 解码；比较值。
///   / Encode over MP with a 1-byte window, then decode via `denco_decoder_in`
///   and compare values.
/// - 判定 / Criteria：解码值等于编码前的值；重编码字节与首轮一致。
///   / The decoded value equals the encoded value and re-encoding is identical.
#[test]
fn mp_leaf_seq_arena_allocator_() {
    let bump = Bump::new();
    let config = MpFormatConfig::map_tag_default();
    let value = arena_value_(&bump);
    let mut encoder = MpEncoder::new(value.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, LeafSeqArena<&Bump>>(&mut encoder);
    let parser = LeafSeqArena::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded: LeafSeqArena<&Bump> =
        decode_1byte_::<_, LeafSeqArena<&Bump>>(decoder, &bytes).expect("arena MP 解码不应失败");
    assert_eq!(
        decoded
            .names
            .iter()
            .map(AsRef::<str>::as_ref)
            .collect::<Vec<&str>>(),
        vec!["x"]
    );
    assert_eq!(decoded.nums.as_slice(), value.nums.as_slice());
    let mut encoder = MpEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, LeafSeqArena<&Bump>>(&mut encoder);
    assert_eq!(again, bytes, "arena MP 重编码字节应一致");
}

/// 验证具体 allocator（`Global`）与旧入口的组合。
/// Verify concrete-allocator (`Global`) shapes with the old entry.
///
/// - 目标 / Goal：显式写死 `Vec<u64, Global>` 的字段仍能走容器子机并往返。
///   / Fields written as `Vec<u64, Global>` still use the container submachine
///   and round-trip.
/// - 手段 / Method：构造显式 `Global` allocator 的类型，JSON/MP 各往返一次。
///   / Round-trip an explicit-`Global` type over JSON and MP.
/// - 判定 / Criteria：解码值等于样本值；重编码字节一致。
///   / The decoded value equals the sample; re-encoding is identical.
#[test]
fn leaf_seq_concrete_global_allocator_() {
    /// 显式写死 `Global` 的叶子序列形状。
    #[derive(Debug, PartialEq, Encode, Decode)]
    struct LeafSeqGlobal {
        /// 显式 `Global` 的叶子序列。
        nums: Vec<u64, Global>,
        /// 显式 `Global` 的元素位置 Option 序列。
        maybe: Vec<Option<u64>, Global>,
    }
    let sample = LeafSeqGlobal {
        nums: vec![1u64, 2],
        maybe: vec![Some(3u64), None],
    };
    let json_config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&json_config.message), json_config);
    let bytes = encode_1byte_::<_, LeafSeqGlobal>(&mut encoder);
    let decoder = JsonDecoder::new(
        LeafSeqGlobal::denco_decoder(&json_config.message),
        json_config,
    );
    let decoded = decode_1byte_::<_, LeafSeqGlobal>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(decoded, sample);

    let mp_config = MpFormatConfig::map_tag_default();
    let mut encoder = MpEncoder::new(sample.denco_encoder(&mp_config.message), mp_config);
    let bytes = encode_1byte_::<_, LeafSeqGlobal>(&mut encoder);
    let decoder = MpDecoder::new(LeafSeqGlobal::denco_decoder(&mp_config.message), mp_config);
    let decoded = decode_1byte_::<_, LeafSeqGlobal>(decoder, &bytes).expect("MP 解码不应失败");
    assert_eq!(decoded, sample);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// CP3（batch 2 user_seq）被测类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// `Vec<User>` 的元素用户类型：自身含 leaf 序列字段（验证机器递归组合）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct RowInner {
    /// 标量字段。
    id: u64,
    /// 叶子序列字段（自身的 parser/generator 也走 container 子机）。
    name: String,
    /// `Vec<leaf>` 字段。
    tags: Vec<u64>,
}

/// 嵌套用户类型：元素自身含用户类型字段（两层用户子机组合）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct RowOuter {
    /// 嵌套的用户类型字段。
    inner: RowInner,
    /// 标量序列字段。
    dims: Vec<u64>,
}

/// `Vec<User>` / `Vec<Option<User>>` 的容器形状集合。
#[derive(Debug, PartialEq, Encode, Decode)]
struct UserSeqLegacy {
    /// `Vec<User>`。
    inners: Vec<RowInner>,
    /// `Vec<Option<User>>`：元素位置显式 null。
    maybe_inners: Vec<Option<RowInner>>,
    /// `VecDeque<User>`。
    deque_inners: VecDeque<RowInner>,
    /// `Vec<嵌套用户类型>`。
    nested_inners: Vec<RowOuter>,
    /// `Option<Vec<User>>`：字段位置容器 Option（`or_null()` 适配器）。
    maybe_field: Option<Vec<RowInner>>,
}

/// 借用字段用户类型（`&'a str`），作为 `Vec` 元素。
#[derive(Debug, PartialEq, Encode, Decode)]
struct BorrowedRowInner<'a, A: Allocator> {
    /// 借用字段：解码时拷进 arena。
    name: &'a str,
    /// 标量字段。
    id: u64,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// `Vec<借用字段用户类型>` / `Vec<Option<..>>`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct BorrowedRows<'a, A: Allocator> {
    /// `Vec<BorrowedRowInner<'a, A>>`。
    rows: Vec<BorrowedRowInner<'a, A>>,
    /// `Vec<Option<BorrowedRowInner<'a, A>>>`。
    maybe_rows: Vec<Option<BorrowedRowInner<'a, A>>>,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 构造 user_seq 样本值。
fn user_seq_sample_() -> UserSeqLegacy {
    UserSeqLegacy {
        inners: vec![RowInner {
            id: 1u64,
            name: "a".to_string(),
            tags: vec![7u64, 8],
        }],
        maybe_inners: vec![
            Some(RowInner {
                id: 2u64,
                name: "b".to_string(),
                tags: Vec::new(),
            }),
            None,
        ],
        deque_inners: VecDeque::from([RowInner {
            id: 3u64,
            name: "c".to_string(),
            tags: vec![9u64],
        }]),
        nested_inners: vec![RowOuter {
            inner: RowInner {
                id: 4u64,
                name: "d".to_string(),
                tags: vec![10u64],
            },
            dims: vec![1u64],
        }],
        maybe_field: Some(vec![RowInner {
            id: 5u64,
            name: "e".to_string(),
            tags: Vec::new(),
        }]),
    }
}

/// user_seq 样本的期望紧凑 JSON（声明顺序）。
fn user_seq_json_() -> &'static [u8] {
    br#"{"inners":[{"id":1,"name":"a","tags":[7,8]}],"maybe_inners":[{"id":2,"name":"b","tags":[]},null],"deque_inners":[{"id":3,"name":"c","tags":[9]}],"nested_inners":[{"inner":{"id":4,"name":"d","tags":[10]},"dims":[1]}],"maybe_field":[{"id":5,"name":"e","tags":[]}]}"#
}

/// 把 async future 在栈上轮询到就绪（栈上 waker，无执行器依赖）。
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

/// 真实异步 JSON 编码（格式层 wrapper → `TrEncoder`）。
fn encode_async_json_<T, E>(mut encoder: E) -> Vec<u8>
where
    E: TrEncoder<T>,
{
    let mut buf = [0u8; 2048usize];
    let mut writer = SliceBuffWrite::new(&mut buf[..]);
    let sum = block_on_(support::encode_async_::<_, T, _, _>(
        &mut encoder,
        &mut writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步编码失败：{error:?}"));
    buf[..sum].to_vec()
}

/// 真实异步 JSON 解码（1 字节 demand）。
fn decode_async_json_<P: abs_denco::message::TrMessageDecoder>(
    parser: P,
    config: JsonFormatConfig,
    bytes: &[u8],
) -> P::Output {
    let mut reader = SliceBuffRead::new(bytes);
    let decoder = JsonDecoder::new(parser, config);
    block_on_(support::decode_async_(
        decoder,
        &mut reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|error| panic!("异步解码失败：{error:?}"))
}

/// 验证 JSON 整块窗口的 `Vec<User>` 编解码往返与精确 wire。
/// Verify JSON full-block `Vec<User>` round-trip and exact wire.
///
/// - 目标 / Goal：`Vec<User>` / `Vec<Option<User>>` / `VecDeque<User>` /
///   嵌套用户类型 / 字段位置 `Option<Vec<User>>` 经容器子机编码后的 JSON 与
///   既有扁平实现 wire 一致，并能解回原值。
///   / The JSON wire of every user-sequence field, produced through the container
///   submachines, equals the existing flat-impl wire and decodes back.
/// - 手段 / Method：JSON 整块编码 → 与期望字面量逐字节比较；再整块解码断言值。
///   / Encode in one block, compare byte-wise with the expected literal, then
///   decode in one block and assert the value.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；解码值等于样本值。
///   / Bytes equal the compact JSON literal; the decoded value equals the sample.
#[test]
fn json_user_seq_whole_block_() {
    let sample = user_seq_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, UserSeqLegacy>(&mut encoder);
    assert_eq!(bytes.as_slice(), user_seq_json_());
    let decoder = JsonDecoder::new(UserSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_all_::<_, UserSeqLegacy>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 JSON 1 字节窗口的 `Vec<User>` 往返（与整块 wire 一致）。
/// Verify JSON 1-byte-window `Vec<User>` round-trip (wire equals full block).
///
/// - 目标 / Goal：用户类型子机在最小输入/输出窗口下行为与整块一致。
///   / User-type submachines behave identically under the smallest windows.
/// - 手段 / Method：1 字节窗口编码与解码 `UserSeqLegacy`。
///   / Encode and decode `UserSeqLegacy` with 1-byte windows.
/// - 判定 / Criteria：编码字节等于整块 wire；解码值等于样本值。
///   / Encoded bytes equal the full-block wire; decoded value equals the sample.
#[test]
fn json_user_seq_1byte_() {
    let sample = user_seq_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, UserSeqLegacy>(&mut encoder);
    assert_eq!(bytes.as_slice(), user_seq_json_());
    let decoder = JsonDecoder::new(UserSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, UserSeqLegacy>(decoder, &bytes).expect("JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP MapTag 布局的整块与 1 字节窗口往返。
/// Verify MP MapTag layout full-block and 1-byte-window round-trips.
///
/// - 目标 / Goal：`Vec<User>` 在 MP MapTag 布局下与旧 wire 一致。
///   / `Vec<User>` matches the old wire under MP MapTag layout.
/// - 手段 / Method：分别用整块与 1 字节窗口编码，再解码；两次编码字节必须相等。
///   / Encode with full-block and 1-byte windows, decode, and require both
///   encodings to be byte-identical.
/// - 判定 / Criteria：两种窗口的编码字节一致；解码值等于样本值。
///   / Both window encodings are identical; decoded values equal the sample.
#[test]
fn mp_map_tag_user_seq_() {
    let sample = user_seq_sample_();
    let config = MpFormatConfig::map_tag_default();
    let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
    let whole = encode_all_::<_, UserSeqLegacy>(&mut encoder);
    let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
    let one_byte = encode_1byte_::<_, UserSeqLegacy>(&mut encoder);
    assert_eq!(whole, one_byte, "整块与 1 字节窗口的 MP wire 必须一致");
    let decoder = MpDecoder::new(UserSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, UserSeqLegacy>(decoder, &whole).expect("MP 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP Array 布局（位置 key + nil 占位）的往返。
/// Verify the MP Array layout (positional keys + nil placeholders) round-trip.
///
/// - 目标 / Goal：`Vec<Option<User>>` 元素 null 与字段位置 Option 在 Array 布局
///   下用 nil 占位且可解回。
///   / `Vec<Option<User>>` element null and field-position Options use nil
///   placeholders under the Array layout and decode back.
/// - 手段 / Method：1 字节窗口编码 → 解码；再把 `maybe_field = None` 往返一次。
///   / Encode with a 1-byte window, decode; then round-trip with
///   `maybe_field = None`.
/// - 判定 / Criteria：两次解码值都等于对应样本值。
///   / Both decoded values equal the corresponding samples.
#[test]
fn mp_array_user_seq_() {
    let sample = user_seq_sample_();
    let config = MpFormatConfig::array_compat();
    let bytes = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_1byte_::<_, UserSeqLegacy>(&mut encoder)
    };
    let decoder = MpDecoder::new(UserSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, UserSeqLegacy>(decoder, &bytes).expect("MP 解码不应失败");
    assert_eq!(decoded, sample);
    let mut sample_none = user_seq_sample_();
    sample_none.maybe_field = None;
    let bytes = {
        let mut encoder = MpEncoder::new(sample_none.denco_encoder(&config.message), config);
        encode_1byte_::<_, UserSeqLegacy>(&mut encoder)
    };
    let decoder = MpDecoder::new(UserSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, UserSeqLegacy>(decoder, &bytes).expect("MP 解码不应失败");
    assert_eq!(decoded, sample_none);
}

/// 验证借用字段用户类型作为 `Vec` 元素的 arena 往返。
/// Verify borrowed-field user types as `Vec` elements over an arena.
///
/// - 目标 / Goal：`Vec<BorrowedRowInner<'a, A>>` / `Vec<Option<..>>` 的容器子机
///   把用户子机的 provider 穿透到元素子机，借用值落进同一 arena。
///   / The container submachine forwards the allocator provider down to the user
///   element submachine, so borrowed values land in the same arena.
/// - 手段 / Method：`A = &'a Bump`，`denco_decoder_in(&bump, config)` JSON 1 字节
///   窗口解码；断言借用值、arena 增长，再重编码比对字节。
///   / With `A = &'a Bump`, decode JSON with a 1-byte window via
///   `denco_decoder_in(&bump, config)`; assert borrowed values, arena growth,
///   then re-encode and compare bytes.
/// - 判定 / Criteria：解码值正确、arena 有分配、重编码字节等于输入。
///   / Values are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_user_seq_borrowed_user_1byte_() {
    let bump = Bump::new();
    let config = JsonFormatConfig::compact_default();
    let bytes = br#"{"rows":[{"name":"a","id":1},{"name":"b","id":2}],"maybe_rows":[{"name":"c","id":3},null]}"#;
    let parser = BorrowedRows::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded: BorrowedRows<&Bump> =
        decode_1byte_::<_, BorrowedRows<&Bump>>(decoder, bytes).expect("arena JSON 解码不应失败");
    assert_eq!(
        decoded
            .rows
            .iter()
            .map(|row| (row.name, row.id))
            .collect::<Vec<(&str, u64)>>(),
        vec![("a", 1u64), ("b", 2u64)]
    );
    assert_eq!(
        decoded
            .maybe_rows
            .iter()
            .map(|row| row.as_ref().map(|row| (row.name, row.id)))
            .collect::<Vec<Option<(&str, u64)>>>(),
        vec![Some(("c", 3u64)), None]
    );
    assert!(
        bump.allocated_bytes() > 0usize,
        "arena 应有分配（用户元素借用字符串）"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, BorrowedRows<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "arena 用户序列重编码字节应一致");
}

/// 验证异步驱动与同步结果一致（`Vec<User>`）。
/// Verify the async driver matches the sync result (`Vec<User>`).
///
/// - 目标 / Goal：容器子机不依赖驱动方式；异步解码/编码与同步字节一致。
///   / Container submachines are driver-agnostic; async decode/encode matches the
///   sync bytes.
/// - 手段 / Method：同一 JSON 输入分别走同步整块与真实异步驱动解码；再用异步
///   编码器编码，与同步编码字节对比。
///   / Decode the same JSON input via the sync full-block driver and the real
///   async driver; then encode asynchronously and compare with sync bytes.
/// - 判定 / Criteria：两种驱动的解码值相同；异步编码字节等于同步编码字节。
///   / Both drivers yield the same value; async encoding equals sync bytes.
#[test]
fn json_user_seq_async_matches_sync_() {
    let sample = user_seq_sample_();
    let config = JsonFormatConfig::compact_default();
    let sync_bytes = {
        let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
        encode_all_::<_, UserSeqLegacy>(&mut encoder)
    };
    let async_value = decode_async_json_(
        UserSeqLegacy::denco_decoder(&config.message),
        JsonFormatConfig::compact_default(),
        &sync_bytes,
    );
    assert_eq!(async_value, sample);
    let async_bytes = encode_async_json_::<UserSeqLegacy, _>(JsonEncoder::new(
        async_value.denco_encoder(&config.message),
        config,
    ));
    assert_eq!(async_bytes, sync_bytes, "异步编码字节应等于同步编码字节");
}
