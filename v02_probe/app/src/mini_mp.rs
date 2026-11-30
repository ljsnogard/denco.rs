//! 一个最小 MessagePack 子集，用来验证 sans-io trait 形状。
//!
//! 支持：null、bool、整数、f64、str、bin、array、map、结构体（map）、
//! unit/newtype/tuple/struct 枚举变体（单条目 map）。
//! 不支持：f32 的独立编码（统一写 f64）、ext、i128/u128。

use std::{string::String, vec::Vec};
use core::{fmt, str};

use v02_core::{
    buf::{Input, Output},
    de::{Decoder, EnumDecoder, MapDecoder, SeqDecoder, StructDecoder},
    error::{Error, FormatError},
    ser::{Encode, Encoder, MapEncoder, SeqEncoder, StructEncoder},
};

/// MessagePack 格式错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MpError {
    message_: String,
}

impl MpError {
    /// 用一段文本构造错误。
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message_: message.to_string(),
        }
    }
}

impl fmt::Display for MpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message_)
    }
}

impl core::error::Error for MpError {}

impl FormatError for MpError {
    fn custom(message: impl fmt::Display) -> Self {
        Self::new(message)
    }
}

//-- ---- 编码 -----------------------------------------------------------------

/// MessagePack 编码器。
pub struct MpEncoder<'o> {
    output_: Output<'o>,
}

impl<'o> MpEncoder<'o> {
    /// 从输出窗口构造编码器。
    pub fn new(output: Output<'o>) -> Self {
        Self { output_: output }
    }

    /// 已写入的字节数。
    pub fn position(&self) -> usize {
        self.output_.position()
    }

    fn write_(&mut self, bytes: &[u8]) -> Result<(), Error<MpError>> {
        self.output_
            .write(bytes)
            .map_err(|_| Error::OutputFull)
    }

    fn write_u8_(&mut self, byte: u8) -> Result<(), Error<MpError>> {
        self.output_.write_u8(byte).map_err(|_| Error::OutputFull)
    }

    fn write_str_header_(&mut self, len: usize) -> Result<(), Error<MpError>> {
        if len <= 0x1f {
            self.write_u8_(0xa0 | len as u8)
        } else if len <= u8::MAX as usize {
            self.write_u8_(0xd9)?;
            self.write_u8_(len as u8)
        } else if len <= u16::MAX as usize {
            self.write_u8_(0xda)?;
            self.write_(&(len as u16).to_be_bytes())
        } else if len <= u32::MAX as usize {
            self.write_u8_(0xdb)?;
            self.write_(&(len as u32).to_be_bytes())
        } else {
            Err(Error::custom("string is too long for MessagePack"))
        }
    }

    fn write_bin_header_(&mut self, len: usize) -> Result<(), Error<MpError>> {
        if len <= u8::MAX as usize {
            self.write_u8_(0xc4)?;
            self.write_u8_(len as u8)
        } else if len <= u16::MAX as usize {
            self.write_u8_(0xc5)?;
            self.write_(&(len as u16).to_be_bytes())
        } else if len <= u32::MAX as usize {
            self.write_u8_(0xc6)?;
            self.write_(&(len as u32).to_be_bytes())
        } else {
            Err(Error::custom("bytes are too long for MessagePack"))
        }
    }

    fn write_array_header_(&mut self, len: usize) -> Result<(), Error<MpError>> {
        if len <= 0x0f {
            self.write_u8_(0x90 | len as u8)
        } else if len <= u16::MAX as usize {
            self.write_u8_(0xdc)?;
            self.write_(&(len as u16).to_be_bytes())
        } else if len <= u32::MAX as usize {
            self.write_u8_(0xdd)?;
            self.write_(&(len as u32).to_be_bytes())
        } else {
            Err(Error::custom("array is too long for MessagePack"))
        }
    }

    fn write_map_header_(&mut self, len: usize) -> Result<(), Error<MpError>> {
        if len <= 0x0f {
            self.write_u8_(0x80 | len as u8)
        } else if len <= u16::MAX as usize {
            self.write_u8_(0xde)?;
            self.write_(&(len as u16).to_be_bytes())
        } else if len <= u32::MAX as usize {
            self.write_u8_(0xdf)?;
            self.write_(&(len as u32).to_be_bytes())
        } else {
            Err(Error::custom("map is too long for MessagePack"))
        }
    }
}

impl<'o> Encoder<'o> for MpEncoder<'o> {
    type Error = MpError;

    fn output(&mut self) -> &mut Output<'o> {
        &mut self.output_
    }

    fn encode_bool(&mut self, value: bool) -> Result<(), Error<Self::Error>> {
        self.write_u8_(if value { 0xc3 } else { 0xc2 })
    }

    fn encode_u64(&mut self, value: u64) -> Result<(), Error<Self::Error>> {
        if value <= 0x7f {
            self.write_u8_(value as u8)
        } else if value <= u8::MAX as u64 {
            self.write_u8_(0xcc)?;
            self.write_u8_(value as u8)
        } else if value <= u16::MAX as u64 {
            self.write_u8_(0xcd)?;
            self.write_(&(value as u16).to_be_bytes())
        } else if value <= u32::MAX as u64 {
            self.write_u8_(0xce)?;
            self.write_(&(value as u32).to_be_bytes())
        } else {
            self.write_u8_(0xcf)?;
            self.write_(&value.to_be_bytes())
        }
    }

    fn encode_i64(&mut self, value: i64) -> Result<(), Error<Self::Error>> {
        if value >= 0 {
            return self.encode_u64(value as u64);
        }
        if value >= -32 {
            self.write_u8_(value as i8 as u8)
        } else if value >= i8::MIN as i64 {
            self.write_u8_(0xd0)?;
            self.write_u8_(value as i8 as u8)
        } else if value >= i16::MIN as i64 {
            self.write_u8_(0xd1)?;
            self.write_(&(value as i16).to_be_bytes())
        } else if value >= i32::MIN as i64 {
            self.write_u8_(0xd2)?;
            self.write_(&(value as i32).to_be_bytes())
        } else {
            self.write_u8_(0xd3)?;
            self.write_(&value.to_be_bytes())
        }
    }

    fn encode_f64(&mut self, value: f64) -> Result<(), Error<Self::Error>> {
        self.write_u8_(0xcb)?;
        self.write_(&value.to_be_bytes())
    }

    fn encode_str(&mut self, value: &str) -> Result<(), Error<Self::Error>> {
        self.write_str_header_(value.len())?;
        self.write_(value.as_bytes())
    }

    fn encode_bytes(&mut self, value: &[u8]) -> Result<(), Error<Self::Error>> {
        self.write_bin_header_(value.len())?;
        self.write_(value)
    }

    fn encode_none(&mut self) -> Result<(), Error<Self::Error>> {
        self.write_u8_(0xc0)
    }

    fn encode_seq(
        &mut self,
        len: Option<usize>,
    ) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>> {
        let len = len.ok_or_else(|| Error::custom("MessagePack requires a known sequence length"))?;
        self.write_array_header_(len)?;
        Ok(SeqEncoder::new(self, true))
    }

    fn encode_tuple(&mut self, len: usize) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_array_header_(len)?;
        Ok(SeqEncoder::new(self, true))
    }

    fn encode_map(
        &mut self,
        len: Option<usize>,
    ) -> Result<MapEncoder<'_, 'o, Self>, Error<Self::Error>> {
        let len = len.ok_or_else(|| Error::custom("MessagePack requires a known map length"))?;
        self.write_map_header_(len)?;
        Ok(MapEncoder::new(self, true))
    }

    fn encode_struct(
        &mut self,
        _name: &'static str,
        len: usize,
    ) -> Result<StructEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_map_header_(len)?;
        Ok(StructEncoder::new(self, true))
    }

    fn encode_unit_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<(), Error<Self::Error>> {
        self.write_array_header_(1)?;
        self.encode_str(variant)
    }

    fn encode_newtype_variant<T: Encode + ?Sized>(
        &mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error<Self::Error>> {
        self.write_array_header_(2)?;
        self.encode_str(variant)?;
        value.encode(self)
    }

    fn encode_tuple_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_array_header_(1 + len)?;
        self.encode_str(variant)?;
        Ok(SeqEncoder::new(self, false))
    }

    fn encode_struct_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<StructEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_array_header_(2)?;
        self.encode_str(variant)?;
        self.write_map_header_(len)?;
        Ok(StructEncoder::new(self, true))
    }

    fn write_separator(&mut self) -> Result<(), Error<Self::Error>> {
        Ok(())
    }

    fn write_key_separator(&mut self) -> Result<(), Error<Self::Error>> {
        Ok(())
    }

    fn write_field_name(&mut self, name: &'static str) -> Result<(), Error<Self::Error>> {
        self.encode_str(name)
    }

    fn end_seq(&mut self) -> Result<(), Error<Self::Error>> {
        Ok(())
    }

    fn end_map(&mut self) -> Result<(), Error<Self::Error>> {
        Ok(())
    }
}

//-- ---- 解码 -----------------------------------------------------------------

/// MessagePack 解码器。
#[derive(Debug, Clone, Copy, Default)]
pub struct MpDecoder;

impl<'i> MpDecoder {
    fn read_u8_(&mut self, input: &mut Input<'i>) -> Result<u8, Error<MpError>> {
        input.take_u8().ok_or(Error::Incomplete)
    }

    fn read_u16_(&mut self, input: &mut Input<'i>) -> Result<u16, Error<MpError>> {
        let bytes = input.take(2).ok_or(Error::Incomplete)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32_(&mut self, input: &mut Input<'i>) -> Result<u32, Error<MpError>> {
        let bytes = input.take(4).ok_or(Error::Incomplete)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_u64_(&mut self, input: &mut Input<'i>) -> Result<u64, Error<MpError>> {
        let bytes = input.take(8).ok_or(Error::Incomplete)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_str_header_(&mut self, input: &mut Input<'i>) -> Result<usize, Error<MpError>> {
        let tag = self.read_u8_(input)?;
        match tag {
            0xa0..=0xbf => Ok((tag & 0x1f) as usize),
            0xd9 => Ok(self.read_u8_(input)? as usize),
            0xda => Ok(self.read_u16_(input)? as usize),
            0xdb => Ok(self.read_u32_(input)? as usize),
            _ => Err(Error::custom("expected a MessagePack string")),
        }
    }

    fn read_bin_header_(&mut self, input: &mut Input<'i>) -> Result<usize, Error<MpError>> {
        let tag = self.read_u8_(input)?;
        match tag {
            0xc4 => Ok(self.read_u8_(input)? as usize),
            0xc5 => Ok(self.read_u16_(input)? as usize),
            0xc6 => Ok(self.read_u32_(input)? as usize),
            _ => Err(Error::custom("expected MessagePack binary")),
        }
    }

    fn read_array_header_(&mut self, input: &mut Input<'i>) -> Result<usize, Error<MpError>> {
        let tag = self.read_u8_(input)?;
        match tag {
            0x90..=0x9f => Ok((tag & 0x0f) as usize),
            0xdc => Ok(self.read_u16_(input)? as usize),
            0xdd => Ok(self.read_u32_(input)? as usize),
            _ => Err(Error::custom("expected a MessagePack array")),
        }
    }

    fn read_map_header_(&mut self, input: &mut Input<'i>) -> Result<usize, Error<MpError>> {
        let tag = self.read_u8_(input)?;
        match tag {
            0x80..=0x8f => Ok((tag & 0x0f) as usize),
            0xde => Ok(self.read_u16_(input)? as usize),
            0xdf => Ok(self.read_u32_(input)? as usize),
            _ => Err(Error::custom("expected a MessagePack map")),
        }
    }

    fn skip_(&mut self, input: &mut Input<'i>, count: usize) -> Result<(), Error<MpError>> {
        if input.advance(count) {
            Ok(())
        } else {
            Err(Error::Incomplete)
        }
    }
}

impl<'i> Decoder<'i> for MpDecoder {
    type Error = MpError;

    fn decode_bool(&mut self, input: &mut Input<'i>) -> Result<bool, Error<Self::Error>> {
        match self.read_u8_(input)? {
            0xc2 => Ok(false),
            0xc3 => Ok(true),
            _ => Err(Error::custom("expected a MessagePack bool")),
        }
    }

    fn decode_u64(&mut self, input: &mut Input<'i>) -> Result<u64, Error<Self::Error>> {
        let tag = self.read_u8_(input)?;
        match tag {
            0x00..=0x7f => Ok(u64::from(tag)),
            0xcc => Ok(u64::from(self.read_u8_(input)?)),
            0xcd => Ok(u64::from(self.read_u16_(input)?)),
            0xce => Ok(u64::from(self.read_u32_(input)?)),
            0xcf => self.read_u64_(input),
            _ => Err(Error::custom("expected an unsigned MessagePack integer")),
        }
    }

    fn decode_i64(&mut self, input: &mut Input<'i>) -> Result<i64, Error<Self::Error>> {
        let tag = self.read_u8_(input)?;
        match tag {
            0x00..=0x7f => Ok(i64::from(tag)),
            0xe0..=0xff => Ok(i64::from(tag as i8)),
            0xcc => Ok(i64::from(self.read_u8_(input)?)),
            0xcd => Ok(i64::from(self.read_u16_(input)?)),
            0xce => Ok(i64::from(self.read_u32_(input)?)),
            0xcf => {
                let value = self.read_u64_(input)?;
                value
                    .try_into()
                    .map_err(|_| Error::custom("u64 does not fit in i64"))
            }
            0xd0 => Ok(i64::from(self.read_u8_(input)? as i8)),
            0xd1 => Ok(i64::from(self.read_u16_(input)? as i16)),
            0xd2 => Ok(i64::from(self.read_u32_(input)? as i32)),
            0xd3 => self.read_u64_(input).map(|value| value as i64),
            _ => Err(Error::custom("expected a MessagePack integer")),
        }
    }

    fn decode_f64(&mut self, input: &mut Input<'i>) -> Result<f64, Error<Self::Error>> {
        match self.read_u8_(input)? {
            0xca => Ok(f64::from(f32::from_bits(self.read_u32_(input)?))),
            0xcb => Ok(f64::from_bits(self.read_u64_(input)?)),
            _ => Err(Error::custom("expected a MessagePack float")),
        }
    }

    fn decode_str(&mut self, input: &mut Input<'i>) -> Result<&'i str, Error<Self::Error>> {
        let len = self.read_str_header_(input)?;
        let bytes = input.take(len).ok_or(Error::Incomplete)?;
        str::from_utf8(bytes).map_err(|error| Error::custom(format_args!("invalid UTF-8: {error}")))
    }

    fn decode_bytes(&mut self, input: &mut Input<'i>) -> Result<&'i [u8], Error<Self::Error>> {
        let len = self.read_bin_header_(input)?;
        input.take(len).ok_or(Error::Incomplete)
    }

    fn decode_none(&mut self, input: &mut Input<'i>) -> Result<bool, Error<Self::Error>> {
        if input.peek() == Some(0xc0) {
            input.advance(1);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn decode_seq<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
    ) -> Result<SeqDecoder<'d, 'i, Self>, Error<Self::Error>> {
        let len = self.read_array_header_(input)?;
        Ok(SeqDecoder::new(self, input, Some(len)))
    }

    fn decode_map<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
    ) -> Result<MapDecoder<'d, 'i, Self>, Error<Self::Error>> {
        let len = self.read_map_header_(input)?;
        Ok(MapDecoder::new(self, input, Some(len)))
    }

    fn decode_struct<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
        _name: &'static str,
    ) -> Result<StructDecoder<'d, 'i, Self>, Error<Self::Error>> {
        let len = self.read_map_header_(input)?;
        Ok(StructDecoder::new(self, input, Some(len)))
    }

    fn decode_enum<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
        _name: &'static str,
    ) -> Result<EnumDecoder<'d, 'i, Self>, Error<Self::Error>> {
        let len = self.read_array_header_(input)?;
        let sequence = SeqDecoder::new(self, input, Some(len));
        Ok(EnumDecoder::new(sequence))
    }

    fn decode_field_name(&mut self, input: &mut Input<'i>) -> Result<&'i str, Error<Self::Error>> {
        self.decode_str(input)
    }

    fn skip_value(&mut self, input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        let tag = self.read_u8_(input)?;
        match tag {
            0x00..=0x7f | 0xe0..=0xff | 0xc0 | 0xc2 | 0xc3 => Ok(()),
            0xcc | 0xd0 => self.skip_(input, 1),
            0xcd | 0xd1 => self.skip_(input, 2),
            0xce | 0xd2 | 0xca => self.skip_(input, 4),
            0xcf | 0xd3 | 0xcb => self.skip_(input, 8),
            0xa0..=0xbf => self.skip_(input, (tag & 0x1f) as usize),
            0xd9 => {
                let len = self.read_u8_(input)? as usize;
                self.skip_(input, len)
            }
            0xda => {
                let len = self.read_u16_(input)? as usize;
                self.skip_(input, len)
            }
            0xdb => {
                let len = self.read_u32_(input)? as usize;
                self.skip_(input, len)
            }
            0xc4 => {
                let len = self.read_u8_(input)? as usize;
                self.skip_(input, len)
            }
            0xc5 => {
                let len = self.read_u16_(input)? as usize;
                self.skip_(input, len)
            }
            0xc6 => {
                let len = self.read_u32_(input)? as usize;
                self.skip_(input, len)
            }
            0x90..=0x9f => {
                let len = (tag & 0x0f) as usize;
                for _ in 0..len {
                    self.skip_value(input)?;
                }
                Ok(())
            }
            0xdc => {
                let len = self.read_u16_(input)? as usize;
                for _ in 0..len {
                    self.skip_value(input)?;
                }
                Ok(())
            }
            0xdd => {
                let len = self.read_u32_(input)? as usize;
                for _ in 0..len {
                    self.skip_value(input)?;
                }
                Ok(())
            }
            0x80..=0x8f => {
                let len = (tag & 0x0f) as usize;
                for _ in 0..len {
                    self.skip_value(input)?;
                    self.skip_value(input)?;
                }
                Ok(())
            }
            0xde => {
                let len = self.read_u16_(input)? as usize;
                for _ in 0..len {
                    self.skip_value(input)?;
                    self.skip_value(input)?;
                }
                Ok(())
            }
            0xdf => {
                let len = self.read_u32_(input)? as usize;
                for _ in 0..len {
                    self.skip_value(input)?;
                    self.skip_value(input)?;
                }
                Ok(())
            }
            _ => Err(Error::custom("unsupported MessagePack tag")),
        }
    }

    fn is_human_readable(&self) -> bool {
        false
    }
}

/// 编码辅助：把一个值编码到可复用缓冲区。
///
/// 输出不足时扩容后从头重试；由于编码是纯函数，重试不会产生重复字节。
pub fn encode_into<T: Encode + ?Sized>(
    value: &T,
    buffer: &mut Vec<u8>,
) -> Result<(), Error<MpError>> {
    if buffer.is_empty() {
        buffer.resize(256, 0);
    }
    loop {
        let capacity = buffer.len();
        let result = {
            let mut encoder = MpEncoder::new(Output::new(&mut buffer[..]));
            let result = value.encode(&mut encoder);
            result.map(|()| encoder.position())
        };
        match result {
            Ok(written) => {
                buffer.truncate(written);
                return Ok(());
            }
            Err(Error::OutputFull) => {
                buffer.resize(capacity.saturating_mul(2).max(1), 0);
            }
            Err(error) => return Err(error),
        }
    }
}

/// 把一个值编码成字节。
///
/// # Errors
///
/// 格式拒绝该值时返回错误。
pub fn to_vec<T: Encode + ?Sized>(value: &T) -> Result<Vec<u8>, Error<MpError>> {
    let mut buffer = Vec::new();
    encode_into(value, &mut buffer)?;
    Ok(buffer)
}
