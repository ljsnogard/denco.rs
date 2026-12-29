//! JSON enum unit payload 的严格性回归：JSON 只接受 `null`。
//!
//! Regression for JSON enum unit payload strictness: JSON only accepts `null`.
//!
//! MP 侧对 wrapped unit 的 payload 是**宽容**的（接受 `nil` / 空数组 / 空 map，
//! 见 `mp_denco/tests/enum_orthogonal_.rs` 的 `wrapped_unit_lenient_decode_`），
//! 而 JSON 侧只接受 `null` 字面量，`[]`/`{}`/数字都会被拒绝。本文件把这一
//! MP/JSON 非对称固化成回归测试。
//!
//! The MP side is lenient about wrapped-unit payloads (accepts `nil` / empty
//! array / empty map; see `wrapped_unit_lenient_decode_` in
//! `mp_denco/tests/enum_orthogonal_.rs`), while the JSON side only accepts the
//! `null` literal and rejects `[]` / `{}` / numbers. This file pins that
//! MP/JSON asymmetry as a regression test.

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
    message::{DuplicatePolicy, MessageConfig, OptionRepr, OrderPolicy, UnknownPolicy},
};
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};

/// 测试用 enum：unit 与 newtype 两个 variant。
/// Test enum: one unit variant and one newtype variant.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[denco(tagged)]
enum Kind {
    /// unit variant（JSON wire 是 `["Unit",null]`）。
    Unit,
    /// newtype variant（JSON wire 是 `["Num",42]`）。
    Num(u64),
}

/// 紧凑 JSON 配置：任意字段顺序、未知/重复报错、`Option` 写 `null`。
/// Compact JSON config: any field order, unknown/duplicate error, `Option` as
/// `null`.
fn config_() -> JsonFormatConfig {
    JsonFormatConfig::new(MessageConfig {
        order: OrderPolicy::Any,
        unknown: UnknownPolicy::Error,
        duplicate: DuplicatePolicy::Error,
        option_repr: OptionRepr::Null,
    })
}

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

/// 1 字节输入窗口的同步解码。
/// Sync decode with a 1-byte input window.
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

/// 验证 JSON enum unit payload 只接受 `null`（与 MP 的宽容读形成对照）。
/// Verify JSON enum unit payloads only accept `null` (contrasting with the
/// lenient MP reader).
///
/// - 目标 / Goal：JSON enum 恒为 `["Variant", payload]`；unit variant 的
///   payload 只能是 `null`，`[]`/`{}`/数字都必须被拒绝（MP 侧的 unit 宽容性
///   不适用于 JSON）。
///   / JSON enums are always `["Variant", payload]`; a unit variant's payload
///   may only be `null`, so `[]`/`{}`/numbers must be rejected (the MP-side
///   unit leniency does not apply to JSON).
/// - 手段 / Method：用 derive 的 `Encode` 编码 `Kind::Unit`/`Kind::Num(42)` 并
///   逐字节断言；再用手拼 wire 走 1 字节窗口解码，覆盖合法 `null` 与四种非法
///   payload。
///   / Encode `Kind::Unit`/`Kind::Num(42)` with the derive `Encode` and assert
///   bytes; then decode hand-built wires through a 1-byte window, covering the
///   legal `null` and four illegal payloads.
/// - 判定 / Criteria：合法 wire 编码为 `["Unit",null]`/`["Num",42]` 且可回解；
///   非法 payload 解出 `Err`。
///   / Legal wires encode to `["Unit",null]`/`["Num",42]` and roundtrip; illegal
///   payloads return `Err`.
#[test]
fn json_enum_unit_strict_() {
    let config = config_();
    // 编码：unit 的 payload 恒为 null；newtype 的 payload 是 JSON 值。
    let unit_encoder = Kind::Unit.denco_encoder(&config.message);
    let mut unit_encoder = JsonEncoder::new(unit_encoder, config);
    assert_eq!(
        encode_full_::<_, Kind>(&mut unit_encoder),
        br#"["Unit",null]"#.to_vec(),
        "JSON unit variant 必须是 [\"Unit\",null]"
    );
    let num_encoder = Kind::Num(42u64).denco_encoder(&config.message);
    let mut num_encoder = JsonEncoder::new(num_encoder, config);
    assert_eq!(
        encode_full_::<_, Kind>(&mut num_encoder),
        br#"["Num",42]"#.to_vec(),
        "JSON newtype variant 必须是 [\"Num\",42]"
    );
    // 合法 null：1 字节窗口回解。
    assert_eq!(
        decode_1byte_::<_, Kind>(
            JsonDecoder::new(Kind::denco_decoder(&config.message), config),
            br#"["Unit",null]"#,
        )
        .expect("JSON unit 的 null payload 应可解码"),
        Kind::Unit
    );
    // 非法 unit payload：空数组 / 空 map / 数字 / 字符串都拒绝。
    for wire in [
        &br#"["Unit",[]]"#[..],
        &br#"["Unit",{}]"#[..],
        &br#"["Unit",0]"#[..],
        &br#"["Unit","x"]"#[..],
    ] {
        assert!(
            decode_1byte_::<_, Kind>(
                JsonDecoder::new(Kind::denco_decoder(&config.message), config),
                wire,
            )
            .is_err(),
            "JSON unit payload 只接受 null，wire 必须被拒绝：{}",
            String::from_utf8_lossy(wire)
        );
    }
}
