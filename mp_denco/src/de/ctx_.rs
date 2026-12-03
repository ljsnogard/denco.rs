//! MessagePack 用户类型层的解码上下文（位置模式）。

use alloc::{alloc::Global, vec::Vec};

use abs_denco::de::{DecodeMachineStatus, TrDecodeCtx, TrDecodeMachine, TrDecodeValue, TrDecoder};
use abs_str::String;

use super::{
    bytes_::{BytesDecodeMachine, BytesDecoder},
    str_::{StrDecodeMachine, StrDecoder},
    u64_::U64Decoder,
};
use crate::{
    error_::{MpDecodeError, MpDecodeKind},
    format_::{ArrayHeaderScan, DecodeFormat},
};

/// MessagePack 用户类型层的解码上下文。
///
/// 第一版只做位置模式：结构体按 array 头声明的条目数逐个读取字段值，不校验
/// 字段名。命名 map 模式需要 MP format 层先支持 map 头，留给后续。
#[derive(Clone, Copy, Debug, Default)]
pub struct MpDecodeCtx;

impl MpDecodeCtx {
    /// 创建一个 MessagePack 解码上下文。
    pub const fn new() -> Self {
        MpDecodeCtx
    }
}

impl TrDecodeValue<u64, MpDecodeError> for MpDecodeCtx {
    type Decoder = U64Decoder;

    fn decode(&self) -> Self::Decoder {
        U64Decoder::new()
    }
}

impl TrDecodeValue<String<Global>, MpDecodeError> for MpDecodeCtx {
    type Decoder = StringDecoder;

    fn decode(&self) -> Self::Decoder {
        StringDecoder::new_()
    }
}

impl TrDecodeValue<Vec<u8, Global>, MpDecodeError> for MpDecodeCtx {
    type Decoder = VecBytesDecoder;

    fn decode(&self) -> Self::Decoder {
        VecBytesDecoder::new_()
    }
}

impl TrDecodeCtx for MpDecodeCtx {
    type Error = MpDecodeError;

    type BeginStruct = MpArrayHeaderDecode;
    fn begin_struct(&self, fields: usize) -> Self::BeginStruct {
        MpArrayHeaderDecode::new_(fields)
    }

    type FieldHead = MpNoopDecode;
    fn field_head(&self, _index: usize, _name: &'static str) -> Self::FieldHead {
        MpNoopDecode
    }

    type EndStruct = MpNoopDecode;
    fn end_struct(&self) -> Self::EndStruct {
        MpNoopDecode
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

/// `abs_str::String<Global>` 字段的 MessagePack `str` 解码器。
///
/// 薄包装：内部复用 [`StrDecoder`]，只把 `TrDecoder<T>` 的 `T` 与 `Output`
/// 固定为字段类型，避免 `str` 与 `String<Global>` 在泛型驱动里产生推断歧义。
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
    type Error = MpDecodeError;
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

/// `Vec<u8, Global>` 字段的 MessagePack `bin` 解码器。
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
    type Error = MpDecodeError;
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

/// 读取一个 MessagePack array 长度头，并校验条目数等于结构体字段数。
///
/// 它是 [`TrDecodeCtx`] 的关联类型，因此必须公开；构造只允许格式 crate 内部
/// 使用。支持 1 字节窗口。
#[doc(hidden)]
pub struct MpArrayHeaderDecode {
    format_: DecodeFormat,
    fields_: usize,
}

impl MpArrayHeaderDecode {
    pub(crate) fn new_(fields: usize) -> Self {
        MpArrayHeaderDecode {
            format_: DecodeFormat::new_(),
            fields_: fields,
        }
    }
}

impl TrDecodeMachine for MpArrayHeaderDecode {
    type Error = MpDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        match self.format_.read_array_header(rx, 0usize)? {
            ArrayHeaderScan::NeedMore { read, needed } => {
                Ok(DecodeMachineStatus::Progress { read, needed })
            }
            ArrayHeaderScan::Done { len, read, sum } => {
                if len as usize != self.fields_ {
                    // 长度不匹配目前复用 `InvalidTag`；专门的错误种类留待后续。
                    return Err(MpDecodeError::new_(MpDecodeKind::InvalidTag, read, sum));
                }
                Ok(DecodeMachineStatus::Success { read, sum })
            }
        }
    }
}

/// 位置模式下没有字段名 token，也没有结构体终止符。
#[doc(hidden)]
pub struct MpNoopDecode;

impl TrDecodeMachine for MpNoopDecode {
    type Error = MpDecodeError;

    fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        Ok(DecodeMachineStatus::Success { read: 0, sum: 0 })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use abs_denco::de::{
        DecodeMachineStatus, TrDecodeCtx, TrDecodeMachine, TrDecodeValue, TrDecoder,
    };
    use abs_str::String;

    use super::MpDecodeCtx;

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
                    return Ok(pos + read);
                }
            }
        }
    }

    fn decode_all_<D, T>(mut decoder: D, input: &[u8]) -> D::Output
    where
        D: TrDecoder<T>,
        T: ?Sized,
    {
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
                    DecodeMachineStatus::Success { .. } => break,
                }
            }
        }
        decoder
            .try_into_output()
            .unwrap_or_else(|_| panic!("Success 后必须能取走输出"))
    }

    /// 验证 array 头在 1 字节窗口下读出 fixarray 并校验字段数。
    /// Verify the array header reads fixarray with a 1-byte window and checks the count.
    ///
    /// - 测试目标 / Goal：结构体头 token 校验 MP array 条目数等于字段数。
    ///   / The struct header token checks that the MP array length equals the field count.
    /// - 测试手段 / Method：`begin_struct(3)` 喂入 `0x93`；`begin_struct(2)`
    ///   再喂入 `0x93`。
    ///   / Feed `0x93` to `begin_struct(3)` and then to `begin_struct(2)`.
    /// - 判定标准 / Criteria：前者成功并消费 1 字节；后者返回 `Err`。
    ///   / The former consumes one byte; the latter returns `Err`.
    #[test]
    fn array_header_reads_and_checks_length_() {
        let ctx = MpDecodeCtx::new();
        let mut ok = TrDecodeCtx::begin_struct(&ctx, 3usize);
        assert_eq!(
            drive_machine_(&mut ok, &[0x93u8]).expect("长度匹配"),
            1usize
        );

        let mut bad = TrDecodeCtx::begin_struct(&ctx, 2usize);
        assert!(
            drive_machine_(&mut bad, &[0x93u8]).is_err(),
            "长度不匹配必须失败"
        );
    }

    /// 验证上下文能为三种闭集字段类型构造子解码器。
    /// Verify the context constructs child decoders for the three closed-set types.
    ///
    /// - 测试目标 / Goal：`MpDecodeCtx` 的 `TrDecodeValue` 实现分别产出
    ///   `u64`、`abs_str::String<Global>`、`Vec<u8, Global>` 的解码器。
    ///   / The `TrDecodeValue` impls produce decoders for the three field types.
    /// - 测试手段 / Method：分别用 1 字节窗口解码 fixint `42`、fixstr `hi`、
    ///   bin8 `[1,2]`。
    ///   / Decode fixint `42`, fixstr `hi` and bin8 `[1,2]` with a 1-byte window.
    /// - 判定标准 / Criteria：结果分别为 42、`hi`、`[1,2]`。
    ///   / The values are 42, `hi` and `[1,2]`.
    #[test]
    fn ctx_constructs_closed_set_decoders_() {
        let ctx = MpDecodeCtx::new();

        let number = TrDecodeValue::<u64, _>::decode(&ctx);
        assert_eq!(decode_all_(number, &[0x2au8]), 42u64);

        let string = TrDecodeValue::<String<Global>, _>::decode(&ctx);
        assert_eq!(&*decode_all_(string, &[0xa2u8, b'h', b'i']), "hi");

        let bytes = TrDecodeValue::<Vec<u8, Global>, _>::decode(&ctx);
        assert_eq!(
            &decode_all_(bytes, &[0xc4u8, 0x02, 0x01, 0x02])[..],
            &[1u8, 2u8]
        );
    }

    /// 验证位置模式的字段头与结构体尾是零字节 token。
    /// Verify positional field heads and struct ends are zero-byte tokens.
    ///
    /// - 测试目标 / Goal：位置模式不读字段名，也没有终止符。
    ///   / Positional mode reads no field names and has no terminator.
    /// - 测试手段 / Method：直接对 `ctx.field_head` / `ctx.end_struct` 调用
    ///   `feed`，输入给一个非零字节。
    ///   / Call `feed` on the tokens with a non-zero input byte.
    /// - 判定标准 / Criteria：都返回 `Success { read: 0 }`，不消费输入。
    ///   / All return `Success { read: 0 }` and consume nothing.
    #[test]
    fn field_head_and_end_are_noops_() {
        let ctx = MpDecodeCtx::new();
        let mut head = TrDecodeCtx::field_head(&ctx, 0usize, "id");
        match head.feed(&[0xffu8]).expect("不应失败") {
            DecodeMachineStatus::Success { read, .. } => assert_eq!(read, 0usize),
            DecodeMachineStatus::Progress { .. } => panic!("字段头应立即成功"),
        }
        let mut end = TrDecodeCtx::end_struct(&ctx);
        match end.feed(&[0xffu8]).expect("不应失败") {
            DecodeMachineStatus::Success { read, .. } => assert_eq!(read, 0usize),
            DecodeMachineStatus::Progress { .. } => panic!("结构体尾应立即成功"),
        }
    }
}
