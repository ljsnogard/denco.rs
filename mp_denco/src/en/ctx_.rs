//! MessagePack 用户类型层的编码上下文（位置模式）。

use alloc::{alloc::Global, vec::Vec};

use abs_denco::en::{EncodeMachineStatus, TrEncodeCtx, TrEncodeMachine, TrEncodeValue, TrEncoder};
use abs_str::String;

use super::{
    bytes_::{BytesEncodeMachine, BytesEncoder},
    str_::{StrEncodeMachine, StrEncoder},
    u64_::U64Encoder,
};
use crate::{error_::MpEncodeError, format_::EncodeFormat};

/// MessagePack 用户类型层的编码上下文。
///
/// 第一版只做位置模式：结构体写成 array 头 + 按声明顺序排列的字段值，不写字段
/// 名。命名 map 模式需要 MP format 层先支持 map 头，留给后续。
#[derive(Clone, Copy, Debug, Default)]
pub struct MpEncodeCtx;

impl MpEncodeCtx {
    /// 创建一个 MessagePack 编码上下文。
    pub const fn new() -> Self {
        MpEncodeCtx
    }
}

impl TrEncodeValue<u64, MpEncodeError> for MpEncodeCtx {
    type Encoder<'v> = U64Encoder;

    fn encode<'v>(&self, value: &'v u64) -> Self::Encoder<'v> {
        U64Encoder::new(*value)
    }
}

impl TrEncodeValue<String<Global>, MpEncodeError> for MpEncodeCtx {
    type Encoder<'v> = StringEncoder<'v>;

    fn encode<'v>(&self, value: &'v String<Global>) -> Self::Encoder<'v> {
        StringEncoder::new_(value)
    }
}

impl TrEncodeValue<Vec<u8, Global>, MpEncodeError> for MpEncodeCtx {
    type Encoder<'v> = VecBytesEncoder<'v>;

    fn encode<'v>(&self, value: &'v Vec<u8, Global>) -> Self::Encoder<'v> {
        VecBytesEncoder::new_(value.as_slice())
    }
}

impl TrEncodeCtx for MpEncodeCtx {
    type Error = MpEncodeError;

    type BeginStruct = MpArrayHeaderEncode;
    fn begin_struct(&self, fields: usize) -> Self::BeginStruct {
        MpArrayHeaderEncode::new_(fields)
    }

    type FieldHead = MpNoopEncode;
    fn field_head(&self, _index: usize, _name: &'static str) -> Self::FieldHead {
        MpNoopEncode
    }

    type EndStruct = MpNoopEncode;
    fn end_struct(&self) -> Self::EndStruct {
        MpNoopEncode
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

/// `abs_str::String<Global>` 字段的 MessagePack `str` 编码器。
///
/// 薄包装：内部复用 [`StrEncoder`]，只把 `TrEncoder<T>` 的 `T` 固定为字段
/// 类型，避免 `str` 与 `String<Global>` 在泛型驱动里产生推断歧义。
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
    type Error = MpEncodeError;
    type Machine<'a>
        = StrEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        self.inner_.machine()
    }
}

/// `Vec<u8, Global>` 字段的 MessagePack `bin` 编码器。
#[doc(hidden)]
pub struct VecBytesEncoder<'v> {
    inner_: BytesEncoder<'v>,
}

impl<'v> VecBytesEncoder<'v> {
    pub(crate) fn new_(value: &'v [u8]) -> Self {
        VecBytesEncoder {
            inner_: BytesEncoder::new(value),
        }
    }
}

impl<'v> TrEncoder<Vec<u8, Global>> for VecBytesEncoder<'v> {
    type Error = MpEncodeError;
    type Machine<'a>
        = BytesEncodeMachine<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        self.inner_.machine()
    }
}

/// 写出一个 MessagePack array 长度头。
///
/// 它是 [`TrEncodeCtx`] 的关联类型，因此必须公开；构造只允许格式 crate 内部
/// 使用。支持 1 字节窗口。
#[doc(hidden)]
pub struct MpArrayHeaderEncode {
    format_: EncodeFormat,
    total_: usize,
}

impl MpArrayHeaderEncode {
    pub(crate) fn new_(fields: usize) -> Self {
        let mut format = EncodeFormat::new_();
        let _ = format.begin_array(fields);
        MpArrayHeaderEncode {
            format_: format,
            total_: 0,
        }
    }
}

impl TrEncodeMachine for MpArrayHeaderEncode {
    type Error = MpEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        if let Some(kind) = self.format_.array_error_() {
            return Err(MpEncodeError::new_(kind, 0, 0));
        }
        let written = self.format_.write_array_header(tx);
        self.total_ += written;
        if self.format_.array_header_done_() {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: self.total_,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: self.format_.array_header_needed_(),
            })
        }
    }
}

/// 位置模式下不写字段名、也没有结构体终止符。
#[doc(hidden)]
pub struct MpNoopEncode;

impl TrEncodeMachine for MpNoopEncode {
    type Error = MpEncodeError;

    fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        Ok(EncodeMachineStatus::Success { written: 0, sum: 0 })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use abs_denco::en::{
        EncodeMachineStatus, TrEncodeCtx, TrEncodeMachine, TrEncodeValue, TrEncoder,
    };

    use super::MpEncodeCtx;

    fn drive_machine_<M>(machine: &mut M, window: usize) -> Vec<u8>
    where
        M: TrEncodeMachine,
    {
        let mut out = Vec::new();
        loop {
            let mut tx = alloc::vec![0u8; window];
            match machine.feed(&mut tx).expect("编码不应失败") {
                EncodeMachineStatus::Progress { written, .. } => {
                    assert!(written > 0usize, "窗口足够时状态机必须前进");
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

    /// 验证 array 头在 1 字节窗口下写出 fixarray 与 array16。
    /// Verify array headers write fixarray and array16 with a 1-byte window.
    ///
    /// - 测试目标 / Goal：结构体头 token 按字段数量选择 MP array 头。
    ///   / The struct header token selects the MP array header by field count.
    /// - 测试手段 / Method：`begin_struct(3)` 与 `begin_struct(16)`，1 字节驱动。
    ///   / `begin_struct(3)` and `begin_struct(16)`, driven one byte at a time.
    /// - 判定标准 / Criteria：分别为 `0x93` 与 `0xdc 0x00 0x10`。
    ///   / The outputs are `0x93` and `0xdc 0x00 0x10`.
    #[test]
    fn array_header_writes_positional_header_() {
        let ctx = MpEncodeCtx::new();
        let mut small = TrEncodeCtx::begin_struct(&ctx, 3usize);
        assert_eq!(drive_machine_(&mut small, 1usize), [0x93u8]);
        let mut wide = TrEncodeCtx::begin_struct(&ctx, 16usize);
        assert_eq!(drive_machine_(&mut wide, 1usize), [0xdcu8, 0x00, 0x10]);
    }

    /// 验证上下文能为三种闭集字段类型构造子编码器。
    /// Verify the context constructs child encoders for the three closed-set types.
    ///
    /// - 测试目标 / Goal：`MpEncodeCtx` 的 `TrEncodeValue` 实现分别产出
    ///   `u64`、`abs_str::String<Global>`、`Vec<u8, Global>` 的编码器。
    ///   / The `TrEncodeValue` impls produce encoders for the three field types.
    /// - 测试手段 / Method：分别构造并在 1 字节窗口下驱动。
    ///   / Construct each and drive it with a 1-byte window.
    /// - 判定标准 / Criteria：分别得到 fixint `42`、fixstr `hi`、bin8 `[1,2]`。
    ///   / The results are fixint `42`, fixstr `hi` and bin8 `[1,2]`.
    #[test]
    fn ctx_constructs_closed_set_encoders_() {
        use alloc::alloc::Global;

        use abs_str::String;

        let ctx = MpEncodeCtx::new();

        let mut number = TrEncodeValue::<u64, _>::encode(&ctx, &42u64);
        assert_eq!(drive_encoder_::<_, u64>(&mut number, 1usize), [0x2au8]);

        let text = String::from_str_in("hi", Global);
        let mut string = TrEncodeValue::<String<Global>, _>::encode(&ctx, &text);
        assert_eq!(
            drive_encoder_::<_, String<Global>>(&mut string, 1usize),
            [0xa2u8, b'h', b'i']
        );

        let bytes = alloc::vec![1u8, 2u8];
        let mut vec = TrEncodeValue::<Vec<u8, Global>, _>::encode(&ctx, &bytes);
        assert_eq!(
            drive_encoder_::<_, Vec<u8, Global>>(&mut vec, 1usize),
            [0xc4u8, 0x02, 0x01, 0x02]
        );
    }

    /// 验证位置模式的字段头与结构体尾是零字节 token。
    /// Verify positional field heads and struct ends are zero-byte tokens.
    ///
    /// - 测试目标 / Goal：位置模式不写字段名，也没有终止符。
    ///   / Positional mode writes no field names and has no terminator.
    /// - 测试手段 / Method：直接对 `MpNoopEncode` 与 `ctx.field_head` /
    ///   `ctx.end_struct` 调用 `feed`。
    ///   / Call `feed` on `MpNoopEncode` and the tokens from `ctx`.
    /// - 判定标准 / Criteria：都返回 `Success { written: 0 }`。
    ///   / All return `Success { written: 0 }`.
    #[test]
    fn field_head_and_end_are_noops_() {
        let ctx = MpEncodeCtx::new();
        let mut head = TrEncodeCtx::field_head(&ctx, 0usize, "id");
        match head.feed(&mut []).expect("不应失败") {
            EncodeMachineStatus::Success { written, .. } => assert_eq!(written, 0usize),
            EncodeMachineStatus::Progress { .. } => panic!("字段头应立即成功"),
        }
        let mut end = TrEncodeCtx::end_struct(&ctx);
        match end.feed(&mut []).expect("不应失败") {
            EncodeMachineStatus::Success { written, .. } => assert_eq!(written, 0usize),
            EncodeMachineStatus::Progress { .. } => panic!("结构体尾应立即成功"),
        }
    }
}
