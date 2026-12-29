//! MP 编码产品机的 owned 编码输出与 `EncodeAction::Fail` 集成测试。
//!
//! 覆盖 v0.3 owned 编码契约（issue #28 §3 / §8）：
//!
//! * `EncodeValue::OwnedString` / `EncodeValue::OwnedBytes` 由编码状态自持有，
//!   直到长度头与 payload 跨 feed 全部写完（1 字节输出窗口、多 feed）；
//! * owned 值出现在 `WriteValue`、`WriteField`、`WriteEntry`、
//!   `WriteEntryBeginOneOf` 等动作位置时都按对应的 MP 最小表示写出；
//! * `EncodeAction::Fail(TrMessageError)` 转成 `MpEncodeKind::Message`，保留
//!   `TrMessageError` 的附件，并携带失败前已写出的字节数；
//! * 非 `Message` 错误种类的 `attachment()` 返回 `None`。
//!
//! Owned encoding output and `EncodeAction::Fail` integration tests for the MP
//! encoding product machine.

use abs_denco::{
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
    message::{
        EncodeAck, EncodeAction, EncodeValue, ErrorAttachment, ErrorPath, FieldRef, TagWidth,
        TokenKind, TokenKindMask, TrMessageEncoder, TrMessageError,
    },
};
use mp_denco::{
    MpEncodeKind,
    message::{MpEncoder, MpFormatConfig},
};

/// 按脚本返回固定动作序列的测试 generator。
///
/// 每个动作完成后由产品机 `ack` 推进到下一个动作；脚本耗尽后返回
/// `EncodeAction::Done`。`EncodeAction` 不再是 `Copy`，因此 `next()` 返回
/// 克隆的动作（含 owned 数据）；真实 generator 通常直接构造动作，这里仅用于
/// 产品机级测试。
struct ScriptGen {
    actions_: Vec<EncodeAction<'static>>,
    index_: usize,
}

impl ScriptGen {
    fn new_(actions: Vec<EncodeAction<'static>>) -> Self {
        ScriptGen {
            actions_: actions,
            index_: 0usize,
        }
    }
}

impl TrMessageEncoder<'static> for ScriptGen {
    type Value = ();
    const TAG_WIDTH: TagWidth = TagWidth::U16;

    fn next(&mut self) -> EncodeAction<'static> {
        match self.actions_.get(self.index_) {
            Some(action) => action.clone(),
            None => EncodeAction::Done,
        }
    }

    fn ack(&mut self, _ack: EncodeAck) {
        if self.index_ < self.actions_.len() {
            self.index_ += 1usize;
        }
    }
}

/// 用给定输出窗口驱动脚本 generator，返回完整 MP 字节或编码错误。
fn encode_actions_(
    actions: Vec<EncodeAction<'static>>,
    config: MpFormatConfig,
    window: usize,
) -> Result<Vec<u8>, mp_denco::MpEncodeError> {
    let mut out = Vec::new();
    let mut encoder = MpEncoder::new(ScriptGen::new_(actions), config);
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

/// 单个 `WriteValue { kind, value }` 动作脚本。
fn write_value_actions_(
    kind: TokenKind,
    value: EncodeValue<'static>,
) -> Vec<EncodeAction<'static>> {
    vec![EncodeAction::WriteValue { kind, value }]
}

/// 验证 owned 字符串/字节串在多种窗口下的精确 MP wire。
/// Verify exact MP wire for owned strings/bytes under multiple window sizes.
///
/// - 目标 / Goal：`OwnedString` 按 fixstr/str8/str16 最小头写出，`OwnedBytes` 按
///   bin8/bin16 写出，且 1 字节输出窗口下跨 feed 写完、字节与整块窗口一致。
///   / `OwnedString` uses fixstr/str8/str16 minimal headers and `OwnedBytes` uses
///   bin8/bin16, written across feeds under a 1-byte window with bytes identical
///   to the bulk window.
/// - 手段 / Method：为每种 owned 输入构造脚本 generator，分别以 1/2/7/64 字节
///   输出窗口驱动产品机，收集字节。
///   / Build a script generator per owned input, drive the product machine with
///   1/2/7/64-byte output windows, and collect the bytes.
/// - 判定 / Criteria：输出字节逐字相等；所有窗口结果一致；编码返回 `Ok`。
///   / Output bytes match exactly, all windows agree, and encoding returns `Ok`.
#[test]
fn owned_string_and_bytes_windows_() {
    let cases: Vec<(TokenKind, EncodeValue<'static>, Vec<u8>)> = vec![
        (
            TokenKind::String,
            EncodeValue::OwnedString(String::from("hi")),
            vec![0xa2u8, b'h', b'i'],
        ),
        (
            TokenKind::String,
            EncodeValue::OwnedString("x".repeat(32usize)),
            {
                let mut expected = vec![0xd9u8, 0x20u8];
                expected.extend_from_slice(&[b'x'; 32usize]);
                expected
            },
        ),
        (
            TokenKind::String,
            EncodeValue::OwnedString("x".repeat(300usize)),
            {
                let mut expected = vec![0xdau8, 0x01u8, 0x2cu8];
                expected.extend_from_slice(&[b'x'; 300usize]);
                expected
            },
        ),
        (
            TokenKind::Bytes,
            EncodeValue::OwnedBytes(vec![0xaau8, 0xbbu8]),
            vec![0xc4u8, 0x02u8, 0xaau8, 0xbbu8],
        ),
        (
            TokenKind::Bytes,
            EncodeValue::OwnedBytes(vec![0x5au8; 300usize]),
            {
                let mut expected = vec![0xc5u8, 0x01u8, 0x2cu8];
                expected.extend_from_slice(&[0x5au8; 300usize]);
                expected
            },
        ),
    ];
    for (kind, value, expected) in cases {
        for window in [1usize, 2usize, 7usize, 64usize] {
            let actual = encode_actions_(
                write_value_actions_(kind, value.clone()),
                MpFormatConfig::map_tag_default(),
                window,
            )
            .unwrap_or_else(|error| panic!("{kind:?} window={window} 编码不应失败：{error}"));
            assert_eq!(actual, expected, "{kind:?} window={window} 的 wire 不符");
        }
    }
}

/// 验证 32 位长度头（str32/bin32）的 owned 数据跨 feed 写出。
/// Verify owned data with 32-bit length headers (str32/bin32) across feeds.
///
/// - 目标 / Goal：长度超过 `u16::MAX` 的 `OwnedString` 写 `0xdb` + 4 字节长度，
///   `OwnedBytes` 写 `0xc6` + 4 字节长度；1 字节窗口下仍完整写出。
///   / An `OwnedString` longer than `u16::MAX` writes `0xdb` + 4-byte length and
///   `OwnedBytes` writes `0xc6` + 4-byte length; both complete under a 1-byte
///   window.
/// - 手段 / Method：构造 70_000 字节的长 owned 字符串与字节串，以 1 字节和
///   4096 字节窗口编码并比较输出。
///   / Build 70_000-byte owned string and byte inputs, encode with 1-byte and
///   4096-byte windows and compare outputs.
/// - 判定 / Criteria：头部字节正确、总长度正确；两种窗口输出完全一致。
///   / Headers and total lengths are correct and both windows agree.
#[test]
fn owned_long_str32_and_bin32_cross_feed_() {
    let text = "x".repeat(70_000usize);
    let mut expected_str = vec![0xdbu8, 0x00u8, 0x01u8, 0x11u8, 0x70u8];
    expected_str.extend_from_slice(text.as_bytes());
    for window in [1usize, 4096usize] {
        let actual = encode_actions_(
            write_value_actions_(TokenKind::String, EncodeValue::OwnedString(text.clone())),
            MpFormatConfig::map_tag_default(),
            window,
        )
        .expect("长 owned 字符串编码不应失败");
        assert_eq!(actual, expected_str, "str32 window={window}");
    }

    let raw = vec![0x5au8; 70_000usize];
    let mut expected_bin = vec![0xc6u8, 0x00u8, 0x01u8, 0x11u8, 0x70u8];
    expected_bin.extend_from_slice(&raw);
    for window in [1usize, 4096usize] {
        let actual = encode_actions_(
            write_value_actions_(TokenKind::Bytes, EncodeValue::OwnedBytes(raw.clone())),
            MpFormatConfig::map_tag_default(),
            window,
        )
        .expect("长 owned 字节串编码不应失败");
        assert_eq!(actual, expected_bin, "bin32 window={window}");
    }
}

/// 验证 owned 值用于 struct 字段、自由 map key/value 时的 wire。
/// Verify the wire when owned values are used for struct fields and free-map
/// keys/values.
///
/// - 目标 / Goal：`WriteField`、`WriteFieldBegin` + `WriteValue`、
///   `WriteEntry`、`WriteEntryBeginOneOf` 都能把 owned 数据写在正确位置。
///   / Owned data is placed correctly by `WriteField`,
///   `WriteFieldBegin` + `WriteValue`, `WriteEntry`, and
///   `WriteEntryBeginOneOf`.
/// - 手段 / Method：用 MapName 布局编码两个字段（owned 字符串与 owned 字节），
///   再用自由 map 编码一条 owned 字符串 key/owned 字节 value entry 与一条
///   `WriteEntryBeginOneOf` owned key entry。
///   / Encode two struct fields (owned string and owned bytes) under MapName,
///   then a free map with an owned string key/owned bytes value entry and a
///   `WriteEntryBeginOneOf` owned-key entry.
/// - 判定 / Criteria：输出字节与手拼期望逐字相等；1 字节与整块窗口一致。
///   / Output bytes equal the hand-built expectation and 1-byte/bulk windows
///   agree.
#[test]
fn owned_values_in_fields_and_map_entries_() {
    let struct_actions = vec![
        EncodeAction::WriteStructBegin {
            count: 2usize,
            key_width: TagWidth::U16,
        },
        EncodeAction::WriteField {
            field: FieldRef {
                index: 0usize,
                name: "label",
                tag: 1u32,
            },
            key_width: TagWidth::U16,
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(String::from("label-value")),
        },
        EncodeAction::WriteFieldBegin {
            field: FieldRef {
                index: 1usize,
                name: "raw",
                tag: 2u32,
            },
            key_width: TagWidth::U16,
        },
        EncodeAction::WriteValue {
            kind: TokenKind::Bytes,
            value: EncodeValue::OwnedBytes(vec![1u8, 2u8, 3u8]),
        },
        EncodeAction::WriteFieldEnd,
        EncodeAction::WriteStructEnd,
    ];
    let mut expected_struct = vec![0x82u8];
    expected_struct.push(0xa5u8);
    expected_struct.extend_from_slice(b"label");
    expected_struct.push(0xabu8);
    expected_struct.extend_from_slice(b"label-value");
    expected_struct.push(0xa3u8);
    expected_struct.extend_from_slice(b"raw");
    expected_struct.extend_from_slice(&[0xc4u8, 0x03u8, 1u8, 2u8, 3u8]);
    for window in [1usize, 64usize] {
        let actual = encode_actions_(
            struct_actions.clone(),
            MpFormatConfig::map_name_default(),
            window,
        )
        .expect("struct owned 字段编码不应失败");
        assert_eq!(actual, expected_struct, "struct window={window}");
    }

    let map_actions = vec![
        EncodeAction::WriteMapBegin { count: 2usize },
        EncodeAction::WriteEntry {
            key_kind: TokenKind::String,
            key: EncodeValue::OwnedString("k".repeat(40usize)),
            value_kind: TokenKind::Bytes,
            value: EncodeValue::OwnedBytes(vec![9u8; 300usize]),
        },
        EncodeAction::WriteEntryBeginOneOf {
            keys: TokenKindMask::STRING,
            kind: TokenKind::String,
            value: EncodeValue::OwnedString(String::from("key")),
        },
        EncodeAction::WriteValue {
            kind: TokenKind::U64,
            value: EncodeValue::U64(7u64),
        },
        EncodeAction::WriteEntryEnd,
        EncodeAction::WriteMapEnd,
    ];
    let mut expected_map = vec![0x82u8, 0xd9u8, 0x28u8];
    expected_map.extend_from_slice(&[b'k'; 40usize]);
    expected_map.extend_from_slice(&[0xc5u8, 0x01u8, 0x2cu8]);
    expected_map.extend_from_slice(&[9u8; 300usize]);
    expected_map.push(0xa3u8);
    expected_map.extend_from_slice(b"key");
    expected_map.push(0x07u8);
    for window in [1usize, 64usize] {
        let actual = encode_actions_(
            map_actions.clone(),
            MpFormatConfig::map_tag_default(),
            window,
        )
        .expect("自由 map owned key/value 编码不应失败");
        assert_eq!(actual, expected_map, "map window={window}");
    }
}

/// 验证 `EncodeAction::Fail` 映射为 `MpEncodeKind::Message` 并透传附件与偏移。
/// Verify `EncodeAction::Fail` maps to `MpEncodeKind::Message`, preserving the
/// attachment and byte offsets.
///
/// - 目标 / Goal：generator 在写出 2 字节后返回带附件的 `Fail`；产品机返回
///   `MpEncodeKind::Message`，`attachment()` 透传路径/偏移/校验消息，
///   `written()` / `sum()` 等于失败前已写出的 2 字节；Display 保留前缀并包含
///   错误文本与附件。
///   / After writing 2 bytes the generator yields an attached `Fail`; the product
///   machine reports `MpEncodeKind::Message`, `attachment()` exposes path/offset/
///   violation, `written()`/`sum()` equal the 2 bytes written before failing, and
///   Display keeps the prefix while including the error text and attachment.
/// - 手段 / Method：脚本为 `WriteSeqBegin{1}` + `WriteValue{U64,1}` + `Fail`，
///   以 1 字节与整块窗口编码；另测首动作即 `Fail`（写出 0 字节）。
///   / Script `WriteSeqBegin{1}` + `WriteValue{U64,1}` + `Fail` and encode with
///   1-byte/bulk windows; also test `Fail` as the first action (0 bytes written).
/// - 判定 / Criteria：kind 语义相等（`PartialEq` 只比语义种类）、附件字段正确、
///   偏移正确、Display 含期望片段；非 Message 错误附件为 `None`。
///   / The kind compares equal by semantic kind, attachment fields/offsets are
///   correct, Display contains expected substrings, and non-Message errors have
///   no attachment.
#[test]
fn encode_fail_maps_to_message_and_preserves_attachment_() {
    let mut path = ErrorPath::new();
    path.push_field("items");
    path.push_index(0usize);
    let failure = TrMessageError::validation_failed("must not be zero").with_attachment(
        ErrorAttachment::new()
            .with_path(path)
            .with_offset(3usize)
            .with_violation("must not be zero"),
    );
    let actions = vec![
        EncodeAction::WriteSeqBegin { count: 1usize },
        EncodeAction::WriteValue {
            kind: TokenKind::U64,
            value: EncodeValue::U64(1u64),
        },
        EncodeAction::Fail(failure),
    ];
    for window in [1usize, 64usize] {
        let error = encode_actions_(actions.clone(), MpFormatConfig::map_tag_default(), window)
            .expect_err("Fail 动作必须返回编码错误");
        assert_eq!(
            error.kind(),
            MpEncodeKind::Message(TrMessageError::validation_failed("must not be zero")),
            "window={window} 的 kind 应为 Message 且只按语义比较"
        );
        // `written()` 是本次 feed 写入的字节数，`sum()` 是累计写入量：
        // 1 字节窗口下首字节已在上一 feed 写出，因此本次 `written() == 1`。
        assert_eq!(
            error.written(),
            window.min(2usize),
            "window={window} 本次 feed 写入字节数"
        );
        assert_eq!(error.sum(), 2usize, "window={window} 累计写出 2 字节");
        let attachment = error.attachment().expect("Message 错误应透传附件");
        assert_eq!(attachment.path().to_string(), "$.items[0]");
        assert_eq!(attachment.offset(), Some(3usize));
        assert_eq!(attachment.violation(), Some("must not be zero"));
        let rendered = error.to_string();
        assert!(rendered.contains("MessagePack 编码失败"), "{rendered}");
        assert!(
            rendered.contains("校验失败：must not be zero"),
            "{rendered}"
        );
        assert!(rendered.contains("路径 $.items[0]"), "{rendered}");
        assert!(rendered.contains("位置 3"), "{rendered}");
        assert!(
            rendered.contains(&format!("本次写入 {}，累计 2 字节", window.min(2usize))),
            "{rendered}"
        );
    }

    let first = encode_actions_(
        vec![EncodeAction::Fail(TrMessageError::WrongType)],
        MpFormatConfig::map_tag_default(),
        1usize,
    )
    .expect_err("首动作 Fail 必须报错");
    assert_eq!(
        first.kind(),
        MpEncodeKind::Message(TrMessageError::WrongType)
    );
    assert_eq!(first.written(), 0usize);
    assert_eq!(first.sum(), 0usize);
    assert_eq!(first.attachment(), None, "无附件错误应返回 None");

    // 非 Message 错误：attachment() 返回 None，且错误在写出 key 前报出。
    let unsupported = encode_actions_(
        vec![
            EncodeAction::WriteMapBegin { count: 1usize },
            EncodeAction::WriteEntry {
                key_kind: TokenKind::Bool,
                key: EncodeValue::Bool(true),
                value_kind: TokenKind::U64,
                value: EncodeValue::U64(1u64),
            },
        ],
        MpFormatConfig::map_tag_default(),
        1usize,
    )
    .expect_err("bool key 必须报 UnsupportedMapKey");
    assert_eq!(unsupported.kind(), MpEncodeKind::UnsupportedMapKey);
    assert_eq!(unsupported.written(), 1usize);
    assert_eq!(unsupported.attachment(), None);
}
