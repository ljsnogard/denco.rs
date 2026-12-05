//! enum union 级原语（阶段 1）的默认 wire 回归测试。
//!
//! 阶段 1 只把 derive 生成物从「硬编码 2 元数组」重构为 enum 级动作
//! （`WriteEnumHead{has_payload}` / `WriteEnumEnd` / `NeedEnumHead` /
//! `NeedEnumEnd`），JSON 与 MP 的产品机适配这些新动作/事件，而**默认 wire 必须
//! 逐字节不变**。本文件用最小用例汇总断言：
//!
//! * MP 默认 `Tagged`：enum 仍写 `[u16 tag, payload]`（`0x92 0xcd ...`），unit
//!   payload 仍写 nil；
//! * enum 作为 struct 字段（Array 布局）时外层 wire 不变；
//! * 上述字节可被 1 字节窗口解码回原值（既有的逐字节断言见
//!   `mp_denco/tests/variant_repr_.rs` 的 `tagged_default_wire_unchanged_`）。
//!
//! JSON enum wire（`["Variant", null|payload]`）由既有
//! `json_denco/tests/message_json_.rs` 的 `wire_exact_bytes_` 逐字节断言覆盖，
//! 该文件在阶段 1 一行未改；因此本文件只汇总 MP 侧。
//!
//! Stage-1 regression for the union-level enum primitives: the derive output was
//! refactored from hard-coded 2-element sequences to enum-level actions, while
//! JSON and MP product machines absorb the new actions/events. This file sums up
//! that the default MP `Tagged` wire stays byte-for-byte identical. The JSON
//! enum wire is already asserted by the unchanged
//! `json_denco/tests/message_json_.rs::wire_exact_bytes_`.

use std::vec::Vec;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{EncodeAck, EncodeAction, TrMessageEncoder},
};
use denco_macro::{Decode, Encode};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型（derive 生成 enum 级动作序列）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// User types (the derive emits the enum-level action sequence)

/// 阶段 1 回归用 enum：unit 与 newtype 两个 variant。
/// Stage-1 enum with one unit and one newtype variant.
///
/// 显式 `#[denco(tag = N)]` 让默认 `Tagged` 的 u16 固定宽度 tag 可预测
/// （`0xcd 0x00 0x00` / `0xcd 0x00 0x01`）。
/// The explicit `#[denco(tag = N)]` keeps the default `Tagged` u16 tag
/// predictable.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
enum Stage1Shape {
    /// unit variant：payload 写 nil。
    /// Unit variant: the payload is nil.
    #[denco(tag = 0)]
    Unit,
    /// newtype variant：payload 写 u64。
    /// Newtype variant: the payload is a u64.
    #[denco(tag = 1)]
    Num(u64),
}

/// struct 字段容器：验证 enum 作为父机字段时外层 wire 不变。
/// Struct container: verifies the enclosing wire when the enum is a field.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
struct Stage1Envelope {
    /// 普通 u64 字段。
    /// A plain u64 field.
    id: u64,
    /// enum 字段。
    /// The enum field.
    shape: Stage1Shape,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（整块窗口）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Drivers (full windows)

/// 整块输出窗口的同步编码。
/// Sync encode with a full output window.
fn encode_full_<E, T>(encoder: &mut E) -> Vec<u8>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1024usize];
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

/// 整块输入窗口的同步解码。
/// Sync decode with a full input window.
fn decode_full_<D, T>(mut decoder: D, bytes: &[u8]) -> Result<D::Output, D::Error>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    {
        let mut machine = decoder.machine();
        let mut pos = 0usize;
        loop {
            match machine.feed(&bytes[pos..])? {
                DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && pos < bytes.len() {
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

/// 按动作类型给出驱动用的 ack（本文件只驱动 enum 顶层动作）。
/// Synthesize the driving ack for each action (this file only drives top-level
/// enum actions).
fn ack_for_(action: &EncodeAction<'_>) -> EncodeAck {
    match action {
        EncodeAction::WriteEnumHead { .. } => EncodeAck::EnumHead,
        EncodeAction::WriteVariantTag { .. } => EncodeAck::VariantTag,
        EncodeAction::WriteValue { .. } => EncodeAck::Value,
        EncodeAction::WriteEnumEnd => EncodeAck::EnumEnd,
        other => panic!("本用例不应出现 enum 顶层之外的编码动作：{other:?}"),
    }
}

/// 驱动 derive 编码子机，收集完整动作序列（含末尾 `Done`）。
/// Drive the derive encoder and collect the full action sequence (including the
/// trailing `Done`).
fn drive_encode_<'v>(value: &'v Stage1Shape, config: &'v MpFormatConfig) -> Vec<EncodeAction<'v>> {
    let mut generator = value.denco_encoder(&config.message);
    let mut actions = Vec::new();
    loop {
        let action = generator.next();
        let done = matches!(action, EncodeAction::Done);
        actions.push(action);
        if done {
            return actions;
        }
        let ack = ack_for_(&action);
        generator.ack(ack);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// Tests

/// 验证 derive 的 enum 编码生成物改用 enum 级动作。
/// Verify the derive enum encoding output uses enum-level actions.
///
/// - 目标 / Goal：enum 编码不再发外层 `WriteSeqBegin{2}` / `WriteSeqEnd`，而是
///   `WriteEnumHead{has_payload}` → `WriteVariantTag` → payload →
///   `WriteEnumEnd`；`has_payload` 正确区分 unit（`false`）与带 payload
///   （`true`）的 variant。
///   / The enum encoder no longer emits the outer `WriteSeqBegin{2}` /
///   `WriteSeqEnd`; it emits `WriteEnumHead{has_payload}` →
///   `WriteVariantTag` → payload → `WriteEnumEnd`, with `has_payload` reporting
///   the variant shape.
/// - 手段 / Method：用默认配置驱动 `Stage1Shape::Unit` 与 `Stage1Shape::Num(42)`
///   的 derive 编码子机，收集动作序列。
///   / Drive the derive encoder for `Stage1Shape::Unit` and
///   `Stage1Shape::Num(42)` with the default config and collect the actions.
/// - 判定 / Criteria：两个序列都含 `WriteEnumEnd` 且不含
///   `WriteSeqBegin`/`WriteSeqEnd`；unit 的 `WriteEnumHead.has_payload` 为
///   `false`、newtype 的为 `true`。
///   / Both sequences contain `WriteEnumEnd` and no `WriteSeqBegin` /
///   `WriteSeqEnd`; the unit `WriteEnumHead.has_payload` is `false` and the
///   newtype one is `true`.
#[test]
fn derive_emits_enum_level_actions_() {
    let config = MpFormatConfig::array_default();
    let has_enum_head = |actions: &[EncodeAction<'_>], has_payload: bool| {
        actions
            .iter()
            .any(|action| matches!(action, EncodeAction::WriteEnumHead { has_payload: got } if *got == has_payload))
    };
    let has_legacy_seq = |actions: &[EncodeAction<'_>]| {
        actions.iter().any(|action| {
            matches!(
                action,
                EncodeAction::WriteSeqBegin { .. } | EncodeAction::WriteSeqEnd
            )
        })
    };

    let unit_actions = drive_encode_(&Stage1Shape::Unit, &config);
    assert!(
        has_enum_head(&unit_actions, false),
        "unit 应发 WriteEnumHead{{has_payload:false}}"
    );
    assert!(
        unit_actions.contains(&EncodeAction::WriteEnumEnd),
        "unit 应发 WriteEnumEnd"
    );
    assert!(
        !has_legacy_seq(&unit_actions),
        "enum 外层不应再发 WriteSeqBegin/End"
    );

    let num_actions = drive_encode_(&Stage1Shape::Num(42u64), &config);
    assert!(
        has_enum_head(&num_actions, true),
        "newtype 应发 WriteEnumHead{{has_payload:true}}"
    );
    assert!(
        num_actions
            .iter()
            .any(|action| matches!(action, EncodeAction::WriteVariantTag { .. })),
        "newtype 应发 WriteVariantTag"
    );
    assert!(
        num_actions
            .iter()
            .any(|action| matches!(action, EncodeAction::WriteValue { .. })),
        "newtype 应发 payload WriteValue"
    );
    assert!(
        num_actions.contains(&EncodeAction::WriteEnumEnd),
        "newtype 应发 WriteEnumEnd"
    );
    assert!(
        !has_legacy_seq(&num_actions),
        "enum 外层不应再发 WriteSeqBegin/End"
    );
}

/// 验证默认 MP `Tagged` 的 enum wire 在阶段 1 重构后逐字节不变。
/// Verify the default MP `Tagged` enum wire stays byte-for-byte identical after
/// the stage-1 refactor.
///
/// - 目标 / Goal：enum 外层仍是 2 元数组（`0x92`），variant 标识仍是固定宽度
///   u16 tag（`0xcd` + 2 字节），unit payload 仍是 nil（`0xc0`）；enum 作为
///   `Array` 布局 struct 字段时外层 `0x92` 也不变。
///   / The enum wrapper is still a 2-element array (`0x92`), the variant id is
///   still a fixed-width u16 tag (`0xcd` + 2 bytes), and the unit payload is
///   still nil (`0xc0`); the enclosing `0x92` is unchanged when the enum is a
///   field of an `Array`-layout struct.
/// - 手段 / Method：用 `MpFormatConfig::array_default()`（默认 `Tagged`）对
///   `Stage1Shape::Unit`、`Stage1Shape::Num(42)` 与 `Stage1Envelope` 编码，
///   再整块窗口解码。
///   / Encode `Stage1Shape::Unit`, `Stage1Shape::Num(42)` and `Stage1Envelope`
///   with `MpFormatConfig::array_default()` (default `Tagged`), then decode with
///   a full input window.
/// - 判定 / Criteria：编码字节等于手写 wire（`92 cd 00 00 c0` 等），解码结果
///   等于原值。
///   / Encoded bytes equal the hand-written wire (`92 cd 00 00 c0` etc.) and
///   decoding returns the original values.
#[test]
fn default_tagged_enum_wire_unchanged_() {
    let config = MpFormatConfig::array_default();

    // unit variant：`[u16 tag(0x0000), nil]`。
    let unit = Stage1Shape::Unit;
    let unit_wire = vec![0x92u8, 0xcdu8, 0x00u8, 0x00u8, 0xc0u8];
    let generator = unit.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    assert_eq!(
        encode_full_::<_, Stage1Shape>(&mut encoder),
        unit_wire,
        "unit variant 默认 Tagged wire 必须不变"
    );
    let decoder = MpDecoder::new(Stage1Shape::denco_decoder(&config.message), config);
    assert_eq!(decode_full_(decoder, &unit_wire).expect("unit 解码"), unit);

    // newtype variant：`[u16 tag(0x0001), 42]`。
    let num = Stage1Shape::Num(42u64);
    let num_wire = vec![0x92u8, 0xcdu8, 0x00u8, 0x01u8, 0x2au8];
    let generator = num.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    assert_eq!(
        encode_full_::<_, Stage1Shape>(&mut encoder),
        num_wire,
        "newtype variant 默认 Tagged wire 必须不变"
    );
    let decoder = MpDecoder::new(Stage1Shape::denco_decoder(&config.message), config);
    assert_eq!(decode_full_(decoder, &num_wire).expect("newtype 解码"), num);

    // enum 作为 Array 布局 struct 字段：`[id, [tag, nil]]`。
    let envelope = Stage1Envelope {
        id: 5u64,
        shape: Stage1Shape::Unit,
    };
    let envelope_wire = vec![0x92u8, 0x05u8, 0x92u8, 0xcdu8, 0x00u8, 0x00u8, 0xc0u8];
    let generator = envelope.denco_encoder(&config.message);
    let mut encoder = MpEncoder::new(generator, config);
    assert_eq!(
        encode_full_::<_, Stage1Envelope>(&mut encoder),
        envelope_wire,
        "enum 作为 struct 字段时外层 wire 必须不变"
    );
    let decoder = MpDecoder::new(Stage1Envelope::denco_decoder(&config.message), config);
    assert_eq!(
        decode_full_(decoder, &envelope_wire).expect("struct 字段解码"),
        envelope
    );
}
