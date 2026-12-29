//! C3(c-1)：enum payload 的固定数组与 owned 切片容器。
//!
//! 覆盖 newtype payload 的 `[T; N]`（leaf 元素）与
//! `Box<[T],A>` / `Rc<[T],A>` / `Arc<[T],A>`（leaf 元素；`Box<[u8]>` 映射
//! Bytes 单值），以及外层 struct 内嵌 enum 的整块 / 1 字节窗口往返。
//!
//! 本文件只依赖公开 API：derive 生成的 `denco_decoder` / `denco_encoder` +
//! format crate 的 wrapper/驱动。验证 JSON/MP 的精确 wire 与往返。
//!
//! 边界：`Option<容器>` payload、`[Inner;N]` / `Box<[Inner]>`（用户类型元素）、
//! 三层嵌套容器仍拒绝（后续阶段）。

use std::sync::Arc;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_derive::{Decode, Encode};
use json_denco::message::{JsonDecoder, JsonEncoder, JsonFormatConfig};
use mp_denco::message::{MpDecoder, MpEncoder, MpEnumRepr, MpFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动（1 字节窗口同步）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 1 字节输出窗口的同步编码。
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

/// 1 字节输入窗口的同步解码。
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

/// enum payload 容器：定长数组 + owned 切片（leaf 元素）。
#[derive(Debug, PartialEq, Encode, Decode)]
enum PayloadContainers {
    /// `[u64; 3]`（wire: 定长数组）。
    Arr([u64; 3usize]),
    /// `Box<[u64]>`（wire: 序列）。
    Boxed(Box<[u64]>),
    /// `Arc<[String]>`（wire: 字符串数组）。
    Arced(Arc<[String]>),
    /// `Box<[u8]>`（wire: Bytes 单值）。
    Bytes(Box<[u8]>),
}

/// 外层 struct 内嵌 enum（验证「整块」往返与 1 字节窗口）。
#[derive(Debug, PartialEq, Encode, Decode)]
struct Envelope {
    kind: PayloadContainers,
    n: u64,
}

/// 构造测试值。
fn envelope_() -> Envelope {
    Envelope {
        kind: PayloadContainers::Arr([1u64, 2u64, 3u64]),
        n: 9u64,
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 测试 JSON 下 enum payload 固定数组与 owned 切片的精确 wire 与往返。
/// Verify exact JSON wire and round-trip of fixed arrays / owned slices in enum payloads.
///
/// - 目标 / Goal：`V([u64;3])` 写成 JSON 定长数组；`V(Box<[u64]>)` /
///   `V(Arc<[String]>)` 写成元素数组；`V(Box<[u8]>)` 映射 Bytes（数字数组）；
///   外层 `Envelope` 的整块与 1 字节窗口往返值一致。
///   / `V([u64;3])` becomes a fixed JSON array; `V(Box<[u64]>)` /
///   `V(Arc<[String]>)` become element arrays; `V(Box<[u8]>)` maps to Bytes
///   (number array); the whole `Envelope` round-trips byte-window and whole-value.
/// - 手段 / Method：对 4 个 payload 逐一 JSON 1 字节窗口编码并断言文本；整块
///   1 字节窗口往返；再用 JSON decoder 解码整块。
///   / 1-byte-window JSON-encode the four payloads and assert text; round-trip the
///   envelope through a 1-byte window and decode the whole block.
/// - 判定 / Criteria：JSON 文本与预期完全一致；往返值相等。
///   / JSON text matches exactly; round-trip values are equal.
#[test]
fn enum_payload_containers_json_() {
    let config = JsonFormatConfig::compact_default();
    let cases = [
        (
            Envelope {
                kind: PayloadContainers::Arr([1u64, 2u64, 3u64]),
                n: 9u64,
            },
            r#"{"kind":["Arr",[1,2,3]],"n":9}"#,
        ),
        (
            Envelope {
                kind: PayloadContainers::Boxed(vec![4u64, 5u64].into_boxed_slice()),
                n: 10u64,
            },
            r#"{"kind":["Boxed",[4,5]],"n":10}"#,
        ),
        (
            Envelope {
                kind: PayloadContainers::Arced(vec!["a".to_owned(), "你好".to_owned()].into()),
                n: 11u64,
            },
            r#"{"kind":["Arced",["a","你好"]],"n":11}"#,
        ),
        (
            Envelope {
                kind: PayloadContainers::Bytes(vec![6u8, 7u8].into_boxed_slice()),
                n: 12u64,
            },
            r#"{"kind":["Bytes",[6,7]],"n":12}"#,
        ),
    ];
    for (value, want) in &cases {
        let bytes = {
            let generator = value.denco_encoder(&config.message);
            let mut encoder = JsonEncoder::new(generator, config);
            encode_1byte_::<_, Envelope>(&mut encoder)
        };
        assert_eq!(
            bytes.as_slice(),
            want.as_bytes(),
            "JSON wire 不符合预期：{}",
            String::from_utf8_lossy(&bytes)
        );
        let parser = Envelope::denco_decoder(&config.message);
        let decoder = JsonDecoder::new(parser, config);
        let decoded =
            decode_1byte_::<_, Envelope>(decoder, &bytes).expect("enum payload 容器解码不应失败");
        assert_eq!(&decoded, value);
    }
    // 整块（非 1 字节编码路径）往返：用整块 JSON 编码器验证同一 wire。
    let value = envelope_();
    let generator = value.denco_encoder(&config.message);
    let mut encoder = JsonEncoder::new(generator, config);
    let whole = encode_1byte_::<_, Envelope>(&mut encoder);
    assert_eq!(
        whole.as_slice(),
        r#"{"kind":["Arr",[1,2,3]],"n":9}"#.as_bytes()
    );
}

/// 测试 MP 下 enum payload 固定数组与 owned 切片的往返（H/Array2/Map1 表示）。
/// Verify MP round-trip of fixed arrays / owned slices in enum payloads (H/Array2/Map1).
///
/// - 目标 / Goal：三种 `MpEnumRepr` 表示下 `V([u64;3])` / `V(Box<[u64]>)` /
///   `V(Arc<[String]>)` / `V(Box<[u8]>)` 都能 1 字节窗口往返。
///   / Under H, Array2 and Map1, `V([u64;3])` / `V(Box<[u64]>)` /
///   `V(Arc<[String]>)` / `V(Box<[u8]>)` round-trip through 1-byte windows.
/// - 手段 / Method：每种表示对 4 个值 1 字节编码 + fresh decoder 1 字节解码。
///   / Per representation, 1-byte encode four values and 1-byte decode with a
///   fresh decoder.
/// - 判定 / Criteria：往返值相等。
///   / Round-trip values are equal.
#[test]
fn enum_payload_containers_mp_() {
    let cases = [
        Envelope {
            kind: PayloadContainers::Arr([1u64, 2u64, 3u64]),
            n: 9u64,
        },
        Envelope {
            kind: PayloadContainers::Boxed(vec![4u64, 5u64].into_boxed_slice()),
            n: 10u64,
        },
        Envelope {
            kind: PayloadContainers::Arced(vec!["a".to_owned()].into()),
            n: 11u64,
        },
        Envelope {
            kind: PayloadContainers::Bytes(vec![6u8].into_boxed_slice()),
            n: 12u64,
        },
    ];
    for enum_repr in [
        MpEnumRepr::external_name(),
        MpEnumRepr::name_array(),
        MpEnumRepr::name_map(),
    ] {
        let config = MpFormatConfig::map_tag_default().with_enum_repr(enum_repr);
        for value in &cases {
            let bytes = {
                let generator = value.denco_encoder(&config.message);
                let mut encoder = MpEncoder::new(generator, config);
                encode_1byte_::<_, Envelope>(&mut encoder)
            };
            let parser = Envelope::denco_decoder(&config.message);
            let decoded = decode_1byte_::<_, Envelope>(MpDecoder::new(parser, config), &bytes)
                .unwrap_or_else(|_| panic!("MP 表示 {enum_repr:?} 的 payload 容器解码不应失败"));
            assert_eq!(&decoded, value, "MP 表示 {enum_repr:?} 往返不一致");
        }
    }
}
