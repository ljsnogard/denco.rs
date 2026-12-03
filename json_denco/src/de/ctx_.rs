//! JSON 用户类型层的解码上下文。

use alloc::{alloc::Global, vec::Vec};

use abs_denco::de::{DecodeMachineStatus, TrDecodeCtx, TrDecodeMachine, TrDecodeValue, TrDecoder};
use abs_str::String;

use super::{
    bytes_::{BytesDecodeMachine, BytesDecoder},
    str_::{StrDecodeMachine, StrDecoder},
    u64_::U64Decoder,
};
use crate::error_::{JsonDecodeError, JsonDecodeKind};

/// JSON 用户类型层的解码上下文。
///
/// 当前固定按命名对象解析、按固定字段顺序校验字段名；不做空白跳过、按名乱序
/// 匹配或未知字段跳过。后续配置（命名为/位置、未知字段策略）放在这个类型里。
#[derive(Clone, Copy, Debug, Default)]
pub struct JsonDecodeCtx;

impl JsonDecodeCtx {
    /// 创建一个 JSON 解码上下文。
    pub const fn new() -> Self {
        JsonDecodeCtx
    }
}

impl TrDecodeValue<u64, JsonDecodeError> for JsonDecodeCtx {
    type Decoder = U64Decoder;

    fn decode(&self) -> Self::Decoder {
        U64Decoder::new()
    }
}

impl TrDecodeValue<String<Global>, JsonDecodeError> for JsonDecodeCtx {
    type Decoder = StringDecoder;

    fn decode(&self) -> Self::Decoder {
        StringDecoder::new_()
    }
}

impl TrDecodeValue<Vec<u8, Global>, JsonDecodeError> for JsonDecodeCtx {
    type Decoder = VecBytesDecoder;

    fn decode(&self) -> Self::Decoder {
        VecBytesDecoder::new_()
    }
}

impl TrDecodeCtx for JsonDecodeCtx {
    type Error = JsonDecodeError;

    type BeginStruct = JsonLiteralDecode;
    fn begin_struct(&self, _fields: usize) -> Self::BeginStruct {
        JsonLiteralDecode::new_(b"{")
    }

    type FieldHead = JsonFieldHeadDecode;
    fn field_head(&self, index: usize, name: &'static str) -> Self::FieldHead {
        JsonFieldHeadDecode::new_(index, name)
    }

    type EndStruct = JsonLiteralDecode;
    fn end_struct(&self) -> Self::EndStruct {
        JsonLiteralDecode::new_(b"}")
    }

    fn sub_ctx(&self) -> Self {
        *self
    }

    fn rebase_decode(
        &self,
        err: Self::Error,
        parent_read: usize,
        parent_sum: usize,
    ) -> Self::Error {
        err.rebase_(parent_read, parent_sum)
    }
}

/// `abs_str::String<Global>` 字段的 JSON 解码器。
///
/// 薄包装：内部复用 [`StrDecoder`] 的字符串 token 状态机，只把
/// [`TrDecoder<T>`] 的 `T` 与 `Output` 固定为字段类型。这样 [`StrDecoder`] 本身
/// 仍然只实现 `TrDecoder<str>`，泛型驱动不会在 `str` 与 `String<Global>` 之间
/// 产生类型推断歧义。
#[doc(hidden)]
pub struct StringDecoder {
    inner_: StrDecoder<Global>,
}

impl StringDecoder {
    pub(crate) fn new_() -> Self {
        StringDecoder {
            inner_: StrDecoder::new(),
        }
    }
}

impl TrDecoder<String<Global>> for StringDecoder {
    type Error = JsonDecodeError;
    type Machine<'a>
        = StrDecodeMachine<'a, Global>
    where
        Self: 'a;
    type Output = String<Global>;

    fn machine(&mut self) -> Self::Machine<'_> {
        self.inner_.machine()
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let StringDecoder { inner_ } = self;
        inner_
            .try_into_output()
            .map_err(|inner_| StringDecoder { inner_ })
    }
}

/// `Vec<u8, Global>` 字段的 JSON 解码器。
///
/// 薄包装：内部复用 [`BytesDecoder`] 的数字数组状态机，只把
/// [`TrDecoder<T>`] 的 `T` 与 `Output` 固定为字段类型；理由同 [`StringDecoder`]。
#[doc(hidden)]
pub struct VecBytesDecoder {
    inner_: BytesDecoder<Global>,
}

impl VecBytesDecoder {
    pub(crate) fn new_() -> Self {
        VecBytesDecoder {
            inner_: BytesDecoder::new(),
        }
    }
}

impl TrDecoder<Vec<u8, Global>> for VecBytesDecoder {
    type Error = JsonDecodeError;
    type Machine<'a>
        = BytesDecodeMachine<'a, Global>
    where
        Self: 'a;
    type Output = Vec<u8, Global>;

    fn machine(&mut self) -> Self::Machine<'_> {
        self.inner_.machine()
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let VecBytesDecoder { inner_ } = self;
        inner_
            .try_into_output()
            .map_err(|inner_| VecBytesDecoder { inner_ })
    }
}

/// 读取一个固定的 JSON 字面量 token（`{`、`}` 等）。
///
/// 它是 [`TrDecodeCtx`] 的关联类型，因此必须公开；构造只允许格式 crate 内部
/// 使用。`feed` 每次只消费 `rx` 中能匹配的前缀，支持 1 字节窗口；失败时
/// 不消费非法字节。
#[doc(hidden)]
pub struct JsonLiteralDecode {
    expect_: &'static [u8],
    pos_: usize,
    total_: usize,
}

impl JsonLiteralDecode {
    pub(crate) fn new_(expect: &'static [u8]) -> Self {
        JsonLiteralDecode {
            expect_: expect,
            pos_: 0,
            total_: 0,
        }
    }

    fn error_(&self, read: usize) -> JsonDecodeError {
        JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, read, self.total_ + read)
    }
}

impl TrDecodeMachine for JsonLiteralDecode {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        while read < rx.len() && self.pos_ < self.expect_.len() {
            if rx[read] != self.expect_[self.pos_] {
                return Err(self.error_(read));
            }
            read += 1;
            self.pos_ += 1;
        }
        self.total_ += read;
        if self.pos_ == self.expect_.len() {
            Ok(DecodeMachineStatus::Success {
                read,
                sum: self.total_,
            })
        } else {
            Ok(DecodeMachineStatus::Progress { read, needed: 1 })
        }
    }
}

/// JSON 字段头 token：`,`（非首字段）、`"`、字段名、`"`、`:`。
///
/// 按固定字段顺序校验名字；名字不匹配、引号/冒号缺失都算语法错误，失败时
/// 不消费非法字节。
#[doc(hidden)]
pub struct JsonFieldHeadDecode {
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

impl JsonFieldHeadDecode {
    pub(crate) fn new_(index: usize, name: &'static str) -> Self {
        JsonFieldHeadDecode {
            index_: index,
            name_: name,
            stage_: JsonFieldHeadStage::Comma,
            pos_: 0,
            total_: 0,
        }
    }

    fn error_(&self, read: usize) -> JsonDecodeError {
        JsonDecodeError::new_(JsonDecodeKind::InvalidSyntax, read, self.total_ + read)
    }
}

impl TrDecodeMachine for JsonFieldHeadDecode {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        loop {
            match self.stage_ {
                JsonFieldHeadStage::Comma => {
                    if self.index_ == 0 {
                        self.stage_ = JsonFieldHeadStage::OpenQuote;
                        continue;
                    }
                    if read == rx.len() {
                        break;
                    }
                    if rx[read] != b',' {
                        return Err(self.error_(read));
                    }
                    read += 1;
                    self.stage_ = JsonFieldHeadStage::OpenQuote;
                }
                JsonFieldHeadStage::OpenQuote => {
                    if read == rx.len() {
                        break;
                    }
                    if rx[read] != b'"' {
                        return Err(self.error_(read));
                    }
                    read += 1;
                    self.pos_ = 0;
                    self.stage_ = JsonFieldHeadStage::Name;
                }
                JsonFieldHeadStage::Name => {
                    let name = self.name_.as_bytes();
                    if self.pos_ == name.len() {
                        self.stage_ = JsonFieldHeadStage::CloseQuote;
                        continue;
                    }
                    if read == rx.len() {
                        break;
                    }
                    if rx[read] != name[self.pos_] {
                        return Err(self.error_(read));
                    }
                    read += 1;
                    self.pos_ += 1;
                }
                JsonFieldHeadStage::CloseQuote => {
                    if read == rx.len() {
                        break;
                    }
                    if rx[read] != b'"' {
                        return Err(self.error_(read));
                    }
                    read += 1;
                    self.stage_ = JsonFieldHeadStage::Colon;
                }
                JsonFieldHeadStage::Colon => {
                    if read == rx.len() {
                        break;
                    }
                    if rx[read] != b':' {
                        return Err(self.error_(read));
                    }
                    read += 1;
                    self.stage_ = JsonFieldHeadStage::Done;
                }
                JsonFieldHeadStage::Done => {
                    self.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: self.total_,
                    });
                }
            }
        }
        self.total_ += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 1 })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use abs_denco::de::{
        DecodeMachineStatus, TrDecodeCtx, TrDecodeError, TrDecodeMachine, TrDecodeValue, TrDecoder,
    };
    use abs_str::String;

    use super::{JsonDecodeCtx, JsonFieldHeadDecode};

    use alloc::alloc::Global;

    fn drive_machine_<M>(machine: &mut M, input: &[u8]) -> Result<usize, M::Error>
    where
        M: TrDecodeMachine,
    {
        let mut pos = 0usize;
        loop {
            let end = (pos + 1usize).min(input.len());
            match machine.feed(&input[pos..end])? {
                DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && end < input.len() {
                        panic!("输入未耗尽时状态机必须前进");
                    }
                    pos += read;
                }
                DecodeMachineStatus::Success { read, .. } => {
                    pos += read;
                    return Ok(pos);
                }
            }
        }
    }

    fn decode_all_<D, T>(mut decoder: D, input: &[u8]) -> D::Output
    where
        D: TrDecoder<T>,
        T: ?Sized,
    {
        let mut pos = 0usize;
        let mut machine = decoder.machine();
        loop {
            let end = (pos + 1usize).min(input.len());
            match machine.feed(&input[pos..end]).expect("解码不应失败") {
                DecodeMachineStatus::Progress { read, .. } => {
                    if read == 0usize && end < input.len() {
                        panic!("输入未耗尽时状态机必须前进");
                    }
                    pos += read;
                }
                DecodeMachineStatus::Success { .. } => {
                    drop(machine);
                    return decoder
                        .try_into_output()
                        .unwrap_or_else(|_| panic!("Success 后必须能取走输出"));
                }
            }
        }
    }

    /// 验证字段头 token 在 1 字节窗口下读完 `,"name":`。
    /// Verify the field-head token consumes `,"name":` with a 1-byte window.
    ///
    /// - 测试目标 / Goal：字段头 token 的逗号、引号、字段名、冒号可以跨多次
    ///   `feed` 续读并校验。
    ///   / The comma, quotes, name and colon resume across `feed` calls.
    /// - 测试手段 / Method：用 `JsonFieldHeadDecode::new_(1, "name")` 构造，
    ///   每次只喂 1 字节输入。
    ///   / Construct with index 1 and name `name`, feeding one byte at a time.
    /// - 判定标准 / Criteria：返回的消费量为 `,"name":` 的长度。
    ///   / The consumed length equals the length of `,"name":`.
    #[test]
    fn field_head_reads_compact_json_() {
        let mut head = JsonFieldHeadDecode::new_(1usize, "name");
        let consumed = drive_machine_(&mut head, br#","name":"#).expect("字段头应当匹配");
        assert_eq!(consumed, br#","name":"#.len());
    }

    /// 验证字段名不匹配时错误定位到第一个不匹配的字节。
    /// Verify a name mismatch points at the first mismatching byte.
    ///
    /// - 测试目标 / Goal：字段名校验失败时 `sum` 指向非法字节之前的位置。
    ///   / On a name mismatch, `sum` points just before the invalid byte.
    /// - 测试手段 / Method：输入 `,"nXme":`，1 字节窗口推进。
    ///   / Feed `,"nXme":` one byte at a time.
    /// - 判定标准 / Criteria：返回 `Err`，`sum` 等于 `X` 之前的字节数 3。
    ///   / The result is `Err` with `sum == 3` (bytes before `X`).
    #[test]
    fn field_head_rejects_wrong_name_() {
        let mut head = JsonFieldHeadDecode::new_(1usize, "name");
        let err = drive_machine_(&mut head, br#","nXme":"#).expect_err("名字不匹配必须失败");
        assert_eq!(err.sum(), 3usize);
    }

    /// 验证上下文能为三种闭集字段类型构造子解码器并解出字段值。
    /// Verify the context constructs decoders for the three closed-set field types.
    ///
    /// - 测试目标 / Goal：`JsonDecodeCtx` 的 `TrDecodeValue` 实现分别产出
    ///   `u64`、`abs_str::String<Global>`、`Vec<u8, Global>` 的解码器。
    ///   / The `TrDecodeValue` impls produce decoders for the three field types.
    /// - 测试手段 / Method：分别用 1 字节窗口解码 `42 `、`"hi"`、`[1,2]`。
    ///   / Decode `42 `, `"hi"` and `[1,2]` with a 1-byte window.
    /// - 判定标准 / Criteria：结果分别为 42、`hi`、`[1,2]`。
    ///   / The values are 42, `hi` and `[1,2]`.
    #[test]
    fn ctx_constructs_closed_set_decoders_() {
        let ctx = JsonDecodeCtx::new();

        let number = TrDecodeValue::<u64, _>::decode(&ctx);
        assert_eq!(decode_all_(number, b"42 "), 42u64);

        let string = TrDecodeValue::<String<Global>, _>::decode(&ctx);
        assert_eq!(&*decode_all_(string, br#""hi""#), "hi");

        let bytes = TrDecodeValue::<Vec<u8, Global>, _>::decode(&ctx);
        assert_eq!(&decode_all_(bytes, b"[1,2]")[..], &[1u8, 2u8]);
    }

    /// 验证结构体头尾 token 在 1 字节窗口下读取 `{` 与 `}`。
    /// Verify the struct begin/end tokens read `{` and `}` with a 1-byte window.
    ///
    /// - 测试目标 / Goal：`begin_struct` / `end_struct` 返回可推进的 token。
    ///   / `begin_struct` / `end_struct` return drivable tokens.
    /// - 测试手段 / Method：从 `JsonDecodeCtx` 取 token，分别 1 字节推进。
    ///   / Obtain the tokens from `JsonDecodeCtx` and drive them one byte at a time.
    /// - 判定标准 / Criteria：分别消费 `{` 与 `}`。
    ///   / Each consumes one brace byte.
    #[test]
    fn struct_tokens_read_braces_() {
        let ctx = JsonDecodeCtx::new();
        let mut begin = TrDecodeCtx::begin_struct(&ctx, 3usize);
        assert_eq!(
            drive_machine_(&mut begin, b"{").expect("应当读到 `{`"),
            1usize
        );
        let mut end = TrDecodeCtx::end_struct(&ctx);
        assert_eq!(
            drive_machine_(&mut end, b"}").expect("应当读到 `}`"),
            1usize
        );
    }
}
