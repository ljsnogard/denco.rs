//! JSON 用户类型层的编码上下文。

use alloc::{alloc::Global, vec::Vec};

use abs_denco::en::{EncodeMachineStatus, TrEncodeCtx, TrEncodeMachine, TrEncodeValue, TrEncoder};
use abs_str::String;

use super::{
    bytes_::{BytesEncodeMachine, BytesEncoder},
    str_::{StrEncodeMachine, StrEncoder},
    u64_::U64Encoder,
};
use crate::error_::JsonEncodeError;

/// JSON 用户类型层的编码上下文。
///
/// 当前没有配置项：JSON 结构体固定写成对象，字段名固定写出。后续的
/// pretty/compact、字段模式等配置放在这个类型里；它是 `Copy` 的，`sub_ctx`
/// 只需要复制配置。
#[derive(Clone, Copy, Debug, Default)]
pub struct JsonEncodeCtx;

impl JsonEncodeCtx {
    /// 创建一个 JSON 编码上下文。
    pub const fn new() -> Self {
        JsonEncodeCtx
    }
}

impl TrEncodeValue<u64, JsonEncodeError> for JsonEncodeCtx {
    type Encoder<'v> = U64Encoder;

    fn encode<'v>(&self, value: &'v u64) -> Self::Encoder<'v> {
        U64Encoder::new(*value)
    }
}

impl TrEncodeValue<String<Global>, JsonEncodeError> for JsonEncodeCtx {
    type Encoder<'v> = StringEncoder<'v>;

    fn encode<'v>(&self, value: &'v String<Global>) -> Self::Encoder<'v> {
        StringEncoder::new_(value)
    }
}

impl TrEncodeValue<Vec<u8, Global>, JsonEncodeError> for JsonEncodeCtx {
    type Encoder<'v> = VecBytesEncoder<'v>;

    fn encode<'v>(&self, value: &'v Vec<u8, Global>) -> Self::Encoder<'v> {
        VecBytesEncoder::new_(value)
    }
}

impl TrEncodeCtx for JsonEncodeCtx {
    type Error = JsonEncodeError;

    type BeginStruct = JsonLiteralEncode;
    fn begin_struct(&self, _fields: usize) -> Self::BeginStruct {
        JsonLiteralEncode::new_(b"{")
    }

    type FieldHead = JsonFieldHeadEncode;
    fn field_head(&self, index: usize, name: &'static str) -> Self::FieldHead {
        JsonFieldHeadEncode::new_(index, name)
    }

    type EndStruct = JsonLiteralEncode;
    fn end_struct(&self) -> Self::EndStruct {
        JsonLiteralEncode::new_(b"}")
    }

    fn sub_ctx(&self) -> Self {
        *self
    }

    fn rebase_encode(
        &self,
        err: Self::Error,
        parent_written: usize,
        parent_sum: usize,
    ) -> Self::Error {
        err.rebase_(parent_written, parent_sum)
    }
}

/// `abs_str::String<Global>` 字段的 JSON 编码器。
///
/// 薄包装：内部复用 [`StrEncoder`] 的字符串 token 状态机，只把
/// [`TrEncoder<T>`] 的 `T` 固定为字段类型。这样 [`StrEncoder`] 本身仍然只实现
/// `TrEncoder<str>`，泛型驱动不会在 `str` 与 `String<Global>` 之间产生类型推断
/// 歧义。
#[doc(hidden)]
pub struct StringEncoder<'v> {
    inner_: StrEncoder<'v>,
}

impl<'v> StringEncoder<'v> {
    pub(crate) fn new_(value: &'v String<Global>) -> Self {
        StringEncoder {
            inner_: StrEncoder::new(value),
        }
    }
}

impl<'v> TrEncoder<String<Global>> for StringEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = StrEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        self.inner_.machine()
    }
}

/// `Vec<u8, Global>` 字段的 JSON 编码器。
///
/// 薄包装：内部复用 [`BytesEncoder`] 的数字数组状态机，只把
/// [`TrEncoder<T>`] 的 `T` 固定为字段类型；理由同 [`StringEncoder`]。
#[doc(hidden)]
pub struct VecBytesEncoder<'v> {
    inner_: BytesEncoder<'v>,
}

impl<'v> VecBytesEncoder<'v> {
    pub(crate) fn new_(value: &'v Vec<u8, Global>) -> Self {
        VecBytesEncoder {
            inner_: BytesEncoder::new(value.as_slice()),
        }
    }
}

impl<'v> TrEncoder<Vec<u8, Global>> for VecBytesEncoder<'v> {
    type Error = JsonEncodeError;
    type Machine<'a>
        = BytesEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        self.inner_.machine()
    }
}

/// 写出一个固定的 JSON 字面量 token（`{`、`}` 等）。
///
/// 它是 [`TrEncodeCtx`] 的关联类型，因此必须公开；构造只允许格式 crate 内部
/// 使用。`feed` 每次只写出 `tx` 能容纳的前缀，支持 1 字节窗口。
#[doc(hidden)]
pub struct JsonLiteralEncode {
    bytes_: &'static [u8],
    pos_: usize,
    total_: usize,
}

impl JsonLiteralEncode {
    pub(crate) fn new_(bytes: &'static [u8]) -> Self {
        JsonLiteralEncode {
            bytes_: bytes,
            pos_: 0,
            total_: 0,
        }
    }
}

impl TrEncodeMachine for JsonLiteralEncode {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let mut written = 0usize;
        while written < tx.len() && self.pos_ < self.bytes_.len() {
            tx[written] = self.bytes_[self.pos_];
            written += 1;
            self.pos_ += 1;
        }
        self.total_ += written;
        if self.pos_ == self.bytes_.len() {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: self.total_,
            })
        } else {
            Ok(EncodeMachineStatus::Progress { written, needed: 1 })
        }
    }
}

/// JSON 字段头 token：`,`（非首字段）、`"`、字段名、`"`、`:`。
///
/// 字段名来自 Rust 标识符，只写出 UTF-8 原始字节，不做 JSON 转义；标识符不会
/// 包含引号、反斜杠或控制字符，因此这里无需转义路径。
#[doc(hidden)]
pub struct JsonFieldHeadEncode {
    index_: usize,
    name_: &'static str,
    stage_: JsonFieldHeadStage,
    pos_: usize,
    total_: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsonFieldHeadStage {
    Comma,
    OpenQuote,
    Name,
    CloseQuote,
    Colon,
    Done,
}

impl JsonFieldHeadEncode {
    pub(crate) fn new_(index: usize, name: &'static str) -> Self {
        JsonFieldHeadEncode {
            index_: index,
            name_: name,
            stage_: JsonFieldHeadStage::Comma,
            pos_: 0,
            total_: 0,
        }
    }
}

impl TrEncodeMachine for JsonFieldHeadEncode {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let mut written = 0usize;
        loop {
            match self.stage_ {
                JsonFieldHeadStage::Comma => {
                    if self.index_ == 0 {
                        self.stage_ = JsonFieldHeadStage::OpenQuote;
                        continue;
                    }
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = b',';
                    written += 1;
                    self.stage_ = JsonFieldHeadStage::OpenQuote;
                }
                JsonFieldHeadStage::OpenQuote => {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = b'"';
                    written += 1;
                    self.pos_ = 0;
                    self.stage_ = JsonFieldHeadStage::Name;
                }
                JsonFieldHeadStage::Name => {
                    let name = self.name_.as_bytes();
                    if self.pos_ == name.len() {
                        self.stage_ = JsonFieldHeadStage::CloseQuote;
                        continue;
                    }
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = name[self.pos_];
                    written += 1;
                    self.pos_ += 1;
                }
                JsonFieldHeadStage::CloseQuote => {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = b'"';
                    written += 1;
                    self.stage_ = JsonFieldHeadStage::Colon;
                }
                JsonFieldHeadStage::Colon => {
                    if written == tx.len() {
                        break;
                    }
                    tx[written] = b':';
                    written += 1;
                    self.stage_ = JsonFieldHeadStage::Done;
                }
                JsonFieldHeadStage::Done => {
                    self.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: self.total_,
                    });
                }
            }
        }
        self.total_ += written;
        Ok(EncodeMachineStatus::Progress { written, needed: 1 })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use abs_denco::en::{
        EncodeMachineStatus, TrEncodeCtx, TrEncodeMachine, TrEncodeValue, TrEncoder,
    };

    use super::JsonEncodeCtx;

    fn drive_machine_<M>(machine: &mut M, window: usize) -> Vec<u8>
    where
        M: TrEncodeMachine,
    {
        let mut out = Vec::new();
        loop {
            let mut tx = alloc::vec![0u8; window];
            match machine.feed(&mut tx).expect("编码不应失败") {
                EncodeMachineStatus::Progress { written, .. } => {
                    assert!(written > 0, "窗口足够时状态机必须前进");
                    out.extend_from_slice(&tx[..written]);
                }
                EncodeMachineStatus::Success { written, .. } => {
                    out.extend_from_slice(&tx[..written]);
                    return out;
                }
            }
        }
    }

    fn drive_encoder_<E, T>(encoder: &mut E, window: usize) -> Vec<u8>
    where
        E: TrEncoder<T>,
        T: ?Sized,
    {
        let mut machine = encoder.machine();
        drive_machine_(&mut machine, window)
    }

    /// 验证字段头 token 在 1 字节窗口下写出完整的 `,"name":`。
    /// Verify the field-head token writes the full `,"name":` with a 1-byte window.
    ///
    /// - 测试目标 / Goal：字段头 token 的逗号、引号、字段名、冒号可以跨多次
    ///   `feed` 续写。
    ///   / The comma, quotes, name and colon resume across `feed` calls.
    /// - 测试手段 / Method：用 `JsonFieldHeadEncode::new_(1, "name")` 构造，
    ///   每次只给 1 字节输出窗口。
    ///   / Construct with index 1 and name `name`, feeding a 1-byte window.
    /// - 判定标准 / Criteria：输出字节恰为 `,"name":`。
    ///   / The output bytes are exactly `,"name":`.
    #[test]
    fn field_head_writes_compact_json_() {
        let mut head = super::JsonFieldHeadEncode::new_(1usize, "name");
        let bytes = drive_machine_(&mut head, 1usize);
        assert_eq!(bytes, br#","name":"#);
    }

    /// 验证首字段的字段头不写前导逗号。
    /// Verify the first field head omits the leading comma.
    ///
    /// - 测试目标 / Goal：`index == 0` 时字段头从引号开始。
    ///   / With `index == 0` the field head starts with a quote.
    /// - 测试手段 / Method：用 `JsonFieldHeadEncode::new_(0, "id")` 构造并
    ///   1 字节驱动。
    ///   / Construct with index 0 and name `id`, driving with one byte.
    /// - 判定标准 / Criteria：输出字节恰为 `"id":`。
    ///   / The output bytes are exactly `"id":`.
    #[test]
    fn first_field_head_has_no_comma_() {
        let mut head = super::JsonFieldHeadEncode::new_(0usize, "id");
        let bytes = drive_machine_(&mut head, 1usize);
        assert_eq!(bytes, br#""id":"#);
    }

    /// 验证上下文能为三种闭集字段类型构造子编码器。
    /// Verify the context constructs child encoders for the three closed-set types.
    ///
    /// - 测试目标 / Goal：`JsonEncodeCtx` 的 `TrEncodeValue` 实现分别产出
    ///   `u64`、`abs_str::String<Global>`、`Vec<u8, Global>` 的编码器。
    ///   / The `TrEncodeValue` impls produce encoders for the three field types.
    /// - 测试手段 / Method：分别构造并在 1 字节窗口下驱动。
    ///   / Construct each and drive it with a 1-byte window.
    /// - 判定标准 / Criteria：分别得到 `42`、`"hi"`、`[1,2]`。
    ///   / The results are `42`, `"hi"` and `[1,2]`.
    #[test]
    fn ctx_constructs_closed_set_encoders_() {
        use alloc::alloc::Global;

        use abs_str::String;

        let ctx = JsonEncodeCtx::new();

        let mut number = TrEncodeValue::<u64, _>::encode(&ctx, &42u64);
        assert_eq!(drive_encoder_::<_, u64>(&mut number, 1usize), b"42");

        let text = String::from_str_in("hi", Global);
        let mut string = TrEncodeValue::<String<Global>, _>::encode(&ctx, &text);
        assert_eq!(
            drive_encoder_::<_, String<Global>>(&mut string, 1usize),
            br#""hi""#
        );

        let bytes = alloc::vec![1u8, 2u8];
        let mut vec = TrEncodeValue::<Vec<u8, Global>, _>::encode(&ctx, &bytes);
        assert_eq!(
            drive_encoder_::<_, Vec<u8, Global>>(&mut vec, 1usize),
            b"[1,2]"
        );
    }

    /// 验证结构体头尾 token 在 1 字节窗口下写出 `{` 与 `}`。
    /// Verify the struct begin/end tokens write `{` and `}` with a 1-byte window.
    ///
    /// - 测试目标 / Goal：`begin_struct` / `end_struct` 返回可推进的 token。
    ///   / `begin_struct` / `end_struct` return drivable tokens.
    /// - 测试手段 / Method：从 `JsonEncodeCtx` 取 token，分别 1 字节驱动。
    ///   / Obtain the tokens from `JsonEncodeCtx` and drive them one byte at a time.
    /// - 判定标准 / Criteria：分别得到 `{` 与 `}`。
    ///   / The outputs are `{` and `}`.
    #[test]
    fn struct_tokens_write_braces_() {
        let ctx = JsonEncodeCtx::new();
        let mut begin = TrEncodeCtx::begin_struct(&ctx, 3usize);
        assert_eq!(drive_machine_(&mut begin, 1usize), b"{");
        let mut end = TrEncodeCtx::end_struct(&ctx);
        assert_eq!(drive_machine_(&mut end, 1usize), b"}");
    }
}
