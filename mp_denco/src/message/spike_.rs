//! SPIKE（临时，落地后删除）：MP 首 tag → 候选 `TokenKind` 分类表与 1 字节窗口。
//!
//! 本模块只在 `cargo test` 下编译，用来回答下一会话提示词 §2 的问题：
//! 首 tag 是否能在只 peek、不消费的前提下唯一映射到候选 `TokenKind`，
//! `U16|STRING` 是否严格不相交，以及 `LeafDecoder` 是否需要预喂首字节。
//!
//! 它不是公共 API 的一部分；`NeedValueOneOf` 落地后删除本文件与 `mod.rs` 的
//! 注册行。

use abs_denco::{de::DecodeMachineStatus, message::TokenKind};

use super::leaf_::{LeafDecoder, LeafOutput};

/// SPIKE 专用：语义种类 → bit（显式赋值，与计划的 `TokenKindMask` 布局一致）。
const fn bit_(kind: TokenKind) -> u32 {
    match kind {
        TokenKind::U8 => 1u32 << 0,
        TokenKind::U16 => 1u32 << 1,
        TokenKind::U32 => 1u32 << 2,
        TokenKind::U64 => 1u32 << 3,
        TokenKind::U128 => 1u32 << 4,
        TokenKind::I8 => 1u32 << 5,
        TokenKind::I16 => 1u32 << 6,
        TokenKind::I32 => 1u32 << 7,
        TokenKind::I64 => 1u32 << 8,
        TokenKind::I128 => 1u32 << 9,
        TokenKind::F32 => 1u32 << 10,
        TokenKind::F64 => 1u32 << 11,
        TokenKind::Bool => 1u32 << 12,
        TokenKind::Char => 1u32 << 13,
        TokenKind::Unit => 1u32 << 14,
        TokenKind::String => 1u32 << 15,
        TokenKind::Bytes => 1u32 << 16,
    }
}

/// `U16 | String` 候选集（`U16OrStr` 的 mask）。
const U16_OR_STRING_: u32 = bit_(TokenKind::U16) | bit_(TokenKind::String);

/// 无符号整数 tag（fixint / uint8..64）能落到的 kind。
///
/// 与 `NeedValue` 的接受面一致：`NarrowUInt`/`U64` 只收无符号 tag，而 `IntDecoder`
/// 也接受无符号 tag（值在目标范围内即可）。
const UNSIGNED_TAG_KINDS_: &[TokenKind] = &[
    TokenKind::U8,
    TokenKind::U16,
    TokenKind::U32,
    TokenKind::U64,
    TokenKind::I8,
    TokenKind::I16,
    TokenKind::I32,
    TokenKind::I64,
];

/// 有符号整数 tag（int8..64 / negative fixint）能落到的 kind。
const SIGNED_TAG_KINDS_: &[TokenKind] =
    &[TokenKind::I8, TokenKind::I16, TokenKind::I32, TokenKind::I64];

/// MP str tag 能落到的 kind。
const STR_TAG_KINDS_: &[TokenKind] = &[TokenKind::String, TokenKind::Char];

/// MP bin tag 能落到的 kind（`U128`/`I128` 只接受长度恰为 16 的 bin）。
const BIN_TAG_KINDS_: &[TokenKind] =
    &[TokenKind::Bytes, TokenKind::U128, TokenKind::I128];

/// 首 tag → 候选 kind 列表；不是叶子值开头的 tag 返回 `None`。
fn classify_(tag: u8) -> Option<&'static [TokenKind]> {
    match tag {
        0x00..=0x7f | 0xcc..=0xcf => Some(UNSIGNED_TAG_KINDS_),
        0xd0..=0xd3 | 0xe0..=0xff => Some(SIGNED_TAG_KINDS_),
        0xca => Some(&[TokenKind::F32]),
        0xcb => Some(&[TokenKind::F64]),
        0xc2 | 0xc3 => Some(&[TokenKind::Bool]),
        0xc0 => Some(&[TokenKind::Unit]),
        0xa0..=0xbf | 0xd9..=0xdb => Some(STR_TAG_KINDS_),
        0xc4..=0xc6 => Some(BIN_TAG_KINDS_),
        _ => None,
    }
}

/// 在 mask 内按首 tag 选唯一的 kind；零个或多个候选都返回 `None`。
///
/// 多个候选（重叠集合，如 `U16|U32`）在 v1 不支持：不做隐式 canonical 选择。
fn select_(kinds: u32, tag: u8) -> Option<TokenKind> {
    let mut chosen = None;
    for &kind in classify_(tag)? {
        if kinds & bit_(kind) == 0u32 {
            continue;
        }
        if chosen.is_some() {
            return None;
        }
        chosen = Some(kind);
    }
    chosen
}

/// 是否是有符号整数 kind。
fn is_signed_int_(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::I8 | TokenKind::I16 | TokenKind::I32 | TokenKind::I64 | TokenKind::I128
    )
}

/// 是否是整数 kind。
fn is_int_(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::U8
            | TokenKind::U16
            | TokenKind::U32
            | TokenKind::U64
            | TokenKind::U128
            | TokenKind::I8
            | TokenKind::I16
            | TokenKind::I32
            | TokenKind::I64
            | TokenKind::I128
    )
}

/// 逐字节喂入 wire，返回选中的 kind 与叶子输出。
fn decode_1b_(wire: &[u8], kinds: u32) -> (TokenKind, LeafOutput) {
    let kind = select_(kinds, wire[0]).expect("spike：首字节必须唯一选中 kind");
    let mut decoder = LeafDecoder::new_for_(kind).expect("非 Unit 的 kind 一定有 codec");
    let mut read = 0usize;
    while read < wire.len() {
        let status = decoder
            .feed_(&wire[read..read + 1usize])
            .expect("1 字节窗口不应报错");
        match status {
            DecodeMachineStatus::Progress { read: step, .. } => {
                assert_eq!(step, 1usize, "单字节窗口一次最多消费 1 字节");
                read += step;
            }
            DecodeMachineStatus::Success { read: step, .. } => {
                read += step;
                assert_eq!(read, wire.len(), "叶子应在 wire 末字节完成");
                return (kind, decoder.take_output_().expect("完成态应能取出输出"));
            }
        }
    }
    panic!("叶子没有在 wire 内完成");
}

#[cfg(test)]
mod tests_ {
    use alloc::vec::Vec;
    use std::vec;

    use abs_denco::message::TokenKind;

    use super::{
        BIN_TAG_KINDS_, U16_OR_STRING_, bit_, classify_, decode_1b_, is_int_, is_signed_int_,
        select_,
    };

    /// 验证 MP 首 tag 分类表的完整覆盖与「整数 vs 文本」严格不相交。
    /// Verify the full MP first-tag table and strict integer/text disjointness.
    ///
    /// - 目标 / Goal：256 个首字节里，每个能开启叶子值的 tag 都落到预期的 kind
    ///   集合；任何 tag 的候选集合都不含「整数 kind 与 String/Char 同时出现」。
    ///   / Every leaf-opening tag among the 256 first bytes maps to the expected
    ///   kind set, and no tag's candidates mix integer kinds with String/Char.
    /// - 手段 / Method：对 `0..=255` 调用 `classify_`，按区间断言集合，并检查
    ///   相交性；再逐组列出候选。
    ///   / Call `classify_` for `0..=255`, assert the expected sets per range,
    ///   check disjointness, then list candidates group by group.
    /// - 判定 / Criteria：区间与集合完全匹配；整数 tag 的候选全为整数 kind，
    ///   文本 tag 的候选全为 `String`/`Char`，`U16|STRING` 在两类 tag 上分别
    ///   唯一选中 `U16` / `String`。
    ///   / Ranges and sets match exactly; integer tags yield only integer kinds,
    ///   text tags only `String`/`Char`, and `U16|STRING` selects `U16` /
    ///   `String` uniquely on each class.
    #[test]
    fn mp_tag_table_is_disjoint_() {
        for raw in 0u16..=255u16 {
            let tag = raw as u8;
            let Some(kinds) = classify_(tag) else {
                continue;
            };
            if (0x00u8..=0x7fu8).contains(&tag) || (0xccu8..=0xcfu8).contains(&tag) {
                assert!(
                    kinds.iter().all(|kind| is_int_(*kind)),
                    "无符号整数 tag {tag:#04x} 不应落到非整数 kind"
                );
            } else if (0xd0u8..=0xd3u8).contains(&tag) || tag >= 0xe0u8 {
                assert!(
                    kinds.iter().all(|kind| is_signed_int_(*kind)),
                    "有符号整数 tag {tag:#04x} 不应落到无符号 kind"
                );
            } else if (0xa0u8..=0xbfu8).contains(&tag) || (0xd9u8..=0xdbu8).contains(&tag) {
                assert_eq!(kinds, &[TokenKind::String, TokenKind::Char]);
            } else if (0xc4u8..=0xc6u8).contains(&tag) {
                assert_eq!(kinds, BIN_TAG_KINDS_);
            }
            let has_int = kinds.iter().any(|kind| is_int_(*kind));
            let has_text = kinds
                .iter()
                .any(|kind| matches!(kind, TokenKind::String | TokenKind::Char));
            assert!(
                !(has_int && has_text),
                "tag {tag:#04x} 的候选集合同时含整数与文本 kind"
            );
        }

        for tag in [0x00u8, 0x7f, 0xcc, 0xcd, 0xce, 0xcf] {
            assert_eq!(
                select_(U16_OR_STRING_, tag),
                Some(TokenKind::U16),
                "整数 tag {tag:#04x} 应唯一选中 U16"
            );
        }
        for tag in [0xa0u8, 0xbf, 0xd9, 0xda, 0xdb] {
            assert_eq!(
                select_(U16_OR_STRING_, tag),
                Some(TokenKind::String),
                "文本 tag {tag:#04x} 应唯一选中 String"
            );
        }
        for tag in [
            0xc0u8, 0xc1, 0xc2, 0xc3, 0xc4, 0xc7, 0xca, 0xcb, 0xd0, 0xd4, 0xe0, 0x80, 0x90, 0xdc,
            0xde,
        ] {
            assert_eq!(
                select_(U16_OR_STRING_, tag),
                None,
                "非候选 tag {tag:#04x} 不应被选中"
            );
        }

        assert_eq!(select_(bit_(TokenKind::I32), 0xd0), Some(TokenKind::I32));
        assert_eq!(select_(bit_(TokenKind::U16), 0xd0), None);
        assert_eq!(select_(bit_(TokenKind::Char), 0xa1), Some(TokenKind::Char));
        assert_eq!(select_(bit_(TokenKind::U128), 0xc4), Some(TokenKind::U128));
        assert_eq!(
            select_(bit_(TokenKind::U16) | bit_(TokenKind::U32), 0x05),
            None,
            "重叠候选集合不做隐式 canonical 选择"
        );
    }

    /// 验证 `U16OrStr` 形状在 1 字节窗口下可以无 tag 解码（不预喂首字节）。
    /// Verify the `U16OrStr` shape decodes tagless under a one-byte window
    /// without pre-feeding the first byte.
    ///
    /// - 目标 / Goal：整数（fixint/uint8/uint16 边界值）与字符串（空串、单字符）
    ///   都能由首字节分类选中，并由既有 `LeafDecoder` 逐字节完成。
    ///   / Integers (fixint/uint8/uint16 boundary values) and strings (empty,
    ///   single char) are selected by first-byte classification and completed
    ///   byte by byte by the existing `LeafDecoder`.
    /// - 手段 / Method：对每个样本构造 wire，逐字节调用 `feed_`，每步校验消费量
    ///   恰为 1。
    ///   / Build each wire sample, call `feed_` one byte at a time, asserting the
    ///   consumed amount is exactly one per step.
    /// - 判定 / Criteria：分类选中的 kind 与输出值符合样本，跨 feed 不丢状态。
    ///   / The selected kind and output value match the sample with no state lost
    ///   across feeds.
    #[test]
    fn mp_u16_or_str_one_byte_window_() {
        let cases: [(Vec<u8>, Option<u16>, Option<&str>); 6] = [
            (vec![0x05u8], Some(5u16), None),
            (vec![0x7fu8], Some(127u16), None),
            (vec![0xccu8, 0x80u8], Some(128u16), None),
            (vec![0xcdu8, 0x01u8, 0x2cu8], Some(300u16), None),
            (vec![0x00u8], Some(0u16), None),
            (vec![0xa0u8], None, Some("")),
        ];
        for (wire, number, text) in cases {
            let (kind, output) = decode_1b_(&wire, U16_OR_STRING_);
            match (kind, output) {
                (TokenKind::U16, super::LeafOutput::U16(value)) => {
                    assert_eq!(Some(value), number, "wire={wire:02x?}");
                }
                (TokenKind::String, super::LeafOutput::Str(value)) => {
                    assert_eq!(Some(&*value), text, "wire={wire:02x?}");
                }
                (kind, _) => panic!("wire={wire:02x?} 得到意外的 kind {kind:?}"),
            }
        }

        let (kind, output) = decode_1b_(&[0xa1u8, b'x'], U16_OR_STRING_);
        assert_eq!(kind, TokenKind::String);
        match output {
            super::LeafOutput::Str(value) => assert_eq!(&*value, "x"),
            _ => panic!("期望字符串输出"),
        }
    }
}
