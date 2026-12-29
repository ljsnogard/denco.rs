//! `PhantomData<T>` 字段自动跳过（不参与 wire / 扫描）的 derive 测试。
//!
//! `PhantomData<T>` fields are skipped automatically: no wire, no scan.
//!
//! 覆盖：
//! - 无注解的 `PhantomData<u8>` 字段不改变 wire（与对照 struct 逐字节相同）；
//! - `PhantomData<A>` 作为 allocator 参数 witness 时仍可用 `denco_decoder_in` 解码；
//! - 非 allocator 泛型参数只出现在 `PhantomData<T>` 里也能派生；
//! - 兼容：`#[denco(skip)]` 写在 `PhantomData` 上仍然有效（冗余，不报错）。

use core::marker::PhantomData;
use std::alloc::Global;

use abs_denco::{
    de::{DecodeMachineStatus, TrDecodeMachine, TrDecoder},
    en::{EncodeMachineStatus, TrEncodeMachine, TrEncoder},
};
use denco_derive::{Decode, Encode};
use mp_denco::message::{MpDecoder, MpEncoder, MpFormatConfig};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 带自动跳过的 `PhantomData` 字段；wire 应与 [`Plain`] 完全一致。
///
/// A struct with an auto-skipped `PhantomData` field; its wire must equal [`Plain`].
#[derive(Debug, PartialEq, Decode, Encode)]
struct Marked {
    id: u64,
    _marker: PhantomData<u8>,
}

/// 对照：没有 `PhantomData` 字段。
///
/// Control: no `PhantomData` field.
#[derive(Debug, PartialEq, Decode, Encode)]
struct Plain {
    id: u64,
}

/// `PhantomData<A>` 作为 allocator 参数 witness（借用-only 场景的最小化）。
///
/// `PhantomData<A>` as the allocator-parameter witness (minimal borrow-only shape).
#[derive(Decode, Encode)]
struct Witness<A: core::alloc::Allocator> {
    id: u64,
    _alloc: PhantomData<A>,
}

/// 非 allocator 泛型参数只出现在 `PhantomData<T>` 里。
///
/// A non-allocator type parameter used only inside `PhantomData<T>`.
#[derive(Debug, PartialEq, Decode, Encode)]
struct Tagged<T> {
    id: u64,
    _marker: PhantomData<T>,
}

/// 兼容：`PhantomData` 上再写 `#[denco(skip)]` 仍是冗余无操作。
///
/// Compatibility: an extra `#[denco(skip)]` on `PhantomData` stays a no-op.
#[derive(Debug, PartialEq, Decode, Encode)]
struct RedundantSkip {
    id: u64,
    #[denco(skip)]
    _marker: PhantomData<u8>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 构造 MP 格式配置。
/// Build the MP format config.
fn mp_config_() -> MpFormatConfig {
    MpFormatConfig::map_tag_default()
}

/// 1 字节输出窗口的同步编码，带死循环保护。
/// Encode through a one-byte output window with a hang guard.
fn encode_all_<T, E>(mut encoder: impl TrEncoder<T, Error = E>) -> Vec<u8>
where
    T: ?Sized,
    E: core::fmt::Debug,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    let mut guard = 0usize;
    loop {
        guard += 1usize;
        assert!(
            guard < 100_000usize,
            "编码超过 100000 次 feed（疑似死循环）"
        );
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

/// 1 字节输入窗口的同步解码，带死循环保护。
/// Decode through a one-byte input window with a hang guard.
fn decode_all_<D, T>(mut decoder: D, bytes: &[u8]) -> D::Output
where
    D: TrDecoder<T>,
    T: ?Sized,
    D::Error: core::fmt::Debug,
{
    {
        let mut machine = decoder.machine();
        let mut pos = 0usize;
        let mut guard = 0usize;
        loop {
            guard += 1usize;
            assert!(
                guard < 100_000usize,
                "解码超过 100000 次 feed（疑似死循环）at pos={pos}"
            );
            let end = (pos + 1usize).min(bytes.len());
            match machine.feed(&bytes[pos..end]).expect("解码不应失败") {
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
    match decoder.try_into_output() {
        Ok(output) => output,
        Err(_) => panic!("Success 后必须能取走输出"),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证无注解的 `PhantomData` 字段不产生 wire 字节。
/// Verify an unannotated `PhantomData` field writes no wire bytes.
///
/// - 目标 / Goal：`Marked` 与只有 `id` 的 `Plain` 编码结果逐字节相同。
///   / `Marked` encodes byte-for-byte like `Plain` with only `id`.
/// - 手段 / Method：分别用 1 字节窗口 MP 编码两个值，再解码 `Marked` 回原值。
///   / Encode both with one-byte MP windows, then decode `Marked` back.
/// - 判定 / Criteria：两份字节相等，解码结果等于输入。
///   / The byte strings are equal and the decoded value equals the input.
#[test]
fn phantom_data_is_not_on_wire_() {
    let config = mp_config_();
    let marked = encode_all_::<Marked, _>(MpEncoder::new(
        Marked {
            id: 7u64,
            _marker: PhantomData,
        }
        .denco_encoder(&config.message),
        config,
    ));
    let plain = encode_all_::<Plain, _>(MpEncoder::new(
        Plain { id: 7u64 }.denco_encoder(&mp_config_().message),
        mp_config_(),
    ));
    assert_eq!(marked, plain, "PhantomData 字段不应产生 wire 字节");

    let decoded = decode_all_(
        MpDecoder::new(Marked::denco_decoder(&mp_config_().message), mp_config_()),
        &marked,
    );
    assert_eq!(
        decoded,
        Marked {
            id: 7u64,
            _marker: PhantomData,
        }
    );
}

/// 验证 `PhantomData<A>` witness 仍可用 `denco_decoder_in` 解码。
/// Verify a `PhantomData<A>` witness still decodes through `denco_decoder_in`.
///
/// - 目标 / Goal：只有 `id` + `PhantomData<A>` 的类型在 `A = Global` 下往返。
///   / A type with only `id` + `PhantomData<A>` round-trips with `A = Global`.
/// - 手段 / Method：用 `denco_encoder` / `denco_decoder_in` 做 1 字节窗口往返。
///   / Round-trip through one-byte windows with `denco_encoder` /
///   `denco_decoder_in`.
/// - 判定 / Criteria：解码结果的 `id` 等于输入。
///   / The decoded `id` equals the input.
#[test]
fn phantom_data_witness_supports_decoder_in_() {
    let config = mp_config_();
    let value = Witness::<Global> {
        id: 9u64,
        _alloc: PhantomData,
    };
    let encoded = encode_all_::<Witness<Global>, _>(MpEncoder::new(
        value.denco_encoder(&config.message),
        config,
    ));
    let decoded = decode_all_(
        MpDecoder::new(
            Witness::<Global>::denco_decoder_in(Global, &mp_config_().message),
            mp_config_(),
        ),
        &encoded,
    );
    assert_eq!(decoded.id, 9u64);
}

/// 验证非 allocator 泛型参数只出现在 `PhantomData<T>` 时可派生。
/// Verify a non-allocator parameter used only in `PhantomData<T>` derives fine.
///
/// - 目标 / Goal：`Tagged<u8>` 的 MP 往返成立，且与 `Plain` 的 wire 相同。
///   / `Tagged<u8>` round-trips in MP and shares `Plain`'s wire.
/// - 手段 / Method：编码 `Tagged { id: 3 }` 与 `Plain { id: 3 }` 并解码前者。
///   / Encode `Tagged { id: 3 }` and `Plain { id: 3 }`, then decode the former.
/// - 判定 / Criteria：字节相等，解码结果等于输入。
///   / The bytes are equal and the decoded value equals the input.
#[test]
fn non_allocator_phantom_param_is_fine_() {
    let config = mp_config_();
    let tagged = encode_all_::<Tagged<u8>, _>(MpEncoder::new(
        Tagged::<u8> {
            id: 3u64,
            _marker: PhantomData,
        }
        .denco_encoder(&config.message),
        config,
    ));
    let plain = encode_all_::<Plain, _>(MpEncoder::new(
        Plain { id: 3u64 }.denco_encoder(&mp_config_().message),
        mp_config_(),
    ));
    assert_eq!(tagged, plain);

    let decoded = decode_all_(
        MpDecoder::new(
            Tagged::<u8>::denco_decoder(&mp_config_().message),
            mp_config_(),
        ),
        &tagged,
    );
    assert_eq!(
        decoded,
        Tagged::<u8> {
            id: 3u64,
            _marker: PhantomData,
        }
    );
}

/// 验证 `PhantomData` 上的 `#[denco(skip)]` 仍然兼容（冗余无操作）。
/// Verify `#[denco(skip)]` on `PhantomData` stays compatible (redundant no-op).
///
/// - 目标 / Goal：显式 skip 的 `PhantomData` 字段编译并往返，wire 与 `Plain` 相同。
///   / An explicitly skipped `PhantomData` field compiles and round-trips, with
///   `Plain`'s wire.
/// - 手段 / Method：编码 `RedundantSkip { id: 5 }` 与 `Plain { id: 5 }` 并解码前者。
///   / Encode `RedundantSkip { id: 5 }` and `Plain { id: 5 }`, then decode the former.
/// - 判定 / Criteria：字节相等，解码结果等于输入。
///   / The bytes are equal and the decoded value equals the input.
#[test]
fn redundant_skip_on_phantom_data_still_works_() {
    let config = mp_config_();
    let marked = encode_all_::<RedundantSkip, _>(MpEncoder::new(
        RedundantSkip {
            id: 5u64,
            _marker: PhantomData,
        }
        .denco_encoder(&config.message),
        config,
    ));
    let plain = encode_all_::<Plain, _>(MpEncoder::new(
        Plain { id: 5u64 }.denco_encoder(&mp_config_().message),
        mp_config_(),
    ));
    assert_eq!(marked, plain);

    let decoded = decode_all_(
        MpDecoder::new(
            RedundantSkip::denco_decoder(&mp_config_().message),
            mp_config_(),
        ),
        &marked,
    );
    assert_eq!(
        decoded,
        RedundantSkip {
            id: 5u64,
            _marker: PhantomData,
        }
    );
}
