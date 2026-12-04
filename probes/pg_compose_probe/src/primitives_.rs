//! 两个组合方案共用的语义原语（协议级；不含字节层、窗口与 IO）。
//!
//! 这一组类型是候选公共名 `TrMessage*` 的探针版本，本会话不提升到 `abs_denco`。

/// tag / key 的固定宽度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TagWidth {
    U16,
    U32,
}

impl TagWidth {
    /// 该宽度在 wire 上占用的字节数。
    pub(crate) const fn bytes_(self) -> usize {
        match self {
            TagWidth::U16 => 2usize,
            TagWidth::U32 => 4usize,
        }
    }
}

/// 叶子 token 的语义种类。`Unit` 用于 unit variant 的 nil payload。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenKind {
    U64,
    Unit,
}

/// 解码侧 wire key。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FieldKey {
    Tag(u32),
}

/// 解码侧值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Value {
    U64(u64),
    Null,
}

/// 编码侧字段身份：一次给出全部形态，token 层按 layout 选用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FieldRef {
    pub(crate) index: usize,
    pub(crate) name: &'static str,
    pub(crate) tag: u32,
}

/// 编码侧值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueRef {
    U64(u64),
    Null,
}

/// 字节层 → 复合层：读到的语义 token。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenEvent {
    SeqBegin { count: usize },
    SeqEnd,
    StructBegin { count: usize },
    StructEnd,
    VariantTag(u32),
    FieldKey(FieldKey),
    Value { kind: TokenKind, value: Value },
}

/// 复合层 → 字节层：下一步读什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecodeAction {
    NeedSeqBegin,
    NeedSeqEnd,
    NeedStructBegin {
        key_width: TagWidth,
    },
    /// v1 生成物不构造（设计里保留该动作）。
    #[allow(dead_code)]
    NeedStructEnd,
    NeedVariantTag {
        tag_width: TagWidth,
    },
    NeedFieldOrEnd,
    NeedValue {
        kind: TokenKind,
    },
    Done,
}

/// 复合层 → 字节层：下一步写什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncodeAction {
    WriteSeqBegin {
        count: usize,
    },
    WriteSeqEnd,
    WriteStructBegin {
        count: usize,
        key_width: TagWidth,
    },
    WriteStructEnd,
    WriteVariantTag {
        tag: u32,
        width: TagWidth,
    },
    WriteFieldBegin {
        field: FieldRef,
        key_width: TagWidth,
    },
    WriteFieldEnd,
    WriteField {
        field: FieldRef,
        key_width: TagWidth,
        kind: TokenKind,
        value: ValueRef,
    },
    WriteValue {
        kind: TokenKind,
        value: ValueRef,
    },
    Done,
}

/// 字节层 → 复合层：写完了什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncodeAck {
    SeqBegin,
    SeqEnd,
    StructBegin,
    StructEnd,
    VariantTag,
    FieldBegin,
    FieldEnd,
    Field,
    Value,
}

/// 复合层语义错误；偏移由产品机（或本探针的驱动）附加。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrMessageError {
    UnexpectedToken,
    WrongType,
    UnknownField,
    UnknownVariant,
    DuplicateField,
    MissingField,
    CountMismatch,
}

/// 解码 parser 的候选 trait（正式名字待定）。
pub(crate) trait TrMessageDecoder {
    type Output;

    const TAG_WIDTH: TagWidth;

    fn start(&self) -> DecodeAction;

    fn on_event(&mut self, event: TokenEvent) -> Result<DecodeAction, TrMessageError>;

    fn finish(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

/// 编码 generator 的候选 trait（正式名字待定）。
pub(crate) trait TrMessageEncoder {
    const TAG_WIDTH: TagWidth;

    fn next(&mut self) -> EncodeAction;

    fn ack(&mut self, ack: EncodeAck);
}
