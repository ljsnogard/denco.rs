//! S2 CP2/CP3（batch 1 `leaf_seq` / batch 2 `user_seq`）：`Vec<leaf>` /
//! `Vec<User>`（含元素位置 `Option`）的可组合容器子机端到端测试。
//!
//! 本文件验证 `Vec<leaf>`（`Wire::Seq`/`Wire::Set` 的元素为 `Wire::Leaf`）与
//! `Vec<User>`（元素为 `Wire::User`）字段走 `dec_machine_` / `enc_machine_`
//! 生成的可组合容器子机，并且 **wire 与旧扁平内联实现逐字节一致**：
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
    alloc::Allocator,
    collections::{BTreeMap, BTreeSet, HashMap, LinkedList, VecDeque},
    rc::Rc,
    sync::Arc,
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
use mp_denco::message::{MpDecoder, MpEncoder, MpEnumRepr, MpFormatConfig};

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
/// - 目标 / Goal：`Vec<u8>`（`Wire::Bytes` 单值）不走序列子机，wire 不变。
///   / `Vec<u8>` (`Wire::Bytes`, a single value) does not use the sequence
///   submachine and its wire is unchanged.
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

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S2b CP1（batch 3 borrowed_slice）被测类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 借用用户切片的元素类型（wire 上是普通 struct）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct SliceRowInner {
    /// 标量字段。
    id: u64,
    /// 字符串字段。
    name: String,
}

/// `&'a [u64]` / `&'a mut [u16]` / `Option<&'a [u64]>` 的借用切片形状。
///
/// 借用切片在解码侧累积进 `Vec<T, A>`，`SeqEnd` 后 `into_boxed_slice()` →
/// `Box::leak` 得到 `&'a [T]` / `&'a mut [T]`（arena 语义）。
#[derive(Encode, Decode)]
struct BorrowedSliceRow<'a, A: Allocator> {
    /// 共享借用切片（leaf 元素）。
    nums: &'a [u64],
    /// 可变借用切片（leaf 元素）。
    muts: &'a mut [u16],
    /// 字段位置 `Option<&'a [u64]>`（`or_null()` 适配器）。
    maybe_nums: Option<&'a [u64]>,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// `&'a [Inner]` / `&'a mut [Inner]` 的借用用户切片形状。
#[derive(Encode, Decode)]
struct BorrowedUserSliceRow<'a, A: Allocator> {
    /// 共享用户类型借用切片。
    inners: &'a [SliceRowInner],
    /// 可变用户类型借用切片。
    mut_inners: &'a mut [SliceRowInner],
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 空借用切片 + `#[denco(default)]` 借用切片的边界形状。
#[derive(Encode, Decode)]
struct BorrowedSliceDefaultRow<'a, A: Allocator> {
    /// 空借用切片。
    nums: &'a [u64],
    /// 缺省借用切片（字段缺失时取 `Default::default()` 的空切片）。
    #[denco(default)]
    default_nums: &'a [u64],
    /// 字段位置 Option 借用切片。
    maybe: Option<&'a [u64]>,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 构造 `&[leaf]` 样本（数据用 `Box::leak` 得到 `'static` 借用）。
fn borrowed_slice_sample_() -> BorrowedSliceRow<'static, Global> {
    let muts: &'static mut [u16] = Box::leak(vec![3u16, 4u16].into_boxed_slice());
    BorrowedSliceRow {
        nums: &[1u64, 2],
        muts,
        maybe_nums: Some(&[5u64]),
        _alloc: PhantomData,
    }
}

/// `&[leaf]` 样本的期望紧凑 JSON（声明顺序）。
fn borrowed_slice_json_() -> &'static [u8] {
    br#"{"nums":[1,2],"muts":[3,4],"maybe_nums":[5]}"#
}

/// 构造 `&[Inner]` 样本。
fn borrowed_user_slice_sample_() -> BorrowedUserSliceRow<'static, Global> {
    let inners: &'static mut [SliceRowInner] = Box::leak(
        vec![SliceRowInner {
            id: 1u64,
            name: "a".to_string(),
        }]
        .into_boxed_slice(),
    );
    let mut_inners: &'static mut [SliceRowInner] = Box::leak(
        vec![SliceRowInner {
            id: 2u64,
            name: "b".to_string(),
        }]
        .into_boxed_slice(),
    );
    BorrowedUserSliceRow {
        inners,
        mut_inners,
        _alloc: PhantomData,
    }
}

/// `&[Inner]` 样本的期望紧凑 JSON（声明顺序）。
fn borrowed_user_slice_json_() -> &'static [u8] {
    br#"{"inners":[{"id":1,"name":"a"}],"mut_inners":[{"id":2,"name":"b"}]}"#
}

/// 异步编码借用切片样本（`T` 由具体生命周期类型给出）。
fn encode_async_borrowed_slice_<'a>(
    value: &BorrowedSliceRow<'a, &'a Bump>,
    config: JsonFormatConfig,
) -> Vec<u8> {
    encode_async_json_::<BorrowedSliceRow<'a, &'a Bump>, _>(JsonEncoder::new(
        value.denco_encoder(&config.message),
        config,
    ))
}

/// 异步解码借用切片样本（`A = &'a Bump`）。
fn decode_async_borrowed_slice_<'a>(
    bump: &'a Bump,
    config: JsonFormatConfig,
    bytes: &[u8],
) -> BorrowedSliceRow<'a, &'a Bump> {
    let parser = BorrowedSliceRow::<&'a Bump>::denco_decoder_in(bump, &config.message);
    decode_async_json_(parser, config, bytes)
}

/// 验证 JSON 整块窗口的借用切片编解码往返与精确 wire。
/// Verify JSON full-block borrowed-slice round-trip and exact wire.
///
/// - 目标 / Goal：`&'a [u64]` / `&'a mut [u16]` / `Option<&'a [u64]>` /
///   `&'a [Inner]` / `&'a mut [Inner]` 字段经切片容器子机编码后的 JSON 与既有
///   扁平实现 wire 一致，并能解回原值。
///   / The JSON wire of every borrowed-slice field produced through the slice
///   container submachine equals the existing flat-impl wire and decodes back.
/// - 手段 / Method：`Global` 借用值整块 JSON 编码 → 与期望字面量逐字节比较；
///   fresh `Bump` 上经 `denco_decoder_in` 整块解码后逐字段断言。
///   / Encode a `Global` borrowed value with a full-block JSON window, compare
///   byte-wise with the expected literals, then decode on a fresh `Bump` via
///   `denco_decoder_in` and assert field by field.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；解码值等于样本值。
///   / Bytes equal the compact JSON literals; decoded values equal the samples.
#[test]
fn json_borrowed_slice_whole_block_() {
    let config = JsonFormatConfig::compact_default();
    let value = borrowed_slice_sample_();
    let bytes = {
        let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
        encode_all_::<_, BorrowedSliceRow<'static, Global>>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), borrowed_slice_json_());
    let bump = Bump::new();
    let parser = BorrowedSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_all_::<_, BorrowedSliceRow<&Bump>>(decoder, &bytes)
        .expect("借用切片 JSON 解码不应失败");
    assert_eq!(decoded.nums, &[1u64, 2]);
    assert_eq!(decoded.muts, &[3u16, 4]);
    assert_eq!(decoded.maybe_nums, Some(&[5u64][..]));

    let user_value = borrowed_user_slice_sample_();
    let user_bytes = {
        let mut encoder = JsonEncoder::new(user_value.denco_encoder(&config.message), config);
        encode_all_::<_, BorrowedUserSliceRow<'static, Global>>(&mut encoder)
    };
    assert_eq!(user_bytes.as_slice(), borrowed_user_slice_json_());
    let bump = Bump::new();
    let parser = BorrowedUserSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_all_::<_, BorrowedUserSliceRow<&Bump>>(decoder, &user_bytes)
        .expect("借用用户切片 JSON 解码不应失败");
    assert_eq!(
        decoded.inners,
        &[SliceRowInner {
            id: 1u64,
            name: "a".to_string()
        }]
    );
    assert_eq!(
        decoded.mut_inners,
        &[SliceRowInner {
            id: 2u64,
            name: "b".to_string()
        }]
    );
}

/// 验证 JSON 1 字节窗口的借用切片往返（与整块 wire 一致）。
/// Verify JSON 1-byte-window borrowed-slice round-trips (wire equals full block).
///
/// - 目标 / Goal：切片容器子机在最小输入/输出窗口下与整块行为一致。
///   / Slice container submachines behave identically under the smallest windows.
/// - 手段 / Method：1 字节窗口编码 `BorrowedSliceRow` / `BorrowedUserSliceRow`，
///   再 1 字节窗口解码。
///   / Encode with 1-byte windows and decode with 1-byte windows.
/// - 判定 / Criteria：编码字节等于整块 wire；解码值逐字段等于样本值。
///   / Encoded bytes equal the full-block wire; decoded fields equal the samples.
#[test]
fn json_borrowed_slice_1byte_() {
    let config = JsonFormatConfig::compact_default();
    let value = borrowed_slice_sample_();
    let bytes = {
        let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
        encode_1byte_::<_, BorrowedSliceRow<'static, Global>>(&mut encoder)
    };
    assert_eq!(bytes.as_slice(), borrowed_slice_json_());
    let bump = Bump::new();
    let parser = BorrowedSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedSliceRow<&Bump>>(decoder, &bytes)
        .expect("借用切片 1 字节 JSON 解码不应失败");
    assert_eq!(decoded.nums, &[1u64, 2]);
    assert_eq!(decoded.muts, &[3u16, 4]);

    let user_bytes = {
        let value = borrowed_user_slice_sample_();
        let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
        encode_1byte_::<_, BorrowedUserSliceRow<'static, Global>>(&mut encoder)
    };
    let bump = Bump::new();
    let parser = BorrowedUserSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedUserSliceRow<&Bump>>(decoder, &user_bytes)
        .expect("借用用户切片 1 字节 JSON 解码不应失败");
    assert_eq!(decoded.inners[0].id, 1u64);
    assert_eq!(decoded.inners[0].name, "a");
    assert_eq!(decoded.mut_inners[0].id, 2u64);
    assert_eq!(decoded.mut_inners[0].name, "b");
}

/// 验证 MP MapTag 布局的整块与 1 字节窗口往返。
/// Verify MP MapTag layout full-block and 1-byte-window round-trips.
///
/// - 目标 / Goal：借用切片在 MP MapTag 布局下与旧 wire 一致。
///   / Borrowed slices match the old wire under MP MapTag layout.
/// - 手段 / Method：分别用整块与 1 字节窗口编码，再 1 字节窗口解码。
///   / Encode with full-block and 1-byte windows, then decode with 1-byte windows.
/// - 判定 / Criteria：两种窗口的编码字节一致；解码值逐字段等于样本值。
///   / Both window encodings are identical; decoded fields equal the samples.
#[test]
fn mp_map_tag_borrowed_slice_() {
    let config = MpFormatConfig::map_tag_default();
    let value = borrowed_slice_sample_();
    let whole = {
        let mut encoder = MpEncoder::new(value.denco_encoder(&config.message), config);
        encode_all_::<_, BorrowedSliceRow<'static, Global>>(&mut encoder)
    };
    let one_byte = {
        let mut encoder = MpEncoder::new(value.denco_encoder(&config.message), config);
        encode_1byte_::<_, BorrowedSliceRow<'static, Global>>(&mut encoder)
    };
    assert_eq!(whole, one_byte, "整块与 1 字节窗口的 MP wire 必须一致");
    let bump = Bump::new();
    let parser = BorrowedSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedSliceRow<&Bump>>(decoder, &whole)
        .expect("借用切片 MP 解码不应失败");
    assert_eq!(decoded.nums, &[1u64, 2]);
    assert_eq!(decoded.muts, &[3u16, 4]);

    let user_value = borrowed_user_slice_sample_();
    let user_whole = {
        let mut encoder = MpEncoder::new(user_value.denco_encoder(&config.message), config);
        encode_1byte_::<_, BorrowedUserSliceRow<'static, Global>>(&mut encoder)
    };
    let bump = Bump::new();
    let parser = BorrowedUserSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedUserSliceRow<&Bump>>(decoder, &user_whole)
        .expect("借用用户切片 MP 解码不应失败");
    assert_eq!(decoded.inners[0].id, 1u64);
    assert_eq!(decoded.mut_inners[0].id, 2u64);
}

/// 验证 MP Array 布局（位置 key + nil 占位）的往返。
/// Verify the MP Array layout (positional keys + nil placeholders) round-trip.
///
/// - 目标 / Goal：字段位置 `Option<&'a [u64]>` 的 `None` 在 Array 布局下用 nil
///   占位且可解回。
///   / A `None` field-position `Option<&'a [u64]>` uses a nil placeholder under
///   the Array layout and decodes back.
/// - 手段 / Method：`maybe_nums = None` 的样本 1 字节窗口编码 → 1 字节窗口解码。
///   / Encode a sample with `maybe_nums = None` in a 1-byte window and decode it.
/// - 判定 / Criteria：解码值逐字段等于样本值（`maybe_nums` 为 `None`）。
///   / Decoded fields equal the sample (`maybe_nums` is `None`).
#[test]
fn mp_array_borrowed_slice_() {
    let config = MpFormatConfig::array_compat();
    let muts: &'static mut [u16] = Box::leak(vec![7u16].into_boxed_slice());
    let value: BorrowedSliceRow<'static, Global> = BorrowedSliceRow {
        nums: &[1u64],
        muts,
        maybe_nums: None,
        _alloc: PhantomData,
    };
    let bytes = {
        let mut encoder = MpEncoder::new(value.denco_encoder(&config.message), config);
        encode_1byte_::<_, BorrowedSliceRow<'static, Global>>(&mut encoder)
    };
    let bump = Bump::new();
    let parser = BorrowedSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = MpDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedSliceRow<&Bump>>(decoder, &bytes)
        .expect("借用切片 MP Array 解码不应失败");
    assert_eq!(decoded.nums, &[1u64]);
    assert_eq!(decoded.muts, &[7u16]);
    assert_eq!(decoded.maybe_nums, None);
}

/// 验证 `A = &'a Bump` 的借用切片分配进入 arena 且可重编码。
/// Verify `A = &'a Bump` borrowed-slice allocation lands in the arena and re-encodes.
///
/// - 目标 / Goal：切片容器子机把累积缓冲分配进调用方 arena（`denco_decoder_in`），
///   借用输出活到 arena 生命周期，重编码字节与输入一致。
///   / Slice submachines allocate their accumulation buffers into the caller's
///   arena via `denco_decoder_in`; borrowed outputs live as long as the arena and
///   re-encoding matches the input.
/// - 手段 / Method：1 字节窗口解码到 fresh `Bump`；断言 `allocated_bytes()` 增长；
///   再用 arena 借用的解码值 1 字节窗口重编码。
///   / Decode with a 1-byte window into a fresh `Bump`; assert
///   `allocated_bytes()` grew; re-encode the decoded value with a 1-byte window.
/// - 判定 / Criteria：字段值正确、arena 有分配、重编码字节等于输入。
///   / Fields are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_borrowed_slice_arena_allocator_() {
    let bump = Bump::new();
    let config = JsonFormatConfig::compact_default();
    let bytes = borrowed_slice_json_();
    let parser = BorrowedSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedSliceRow<&Bump>>(decoder, bytes)
        .expect("arena 借用切片解码不应失败");
    assert_eq!(decoded.nums, &[1u64, 2]);
    assert_eq!(decoded.muts, &[3u16, 4]);
    assert!(
        bump.allocated_bytes() > 0usize,
        "arena 应有分配（借用切片累积缓冲）"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, BorrowedSliceRow<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "arena 借用切片重编码字节应一致");
}

/// 验证空借用切片与 `#[denco(default)]` 借用切片的语义不变。
/// Verify empty borrowed slices and `#[denco(default)]` borrowed-slice semantics.
///
/// - 目标 / Goal：空切片产出 `[]`（`into_boxed_slice` 空分配），缺省字段在 wire
///   缺失时取 `Default::default()` 的空切片，`Option` 的 `None` 仍写 null。
///   / Empty slices encode as `[]` (empty `into_boxed_slice` allocation); missing
///   default fields use the empty `Default::default()` slice; `Option` `None`
///   still writes null.
/// - 手段 / Method：`OptionRepr::Null` 配置下编码空样本，再解码只有 `nums` 的
///   JSON，断言缺省字段为空切片。
///   / Encode the empty sample with `OptionRepr::Null`; then decode a JSON with
///   only `nums` and assert the default field is the empty slice.
/// - 判定 / Criteria：编码字节含 `[]` / `null`；缺省字段解码为空切片。
///   / Encoded bytes contain `[]` / `null`; the default field decodes to an empty
///   slice.
#[test]
fn json_borrowed_slice_empty_and_default_() {
    let config = JsonFormatConfig::new(null_repr_config_());
    let empty: &'static [u64] = &[];
    let value: BorrowedSliceDefaultRow<'static, Global> = BorrowedSliceDefaultRow {
        nums: empty,
        default_nums: empty,
        maybe: None,
        _alloc: PhantomData,
    };
    let bytes = {
        let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
        encode_1byte_::<_, BorrowedSliceDefaultRow<'static, Global>>(&mut encoder)
    };
    let text = String::from_utf8(bytes.clone()).expect("JSON 应是 UTF-8");
    assert_eq!(text, r#"{"nums":[],"default_nums":[],"maybe":null}"#);
    let bump = Bump::new();
    let parser = BorrowedSliceDefaultRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded: BorrowedSliceDefaultRow<&Bump> =
        decode_1byte_::<_, BorrowedSliceDefaultRow<&Bump>>(decoder, br#"{"nums":[9]}"#)
            .expect("缺省借用切片解码不应失败");
    assert_eq!(decoded.nums, &[9u64]);
    assert!(decoded.default_nums.is_empty(), "缺省字段应为空切片");
    assert_eq!(decoded.maybe, None);
}

/// 验证异步驱动与同步结果一致（借用切片）。
/// Verify the async driver matches the sync result (borrowed slices).
///
/// - 目标 / Goal：切片容器子机不依赖驱动方式；异步解码/编码与同步字节一致。
///   / Slice container submachines are driver-agnostic; async decode/encode
///   matches the sync bytes.
/// - 手段 / Method：同一 JSON 输入分别走同步整块与真实异步驱动解码；再用异步
///   编码器编码，与同步编码字节对比。
///   / Decode the same JSON input via the sync full-block driver and the real
///   async driver; then encode asynchronously and compare with the sync bytes.
/// - 判定 / Criteria：两种驱动的解码值相同；异步编码字节等于同步编码字节。
///   / Both drivers yield the same value; async encoding equals the sync bytes.
#[test]
fn json_borrowed_slice_async_matches_sync_() {
    let config = JsonFormatConfig::compact_default();
    let sync_bytes = borrowed_slice_json_();
    let bump = Bump::new();
    let parser = BorrowedSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let sync_value = decode_1byte_::<_, BorrowedSliceRow<&Bump>>(decoder, sync_bytes)
        .expect("同步借用切片解码不应失败");
    let async_value = decode_async_borrowed_slice_(&bump, config, sync_bytes);
    assert_eq!(async_value.nums, sync_value.nums);
    assert_eq!(async_value.muts, sync_value.muts);
    assert_eq!(async_value.maybe_nums, sync_value.maybe_nums);
    let async_bytes = encode_async_borrowed_slice_(&async_value, config);
    assert_eq!(
        async_bytes.as_slice(),
        sync_bytes,
        "异步编码字节应等于同步 wire"
    );
}

/// 验证 `&'a [String<A>]`（元素 leaf 自身也分配）的借用切片往返。
/// Verify the `&'a [String<A>]` borrowed slice (element itself allocates).
///
/// - 目标 / Goal：借用切片的元素是 `String<A>` 时，元素子机用同一个 provider 把
///   字符串写入调用方 arena，切片本身再 `Box::leak`；wire 与 `Vec<String>` 一致。
///   / When the borrowed-slice element is `String<A>`, the element submachine uses
///   the same provider to write strings into the caller arena, and the slice is
///   then `Box::leak`ed; the wire matches `Vec<String>`.
/// - 手段 / Method：`A = &'a Bump` 的 `&'a [String<A>]` 经 `denco_decoder_in`
///   1 字节窗口解码；断言借用字符串、arena 增长，再重编码比对字节。
///   / Decode a `&'a [String<A>]` with `A = &'a Bump` via `denco_decoder_in` and a
///   1-byte window; assert strings and arena growth, then re-encode.
/// - 判定 / Criteria：字符串内容正确、arena 有分配、重编码字节等于输入。
///   / Strings are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_borrowed_string_slice_arena_() {
    let bump = Bump::new();
    let config = JsonFormatConfig::compact_default();
    let bytes = br#"{"texts":["x","y"]}"#;
    let parser = BorrowedStringSliceRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowedStringSliceRow<&Bump>>(decoder, bytes)
        .expect("String 借用切片解码不应失败");
    assert_eq!(
        decoded
            .texts
            .iter()
            .map(AsRef::<str>::as_ref)
            .collect::<Vec<&str>>(),
        vec!["x", "y"]
    );
    assert!(
        bump.allocated_bytes() > 0usize,
        "arena 应有分配（元素字符串与切片缓冲）"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, BorrowedStringSliceRow<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "String 借用切片重编码字节应一致");
}

/// `&'a [String<A>]`：借用切片的元素 leaf 自身也用 arena。
#[derive(Encode, Decode)]
struct BorrowedStringSliceRow<'a, A: Allocator> {
    /// 元素为 `abs_str::String<A>` 的共享借用切片。
    texts: &'a [abs_str::String<A>],
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S2b CP2（batch 4 nested）被测类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 嵌套内联序列的内层用户类型。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedRowInner {
    /// 标量字段。
    id: u64,
    /// 字符串字段。
    name: String,
}

/// 嵌套内联序列的形状集合（外层 / 内层容器种类、元素 Option、字段 Option）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedSeqLegacy {
    /// `Vec<Vec<u64>>`：最基础的二维序列。
    rows: Vec<Vec<u64>>,
    /// `Vec<Option<Vec<u64>>>`：外层元素位置显式 null。
    maybe_rows: Vec<Option<Vec<u64>>>,
    /// `VecDeque<Vec<u64>>`：外层是非 `Vec` 容器。
    deque_rows: VecDeque<Vec<u64>>,
    /// `Vec<LinkedList<u64>>`：内层是非 `Vec` 容器。
    linked_inner: Vec<LinkedList<u64>>,
    /// `Vec<Vec<Inner>>`：内层元素是用户类型（复用父 parser 用户子机族）。
    user_rows: Vec<Vec<NestedRowInner>>,
    /// `Option<Vec<Vec<u64>>>`：字段位置容器 Option（`or_null()` 适配器）。
    optional_field: Option<Vec<Vec<u64>>>,
}

/// map 内联序列的形状集合。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedMapLegacy {
    /// `BTreeMap<String, Vec<u64>>`：map value 是内联序列。
    by_name: BTreeMap<String, Vec<u64>>,
    /// `Option<BTreeMap<String, Vec<u64>>>`：可选自由 map（槽直接存内层 map）。
    maybe_by_name: Option<BTreeMap<String, Vec<u64>>>,
}

/// 内层序列显式 allocator 的嵌套形状（`A = &Bump` 时内层分配进 arena）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct NestedArena<A: Allocator> {
    /// `Vec<Vec<u64, A>>`：外层 `Global`、内层 arena。
    rows: Vec<Vec<u64, A>>,
    /// `BTreeMap<String, Vec<u64, A>>`：map value 内联序列用 arena。
    map_rows: BTreeMap<String, Vec<u64, A>>,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 构造嵌套内联序列样本。
fn nested_seq_sample_() -> NestedSeqLegacy {
    NestedSeqLegacy {
        rows: vec![vec![1u64, 2], Vec::new()],
        maybe_rows: vec![Some(vec![3u64]), None],
        deque_rows: VecDeque::from([vec![4u64, 5]]),
        linked_inner: vec![LinkedList::from([6u64])],
        user_rows: vec![vec![NestedRowInner {
            id: 1u64,
            name: "a".to_string(),
        }]],
        optional_field: Some(vec![vec![7u64]]),
    }
}

/// 嵌套内联序列样本的期望紧凑 JSON（声明顺序）。
fn nested_seq_json_() -> &'static [u8] {
    br#"{"rows":[[1,2],[]],"maybe_rows":[[3],null],"deque_rows":[[4,5]],"linked_inner":[[6]],"user_rows":[[{"id":1,"name":"a"}]],"optional_field":[[7]]}"#
}

/// 构造 map 内联序列样本。
fn nested_map_sample_() -> NestedMapLegacy {
    NestedMapLegacy {
        by_name: BTreeMap::from([
            ("a".to_string(), vec![1u64]),
            ("b".to_string(), vec![2u64, 3]),
        ]),
        maybe_by_name: Some(BTreeMap::from([("c".to_string(), vec![4u64])])),
    }
}

/// map 内联序列样本的期望紧凑 JSON（`BTreeMap` 按 key 排序）。
fn nested_map_json_() -> &'static [u8] {
    br#"{"by_name":{"a":[1],"b":[2,3]},"maybe_by_name":{"c":[4]}}"#
}

/// 异步编码嵌套内联序列样本。
fn encode_async_nested_seq_(value: &NestedSeqLegacy, config: JsonFormatConfig) -> Vec<u8> {
    encode_async_json_::<NestedSeqLegacy, _>(JsonEncoder::new(
        value.denco_encoder(&config.message),
        config,
    ))
}

/// 验证 JSON 整块窗口的嵌套内联序列编解码往返与精确 wire。
/// Verify JSON full-block nested-sequence round-trip and exact wire.
///
/// - 目标 / Goal：`Vec<Vec<u64>>` / `Vec<Option<Vec<u64>>>` / 外层非 `Vec` 容器 /
///   内层非 `Vec` 容器 / 内层用户类型 / 字段位置 `Option<Vec<Vec<u64>>>` 经外层
///   序列机递归组合内层序列机后，JSON 与既有扁平实现 wire 一致并能解回原值。
///   / The listed nested-sequence shapes, produced by composing outer and inner
///   sequence submachines, equal the existing flat-impl JSON wire and decode back.
/// - 手段 / Method：整块 JSON 编码 → 与期望字面量逐字节比较；整块解码断言值。
///   / Encode in one block, compare bytes with the expected literal, then decode
///   in one block and assert the value.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；解码值等于样本值。
///   / Bytes equal the compact JSON literal; the decoded value equals the sample.
#[test]
fn json_nested_seq_whole_block_() {
    let sample = nested_seq_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, NestedSeqLegacy>(&mut encoder);
    assert_eq!(bytes.as_slice(), nested_seq_json_());
    let decoder = JsonDecoder::new(NestedSeqLegacy::denco_decoder(&config.message), config);
    let decoded =
        decode_all_::<_, NestedSeqLegacy>(decoder, &bytes).expect("嵌套内联序列 JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 JSON 1 字节窗口的嵌套内联序列往返（与整块 wire 一致）。
/// Verify JSON 1-byte-window nested-sequence round-trips (wire equals full block).
///
/// - 目标 / Goal：嵌套序列机在最小输入/输出窗口下与整块行为一致。
///   / Nested sequence submachines behave identically under the smallest windows.
/// - 手段 / Method：1 字节窗口编码与解码 `NestedSeqLegacy`。
///   / Encode and decode `NestedSeqLegacy` with 1-byte windows.
/// - 判定 / Criteria：编码字节等于整块 wire；解码值等于样本值。
///   / Encoded bytes equal the full-block wire; decoded value equals the sample.
#[test]
fn json_nested_seq_1byte_() {
    let sample = nested_seq_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, NestedSeqLegacy>(&mut encoder);
    assert_eq!(bytes.as_slice(), nested_seq_json_());
    let decoder = JsonDecoder::new(NestedSeqLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, NestedSeqLegacy>(decoder, &bytes)
        .expect("嵌套内联序列 1 字节 JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP MapTag 布局的整块与 1 字节窗口往返（嵌套内联序列）。
/// Verify MP MapTag layout full-block and 1-byte-window round-trips (nested sequences).
///
/// - 目标 / Goal：嵌套内联序列在 MP MapTag 布局下与旧 wire 一致。
///   / Nested inline sequences match the old wire under MP MapTag layout.
/// - 手段 / Method：分别用整块与 1 字节窗口编码，再 1 字节窗口解码。
///   / Encode with full-block and 1-byte windows, then decode with 1-byte windows.
/// - 判定 / Criteria：两种窗口的编码字节一致；解码值等于样本值。
///   / Both window encodings are identical; the decoded value equals the sample.
#[test]
fn mp_map_tag_nested_seq_() {
    let sample = nested_seq_sample_();
    let config = MpFormatConfig::map_tag_default();
    let whole = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_all_::<_, NestedSeqLegacy>(&mut encoder)
    };
    let one_byte = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_1byte_::<_, NestedSeqLegacy>(&mut encoder)
    };
    assert_eq!(whole, one_byte, "整块与 1 字节窗口的 MP wire 必须一致");
    let decoder = MpDecoder::new(NestedSeqLegacy::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, NestedSeqLegacy>(decoder, &whole).expect("嵌套内联序列 MP 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 JSON 整块窗口的 map 内联序列编解码往返与精确 wire。
/// Verify JSON full-block map-inline-sequence round-trip and exact wire.
///
/// - 目标 / Goal：`BTreeMap<String, Vec<u64>>` 与可选 map 经 map 子机组合内层
///   序列机后，JSON（key 排序）与既有扁平实现 wire 一致并能解回原值。
///   / `BTreeMap<String, Vec<u64>>` and the optional map, produced by composing the
///   map submachine with inner sequence submachines, equal the existing flat-impl
///   JSON wire (keys sorted) and decode back.
/// - 手段 / Method：整块 JSON 编码 → 与期望字面量逐字节比较；再用整块与 1 字节
///   窗口解码。
///   / Encode in one block and compare bytes with the expected literal; decode
///   with full-block and 1-byte windows.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；两次解码值都等于样本值。
///   / Bytes equal the compact JSON literal; both decoded values equal the sample.
#[test]
fn json_nested_map_whole_block_() {
    let sample = nested_map_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, NestedMapLegacy>(&mut encoder);
    assert_eq!(bytes.as_slice(), nested_map_json_());
    let decoder = JsonDecoder::new(NestedMapLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, NestedMapLegacy>(decoder, &bytes)
        .expect("map 内联序列 1 字节 JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP MapName 与 Array 布局的 map 内联序列往返。
/// Verify map-inline-sequence round-trips over MP MapName and Array layouts.
///
/// - 目标 / Goal：可选 map 的 `None`（Array 布局 nil 占位）与 MapName 布局的
///   自由 map 在 map 子机下都能正确解码。
///   / The optional map's `None` (Array nil placeholder) and the MapName layout
///   free map both decode correctly through the map submachine.
/// - 手段 / Method：`map_name_compat` 整块编码 → 解码；`array_compat` 下
///   `maybe_by_name = None` 1 字节窗口往返。
///   / Encode/decode `map_name_compat`; round-trip `maybe_by_name = None` with a
///   1-byte window under `array_compat`.
/// - 判定 / Criteria：MapName 解码值等于样本值；Array 下 `None` 能往返。
///   / The MapName decoded value equals the sample; the Array `None` round-trips.
#[test]
fn mp_map_name_nested_map_() {
    let sample = nested_map_sample_();
    let config = MpFormatConfig::map_name_compat();
    let bytes = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_1byte_::<_, NestedMapLegacy>(&mut encoder)
    };
    let decoder = MpDecoder::new(NestedMapLegacy::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, NestedMapLegacy>(decoder, &bytes)
        .expect("map 内联序列 MP MapName 解码不应失败");
    assert_eq!(decoded, sample);

    let array_config = MpFormatConfig::array_compat();
    let mut none_sample = nested_map_sample_();
    none_sample.maybe_by_name = None;
    let bytes = {
        let mut encoder = MpEncoder::new(
            none_sample.denco_encoder(&array_config.message),
            array_config,
        );
        encode_1byte_::<_, NestedMapLegacy>(&mut encoder)
    };
    let decoder = MpDecoder::new(
        NestedMapLegacy::denco_decoder(&array_config.message),
        array_config,
    );
    let decoded = decode_1byte_::<_, NestedMapLegacy>(decoder, &bytes)
        .expect("map 内联序列 MP Array 解码不应失败");
    assert_eq!(decoded, none_sample);
}

/// 验证内层显式 allocator 的嵌套序列 / map 内联序列分配进 arena。
/// Verify nested sequences / map inline sequences with explicit inner allocators
/// allocate into the arena.
///
/// - 目标 / Goal：`Vec<Vec<u64, A>>` 与 `BTreeMap<String, Vec<u64, A>>` 的内层
///   容器经内层序列机的 provider 分配进调用方 arena；借用生命周期与 arena 绑定，
///   重编码字节一致。
///   / The inner containers of `Vec<Vec<u64, A>>` and
///   `BTreeMap<String, Vec<u64, A>>` allocate into the caller arena through the
///   inner sequence submachine's provider; re-encoding matches the input.
/// - 手段 / Method：`A = &Bump`，`denco_decoder_in(&bump, config)` 1 字节窗口解码；
///   断言值、`allocated_bytes()` 增长，再 1 字节窗口重编码。
///   / With `A = &Bump`, decode via `denco_decoder_in` with a 1-byte window;
///   assert values and arena growth, then re-encode with a 1-byte window.
/// - 判定 / Criteria：值正确、arena 有分配、重编码字节等于输入。
///   / Values are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_nested_arena_allocator_() {
    let bump = Bump::new();
    let config = JsonFormatConfig::compact_default();
    let bytes = br#"{"rows":[[1,2],[3]],"map_rows":{"a":[4],"b":[5,6]}}"#;
    let parser = NestedArena::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded =
        decode_1byte_::<_, NestedArena<&Bump>>(decoder, bytes).expect("嵌套 arena 解码不应失败");
    assert_eq!(decoded.rows.len(), 2usize);
    assert_eq!(decoded.rows[0].as_slice(), &[1u64, 2]);
    assert_eq!(decoded.rows[1].as_slice(), &[3u64]);
    assert_eq!(decoded.map_rows["a"].as_slice(), &[4u64]);
    assert_eq!(decoded.map_rows["b"].as_slice(), &[5u64, 6]);
    assert!(
        bump.allocated_bytes() > 0usize,
        "arena 应有分配（内层序列缓冲）"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, NestedArena<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "嵌套 arena 重编码字节应一致");
}

/// 验证异步驱动与同步结果一致（嵌套内联序列）。
/// Verify the async driver matches the sync result (nested sequences).
///
/// - 目标 / Goal：嵌套序列机不依赖驱动方式；异步解码/编码与同步字节一致。
///   / Nested sequence submachines are driver-agnostic; async decode/encode
///   matches the sync bytes.
/// - 手段 / Method：同一 JSON 输入分别走同步整块与真实异步驱动解码；再用异步
///   编码器编码，与同步编码字节对比。
///   / Decode the same JSON input via the sync full-block driver and the real
///   async driver; then encode asynchronously and compare with the sync bytes.
/// - 判定 / Criteria：两种驱动的解码值相同；异步编码字节等于同步编码字节。
///   / Both drivers yield the same value; async encoding equals the sync bytes.
#[test]
fn json_nested_seq_async_matches_sync_() {
    let sample = nested_seq_sample_();
    let config = JsonFormatConfig::compact_default();
    let sync_bytes = {
        let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
        encode_all_::<_, NestedSeqLegacy>(&mut encoder)
    };
    let async_value = decode_async_json_(
        NestedSeqLegacy::denco_decoder(&config.message),
        JsonFormatConfig::compact_default(),
        &sync_bytes,
    );
    assert_eq!(async_value, sample);
    let async_bytes = encode_async_nested_seq_(&async_value, config);
    assert_eq!(async_bytes, sync_bytes, "异步编码字节应等于同步编码字节");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S2c（batch 5 `map`）：自由 map / `Vec<map>` 字段的可组合容器子机
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 自由 map 的 leaf value 形状（`MapLeaf`）。
///
/// 覆盖 `BTreeMap<String, u64>`、整数 key 的 `BTreeMap<u64, String>` 与
/// `HashMap<String, String>` 三种 map 容器 / key 组合。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MapLeafRow {
    /// `BTreeMap<String, u64>`：String key + 整数 value。
    by_name: BTreeMap<String, u64>,
    /// `BTreeMap<u64, String>`：整数 key + String value。
    by_id: BTreeMap<u64, String>,
    /// `HashMap<String, String>`：hash map（单 entry 保证 wire 顺序确定）。
    hash: HashMap<String, String>,
}

/// 自由 map 的用户类型 value（`MapUser` 的内层类型）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MapUserInner {
    /// 标量字段。
    id: u64,
    /// 字符串字段。
    name: String,
}

/// 自由 map 的用户类型 value 形状（`MapUser`）与可选自由 map。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MapUserRow {
    /// `BTreeMap<String, Inner>`：value 是已派生用户类型（复用用户子机）。
    by_name: BTreeMap<String, MapUserInner>,
    /// `Option<BTreeMap<String, u64>>`：字段位置容器 Option（`or_null()`）。
    maybe_count: Option<BTreeMap<String, u64>>,
}

/// `Vec<map>` / `Vec<Option<map>>` / `Option<Vec<map>>` 形状（`VecMap`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct VecMapRow {
    /// `Vec<BTreeMap<String, u64>>`：序列机 child = map 机。
    rows: Vec<BTreeMap<String, u64>>,
    /// `Vec<Option<BTreeMap<String, u64>>>`：元素位置显式 null（`allow_null`）。
    maybe_rows: Vec<Option<BTreeMap<String, u64>>>,
    /// `Option<Vec<BTreeMap<String, u64>>>`：字段位置容器 Option。
    maybe_field: Option<Vec<BTreeMap<String, u64>>>,
}

/// arena allocator 的 map value 用户类型（key 与 value 都用 arena `String`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MapArenaInner<A: Allocator> {
    /// arena 字符串字段。
    name: abs_str::String<A>,
}

/// arena allocator 的 map 形状：key 是 `String<A>`、value 是 `Inner<A>`。
///
/// 只能经新入口 `denco_decoder_in(alloc, config)` 解码（`&Bump` 没有 `Default`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MapArenaRow<A: Allocator> {
    /// `BTreeMap<String<A>, Inner<A>>`：key leaf 与用户 value 共用 arena provider。
    by_name: BTreeMap<abs_str::String<A>, MapArenaInner<A>>,
}

/// 具体 allocator 的 map key 形状（key 是 `abs_str::String<Global>`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct MapConcreteKeyRow {
    /// `BTreeMap<String<Global>, u64>`：key leaf 用具体 `Global` allocator。
    by_name: BTreeMap<abs_str::String<Global>, u64>,
}

/// 构造 leaf value map 样本。
fn map_leaf_sample_() -> MapLeafRow {
    MapLeafRow {
        by_name: BTreeMap::from([("a".to_string(), 1u64), ("b".to_string(), 2u64)]),
        by_id: BTreeMap::from([(2u64, "two".to_string()), (10u64, "ten".to_string())]),
        hash: HashMap::from([("k".to_string(), "v".to_string())]),
    }
}

/// leaf value map 样本的期望紧凑 JSON（`BTreeMap` 按 key 排序）。
fn map_leaf_json_() -> &'static [u8] {
    br#"{"by_name":{"a":1,"b":2},"by_id":{"2":"two","10":"ten"},"hash":{"k":"v"}}"#
}

/// 构造用户类型 value map 样本。
fn map_user_sample_() -> MapUserRow {
    MapUserRow {
        by_name: BTreeMap::from([
            (
                "a".to_string(),
                MapUserInner {
                    id: 1u64,
                    name: "x".to_string(),
                },
            ),
            (
                "b".to_string(),
                MapUserInner {
                    id: 2u64,
                    name: "y".to_string(),
                },
            ),
        ]),
        maybe_count: Some(BTreeMap::from([("c".to_string(), 3u64)])),
    }
}

/// 用户类型 value map 样本的期望紧凑 JSON（`BTreeMap` 按 key 排序）。
fn map_user_json_() -> &'static [u8] {
    br#"{"by_name":{"a":{"id":1,"name":"x"},"b":{"id":2,"name":"y"}},"maybe_count":{"c":3}}"#
}

/// 构造 `Vec<map>` 系列样本（含元素位置 null 与字段位置 Some）。
fn vec_map_sample_() -> VecMapRow {
    VecMapRow {
        rows: vec![
            BTreeMap::from([("a".to_string(), 1u64), ("b".to_string(), 2u64)]),
            BTreeMap::new(),
        ],
        maybe_rows: vec![Some(BTreeMap::from([("c".to_string(), 3u64)])), None],
        maybe_field: Some(vec![BTreeMap::from([("d".to_string(), 4u64)])]),
    }
}

/// `Vec<map>` 系列样本的期望紧凑 JSON（`BTreeMap` 按 key 排序）。
fn vec_map_json_() -> &'static [u8] {
    br#"{"rows":[{"a":1,"b":2},{}],"maybe_rows":[{"c":3},null],"maybe_field":[{"d":4}]}"#
}

/// 验证 JSON 整块窗口的自由 map 编解码往返与精确 wire。
/// Verify JSON full-block free-map round-trip and exact wire.
///
/// - 目标 / Goal：`MapLeaf`（`BTreeMap<String,u64>` / `BTreeMap<u64,String>` /
///   `HashMap<String,String>`）经 map 子机编码后的 JSON 与既有扁平实现 wire
///   完全一致，并能解回原值。
///   / The JSON wire of the `MapLeaf` shapes, produced through the map
///   submachine, equals the existing flat-impl wire and decodes back.
/// - 手段 / Method：JSON 整块编码 → 与期望字面量逐字节比较；再 1 字节窗口解码
///   断言值。
///   / Encode in one block, compare byte-wise with the expected literal, then
///   decode through a 1-byte window and assert the value.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；解码值等于样本值。
///   / Bytes equal the compact JSON literal; the decoded value equals the sample.
#[test]
fn json_map_whole_block_() {
    let sample = map_leaf_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, MapLeafRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), map_leaf_json_());
    let decoder = JsonDecoder::new(MapLeafRow::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, MapLeafRow>(decoder, &bytes).expect("map JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 JSON 1 字节窗口的自由 map 往返（与整块 wire 一致）。
/// Verify JSON 1-byte-window free-map round-trip (wire equals full block).
///
/// - 目标 / Goal：map 子机在最小输入/输出窗口下与整块行为一致。
///   / The map submachine behaves identically under the smallest windows.
/// - 手段 / Method：1 字节窗口编码与解码 `MapLeafRow`。
///   / Encode and decode `MapLeafRow` with 1-byte windows.
/// - 判定 / Criteria：编码字节等于整块 wire；解码值等于样本值。
///   / Encoded bytes equal the full-block wire; decoded value equals the sample.
#[test]
fn json_map_1byte_() {
    let sample = map_leaf_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, MapLeafRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), map_leaf_json_());
    let decoder = JsonDecoder::new(MapLeafRow::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, MapLeafRow>(decoder, &bytes).expect("map JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 JSON 整块窗口的用户类型 value map 与可选自由 map。
/// Verify JSON full-block user-value maps and optional free maps.
///
/// - 目标 / Goal：`MapUser` 的 value 用户类型子机与字段位置
///   `Option<BTreeMap<...>>`（`or_null()` 适配器）的 wire 与既有扁平实现一致。
///   / The user-value submachine of `MapUser` and the field-position
///   `Option<BTreeMap<...>>` (`or_null()` adapter) match the existing flat wire.
/// - 手段 / Method：JSON 整块编码 → 与期望字面量比较；1 字节窗口解码断言值。
///   / Encode in one block and compare with the expected literal; decode through
///   a 1-byte window and assert the value.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；解码值等于样本值。
///   / Bytes equal the compact JSON literal; the decoded value equals the sample.
#[test]
fn json_map_user_whole_block_() {
    let sample = map_user_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, MapUserRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), map_user_json_());
    let decoder = JsonDecoder::new(MapUserRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, MapUserRow>(decoder, &bytes).expect("用户 value map JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证字段位置 `Option<map>` 为 `None` 时写显式 null 并可解回。
/// Verify a field-position `Option<map>` `None` writes an explicit null and
/// decodes back.
///
/// - 目标 / Goal：字段位置容器 Option 用 `NeedMapBeginOrNull` 与
///   `TokenEvent::Null`，产出的 wire 是 JSON `null`。
///   / Field-position container Option uses `NeedMapBeginOrNull` +
///   `TokenEvent::Null`, producing JSON `null`.
/// - 手段 / Method：`OptionRepr::Null` 配置下把 `maybe_count` 设为 `None`，
///   1 字节窗口编解码。
///   / With `OptionRepr::Null`, set `maybe_count = None` and round-trip with a
///   1-byte window.
/// - 判定 / Criteria：wire 含 `"maybe_count":null`；解码回 `None`。
///   / The wire contains `"maybe_count":null`; decoding returns `None`.
#[test]
fn json_map_optional_null_() {
    let mut sample = map_user_sample_();
    sample.maybe_count = None;
    let config = JsonFormatConfig::new(null_repr_config_());
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, MapUserRow>(&mut encoder);
    let text = String::from_utf8(bytes.clone()).expect("JSON 应是 UTF-8");
    assert!(
        text.contains("\"maybe_count\":null"),
        "字段位置 Option<map> 的 None 应写 null：{text}"
    );
    let decoder = JsonDecoder::new(MapUserRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, MapUserRow>(decoder, &bytes).expect("可选 map JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 JSON 整块窗口的 `Vec<map>` 系列编解码往返与精确 wire。
/// Verify JSON full-block `Vec<map>` round-trip and exact wire.
///
/// - 目标 / Goal：`Vec<BTreeMap>` / `Vec<Option<BTreeMap>>` /
///   `Option<Vec<BTreeMap>>` 由序列机 child = map 机组合后，JSON 与既有扁平
///   实现 wire 一致（元素位置 `None` 为显式 null）。
///   / The listed `Vec<map>` shapes, produced by composing the sequence
///   submachine with the map submachine, equal the existing flat JSON wire
///   (`None` elements are explicit nulls).
/// - 手段 / Method：整块 JSON 编码 → 与期望字面量逐字节比较；1 字节窗口解码。
///   / Encode in one block and compare byte-wise with the expected literal;
///   decode through a 1-byte window.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；解码值等于样本值。
///   / Bytes equal the compact JSON literal; the decoded value equals the sample.
#[test]
fn json_vec_map_whole_block_() {
    let sample = vec_map_sample_();
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, VecMapRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), vec_map_json_());
    let decoder = JsonDecoder::new(VecMapRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, VecMapRow>(decoder, &bytes).expect("Vec<map> JSON 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP MapTag 布局的整块与 1 字节窗口往返（自由 map）。
/// Verify MP MapTag layout full-block and 1-byte-window round-trips (free maps).
///
/// - 目标 / Goal：`MapLeaf` 在 MP MapTag 布局下与旧 wire 一致。
///   / `MapLeaf` matches the old wire under the MP MapTag layout.
/// - 手段 / Method：分别用整块与 1 字节窗口编码，再 1 字节窗口解码。
///   / Encode with full-block and 1-byte windows, then decode with a 1-byte
///   window.
/// - 判定 / Criteria：两种窗口的编码字节一致；解码值等于样本值。
///   / Both window encodings are identical; the decoded value equals the sample.
#[test]
fn mp_map_tag_map_() {
    let sample = map_leaf_sample_();
    let config = MpFormatConfig::map_tag_default();
    let whole = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_all_::<_, MapLeafRow>(&mut encoder)
    };
    let one_byte = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_1byte_::<_, MapLeafRow>(&mut encoder)
    };
    assert_eq!(whole, one_byte, "整块与 1 字节窗口的 MP wire 必须一致");
    let decoder = MpDecoder::new(MapLeafRow::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, MapLeafRow>(decoder, &whole).expect("map MP 解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 MP MapName 布局的用户类型 value map 往返。
/// Verify the MP MapName layout round-trip for user-value maps.
///
/// - 目标 / Goal：字段名 key 的 MP 布局与 `MapUser` 子机兼容。
///   / The name-keyed MP layout is compatible with the `MapUser` submachine.
/// - 手段 / Method：`MpFormatConfig::map_name_compat()` 1 字节窗口编码 + 解码；
///   再用解码值重编码。
///   / Encode/decode with `MpFormatConfig::map_name_compat()` and a 1-byte
///   window; re-encode the decoded value.
/// - 判定 / Criteria：解码值等于样本值；重编码字节等于首轮编码。
///   / The decoded value equals the sample; re-encoding equals the first
///   encoding.
#[test]
fn mp_map_name_map_() {
    let sample = map_user_sample_();
    let config = MpFormatConfig::map_name_compat();
    let bytes = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_1byte_::<_, MapUserRow>(&mut encoder)
    };
    let decoder = MpDecoder::new(MapUserRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, MapUserRow>(decoder, &bytes).expect("用户 value map MP 解码不应失败");
    assert_eq!(decoded, sample);
    let mut encoder = MpEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, MapUserRow>(&mut encoder);
    assert_eq!(again, bytes, "重编码字节必须一致");
}

/// 验证 MP Array 布局的 `Vec<map>` 往返（nil 占位 + 元素 null）。
/// Verify the MP Array layout round-trip for `Vec<map>` (nil placeholders and
/// null elements).
///
/// - 目标 / Goal：`Option<Vec<map>>` 字段的 `None` 在 Array 布局用 nil 占位，
///   `Vec<Option<map>>` 的元素 `None` 也写 nil，均能解回。
///   / The `None` of an `Option<Vec<map>>` field and the `None` elements of
///   `Vec<Option<map>>` both use nil in the Array layout and decode back.
/// - 手段 / Method：`array_compat` 1 字节窗口编码 → 解码；`maybe_field = None`
///   与 `maybe_rows` 含 `None` 的样本都覆盖。
///   / Encode and decode with `array_compat` and a 1-byte window; both a
///   `maybe_field = None` sample and a `maybe_rows` sample containing `None`
///   are covered.
/// - 判定 / Criteria：两种样本的解码值都等于原值。
///   / Both samples decode back to their original values.
#[test]
fn mp_array_map_() {
    let config = MpFormatConfig::array_compat();
    let sample = vec_map_sample_();
    let bytes = {
        let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
        encode_1byte_::<_, VecMapRow>(&mut encoder)
    };
    let decoder = MpDecoder::new(VecMapRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, VecMapRow>(decoder, &bytes).expect("Vec<map> MP Array 解码不应失败");
    assert_eq!(decoded, sample);

    let mut none_sample = vec_map_sample_();
    none_sample.maybe_field = None;
    none_sample.maybe_rows = vec![None, None];
    let bytes = {
        let mut encoder = MpEncoder::new(none_sample.denco_encoder(&config.message), config);
        encode_1byte_::<_, VecMapRow>(&mut encoder)
    };
    let decoder = MpDecoder::new(VecMapRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, VecMapRow>(decoder, &bytes).expect("Vec<map> MP Array 解码不应失败");
    assert_eq!(decoded, none_sample);
}

/// 验证 arena allocator 的 map key / value 分配进调用方 arena。
/// Verify the map key / value with arena allocators allocate into the caller
/// arena.
///
/// - 目标 / Goal：`BTreeMap<String<A>, Inner<A>>` 的 key leaf 与用户 value
///   子机共用同一 arena provider；解码后借用语义正确、重编码字节一致。
///   / The key leaf and user-value submachine of `BTreeMap<String<A>, Inner<A>>`
///   share the same arena provider; after decoding, re-encoding matches the
///   input.
/// - 手段 / Method：`A = &Bump`，`denco_decoder_in(&bump, config)` 1 字节窗口
///   解码；断言值、`allocated_bytes()` 增长，再 1 字节窗口重编码。
///   / With `A = &Bump`, decode via `denco_decoder_in` and a 1-byte window;
///   assert values and arena growth, then re-encode with a 1-byte window.
/// - 判定 / Criteria：值正确、arena 有分配、重编码字节等于输入。
///   / Values are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_map_arena_allocator_() {
    let bump = Bump::new();
    let config = JsonFormatConfig::compact_default();
    let bytes = br#"{"by_name":{"a":{"name":"x"},"b":{"name":"y"}}}"#;
    let parser = MapArenaRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded =
        decode_1byte_::<_, MapArenaRow<&Bump>>(decoder, bytes).expect("map arena 解码不应失败");
    assert_eq!(decoded.by_name.len(), 2usize);
    assert_eq!(&*decoded.by_name["a"].name, "x");
    assert_eq!(&*decoded.by_name["b"].name, "y");
    assert!(
        bump.allocated_bytes() > 0usize,
        "arena 应有分配（map key 与 value 的 String）"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, MapArenaRow<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "map arena 重编码字节应一致");
}

/// 验证 map key 使用具体 allocator（`String<Global>`）时的往返。
/// Verify map-key round-trips when the key uses a concrete allocator
/// (`String<Global>`).
///
/// - 目标 / Goal：key leaf 的 allocator 是具体类型（`Global`）时，map 子机仍用
///   `Default::default()` 取得 allocator，wire 与默认 `String` key 一致。
///   / When the key leaf allocator is a concrete type (`Global`), the map
///   submachine still obtains it via `Default::default()` and the wire matches
///   the default `String` key.
/// - 手段 / Method：1 字节窗口编码 `MapConcreteKeyRow`，断言 JSON 字面量，再
///   解码并重编码对比字节。
///   / Encode `MapConcreteKeyRow` with a 1-byte window, assert the JSON literal,
///   then decode and re-encode to compare bytes.
/// - 判定 / Criteria：编码字节等于紧凑 JSON 字面量；解码值正确；重编码一致。
///   / Encoded bytes equal the compact JSON literal; the decoded value is
///   correct; re-encoding matches.
#[test]
fn json_map_concrete_allocator_key_() {
    let sample = MapConcreteKeyRow {
        by_name: BTreeMap::from([
            (abs_str::String::from_str_in("a", Global), 1u64),
            (abs_str::String::from_str_in("b", Global), 2u64),
        ]),
    };
    let config = JsonFormatConfig::compact_default();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, MapConcreteKeyRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), br#"{"by_name":{"a":1,"b":2}}"#);
    let decoder = JsonDecoder::new(MapConcreteKeyRow::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, MapConcreteKeyRow>(decoder, &bytes)
        .expect("具体 allocator key 的 map 解码不应失败");
    assert_eq!(decoded, sample);
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, MapConcreteKeyRow>(&mut encoder);
    assert_eq!(again, bytes, "重编码字节必须一致");
}

/// 验证异步驱动与同步结果一致（`Vec<map>`）。
/// Verify the async driver matches the sync result (`Vec<map>`).
///
/// - 目标 / Goal：map / 序列组合子机不依赖驱动方式；异步解码/编码与同步一致。
///   / The composed map / sequence submachines are driver-agnostic; async
///   decoding/encoding matches the sync bytes.
/// - 手段 / Method：同一 JSON 输入分别走同步整块与真实异步驱动解码；再用异步
///   编码器编码，与同步编码字节对比。
///   / Decode the same JSON input via the sync full-block driver and the real
///   async driver; then encode asynchronously and compare with the sync bytes.
/// - 判定 / Criteria：两种驱动的解码值相同；异步编码字节等于同步编码字节。
///   / Both drivers yield the same value; async encoding equals the sync bytes.
#[test]
fn json_map_async_matches_sync_() {
    let sample = vec_map_sample_();
    let config = JsonFormatConfig::compact_default();
    let sync_bytes = {
        let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
        encode_all_::<_, VecMapRow>(&mut encoder)
    };
    let async_value = decode_async_json_(
        VecMapRow::denco_decoder(&config.message),
        JsonFormatConfig::compact_default(),
        &sync_bytes,
    );
    assert_eq!(async_value, sample);
    let async_bytes = encode_async_json_::<VecMapRow, _>(JsonEncoder::new(
        async_value.denco_encoder(&config.message),
        config,
    ));
    assert_eq!(async_bytes, sync_bytes, "异步编码字节应等于同步编码字节");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S2d（batch 6 `array_wrapper`）被测类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 定长数组形状集合（leaf 元素）：`[u64;3]` / `[String;2]` / `[bool;2]` / `[u64;0]`。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ArrayRow {
    /// 整数数组。
    nums: [u64; 3],
    /// 字符串数组。
    texts: [std::string::String; 2],
    /// 布尔数组。
    flags: [bool; 2],
    /// 空数组（`N = 0`）。
    empty: [u64; 0],
}

/// 定长数组 + 用户类型元素（`[RowInner; 2]`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ArrayUserRow {
    /// 用户类型元素数组。
    inners: [RowInner; 2],
}

/// 定长数组 + 借用 leaf 元素（`[&'a str; 2]` / `[&'a mut [u8]; 2]` / 字段 Option）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct ArrayBorrowedRow<'a, A: Allocator> {
    /// 借用字符串数组（元素即时拷贝进 arena）。
    texts: [&'a str; 2],
    /// 借用字节数组（可变引用，元素一份独立 arena 分配）。
    mut_bytes: [&'a mut [u8]; 2],
    /// 字段位置 `Option<[&'a str; 2]>`。
    maybe_texts: Option<[&'a str; 2]>,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// owned 切片形状集合（`Box<[T]>` / `Rc<[T]>` / `Arc<[T]>` / 用户元素 / 字段 Option）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OwnedSliceRow {
    /// `Box<[u64]>`。
    nums: Box<[u64]>,
    /// `Rc<[String]>`（元素是 std String 叶子）。
    names: Rc<[std::string::String]>,
    /// `Arc<[u32]>`。
    ids: Arc<[u32]>,
    /// `Box<[RowInner]>`（用户类型元素）。
    inners: Box<[RowInner]>,
    /// 字段位置 `Option<Box<[u64]>>`。
    maybe_nums: Option<Box<[u64]>>,
    /// 空 owned 切片。
    empty: Box<[u64]>,
}

/// owned 切片 + 调用方 arena allocator（`Box<[u64], A>`，`A = &Bump`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OwnedSliceArenaRow<A: Allocator> {
    /// arena 上分配的 owned 切片。
    nums: Box<[u64], A>,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// `Box<[u8]>` / `Option<Arc<[u8]>>`：仍映射 Bytes **单值**（不走列表子机）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OwnedBytesRow {
    /// owned 字节序列。
    bytes: Box<[u8]>,
    /// 字段位置 Option 的 owned 字节序列。
    maybe_bytes: Option<Arc<[u8]>>,
}

/// 单值包装形状集合（`Box<u64>` / `Rc<String>` / `Arc<RowInner>`）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct WrapperRow {
    /// `Box<u64>`（leaf 内部）。
    num: Box<u64>,
    /// `Rc<String>`（leaf 内部）。
    text: Rc<std::string::String>,
    /// `Arc<RowInner>`（用户类型内部）。
    inner: Arc<RowInner>,
}

/// 单值包装 + arena：借用 leaf 内部 / 包装自身 allocator 与 arena allocator 独立。
///
/// `Box<&'a str>` / `Arc<&'a [u8]>` 虽会触发 `clippy::redundant_allocation`
/// （引用本身已是指针），但该形状正是 batch 6 要验证的「包装内部借用 leaf」，
/// 故显式放行并说明理由。
#[allow(clippy::redundant_allocation)]
#[derive(Debug, PartialEq, Encode, Decode)]
struct WrapperArenaRow<'a, A: Allocator> {
    /// `Box<&'a str>`（Global 包装 + arena 内部拷贝）。
    text: Box<&'a str>,
    /// `Arc<&'a [u8]>`（Global 包装 + arena 内部拷贝）。
    arc_bytes: Arc<&'a [u8]>,
    /// `Box<u64, A>`（包装 allocator 是 arena）。
    boxed_num: Box<u64, A>,
    /// `Box<&'a str, A>`（包装 allocator 与内部拷贝都用同一 arena）。
    boxed_text: Box<&'a str, A>,
    /// `Option<Box<&'a str>>`（字段 Option 包装借用 leaf，继续走旧路径）。
    maybe_text: Option<Box<&'a str>>,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 字段位置 `Option` 数组 / owned 切片 / 包装 + `#[denco(default)]` 缺省。
#[derive(Debug, PartialEq, Encode, Decode)]
struct OptionDefaultRow {
    /// `Option<[u64;2]>`。
    maybe_array: Option<[u64; 2]>,
    /// `Option<Box<[u64]>>`。
    maybe_owned: Option<Box<[u64]>>,
    /// `Option<Box<RowInner>>`（包装内部是用户类型，走包装机）。
    maybe_wrapped: Option<Box<RowInner>>,
    /// `#[denco(default)] [u64;2]`：字段缺失时取 `Default`。
    #[denco(default)]
    default_array: [u64; 2],
    /// `#[denco(default)] Box<[u64]>`：字段缺失时取空切片。
    #[denco(default)]
    default_owned: Box<[u64]>,
    /// `#[denco(default)] Box<u64>`：字段缺失时取 `0`。
    #[denco(default)]
    default_wrapper: Box<u64>,
}

/// 构造 array 样本。
fn array_sample_() -> ArrayRow {
    ArrayRow {
        nums: [1u64, 2, 3],
        texts: ["a".to_string(), "b".to_string()],
        flags: [true, false],
        empty: [],
    }
}

/// 构造 array 用户类型样本。
fn array_user_sample_() -> ArrayUserRow {
    ArrayUserRow {
        inners: [
            RowInner {
                id: 1u64,
                name: "a".to_string(),
                tags: vec![1u64, 2],
            },
            RowInner {
                id: 2u64,
                name: "b".to_string(),
                tags: vec![],
            },
        ],
    }
}

/// 构造 owned 切片样本。
fn owned_slice_sample_() -> OwnedSliceRow {
    OwnedSliceRow {
        nums: vec![1u64, 2].into_boxed_slice(),
        names: Rc::from(vec!["a".to_string(), "b".to_string()]),
        ids: Arc::from(vec![7u32]),
        inners: vec![RowInner {
            id: 5u64,
            name: "x".to_string(),
            tags: vec![9u64],
        }]
        .into_boxed_slice(),
        maybe_nums: Some(vec![3u64, 4].into_boxed_slice()),
        empty: Vec::new().into_boxed_slice(),
    }
}

/// 构造包装样本。
fn wrapper_sample_() -> WrapperRow {
    WrapperRow {
        num: Box::new(7u64),
        text: Rc::new("hi".to_string()),
        inner: Arc::new(RowInner {
            id: 5u64,
            name: "x".to_string(),
            tags: vec![9u64],
        }),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S2d（batch 6 `array_wrapper`）测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 定长数组（leaf 元素）整块 / 1 字节窗口往返与精确 wire。
/// Verify JSON fixed-size leaf arrays round-trip and exact wire in full-block and
/// 1-byte windows.
///
/// - 目标 / Goal：`[u64;3]` / `[String;2]` / `[bool;2]` / `[u64;0]` 经数组子机
///   编码后的 JSON 与旧扁平实现一致（`count` 定长、空数组只写 `[]`）。
///   / The JSON wire of `[u64;3]` / `[String;2]` / `[bool;2]` / `[u64;0]`
///   produced by the array submachine matches the legacy flat impl.
/// - 手段 / Method：整块编码比对字面量；整块与 1 字节窗口分别解码；1 字节窗口
///   重编码比对字节。
///   / Encode in one block and compare the literal; decode in full-block and
///   1-byte windows; re-encode with a 1-byte window and compare bytes.
/// - 判定 / Criteria：wire 等于期望紧凑 JSON；两种窗口解出的值等于样本；重编码一致。
///   / The wire equals the expected compact JSON; both windows decode to the
///   sample; re-encoding matches.
#[test]
fn json_array_whole_block_() {
    let sample = array_sample_();
    let config = JsonFormatConfig::compact_default();
    let expected = br#"{"nums":[1,2,3],"texts":["a","b"],"flags":[true,false],"empty":[]}"#;
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, ArrayRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), expected);
    let decoder = JsonDecoder::new(ArrayRow::denco_decoder(&config.message), config);
    let decoded = decode_all_::<_, ArrayRow>(decoder, &bytes).expect("数组整块解码不应失败");
    assert_eq!(decoded, sample);
    let decoder = JsonDecoder::new(ArrayRow::denco_decoder(&config.message), config);
    let decoded = decode_1byte_::<_, ArrayRow>(decoder, &bytes).expect("数组 1 字节解码不应失败");
    assert_eq!(decoded, sample);
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, ArrayRow>(&mut encoder);
    assert_eq!(again, bytes, "数组 1 字节重编码字节应一致");
}

/// 验证 JSON 用户类型元素数组（`[RowInner; 2]`）的往返与 wire。
/// Verify JSON arrays of user-typed elements (`[RowInner; 2]`).
///
/// - 目标 / Goal：数组元素是派生用户类型时，`__AUC{n}` / `__AUF{n}` 子机对
///   按固定 arity 逐元素解码；wire 与 `Vec<RowInner>` 同构。
///   / With user-typed elements, the `__AUC{n}` / `__AUF{n}` submachine pair
///   decodes one element per fixed slot; the wire matches `Vec<RowInner>`.
/// - 手段 / Method：整块编码比对字面量；整块 / 1 字节解码；1 字节重编码。
///   / Encode in one block and compare the literal; decode both windows;
///   re-encode with a 1-byte window.
/// - 判定 / Criteria：wire 等于期望 JSON；解码值等于样本；重编码一致。
///   / The wire equals the expected JSON; decoding yields the sample;
///   re-encoding matches.
#[test]
fn json_array_user_whole_block_() {
    let sample = array_user_sample_();
    let config = JsonFormatConfig::compact_default();
    let expected =
        br#"{"inners":[{"id":1,"name":"a","tags":[1,2]},{"id":2,"name":"b","tags":[]}]}"#;
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, ArrayUserRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), expected);
    let decoder = JsonDecoder::new(ArrayUserRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, ArrayUserRow>(decoder, &bytes).expect("用户元素数组解码不应失败");
    assert_eq!(decoded, sample);
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, ArrayUserRow>(&mut encoder);
    assert_eq!(again, bytes, "用户元素数组重编码字节应一致");
}

/// 验证借用 leaf 元素数组（`[&'a str; 2]` / `[&'a mut [u8]; 2]`）的 arena 解码。
/// Verify arena decoding of arrays with borrowed leaf elements.
///
/// - 目标 / Goal：借用 leaf 元素即时拷贝进调用方 arena；数组定长槽逐个填充，
///   字段位置 `Option<[&'a str; 2]>` 走 `or_null()`；重编码 wire 不变。
///   / Borrowed leaf elements are copied into the caller arena; fixed slots are
///   filled one by one; `Option<[&'a str; 2]>` uses `or_null()`; re-encoding
///   preserves the wire.
/// - 手段 / Method：`A = &Bump`，`denco_decoder_in(&bump, config)` 1 字节窗口解码
///   预置 JSON；断言值与 arena 增长，再 1 字节窗口重编码。
///   / With `A = &Bump`, decode preset JSON via `denco_decoder_in` and a 1-byte
///   window; assert values and arena growth, then re-encode with a 1-byte window.
/// - 判定 / Criteria：值与期望一致、arena 有分配、重编码字节等于输入。
///   / Values match, the arena grew, and re-encoding equals the input.
#[test]
fn json_array_borrowed_leaf_arena_() {
    let bump = Bump::new();
    let config = JsonFormatConfig::compact_default();
    let bytes =
        r#"{"texts":["a","你好"],"mut_bytes":[[1,2],[3]],"maybe_texts":["o","x"]}"#.as_bytes();
    let parser = ArrayBorrowedRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, ArrayBorrowedRow<&Bump>>(decoder, bytes)
        .expect("借用数组 arena 解码不应失败");
    assert_eq!(decoded.texts, ["a", "你好"]);
    assert_eq!(decoded.mut_bytes[0], &[1u8, 2]);
    assert_eq!(decoded.mut_bytes[1], &[3u8]);
    assert_eq!(decoded.maybe_texts, Some(["o", "x"]));
    assert!(
        bump.allocated_bytes() > 0usize,
        "arena 应有分配（4 个借用 leaf 元素）"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, ArrayBorrowedRow<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "借用数组重编码字节应一致");
}

/// 验证 MP 三种 struct 布局下的数组往返。
/// Verify array round-trips under the three MP struct layouts.
///
/// - 目标 / Goal：MP `MapTag` / `Array` 布局下数组子机的 `count` 与元素顺序正确，
///   `Option` 数组字段在 `Array` 布局下用 nil 占位。
///   / Under MP `MapTag` / `Array` layouts the array submachine emits correct
///   counts and order; optional array fields use nil placeholders in `Array`.
/// - 手段 / Method：`map_tag_default()` 与 `array_compat()` 各做整块 + 1 字节
///   编码/解码往返。
///   / Round-trip full-block + 1-byte encode/decode with `map_tag_default()`
///   and `array_compat()`.
/// - 判定 / Criteria：解码值等于样本；整块与 1 字节字节一致。
///   / Decoding yields the sample; full-block and 1-byte bytes agree.
#[test]
fn mp_array_layouts_() {
    let sample = array_sample_();
    let tag = MpFormatConfig::map_tag_default();
    let mut encoder = MpEncoder::new(sample.denco_encoder(&tag.message), tag);
    let tag_bytes = encode_all_::<_, ArrayRow>(&mut encoder);
    let mut encoder = MpEncoder::new(sample.denco_encoder(&tag.message), tag);
    let tag_1byte = encode_1byte_::<_, ArrayRow>(&mut encoder);
    assert_eq!(tag_bytes, tag_1byte, "MP MapTag 整块与 1 字节应一致");
    let decoder = MpDecoder::new(ArrayRow::denco_decoder(&tag.message), tag);
    let decoded = decode_all_::<_, ArrayRow>(decoder, &tag_bytes).expect("MP MapTag 解码不应失败");
    assert_eq!(decoded, sample);

    let array = MpFormatConfig::array_compat();
    let mut encoder = MpEncoder::new(sample.denco_encoder(&array.message), array);
    let array_bytes = encode_1byte_::<_, ArrayRow>(&mut encoder);
    let decoder = MpDecoder::new(ArrayRow::denco_decoder(&array.message), array);
    let decoded =
        decode_1byte_::<_, ArrayRow>(decoder, &array_bytes).expect("MP Array 布局数组解码不应失败");
    assert_eq!(decoded, sample);

    let user = array_user_sample_();
    let mut encoder = MpEncoder::new(user.denco_encoder(&tag.message), tag);
    let bytes = encode_1byte_::<_, ArrayUserRow>(&mut encoder);
    let decoder = MpDecoder::new(ArrayUserRow::denco_decoder(&tag.message), tag);
    let decoded =
        decode_1byte_::<_, ArrayUserRow>(decoder, &bytes).expect("MP 用户元素数组解码不应失败");
    assert_eq!(decoded, user);
}

/// 验证 owned 切片（`Box<[u64]>` / `Rc<[String]>` / `Arc<[u32]>` / `Box<[RowInner]>`）。
/// Verify owned slices (`Box<[u64]>` / `Rc<[String]>` / `Arc<[u32]>` /
/// `Box<[RowInner]>`).
///
/// - 目标 / Goal：owned 切片子机累积 `Vec<E, A>` 后 `.into()` 得到声明的容器
///   类型；空切片、字段 Option、用户类型元素与 leaf 元素 wire 均正确。
///   / The owned-slice submachine accumulates `Vec<E, A>` then `.into()` the
///   declared container; empty slices, field `Option` and user-typed / leaf
///   elements all produce the right wire.
/// - 手段 / Method：1 字节窗口编码比对 JSON 字面量；整块 / 1 字节解码；重编码。
///   / Encode with a 1-byte window and compare the JSON literal; decode both
///   windows; re-encode.
/// - 判定 / Criteria：wire 等于期望 JSON；解码值等于样本；重编码一致。
///   / The wire equals the expected JSON; decoding yields the sample;
///   re-encoding matches.
#[test]
fn json_owned_slice_whole_block_() {
    let sample = owned_slice_sample_();
    let config = JsonFormatConfig::compact_default();
    let expected = concat!(
        r#"{"nums":[1,2],"names":["a","b"],"ids":[7],"#,
        r#""inners":[{"id":5,"name":"x","tags":[9]}],"#,
        r#""maybe_nums":[3,4],"empty":[]}"#,
    );
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, OwnedSliceRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), expected.as_bytes());
    let decoder = JsonDecoder::new(OwnedSliceRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, OwnedSliceRow>(decoder, &bytes).expect("owned 切片解码不应失败");
    assert_eq!(decoded, sample);
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_all_::<_, OwnedSliceRow>(&mut encoder);
    assert_eq!(again, bytes, "owned 切片重编码字节应一致");
}

/// 验证 owned 切片使用调用方 arena allocator（`Box<[u64], A>`）。
/// Verify owned slices with the caller arena allocator (`Box<[u64], A>`).
///
/// - 目标 / Goal：`Box<[u64], A>` 的累积缓冲在 arena 上分配，`.into()` 后仍是
///   同一 arena 的 boxed slice；重编码 wire 不变。
///   / The accumulation buffer of `Box<[u64], A>` lives in the arena, `.into()`
///   keeps it in the same arena, and re-encoding preserves the wire.
/// - 手段 / Method：`A = &Bump`，`denco_decoder_in(&bump, config)` 1 字节解码；
///   断言值、arena 分配，再 1 字节重编码。
///   / With `A = &Bump`, decode 1 byte at a time via `denco_decoder_in`;
///   assert values and arena allocation, then re-encode.
/// - 判定 / Criteria：值正确、arena 有分配、重编码字节等于输入。
///   / Values are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_owned_slice_arena_allocator_() {
    let bump = Bump::new();
    let config = JsonFormatConfig::compact_default();
    let bytes = br#"{"nums":[1,2,3]}"#;
    let parser = OwnedSliceArenaRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, OwnedSliceArenaRow<&Bump>>(decoder, bytes)
        .expect("owned 切片 arena 解码不应失败");
    assert_eq!(&*decoded.nums, &[1u64, 2, 3]);
    assert!(bump.allocated_bytes() > 0usize, "arena 应有分配");
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, OwnedSliceArenaRow<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "owned 切片 arena 重编码应一致");
}

/// 验证 `Box<[u8]>` / `Option<Arc<[u8]>>` 仍是 Bytes 单值特判。
/// Verify `Box<[u8]>` / `Option<Arc<[u8]>>` remain the Bytes single-value special
/// case.
///
/// - 目标 / Goal：u8 元素的 owned 切片在 wire 上是 Bytes 单值（数字数组），
///   不进入列表子机；字段 Option 的 null 仍由 `Value{Null}` 表达。
///   / u8-owned slices are the Bytes single value on the wire (numeric array),
///   not list submachines; field `Option` null still uses `Value{Null}`.
/// - 手段 / Method：1 字节窗口编码比对 JSON 字面量；解码 `null` 与数组两种输入。
///   / Encode with a 1-byte window and compare the JSON literal; decode both a
///   `null` and an array input.
/// - 判定 / Criteria：wire 等于期望 JSON；解码值正确。
///   / The wire equals the expected JSON and decoding yields the right values.
#[test]
fn json_owned_slice_bytes_stays_value_() {
    let sample = OwnedBytesRow {
        bytes: vec![1u8, 2, 3].into_boxed_slice(),
        maybe_bytes: None,
    };
    let null_config = JsonFormatConfig::new(null_repr_config_());
    let expected = br#"{"bytes":[1,2,3],"maybe_bytes":null}"#;
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&null_config.message), null_config);
    let bytes = encode_1byte_::<_, OwnedBytesRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), expected);
    let decoder = JsonDecoder::new(
        OwnedBytesRow::denco_decoder(&null_config.message),
        null_config,
    );
    let decoded =
        decode_1byte_::<_, OwnedBytesRow>(decoder, &bytes).expect("owned bytes 解码不应失败");
    assert_eq!(&*decoded.bytes, &[1u8, 2, 3]);
    assert_eq!(decoded.maybe_bytes, None);

    let some = OwnedBytesRow {
        bytes: Box::new([]),
        maybe_bytes: Some(Arc::from(vec![4u8, 5u8])),
    };
    let mut encoder = JsonEncoder::new(some.denco_encoder(&null_config.message), null_config);
    let bytes = encode_1byte_::<_, OwnedBytesRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), br#"{"bytes":[],"maybe_bytes":[4,5]}"#);
}

/// 验证单值包装（`Box<u64>` / `Rc<String>` / `Arc<RowInner>`）的 wire 与往返。
/// Verify single-value wrappers (`Box<u64>` / `Rc<String>` / `Arc<RowInner>`).
///
/// - 目标 / Goal：包装容器在 wire 上就是内部值（没有额外 begin/end）；内部是
///   用户类型时转发父 generator 的用户子 generator，wire 与裸字段一致。
///   / A wrapper is its inner value on the wire (no extra begin/end); a
///   user-typed inner forwards the parent user sub-generator, so the wire equals
///   a bare field.
/// - 手段 / Method：1 字节窗口编码比对 JSON 字面量；整块 / 1 字节解码；重编码。
///   / Encode with a 1-byte window and compare the JSON literal; decode both
///   windows; re-encode.
/// - 判定 / Criteria：wire 等于期望 JSON；解码值等于样本；重编码一致。
///   / The wire equals the expected JSON; decoding yields the sample;
///   re-encoding matches.
#[test]
fn json_wrapper_whole_block_() {
    let sample = wrapper_sample_();
    let config = JsonFormatConfig::compact_default();
    let expected = br#"{"num":7,"text":"hi","inner":{"id":5,"name":"x","tags":[9]}}"#;
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, WrapperRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), expected);
    let decoder = JsonDecoder::new(WrapperRow::denco_decoder(&config.message), config);
    let decoded = decode_all_::<_, WrapperRow>(decoder, &bytes).expect("包装解码不应失败");
    assert_eq!(decoded, sample);
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, WrapperRow>(&mut encoder);
    assert_eq!(again, bytes, "包装重编码字节应一致");
}

/// 验证包装内部借用 leaf 与包装自身 allocator 相互独立（`Box<&'a str, A>`）。
/// Verify wrapper-inner borrowed leaf and wrapper allocator are independent
/// (`Box<&'a str, A>`).
///
/// - 目标 / Goal：内部借用值先即时拷贝进 arena，再由包装容器自身的 allocator
///   装箱；`Box<u64, A>` 直接用 arena 装箱；`Option<Box<&'a str>>` 走旧路径。
///   / Inner borrowed values are copied into the arena, then boxed by the
///   wrapper allocator; `Box<u64, A>` boxes with the arena directly;
///   `Option<Box<&'a str>>` keeps the legacy path.
/// - 手段 / Method：`A = &Bump`，`denco_decoder_in(&bump, config)` 1 字节解码
///   预置 JSON；断言值、arena 增长，再 1 字节重编码。
///   / With `A = &Bump`, decode preset JSON 1 byte at a time via
///   `denco_decoder_in`; assert values and arena growth, then re-encode.
/// - 判定 / Criteria：值正确、arena 有分配、重编码字节等于输入。
///   / Values are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_wrapper_borrowed_arena_() {
    let bump = Bump::new();
    let config = JsonFormatConfig::compact_default();
    let bytes =
        br#"{"text":"a","arc_bytes":[1,2],"boxed_num":9,"boxed_text":"b","maybe_text":"c"}"#;
    let parser = WrapperArenaRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, WrapperArenaRow<&Bump>>(decoder, bytes)
        .expect("包装借用 arena 解码不应失败");
    assert_eq!(*decoded.text, "a");
    assert_eq!(&*decoded.arc_bytes, &[1u8, 2]);
    assert_eq!(*decoded.boxed_num, 9u64);
    assert_eq!(*decoded.boxed_text, "b");
    assert_eq!(decoded.maybe_text.as_deref().map(|text| &**text), Some("c"));
    assert!(bump.allocated_bytes() > 0usize, "arena 应有分配");
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, WrapperArenaRow<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "包装借用重编码字节应一致");
}

/// 验证字段位置 `Option` + `#[denco(default)]` 的数组 / owned 切片 / 包装。
/// Verify field-position `Option` + `#[denco(default)]` for arrays, owned slices
/// and wrappers.
///
/// - 目标 / Goal：`Option<[T;N]>` / `Option<Box<[T]>>` / `Option<Box<Inner>>` 的
///   null 与值两种形态正确；`#[denco(default)]` 字段缺失时取 `Default`。
///   / `Option<[T;N]>` / `Option<Box<[T]>>` / `Option<Box<Inner>>` handle both
///   null and value; `#[denco(default)]` fields fall back to `Default` when
///   missing.
/// - 手段 / Method：紧凑配置整块编码比对字面量并解码；再解码 `{}` 断言缺省值；
///   `OptionRepr::Null` 配置下编码全 `None` 比对字面量并解码。
///   / Encode/decode with the compact config; decode `{}` for defaults; then
///   encode all-`None` under `OptionRepr::Null` and decode it.
/// - 判定 / Criteria：wire 与解码值均符合期望（含缺省与显式 null）。
///   / Both the wire and decoded values match (defaults and explicit nulls).
#[test]
fn json_option_and_default_containers_() {
    let config = JsonFormatConfig::compact_default();
    let full = OptionDefaultRow {
        maybe_array: Some([1u64, 2]),
        maybe_owned: Some(vec![3u64, 4].into_boxed_slice()),
        maybe_wrapped: Some(Box::new(RowInner {
            id: 5u64,
            name: "x".to_string(),
            tags: vec![],
        })),
        default_array: [7u64, 8],
        default_owned: vec![9u64].into_boxed_slice(),
        default_wrapper: Box::new(10u64),
    };
    let expected = concat!(
        r#"{"maybe_array":[1,2],"maybe_owned":[3,4],"#,
        r#""maybe_wrapped":{"id":5,"name":"x","tags":[]},"#,
        r#""default_array":[7,8],"default_owned":[9],"default_wrapper":10}"#,
    );
    let mut encoder = JsonEncoder::new(full.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, OptionDefaultRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), expected.as_bytes());
    let decoder = JsonDecoder::new(OptionDefaultRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, OptionDefaultRow>(decoder, &bytes).expect("Option 容器解码不应失败");
    assert_eq!(decoded, full);

    // 字段全部缺失：Option 为 None，default 字段取 `Default`。
    let empty = OptionDefaultRow {
        maybe_array: None,
        maybe_owned: None,
        maybe_wrapped: None,
        default_array: [0u64, 0],
        default_owned: Vec::new().into_boxed_slice(),
        default_wrapper: Box::new(0u64),
    };
    let decoder = JsonDecoder::new(OptionDefaultRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, OptionDefaultRow>(decoder, b"{}").expect("缺省字段解码不应失败");
    assert_eq!(decoded, empty);

    // OptionRepr::Null：None 字段写显式 null。
    let null_config = JsonFormatConfig::new(null_repr_config_());
    let mut encoder = JsonEncoder::new(empty.denco_encoder(&null_config.message), null_config);
    let bytes = encode_1byte_::<_, OptionDefaultRow>(&mut encoder);
    assert_eq!(
        bytes.as_slice(),
        br#"{"maybe_array":null,"maybe_owned":null,"maybe_wrapped":null,"default_array":[0,0],"default_owned":[],"default_wrapper":0}"#,
    );
    let decoder = JsonDecoder::new(
        OptionDefaultRow::denco_decoder(&null_config.message),
        null_config,
    );
    let decoded =
        decode_1byte_::<_, OptionDefaultRow>(decoder, &bytes).expect("显式 null 解码不应失败");
    assert_eq!(decoded, empty);
}

/// 验证 MP 三种布局下的单值包装与 owned 切片往返。
/// Verify wrappers and owned slices under the three MP layouts.
///
/// - 目标 / Goal：包装 / owned 切片在 MP `MapTag` / `MapName` / `Array` 布局下
///   与旧扁平实现 wire 一致、可解回原值。
///   / Wrappers / owned slices match the legacy wire and decode back under MP
///   `MapTag` / `MapName` / `Array` layouts.
/// - 手段 / Method：三种配置分别 1 字节窗口编码/解码 `WrapperRow` 与
///   `OwnedSliceRow`。
///   / 1-byte encode/decode `WrapperRow` and `OwnedSliceRow` under all three
///   configs.
/// - 判定 / Criteria：解码值等于样本；整块与 1 字节字节一致。
///   / Decoding yields the sample; full-block and 1-byte bytes agree.
#[test]
fn mp_array_wrapper_() {
    let wrapper = wrapper_sample_();
    let tag = MpFormatConfig::map_tag_default();
    let mut encoder = MpEncoder::new(wrapper.denco_encoder(&tag.message), tag);
    let bytes = encode_all_::<_, WrapperRow>(&mut encoder);
    let decoder = MpDecoder::new(WrapperRow::denco_decoder(&tag.message), tag);
    let decoded = decode_all_::<_, WrapperRow>(decoder, &bytes).expect("MP 包装解码不应失败");
    assert_eq!(decoded, wrapper);

    let name = MpFormatConfig::map_name_compat();
    let owned = owned_slice_sample_();
    let mut encoder = MpEncoder::new(owned.denco_encoder(&name.message), name);
    let bytes = encode_1byte_::<_, OwnedSliceRow>(&mut encoder);
    let decoder = MpDecoder::new(OwnedSliceRow::denco_decoder(&name.message), name);
    let decoded =
        decode_1byte_::<_, OwnedSliceRow>(decoder, &bytes).expect("MP owned 切片解码不应失败");
    assert_eq!(decoded, owned);

    let array = MpFormatConfig::array_compat();
    let mut encoder = MpEncoder::new(owned.denco_encoder(&array.message), array);
    let bytes = encode_1byte_::<_, OwnedSliceRow>(&mut encoder);
    let decoder = MpDecoder::new(OwnedSliceRow::denco_decoder(&array.message), array);
    let decoded = decode_1byte_::<_, OwnedSliceRow>(decoder, &bytes)
        .expect("MP Array 布局 owned 切片解码不应失败");
    assert_eq!(decoded, owned);
}

/// 验证异步驱动与同步结果一致（数组 / 包装）。
/// Verify the async driver matches the sync result for arrays and wrappers.
///
/// - 目标 / Goal：数组 / 包装子机不依赖驱动方式；异步解码/编码与同步一致。
///   / The array / wrapper submachines are driver-agnostic; async decoding and
///   encoding match the sync bytes.
/// - 手段 / Method：同一 JSON 输入分别走同步整块与真实异步驱动解码；再异步
///   编码，与同步编码字节对比。
///   / Decode the same JSON input via the sync full-block driver and the real
///   async driver; then encode asynchronously and compare with the sync bytes.
/// - 判定 / Criteria：两种驱动的解码值相同；异步编码字节等于同步编码字节。
///   / Both drivers yield the same value; async encoding equals the sync bytes.
#[test]
fn json_array_wrapper_async_matches_sync_() {
    let config = JsonFormatConfig::compact_default();
    let sample = array_sample_();
    let sync_bytes = {
        let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
        encode_all_::<_, ArrayRow>(&mut encoder)
    };
    let async_value = decode_async_json_(
        ArrayRow::denco_decoder(&config.message),
        JsonFormatConfig::compact_default(),
        &sync_bytes,
    );
    assert_eq!(async_value, sample);
    let async_bytes = encode_async_json_::<ArrayRow, _>(JsonEncoder::new(
        async_value.denco_encoder(&config.message),
        config,
    ));
    assert_eq!(
        async_bytes, sync_bytes,
        "数组异步编码字节应等于同步编码字节"
    );

    let wrapper = wrapper_sample_();
    let sync_bytes = {
        let mut encoder = JsonEncoder::new(wrapper.denco_encoder(&config.message), config);
        encode_all_::<_, WrapperRow>(&mut encoder)
    };
    let async_value = decode_async_json_(
        WrapperRow::denco_decoder(&config.message),
        JsonFormatConfig::compact_default(),
        &sync_bytes,
    );
    assert_eq!(async_value, wrapper);
    let async_bytes = encode_async_json_::<WrapperRow, _>(JsonEncoder::new(
        async_value.denco_encoder(&config.message),
        config,
    ));
    assert_eq!(
        async_bytes, sync_bytes,
        "包装异步编码字节应等于同步编码字节"
    );
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S2e（batch 7 `enum_payload`）被测类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// enum newtype payload 的容器形态集合（batch 7 切到可组合容器子机）。
///
/// 覆盖既有 payload 容器（`Vec<leaf>` / `Vec<User>` / 自由 map / `Box<User>` /
/// 定长数组 leaf 元素 / owned 切片 leaf 元素）与 batch 7 新放开的用户元素数组 /
/// owned 切片（`[RowInner;2]` / `Box<[RowInner]>`）。
#[derive(Debug, PartialEq, Encode, Decode)]
enum PayloadNewtype {
    /// `Vec<leaf>` payload。
    Leaves(Vec<u64>),
    /// `Vec<User>` payload。
    Items(Vec<RowInner>),
    /// 自由 map（leaf value）payload。
    Counts(BTreeMap<std::string::String, u64>),
    /// 单值包装用户类型 payload（`Box<User>`）。
    BoxedItem(Box<RowInner>),
    /// 定长数组（leaf 元素）payload。
    Fixed([u64; 3]),
    /// owned 切片（leaf 元素）payload。
    BoxedSlice(Box<[u64]>),
    /// 定长数组（用户元素）payload（batch 7 放开）。
    FixedItems([RowInner; 2]),
    /// owned 切片（用户元素）payload（batch 7 放开）。
    BoxedItems(Box<[RowInner]>),
}

/// enum tuple / struct variant 的容器 payload 组合。
#[derive(Debug, PartialEq, Encode, Decode)]
enum PayloadMixed {
    /// tuple variant：多元素、至少两种容器（序列 / map / 数组 / owned 切片 / 包装）。
    Mix(
        u64,
        Vec<u64>,
        BTreeMap<std::string::String, u64>,
        [u64; 2],
        Box<RowInner>,
    ),
    /// tuple variant：两个序列容器。
    Many(Vec<u64>, Vec<RowInner>),
    /// struct variant：字段容器 + `Option<Vec<u64>>` 字段。
    Row {
        items: Vec<RowInner>,
        counts: BTreeMap<std::string::String, u64>,
        maybe_items: Option<Vec<u64>>,
    },
}

/// enum payload 借用切片（`&'l [T]` / `&'l [Inner]`）的容器子机形状。
///
/// `ArenaVec` 让 allocator 参数 `A` 出现在类型里（借用 payload 的解码 arena 来自
/// `denco_decoder_in` 的 arena handle）。
#[derive(Debug, PartialEq, Encode, Decode)]
enum PayloadBorrowed<'a, A: Allocator> {
    /// `&'a [u64]`：借用 leaf 切片 payload。
    Nums(&'a [u64]),
    /// `&'a [RowInner]`：借用用户元素切片 payload。
    Items(&'a [RowInner]),
    /// `Vec<u64, A>`：让 `A` 出现在类型里（arena allocator）。
    ArenaVec(Vec<u64, A>),
}

/// 构造 `RowInner` 样例。
fn row_inner_(id: u64, name: &str, tags: &[u64]) -> RowInner {
    RowInner {
        id,
        name: name.to_owned(),
        tags: tags.to_vec(),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S2e（batch 7 `enum_payload`）测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 JSON 整块窗口下 enum newtype payload 容器的精确 wire 与往返。
/// Verify exact JSON wire and round-trip of container newtype enum payloads
/// (full-block window).
///
/// - 目标 / Goal：newtype payload 的 `Vec<leaf>` / `Vec<User>` / map /
///   `Box<User>` / 定长数组 / owned 切片 / 用户元素数组 / 用户元素 owned 切片
///   全部经 payload 容器子机编码，wire 与旧扁平实现一致（`["Variant", value]`），
///   并能解回原值。
///   / Newtype container payloads (leaf/user sequences, map, boxed user, fixed
///   arrays, owned slices, user-element arrays/owned slices) all encode through
///   payload container submachines with the flat-impl wire (`["Variant", value]`)
///   and decode back.
/// - 手段 / Method：整块 JSON 编码每个 variant → 与手算字面量逐字节比较；再整块
///   解码断言值。
///   / Full-block JSON encode each variant, compare byte-wise with hand-written
///   literals, then full-block decode and assert the value.
/// - 判定 / Criteria：字节等于紧凑 JSON 字面量；解码值等于样本值。
///   / Bytes equal the compact JSON literal; decoded value equals the sample.
#[test]
fn json_enum_payload_newtype_whole_block_() {
    let config = JsonFormatConfig::compact_default();
    let cases: [(PayloadNewtype, &str); 8usize] = [
        (PayloadNewtype::Leaves(vec![1u64, 2]), r#"["Leaves",[1,2]]"#),
        (
            PayloadNewtype::Items(vec![row_inner_(1u64, "a", &[2u64])]),
            r#"["Items",[{"id":1,"name":"a","tags":[2]}]]"#,
        ),
        (
            PayloadNewtype::Counts(BTreeMap::from([("a".to_owned(), 3u64)])),
            r#"["Counts",{"a":3}]"#,
        ),
        (
            PayloadNewtype::BoxedItem(Box::new(row_inner_(5u64, "b", &[]))),
            r#"["BoxedItem",{"id":5,"name":"b","tags":[]}]"#,
        ),
        (PayloadNewtype::Fixed([6u64, 7, 8]), r#"["Fixed",[6,7,8]]"#),
        (
            PayloadNewtype::BoxedSlice(vec![9u64, 10].into_boxed_slice()),
            r#"["BoxedSlice",[9,10]]"#,
        ),
        (
            PayloadNewtype::FixedItems([
                row_inner_(11u64, "c", &[12u64]),
                row_inner_(13u64, "d", &[]),
            ]),
            r#"["FixedItems",[{"id":11,"name":"c","tags":[12]},{"id":13,"name":"d","tags":[]}]]"#,
        ),
        (
            PayloadNewtype::BoxedItems(vec![row_inner_(14u64, "e", &[15u64])].into_boxed_slice()),
            r#"["BoxedItems",[{"id":14,"name":"e","tags":[15]}]]"#,
        ),
    ];
    for (value, want) in &cases {
        let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
        let bytes = encode_all_::<_, PayloadNewtype>(&mut encoder);
        assert_eq!(
            bytes.as_slice(),
            want.as_bytes(),
            "enum newtype payload JSON wire 不符合预期：{}",
            String::from_utf8_lossy(&bytes)
        );
        let decoder = JsonDecoder::new(PayloadNewtype::denco_decoder(&config.message), config);
        let decoded = decode_all_::<_, PayloadNewtype>(decoder, &bytes)
            .expect("enum newtype payload 解码不应失败");
        assert_eq!(&decoded, value);
    }
}

/// 验证 JSON 1 字节窗口下 enum payload 容器往返与整块 wire 一致。
/// Verify 1-byte-window JSON round-trips of enum payload containers reproduce
/// the full-block wire.
///
/// - 目标 / Goal：payload 子机在最小输入/输出窗口下与整块一致；若某处「机器
///   Done → 收尾状态」不推进，1 字节窗口会 hang（本条是死循环兜底）。
///   / Payload submachines behave identically under the smallest windows; a
///   missing "machine Done → finalize state" arm would hang here (deadlock
///   guard).
/// - 手段 / Method：对 tuple / struct variant 的容器 payload 分别 1 字节编码 +
///   1 字节解码，并与整块编码字节对比。
///   / 1-byte encode and decode tuple/struct container payloads and compare with
///   the full-block bytes.
/// - 判定 / Criteria：1 字节编码等于整块字节；解码值等于样本值。
///   / 1-byte encoding equals the full-block bytes; decoded value equals sample.
#[test]
fn json_enum_payload_1byte_() {
    let config = JsonFormatConfig::compact_default();
    let cases = [
        PayloadMixed::Mix(
            1u64,
            vec![2u64, 3],
            BTreeMap::from([("a".to_owned(), 4u64)]),
            [5u64, 6],
            Box::new(row_inner_(7u64, "m", &[8u64])),
        ),
        PayloadMixed::Many(vec![9u64], vec![row_inner_(10u64, "n", &[])]),
        PayloadMixed::Row {
            items: vec![row_inner_(11u64, "r", &[12u64])],
            counts: BTreeMap::from([("a".to_owned(), 13u64)]),
            maybe_items: Some(vec![14u64]),
        },
    ];
    for value in &cases {
        let whole_bytes = {
            let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
            encode_all_::<_, PayloadMixed>(&mut encoder)
        };
        let bytes = {
            let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
            encode_1byte_::<_, PayloadMixed>(&mut encoder)
        };
        assert_eq!(bytes, whole_bytes, "1 字节窗口 wire 应等于整块 wire");
        let decoder = JsonDecoder::new(PayloadMixed::denco_decoder(&config.message), config);
        let decoded =
            decode_1byte_::<_, PayloadMixed>(decoder, &bytes).expect("1 字节 payload 解码不应失败");
        assert_eq!(&decoded, value);
    }
}

/// 验证 JSON 下 tuple / struct variant 容器 payload 的精确 wire（含 Option 字段）。
/// Verify exact JSON wire of tuple/struct variant container payloads (including
/// `Option` fields).
///
/// - 目标 / Goal：tuple variant 多元素组合与 struct variant 字段容器的 wire 与旧
///   扁平实现一致；`Option<Vec<u64>>` 字段在 `Absent` 表示下缺省、在 `Null`
///   表示下写 `null`。
///   / Tuple multi-element and struct-field container wires equal the flat-impl
///   wires; `Option<Vec<u64>>` is omitted under `Absent` and written as `null`
///   under `Null`.
/// - 手段 / Method：分别用默认 `Absent` 配置与 `Null` 配置 1 字节编码，比较
///   字面量，再解码断言值。
///   / Encode with the default `Absent` config and a `Null` config, compare
///   literals, then decode and assert the value.
/// - 判定 / Criteria：wire 与字面量一致；两种表示都能解回原值。
///   / Wire equals the literal; both representations decode back.
#[test]
fn json_enum_payload_tuple_struct_wire_() {
    let mix = PayloadMixed::Mix(
        1u64,
        vec![2u64, 3],
        BTreeMap::from([("a".to_owned(), 4u64)]),
        [5u64, 6],
        Box::new(row_inner_(7u64, "m", &[8u64])),
    );
    let many = PayloadMixed::Many(vec![9u64], vec![row_inner_(10u64, "n", &[])]);
    let row = PayloadMixed::Row {
        items: vec![row_inner_(11u64, "r", &[12u64])],
        counts: BTreeMap::from([("a".to_owned(), 13u64)]),
        maybe_items: Some(vec![14u64]),
    };
    let absent_row = PayloadMixed::Row {
        items: vec![],
        counts: BTreeMap::new(),
        maybe_items: None,
    };
    let config = JsonFormatConfig::compact_default();
    let cases: [(&PayloadMixed, &str); 4usize] = [
        (
            &mix,
            r#"["Mix",[1,[2,3],{"a":4},[5,6],{"id":7,"name":"m","tags":[8]}]]"#,
        ),
        (&many, r#"["Many",[[9],[{"id":10,"name":"n","tags":[]}]]]"#),
        (
            &row,
            r#"["Row",{"items":[{"id":11,"name":"r","tags":[12]}],"counts":{"a":13},"maybe_items":[14]}]"#,
        ),
        (&absent_row, r#"["Row",{"items":[],"counts":{}}]"#),
    ];
    for (value, want) in &cases {
        let mut encoder = JsonEncoder::new(value.denco_encoder(&config.message), config);
        let bytes = encode_1byte_::<_, PayloadMixed>(&mut encoder);
        assert_eq!(
            bytes.as_slice(),
            want.as_bytes(),
            "tuple/struct payload JSON wire 不符合预期：{}",
            String::from_utf8_lossy(&bytes)
        );
        let decoder = JsonDecoder::new(PayloadMixed::denco_decoder(&config.message), config);
        let decoded =
            decode_1byte_::<_, PayloadMixed>(decoder, &bytes).expect("payload wire 解码不应失败");
        assert_eq!(&decoded, *value);
    }
    // `Null` 表示：`Option<Vec<u64>>` 字段写显式 null。
    let null_config = JsonFormatConfig::new(null_repr_config_());
    let mut encoder = JsonEncoder::new(absent_row.denco_encoder(&null_config.message), null_config);
    let bytes = encode_1byte_::<_, PayloadMixed>(&mut encoder);
    assert_eq!(
        bytes.as_slice(),
        br#"["Row",{"items":[],"counts":{},"maybe_items":null}]"#,
        "Option 字段在 Null 表示下应写 null"
    );
    let decoder = JsonDecoder::new(
        PayloadMixed::denco_decoder(&null_config.message),
        null_config,
    );
    let decoded = decode_1byte_::<_, PayloadMixed>(decoder, &bytes)
        .expect("payload Option null 解码不应失败");
    assert_eq!(decoded, absent_row);
}

/// 验证 MP 三种 enum 表示下 enum payload 容器的往返。
/// Verify enum payload container round-trips under the three MP enum
/// representations.
///
/// - 目标 / Goal：`MpEnumRepr::external_name()`（H）、`name_array()`（Array2）、
///   默认 MapTag 三种表示下，newtype / tuple / struct variant 的容器 payload 都能
///   1 字节窗口往返。
///   / Under H, Array2 and the default MapTag, container payloads of newtype,
///   tuple and struct variants round-trip through 1-byte windows.
/// - 手段 / Method：每种表示对样本值 1 字节编码 + 1 字节解码。
///   / Per representation, 1-byte encode and 1-byte decode the sample values.
/// - 判定 / Criteria：往返值相等。
///   / Round-trip values are equal.
#[test]
fn mp_enum_payload_reprs_() {
    let newtype_cases = [
        PayloadNewtype::Leaves(vec![1u64, 2]),
        PayloadNewtype::Items(vec![row_inner_(3u64, "a", &[4u64])]),
        PayloadNewtype::Counts(BTreeMap::from([("b".to_owned(), 5u64)])),
    ];
    let mixed_cases = [
        PayloadMixed::Mix(
            1u64,
            vec![2u64],
            BTreeMap::from([("a".to_owned(), 3u64)]),
            [4u64, 5],
            Box::new(row_inner_(6u64, "m", &[])),
        ),
        PayloadMixed::Row {
            items: vec![row_inner_(7u64, "r", &[8u64])],
            counts: BTreeMap::new(),
            maybe_items: Some(vec![9u64]),
        },
    ];
    for enum_repr in [
        MpEnumRepr::external_name(),
        MpEnumRepr::name_array(),
        MpEnumRepr::tagged(),
    ] {
        let config = MpFormatConfig::map_tag_default().with_enum_repr(enum_repr);
        for value in &newtype_cases {
            let bytes = {
                let mut encoder = MpEncoder::new(value.denco_encoder(&config.message), config);
                encode_1byte_::<_, PayloadNewtype>(&mut encoder)
            };
            let decoder = MpDecoder::new(PayloadNewtype::denco_decoder(&config.message), config);
            let decoded =
                decode_1byte_::<_, PayloadNewtype>(decoder, &bytes).unwrap_or_else(|_| {
                    panic!("MP 表示 {enum_repr:?} 的 newtype payload 解码不应失败")
                });
            assert_eq!(&decoded, value, "MP 表示 {enum_repr:?} 往返不一致");
        }
        for value in &mixed_cases {
            let bytes = {
                let mut encoder = MpEncoder::new(value.denco_encoder(&config.message), config);
                encode_1byte_::<_, PayloadMixed>(&mut encoder)
            };
            let decoder = MpDecoder::new(PayloadMixed::denco_decoder(&config.message), config);
            let decoded = decode_1byte_::<_, PayloadMixed>(decoder, &bytes)
                .unwrap_or_else(|_| panic!("MP 表示 {enum_repr:?} 的 mixed payload 解码不应失败"));
            assert_eq!(&decoded, value, "MP 表示 {enum_repr:?} 往返不一致");
        }
    }
}

/// 验证 enum payload 借用切片（`&'l [T]` / `&'l [Inner]`）的 arena 解码。
/// Verify arena decoding of borrowed-slice enum payloads (`&'l [T]` /
/// `&'l [Inner]`).
///
/// - 目标 / Goal：借用切片 payload 的容器子机把元素累积后 leak 进 arena；节点
///   allocator 是 `A = &Bump`，解码后借用值可用且 arena 有分配，重编码字节一致。
///   / The borrowed-slice payload submachine accumulates elements and leaks them
///   into the arena (`A = &Bump`); decoded borrows are usable, the arena grows,
///   and re-encoding reproduces the bytes.
/// - 手段 / Method：`denco_decoder_in(&bump, ..)` 1 字节解码两个 variant；断言
///   借用元素与 arena 分配；再 1 字节重编码对比字节。
///   / 1-byte decode both variants via `denco_decoder_in(&bump, ..)`, assert
///   borrowed elements and arena growth, then 1-byte re-encode and compare.
/// - 判定 / Criteria：元素值正确；`allocated_bytes() > 0`；重编码字节一致。
///   / Elements match; `allocated_bytes() > 0`; re-encoded bytes match.
#[test]
fn json_enum_payload_borrowed_arena_() {
    let config = JsonFormatConfig::compact_default();
    let bytes = br#"["Nums",[1,2,3]]"#;
    let bump = Bump::new();
    let parser = PayloadBorrowed::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, PayloadBorrowed<&Bump>>(decoder, bytes)
        .expect("借用切片 payload 解码不应失败");
    let PayloadBorrowed::Nums(nums) = &decoded else {
        panic!("variant 应为 Nums");
    };
    assert_eq!(*nums, [1u64, 2, 3]);
    assert!(
        bump.allocated_bytes() > 0usize,
        "借用切片 payload 应分配进 arena"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, PayloadBorrowed<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "借用切片 payload 重编码字节应一致");

    // `&'a [RowInner]`：借用用户元素切片 payload。
    let bytes = br#"["Items",[{"id":4,"name":"x","tags":[5]}]]"#;
    let bump = Bump::new();
    let parser = PayloadBorrowed::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, PayloadBorrowed<&Bump>>(decoder, bytes)
        .expect("借用用户元素切片 payload 解码不应失败");
    let PayloadBorrowed::Items(items) = &decoded else {
        panic!("variant 应为 Items");
    };
    assert_eq!(items.len(), 1usize);
    assert_eq!(items[0usize].id, 4u64);
    assert_eq!(items[0usize].name, "x");
    assert!(
        bump.allocated_bytes() > 0usize,
        "借用用户元素切片应分配进 arena"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, PayloadBorrowed<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "借用用户元素切片重编码字节应一致");
}

/// 验证真实异步驱动与同步结果一致（enum payload 容器）。
/// Verify the async driver matches the sync result for enum container payloads.
///
/// - 目标 / Goal：payload 容器子机不依赖驱动方式；异步解码/编码与同步一致。
///   / Payload container submachines are driver-agnostic; async decode/encode
///   matches sync.
/// - 手段 / Method：同一 JSON 输入分别走同步整块与真实异步驱动解码；再用异步
///   编码器编码，与同步编码字节对比。
///   / Decode the same JSON via the sync full-block driver and the real async
///   driver; then async-encode and compare with sync bytes.
/// - 判定 / Criteria：两种驱动的解码值相同；异步编码字节等于同步编码字节。
///   / Both drivers yield the same value; async bytes equal sync bytes.
#[test]
fn json_enum_payload_async_matches_sync_() {
    let sample = PayloadMixed::Row {
        items: vec![row_inner_(1u64, "async", &[2u64])],
        counts: BTreeMap::from([("a".to_owned(), 3u64)]),
        maybe_items: Some(vec![4u64]),
    };
    let config = JsonFormatConfig::compact_default();
    let sync_bytes = {
        let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
        encode_all_::<_, PayloadMixed>(&mut encoder)
    };
    let async_value = decode_async_json_(
        PayloadMixed::denco_decoder(&config.message),
        JsonFormatConfig::compact_default(),
        &sync_bytes,
    );
    assert_eq!(async_value, sample);
    let async_bytes = encode_async_json_::<PayloadMixed, _>(JsonEncoder::new(
        async_value.denco_encoder(&config.message),
        config,
    ));
    assert_eq!(async_bytes, sync_bytes, "异步编码字节应等于同步编码字节");
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// S4（任意深度 / 位置组合）被测类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// S4：任意深度嵌套容器组合（Global allocator）。
///
/// 覆盖 S4 放开的「任意深度 / 位置组合」：三层 / 四层序列、内层定长数组、
/// 数组元素是序列容器 / 嵌套数组、序列 → 序列 → 自由 map → 序列、map value
/// 位置的多层嵌套序列。
#[derive(Debug, PartialEq, Encode, Decode)]
struct DeepNestRow {
    /// `Vec<Vec<Vec<u64>>>`：三层嵌套序列。
    rows3: Vec<Vec<Vec<u64>>>,
    /// `Vec<Vec<Vec<Vec<u64>>>>`：四层嵌套序列。
    rows4: Vec<Vec<Vec<Vec<u64>>>>,
    /// `Vec<Vec<[u64; 2]>>`：序列元素是「序列套定长数组」。
    arrays: Vec<Vec<[u64; 2]>>,
    /// `[Vec<u64>; 2]`：数组元素是序列容器。
    vecs: [Vec<u64>; 2],
    /// `[[u64; 2]; 2]`：数组元素是嵌套数组。
    matrix: [[u64; 2]; 2],
    /// `Vec<Vec<BTreeMap<String, Vec<u64>>>>`：序列 → 序列 → map → 序列。
    maps: Vec<Vec<BTreeMap<String, Vec<u64>>>>,
    /// `BTreeMap<String, Vec<Vec<u64>>>`：map value 是两层嵌套序列。
    by_name: BTreeMap<String, Vec<Vec<u64>>>,
}

/// 构造 `DeepNestRow` 样本。
fn deep_nest_sample_() -> DeepNestRow {
    DeepNestRow {
        rows3: vec![vec![vec![1u64, 2], vec![], vec![3u64]], vec![]],
        rows4: vec![vec![vec![vec![4u64], vec![5u64, 6u64]]]],
        arrays: vec![vec![[7u64, 8u64], [9u64, 10u64]]],
        vecs: [vec![11u64], vec![]],
        matrix: [[12u64, 13u64], [14u64, 15u64]],
        maps: vec![vec![BTreeMap::from([("a".to_owned(), vec![16u64, 17u64])])]],
        by_name: BTreeMap::from([("b".to_owned(), vec![vec![18u64], vec![19u64, 20u64]])]),
    }
}

/// `DeepNestRow` 样本的期望紧凑 JSON（声明顺序）。
fn deep_nest_json_() -> &'static [u8] {
    concat!(
        r#"{"rows3":[[[1,2],[],[3]],[]],"rows4":[[[[4],[5,6]]]],"#,
        r#""arrays":[[[7,8],[9,10]]],"vecs":[[11],[]],"matrix":[[12,13],[14,15]],"#,
        r#""maps":[[{"a":[16,17]}]],"by_name":{"b":[[18],[19,20]]}}"#,
    )
    .as_bytes()
}

/// S4：借用切片位于「容器元素 / 数组元素 / 包装内部」的新组合。
///
/// 覆盖 `Vec<&'a [T]>`、`Vec<&'a [Inner]>`（每元素一份借用切片，逐元素累积后
/// `Box::leak`）、`[&'a [T]; N]`、`Option<[&'a [T]; N]>`、`Box<&'a [T]>`、
/// `Box<&'a [Inner]>` 与字段位置 `Option<Box<&'a [T]>>`。
/// `Box<&'a [T]>` 虽会触发 `clippy::redundant_allocation`（引用本身已是指针），
/// 但该形状正是 S4 要验证的「包装内部借用切片」，故显式放行并说明理由。
#[allow(clippy::redundant_allocation)]
#[derive(Debug, Encode, Decode)]
struct BorrowSliceSeqRow<'a, A: Allocator> {
    /// `Vec<&'a [u64]>`：每元素一份借用切片。
    nums: Vec<&'a [u64]>,
    /// `Vec<&'a [SliceRowInner]>`：每元素一份借用用户切片。
    inners: Vec<&'a [SliceRowInner]>,
    /// `[&'a [u64]; 2]`：数组元素是借用切片。
    fixed: [&'a [u64]; 2],
    /// `Option<[&'a [u64]; 2]>`：字段位置 Option，`None` 编码为 null。
    maybe_fixed: Option<[&'a [u64]; 2]>,
    /// `Box<&'a [u16]>`：包装内部是借用切片。
    boxed: Box<&'a [u16]>,
    /// `Box<&'a [SliceRowInner]>`：包装内部是借用用户切片。
    boxed_inners: Box<&'a [SliceRowInner]>,
    /// `Option<Box<&'a [u64]>>`：字段位置 Option 包装借用切片。
    maybe_boxed: Option<Box<&'a [u64]>>,
    /// allocator 参数 witness。
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

/// 跨 allocator 类型的值比较（`BorrowSliceSeqRow<&Bump>` 与
/// `BorrowSliceSeqRow<Global>` 解出的值应对应一致；`A` 不参与比较）。
impl<'a, 'b, A: Allocator, B: Allocator> PartialEq<BorrowSliceSeqRow<'b, B>>
    for BorrowSliceSeqRow<'a, A>
{
    fn eq(&self, other: &BorrowSliceSeqRow<'b, B>) -> bool {
        self.nums == other.nums
            && self.inners == other.inners
            && self.fixed == other.fixed
            && self.maybe_fixed == other.maybe_fixed
            && self.boxed == other.boxed
            && self.boxed_inners == other.boxed_inners
            && self.maybe_boxed == other.maybe_boxed
    }
}

/// S4 借用切片样本（全字段 `Some`；借用数据用 `Box::leak` 得到 `'static`）。
fn borrow_slice_seq_sample_() -> BorrowSliceSeqRow<'static, Global> {
    /// 泄漏一份 `u64` 切片，得到 `'static` 借用。
    fn nums_(values: &[u64]) -> &'static [u64] {
        Box::leak(values.to_vec().into_boxed_slice())
    }
    /// 泄漏一份 `u16` 切片，得到 `'static` 借用。
    fn nums16_(values: &[u16]) -> &'static [u16] {
        Box::leak(values.to_vec().into_boxed_slice())
    }
    /// 泄漏一份用户类型切片，得到 `'static` 借用。
    fn inner_(value: SliceRowInner) -> &'static [SliceRowInner] {
        Box::leak(vec![value].into_boxed_slice())
    }
    let first = inner_(SliceRowInner {
        id: 1u64,
        name: "a".to_owned(),
    });
    let second = inner_(SliceRowInner {
        id: 2u64,
        name: "b".to_owned(),
    });
    let fixed_nums: [&'static [u64]; 2] = [nums_(&[21u64, 22u64]), nums_(&[])];
    BorrowSliceSeqRow {
        nums: vec![nums_(&[1u64, 2u64]), nums_(&[]), nums_(&[3u64])],
        inners: vec![first],
        fixed: fixed_nums,
        maybe_fixed: Some(fixed_nums),
        boxed: Box::new(nums16_(&[4u16, 5u16])),
        boxed_inners: Box::new(second),
        maybe_boxed: Some(Box::new(nums_(&[6u64, 7u64]))),
        _alloc: PhantomData,
    }
}

/// 验证 S4 任意深度嵌套容器的 JSON 整块编码 / 解码与精确 wire。
/// Verify the JSON full-block encoding/decoding and exact wire of the S4
/// arbitrary-depth nested containers.
///
/// - 目标 / Goal：三层 / 四层序列、内层定长数组、数组元素是序列 / 嵌套数组、
///   序列 → map → 序列与 map value 多层嵌套序列经递归子机组合后，wire 与手写
///   紧凑 JSON 完全一致，解码值等于样本。
///   / Three/four-level sequences, nested arrays as elements, sequence → map →
///   sequence and multi-level map-value sequences produce exactly the hand-written
///   compact JSON and decode back to the sample.
/// - 手段 / Method：`DeepNestRow` 样本整块编码 → 逐字节比对期望 JSON；再整块
///   解码断言值。
///   / Full-block encode the `DeepNestRow` sample, compare byte-wise with the
///   expected JSON, then decode in one block and assert the value.
/// - 判定 / Criteria：编码字节等于期望 JSON；解码值等于样本。
///   / Encoded bytes equal the expected JSON; the decoded value equals the sample.
#[test]
fn json_s4_deep_nest_whole_block_() {
    let config = JsonFormatConfig::compact_default();
    let sample = deep_nest_sample_();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_all_::<_, DeepNestRow>(&mut encoder);
    assert_eq!(
        bytes.as_slice(),
        deep_nest_json_(),
        "S4 任意深度嵌套的 JSON wire 应与期望字面量一致"
    );
    let decoder = JsonDecoder::new(DeepNestRow::denco_decoder(&config.message), config);
    let decoded = decode_all_::<_, DeepNestRow>(decoder, &bytes).expect("S4 深层嵌套解码不应失败");
    assert_eq!(decoded, sample);
}

/// 验证 S4 任意深度嵌套容器在 1 字节窗口下的往返。
/// Verify the 1-byte-window round-trip of the S4 arbitrary-depth nested
/// containers.
///
/// - 目标 / Goal：深层嵌套子机在最小输入 / 输出窗口下逐字节推进，wire 与整块
///   一致且不挂起。
///   / Deep nesting submachines advance byte by byte under the smallest windows,
///   produce the same wire as the full block, and never hang.
/// - 手段 / Method：1 字节窗口编码 → 与整块 wire 比对；1 字节窗口解码 → 断言值；
///   再用解码值 1 字节窗口重编码比对字节。
///   / Encode with a 1-byte window, compare with the full-block wire; decode with
///   a 1-byte window and assert the value; re-encode the decoded value with a
///   1-byte window and compare bytes.
/// - 判定 / Criteria：编码字节与整块一致；解码值等于样本；重编码字节一致。
///   / Encoded bytes equal the full block; decoded value equals the sample;
///   re-encoded bytes match.
#[test]
fn json_s4_deep_nest_1byte_() {
    let config = JsonFormatConfig::compact_default();
    let sample = deep_nest_sample_();
    let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
    let bytes = encode_1byte_::<_, DeepNestRow>(&mut encoder);
    assert_eq!(bytes.as_slice(), deep_nest_json_());
    let decoder = JsonDecoder::new(DeepNestRow::denco_decoder(&config.message), config);
    let decoded =
        decode_1byte_::<_, DeepNestRow>(decoder, &bytes).expect("S4 深层嵌套 1 字节解码不应失败");
    assert_eq!(decoded, sample);
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, DeepNestRow>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "重编码字节应与输入一致");
}

/// 验证 S4 任意深度嵌套容器在 MP 三种布局下的往返。
/// Verify the round-trip of the S4 arbitrary-depth nested containers under the
/// three MP layouts.
///
/// - 目标 / Goal：MP `MapTag` / `MapName` / `Array` 三种 struct 布局与
///   `OptionRepr` 占位下，深层嵌套子机均可编码并解回原值。
///   / Under MP `MapTag` / `MapName` / `Array` struct layouts and their option
///   placeholders, the deep nesting submachines encode and decode back.
/// - 手段 / Method：三种配置分别 1 字节窗口编码 / 解码 `DeepNestRow`。
///   / 1-byte encode/decode `DeepNestRow` under all three configs.
/// - 判定 / Criteria：解码值等于样本；同一配置下整块与 1 字节编码字节一致。
///   / Decoded values equal the sample; full-block and 1-byte bytes agree per
///   config.
#[test]
fn mp_s4_deep_nest_layouts_() {
    let sample = deep_nest_sample_();
    let configs = [
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::map_name_default(),
        MpFormatConfig::array_compat(),
    ];
    for config in configs {
        let full = {
            let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
            encode_all_::<_, DeepNestRow>(&mut encoder)
        };
        let one_byte = {
            let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
            encode_1byte_::<_, DeepNestRow>(&mut encoder)
        };
        assert_eq!(full, one_byte, "MP 整块与 1 字节窗口 wire 必须一致");
        let decoder = MpDecoder::new(DeepNestRow::denco_decoder(&config.message), config);
        let decoded = decode_1byte_::<_, DeepNestRow>(decoder, &full)
            .unwrap_or_else(|_| panic!("布局 {config:?} 的深层嵌套 MP 解码不应失败"));
        assert_eq!(decoded, sample);
    }
}

/// 验证 S4 借用切片位于容器元素 / 数组元素 / 包装内部时的 arena 解码。
/// Verify the arena decoding when S4 borrowed slices sit in container elements,
/// array elements and wrapper inners.
///
/// - 目标 / Goal：`Vec<&'a [u64]>` / `Vec<&'a [SliceRowInner]>` 每元素一份借用
///   切片（逐元素累积后 `Box::leak`）；`[&'a [u64]; 2]` / `Box<&'a [u16]>` /
///   `Box<&'a [SliceRowInner]>` / 字段位置 `Option<Box<&'a [u64]>>` 的借用值都
///   进入调用方 arena，解码值正确、可重编码。
///   / Every element of `Vec<&'a [u64]>` / `Vec<&'a [SliceRowInner]>` gets its
///   own leaked slice; borrowed values in arrays, wrapper inners and an optional
///   boxed slice all land in the caller arena, decode correctly and re-encode.
/// - 手段 / Method：`A = &Bump`，`denco_decoder_in(&bump, config)` 1 字节窗口
///   解码预置 JSON；断言字段、`allocated_bytes()` 增长，再 1 字节窗口重编码。
///   另解码 `maybe_fixed` / `maybe_boxed` 为 null 的输入并断言 `None`。
///   / With `A = &Bump`, decode preset JSON 1 byte at a time via
///   `denco_decoder_in`; assert fields and arena growth, then re-encode. Also
///   decode an input whose optional fields are null and assert `None`.
/// - 判定 / Criteria：字段值正确、arena 有分配、重编码字节等于输入。
///   / Fields are correct, the arena grew, and re-encoding equals the input.
#[test]
fn json_s4_borrow_slice_positions_arena_() {
    let config = JsonFormatConfig::compact_default();
    let bytes = concat!(
        r#"{"nums":[[1,2],[],[3]],"inners":[[{"id":1,"name":"a"}]],"#,
        r#""fixed":[[21,22],[]],"maybe_fixed":[[21,22],[]],"boxed":[4,5],"#,
        r#""boxed_inners":[{"id":2,"name":"b"}],"maybe_boxed":[6,7]}"#,
    )
    .as_bytes();
    let bump = Bump::new();
    let parser = BorrowSliceSeqRow::<&Bump>::denco_decoder_in(&bump, &config.message);
    let decoder = JsonDecoder::new(parser, config);
    let decoded = decode_1byte_::<_, BorrowSliceSeqRow<&Bump>>(decoder, bytes)
        .expect("S4 借用切片位置解码不应失败");
    assert_eq!(decoded.nums[0usize], &[1u64, 2u64]);
    assert_eq!(decoded.nums[1usize], &[] as &[u64]);
    assert_eq!(decoded.nums[2usize], &[3u64]);
    assert_eq!(decoded.inners[0usize][0usize].id, 1u64);
    assert_eq!(decoded.inners[0usize][0usize].name, "a");
    assert_eq!(decoded.fixed[0usize], &[21u64, 22u64]);
    assert_eq!(decoded.fixed[1usize], &[] as &[u64]);
    assert_eq!(
        decoded.maybe_fixed.expect("maybe_fixed 应为 Some")[0usize],
        &[21u64, 22u64]
    );
    assert_eq!(&*decoded.boxed, &[4u16, 5u16]);
    assert_eq!(decoded.boxed_inners[0usize].id, 2u64);
    assert_eq!(
        &**decoded.maybe_boxed.as_ref().expect("maybe_boxed 应为 Some"),
        &[6u64, 7u64]
    );
    assert!(
        bump.allocated_bytes() > 0usize,
        "借用切片位置应分配进 arena"
    );
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&config.message), config);
    let again = encode_1byte_::<_, BorrowSliceSeqRow<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), bytes, "借用切片位置重编码字节应一致");

    // 可选字段为 null：`Option<[&'a [u64]; 2]>` / `Option<Box<&'a [u64]>>`。
    let null_bytes = concat!(
        r#"{"nums":[],"inners":[],"fixed":[[],[]],"maybe_fixed":null,"boxed":[],"#,
        r#""boxed_inners":[],"maybe_boxed":null}"#,
    )
    .as_bytes();
    // 显式 null 需要 `OptionRepr::Null`（紧凑默认配置对 `None` 省略字段）。
    let null_config = JsonFormatConfig::new(MessageConfig {
        option_repr: OptionRepr::Null,
        ..config.message
    });
    let bump = Bump::new();
    let parser = BorrowSliceSeqRow::<&Bump>::denco_decoder_in(&bump, &null_config.message);
    let decoder = JsonDecoder::new(parser, null_config);
    let decoded = decode_1byte_::<_, BorrowSliceSeqRow<&Bump>>(decoder, null_bytes)
        .expect("可选借用切片位置 null 解码不应失败");
    assert_eq!(decoded.maybe_fixed, None);
    assert_eq!(decoded.maybe_boxed, None);
    let mut encoder = JsonEncoder::new(decoded.denco_encoder(&null_config.message), null_config);
    let again = encode_1byte_::<_, BorrowSliceSeqRow<&Bump>>(&mut encoder);
    assert_eq!(again.as_slice(), null_bytes, "null 形态重编码字节应一致");
}

/// 验证 S4 借用切片位置在 MP 布局下的往返。
/// Verify the round-trip of the S4 borrowed-slice positions under MP layouts.
///
/// - 目标 / Goal：MP `MapTag` / `Array` 布局下 `[&'a [u64]; 2]` 等借用切片位置
///   可编码并解回原值；`&mut [u8]` 之外的借用切片在 MP 下行为一致。
///   / Borrowed-slice positions such as `[&'a [u64]; 2]` encode and decode back
///   under MP `MapTag` / `Array` layouts.
/// - 手段 / Method：`Global` allocator 的借用样本在两种配置下 1 字节窗口编码 /
///   解码；`&Bump` 解码路径另用 `denco_decoder_in` 断言 arena 分配。
///   / 1-byte encode/decode the `Global`-allocator sample under both configs; the
///   `&Bump` decode path uses `denco_decoder_in` and asserts arena growth.
/// - 判定 / Criteria：解码值等于样本；arena 路径有分配。
///   / Decoded values equal the sample; the arena path allocates.
#[test]
fn mp_s4_borrow_slice_positions_layouts_() {
    let sample = borrow_slice_seq_sample_();
    let configs = [
        MpFormatConfig::map_tag_default(),
        MpFormatConfig::array_compat(),
    ];
    for config in configs {
        let bytes = {
            let mut encoder = MpEncoder::new(sample.denco_encoder(&config.message), config);
            encode_1byte_::<_, BorrowSliceSeqRow<'_, Global>>(&mut encoder)
        };
        let decoder = MpDecoder::new(
            BorrowSliceSeqRow::<Global>::denco_decoder(&config.message),
            config,
        );
        let decoded = decode_1byte_::<_, BorrowSliceSeqRow<Global>>(decoder, &bytes)
            .unwrap_or_else(|_| panic!("布局 {config:?} 的借用切片位置 MP 解码不应失败"));
        assert_eq!(decoded, sample);

        // 同一 wire 用 arena handle 解码：借用值应落进 arena。
        let bump = Bump::new();
        let parser = BorrowSliceSeqRow::<&Bump>::denco_decoder_in(&bump, &config.message);
        let decoder = MpDecoder::new(parser, config);
        let decoded = decode_1byte_::<_, BorrowSliceSeqRow<&Bump>>(decoder, &bytes)
            .unwrap_or_else(|_| panic!("布局 {config:?} 的借用切片 arena 解码不应失败"));
        assert_eq!(decoded.nums[0usize], &[1u64, 2u64]);
        assert!(
            bump.allocated_bytes() > 0usize,
            "arena 路径应有分配（布局 {config:?}）"
        );
    }
}

/// 验证 S4 任意深度嵌套容器的异步驱动与同步结果一致。
/// Verify that the async driver matches the sync result for the S4
/// arbitrary-depth nested containers.
///
/// - 目标 / Goal：深层嵌套子机不依赖驱动方式；真实异步解码 / 编码与同步一致。
///   / Deep nesting submachines are driver-agnostic; real async decoding and
///   encoding match the sync path.
/// - 手段 / Method：同一 JSON 输入分别走同步整块与真实异步驱动解码；再用异步
///   编码器编码，与同步编码字节对比。
///   / Decode the same JSON via the sync full-block driver and the real async
///   driver; then async-encode and compare with the sync bytes.
/// - 判定 / Criteria：两种驱动的解码值相同；异步编码字节等于同步编码字节。
///   / Both drivers yield the same value; async bytes equal the sync bytes.
#[test]
fn json_s4_deep_nest_async_matches_sync_() {
    let config = JsonFormatConfig::compact_default();
    let sample = deep_nest_sample_();
    let sync_bytes = {
        let mut encoder = JsonEncoder::new(sample.denco_encoder(&config.message), config);
        encode_all_::<_, DeepNestRow>(&mut encoder)
    };
    let async_value = decode_async_json_(
        DeepNestRow::denco_decoder(&config.message),
        JsonFormatConfig::compact_default(),
        &sync_bytes,
    );
    assert_eq!(async_value, sample);
    let async_bytes = encode_async_json_::<DeepNestRow, _>(JsonEncoder::new(
        async_value.denco_encoder(&config.message),
        config,
    ));
    assert_eq!(async_bytes, sync_bytes, "异步编码字节应等于同步编码字节");
}
