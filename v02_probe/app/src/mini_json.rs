//! 一个最小 JSON 子集，用来验证「长度未知」的 sans-io 状态机。
//!
//! 支持：null、bool、整数、f64、无转义 str、array、object、结构体（object）、
//! unit/newtype/tuple 枚举变体（标签数组）。
//!
//! 不支持：字符串转义、bin、struct 枚举变体、非有限浮点数。

use core::{fmt, str};
use std::vec::Vec;

use v02_core::{
    buf::{Input, Output},
    de::{Decoder, EnumDecoder, IgnoredAny, MapDecoder, SeqDecoder, StructDecoder},
    error::{Error, FormatError},
    ser::{Encode, Encoder, MapEncoder, SeqEncoder, StructEncoder},
};

/// JSON 格式错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonError {
    message_: std::string::String,
}

impl JsonError {
    /// 用一段文本构造错误。
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message_: message.to_string(),
        }
    }
}

impl fmt::Display for JsonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message_)
    }
}

impl core::error::Error for JsonError {}

impl FormatError for JsonError {
    fn custom(message: impl fmt::Display) -> Self {
        Self::new(message)
    }
}

struct NumberBuffer {
    bytes_: [u8; 64],
    len_: usize,
}

impl NumberBuffer {
    fn new_() -> Self {
        Self {
            bytes_: [0u8; 64],
            len_: 0,
        }
    }

    fn as_slice_(&self) -> &[u8] {
        &self.bytes_[..self.len_]
    }
}

impl fmt::Write for NumberBuffer {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let end = self.len_ + value.len();
        if end > self.bytes_.len() {
            return Err(fmt::Error);
        }
        self.bytes_[self.len_..end].copy_from_slice(value.as_bytes());
        self.len_ = end;
        Ok(())
    }
}

//-- ---- 编码 -----------------------------------------------------------------

/// JSON 编码器。
pub struct JsonEncoder<'o> {
    output_: Output<'o>,
}

impl<'o> JsonEncoder<'o> {
    /// 从输出窗口构造编码器。
    pub fn new(output: Output<'o>) -> Self {
        Self { output_: output }
    }

    /// 已写入的字节数。
    pub fn position(&self) -> usize {
        self.output_.position()
    }

    fn write_(&mut self, bytes: &[u8]) -> Result<(), Error<JsonError>> {
        self.output_
            .write(bytes)
            .map_err(|_| Error::OutputFull)
    }

    fn write_u8_(&mut self, byte: u8) -> Result<(), Error<JsonError>> {
        self.output_.write_u8(byte).map_err(|_| Error::OutputFull)
    }

    fn write_number_(&mut self, value: impl fmt::Display) -> Result<(), Error<JsonError>> {
        let mut buffer = NumberBuffer::new_();
        fmt::write(&mut buffer, format_args!("{value}"))
            .map_err(|_| Error::custom("failed to format JSON number"))?;
        self.write_(buffer.as_slice_())
    }

    fn write_str_(&mut self, value: &str) -> Result<(), Error<JsonError>> {
        self.write_u8_(b'"')?;
        for character in value.chars() {
            match character {
                '"' => self.write_(b"\\\"")?,
                '\\' => self.write_(b"\\\\")?,
                '\n' => self.write_(b"\\n")?,
                '\r' => self.write_(b"\\r")?,
                '\t' => self.write_(b"\\t")?,
                character if (character as u32) < 0x20 => {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    let code = character as u32;
                    let bytes = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX[((code >> 4) & 0x0f) as usize],
                        HEX[(code & 0x0f) as usize],
                    ];
                    self.write_(&bytes)?;
                }
                character => {
                    let mut buffer = [0u8; 4];
                    let text = character.encode_utf8(&mut buffer);
                    self.write_(text.as_bytes())?;
                }
            }
        }
        self.write_u8_(b'"')
    }
}

impl<'o> Encoder<'o> for JsonEncoder<'o> {
    type Error = JsonError;

    fn output(&mut self) -> &mut Output<'o> {
        &mut self.output_
    }

    fn encode_bool(&mut self, value: bool) -> Result<(), Error<Self::Error>> {
        self.write_(if value { b"true" } else { b"false" })
    }

    fn encode_u64(&mut self, value: u64) -> Result<(), Error<Self::Error>> {
        self.write_number_(value)
    }

    fn encode_i64(&mut self, value: i64) -> Result<(), Error<Self::Error>> {
        self.write_number_(value)
    }

    fn encode_f64(&mut self, value: f64) -> Result<(), Error<Self::Error>> {
        if !value.is_finite() {
            return Err(Error::custom("JSON cannot represent NaN or infinity"));
        }
        self.write_number_(value)
    }

    fn encode_str(&mut self, value: &str) -> Result<(), Error<Self::Error>> {
        self.write_str_(value)
    }

    fn encode_bytes(&mut self, _value: &[u8]) -> Result<(), Error<Self::Error>> {
        Err(Error::custom("JSON does not support raw bytes"))
    }

    fn encode_none(&mut self) -> Result<(), Error<Self::Error>> {
        self.write_(b"null")
    }

    fn encode_seq(
        &mut self,
        _len: Option<usize>,
    ) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_u8_(b'[')?;
        Ok(SeqEncoder::new(self, true))
    }

    fn encode_tuple(&mut self, _len: usize) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_u8_(b'[')?;
        Ok(SeqEncoder::new(self, true))
    }

    fn encode_map(
        &mut self,
        _len: Option<usize>,
    ) -> Result<MapEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_u8_(b'{')?;
        Ok(MapEncoder::new(self, true))
    }

    fn encode_struct(
        &mut self,
        _name: &'static str,
        _len: usize,
    ) -> Result<StructEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_u8_(b'{')?;
        Ok(StructEncoder::new(self, true))
    }

    fn encode_unit_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<(), Error<Self::Error>> {
        self.write_u8_(b'[')?;
        self.encode_str(variant)?;
        self.write_u8_(b']')
    }

    fn encode_newtype_variant<T: Encode + ?Sized>(
        &mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error<Self::Error>> {
        self.write_u8_(b'[')?;
        self.encode_str(variant)?;
        self.write_u8_(b',')?;
        value.encode(self)?;
        self.write_u8_(b']')
    }

    fn encode_tuple_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.write_u8_(b'[')?;
        self.encode_str(variant)?;
        Ok(SeqEncoder::new(self, false))
    }

    fn encode_struct_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<StructEncoder<'_, 'o, Self>, Error<Self::Error>> {
        Err(Error::custom("JSON struct variants are not supported by this probe"))
    }

    fn write_separator(&mut self) -> Result<(), Error<Self::Error>> {
        self.write_u8_(b',')
    }

    fn write_key_separator(&mut self) -> Result<(), Error<Self::Error>> {
        self.write_u8_(b':')
    }

    fn write_field_name(&mut self, name: &'static str) -> Result<(), Error<Self::Error>> {
        self.encode_str(name)?;
        self.write_u8_(b':')
    }

    fn end_seq(&mut self) -> Result<(), Error<Self::Error>> {
        self.write_u8_(b']')
    }

    fn end_map(&mut self) -> Result<(), Error<Self::Error>> {
        self.write_u8_(b'}')
    }
}

//-- ---- 解码 -----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Array,
    Object,
}

#[derive(Debug)]
struct Frame {
    kind_: FrameKind,
    first_: bool,
}

/// JSON 解码器。
///
/// 栈保存「当前容器是否还是第一个元素」；这是 JSON 逗号状态机的一部分，
/// 与 I/O 完全解耦。
#[derive(Debug, Default)]
pub struct JsonDecoder {
    stack_: Vec<Frame>,
}

impl JsonDecoder {
    /// 创建解码器。
    pub fn new() -> Self {
        Self { stack_: Vec::new() }
    }

    fn skip_whitespace_(&self, input: &mut Input<'_>) {
        while let Some(byte) = input.peek() {
            if matches!(byte, b' ' | b'\n' | b'\r' | b'\t') {
                input.advance(1);
            } else {
                break;
            }
        }
    }

    fn expect_byte_(
        &self,
        input: &mut Input<'_>,
        expected: u8,
    ) -> Result<(), Error<JsonError>> {
        self.skip_whitespace_(input);
        match input.take_u8() {
            Some(byte) if byte == expected => Ok(()),
            Some(_) => Err(Error::custom("unexpected JSON byte")),
            None => Err(Error::Incomplete),
        }
    }

    fn top_frame_(&self) -> Result<&Frame, Error<JsonError>> {
        self.stack_
            .last()
            .ok_or_else(|| Error::custom("JSON decoder has no active container"))
    }

    fn top_frame_mut_(&mut self) -> Result<&mut Frame, Error<JsonError>> {
        self.stack_
            .last_mut()
            .ok_or_else(|| Error::custom("JSON decoder has no active container"))
    }

    fn container_has_next_(
        &mut self,
        input: &mut Input<'_>,
        kind: FrameKind,
        close: u8,
    ) -> Result<bool, Error<JsonError>> {
        self.skip_whitespace_(input);
        if self.top_frame_()?.kind_ != kind {
            return Err(Error::custom("JSON container kind mismatch"));
        }
        if self.top_frame_()?.first_ {
            if input.peek() == Some(close) {
                return Ok(false);
            }
            self.top_frame_mut_()?.first_ = false;
            return Ok(true);
        }
        match input.peek() {
            Some(b',') => {
                input.advance(1);
                self.skip_whitespace_(input);
                Ok(true)
            }
            Some(byte) if byte == close => Ok(false),
            Some(_) => Err(Error::custom("expected `,` or closing bracket")),
            None => Err(Error::Incomplete),
        }
    }

    fn push_frame_(&mut self, kind: FrameKind) {
        self.stack_.push(Frame {
            kind_: kind,
            first_: true,
        });
    }

    fn pop_frame_(&mut self, kind: FrameKind) -> Result<(), Error<JsonError>> {
        match self.stack_.pop() {
            Some(frame) if frame.kind_ == kind => Ok(()),
            _ => Err(Error::custom("JSON container stack underflow")),
        }
    }

    fn scan_number_<'i>(&self, input: &mut Input<'i>) -> Result<&'i str, Error<JsonError>> {
        self.skip_whitespace_(input);
        let start = input.position();
        while let Some(byte) = input.peek() {
            if byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E') {
                input.advance(1);
            } else {
                break;
            }
        }
        if input.position() == start {
            return Err(Error::custom("expected a JSON number"));
        }
        let bytes = input
            .slice(start, input.position())
            .ok_or(Error::Incomplete)?;
        str::from_utf8(bytes).map_err(|error| Error::custom(format_args!("invalid number: {error}")))
    }
}

impl<'i> Decoder<'i> for JsonDecoder {
    type Error = JsonError;

    fn decode_bool(&mut self, input: &mut Input<'i>) -> Result<bool, Error<Self::Error>> {
        self.skip_whitespace_(input);
        if input.starts_with(b"true") {
            input.advance(4);
            Ok(true)
        } else if input.starts_with(b"false") {
            input.advance(5);
            Ok(false)
        } else {
            Err(Error::custom("expected a JSON bool"))
        }
    }

    fn decode_u64(&mut self, input: &mut Input<'i>) -> Result<u64, Error<Self::Error>> {
        let text = self.scan_number_(input)?;
        text.parse::<u64>()
            .map_err(|_| Error::custom("expected an unsigned JSON integer"))
    }

    fn decode_i64(&mut self, input: &mut Input<'i>) -> Result<i64, Error<Self::Error>> {
        let text = self.scan_number_(input)?;
        text.parse::<i64>()
            .map_err(|_| Error::custom("expected a JSON integer"))
    }

    fn decode_f64(&mut self, input: &mut Input<'i>) -> Result<f64, Error<Self::Error>> {
        let text = self.scan_number_(input)?;
        text.parse::<f64>()
            .map_err(|_| Error::custom("expected a JSON number"))
    }

    fn decode_str(&mut self, input: &mut Input<'i>) -> Result<&'i str, Error<Self::Error>> {
        self.skip_whitespace_(input);
        if input.take_u8() != Some(b'"') {
            return Err(Error::custom("expected a JSON string"));
        }
        let start = input.position();
        loop {
            match input.take_u8() {
                Some(b'"') => {
                    let end = input.position() - 1;
                    let bytes = input.slice(start, end).ok_or(Error::Incomplete)?;
                    return str::from_utf8(bytes)
                        .map_err(|error| Error::custom(format_args!("invalid UTF-8: {error}")));
                }
                Some(b'\\') => {
                    return Err(Error::custom(
                        "JSON escapes are not supported by this probe",
                    ))
                }
                Some(_) => {}
                None => return Err(Error::Incomplete),
            }
        }
    }

    fn decode_bytes(&mut self, _input: &mut Input<'i>) -> Result<&'i [u8], Error<Self::Error>> {
        Err(Error::custom("JSON does not support raw bytes"))
    }

    fn decode_none(&mut self, input: &mut Input<'i>) -> Result<bool, Error<Self::Error>> {
        self.skip_whitespace_(input);
        if input.starts_with(b"null") {
            input.advance(4);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn decode_seq<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
    ) -> Result<SeqDecoder<'d, 'i, Self>, Error<Self::Error>> {
        self.expect_byte_(input, b'[')?;
        self.push_frame_(FrameKind::Array);
        Ok(SeqDecoder::new(self, input, None))
    }

    fn decode_map<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
    ) -> Result<MapDecoder<'d, 'i, Self>, Error<Self::Error>> {
        self.expect_byte_(input, b'{')?;
        self.push_frame_(FrameKind::Object);
        Ok(MapDecoder::new(self, input, None))
    }

    fn decode_struct<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
        _name: &'static str,
    ) -> Result<StructDecoder<'d, 'i, Self>, Error<Self::Error>> {
        self.expect_byte_(input, b'{')?;
        self.push_frame_(FrameKind::Object);
        Ok(StructDecoder::new(self, input, None))
    }

    fn decode_enum<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
        _name: &'static str,
    ) -> Result<EnumDecoder<'d, 'i, Self>, Error<Self::Error>> {
        self.expect_byte_(input, b'[')?;
        self.push_frame_(FrameKind::Array);
        let sequence = SeqDecoder::new(self, input, None);
        Ok(EnumDecoder::new(sequence))
    }

    fn decode_key_separator(&mut self, input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        self.skip_whitespace_(input);
        if input.take_u8() != Some(b':') {
            return Err(Error::custom("expected `:` after JSON object key"));
        }
        Ok(())
    }

    fn decode_field_name(&mut self, input: &mut Input<'i>) -> Result<&'i str, Error<Self::Error>> {
        let name = self.decode_str(input)?;
        self.skip_whitespace_(input);
        if input.take_u8() != Some(b':') {
            return Err(Error::custom("expected `:` after JSON object key"));
        }
        Ok(name)
    }

    fn seq_has_next(&mut self, input: &mut Input<'i>) -> Result<bool, Error<Self::Error>> {
        self.container_has_next_(input, FrameKind::Array, b']')
    }

    fn map_has_next(&mut self, input: &mut Input<'i>) -> Result<bool, Error<Self::Error>> {
        self.container_has_next_(input, FrameKind::Object, b'}')
    }

    fn end_seq(&mut self, input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        self.skip_whitespace_(input);
        if input.take_u8() != Some(b']') {
            return Err(Error::custom("expected `]`"));
        }
        self.pop_frame_(FrameKind::Array)
    }

    fn end_map(&mut self, input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        self.skip_whitespace_(input);
        if input.take_u8() != Some(b'}') {
            return Err(Error::custom("expected `}`"));
        }
        self.pop_frame_(FrameKind::Object)
    }

    fn skip_value(&mut self, input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        self.skip_whitespace_(input);
        match input.peek() {
            Some(b'"') => {
                self.decode_str(input)?;
                Ok(())
            }
            Some(b'n') => {
                if self.decode_none(input)? {
                    Ok(())
                } else {
                    Err(Error::custom("expected null"))
                }
            }
            Some(b't') | Some(b'f') => {
                self.decode_bool(input)?;
                Ok(())
            }
            Some(b'-') | Some(b'0'..=b'9') => {
                self.decode_f64(input)?;
                Ok(())
            }
            Some(b'[') => {
                let mut sequence = self.decode_seq(input)?;
                while sequence.next_element::<IgnoredAny, ()>(&())?.is_some() {}
                sequence.finish()
            }
            Some(b'{') => {
                let mut map = self.decode_map(input)?;
                while map.next_key::<IgnoredAny, ()>(&())?.is_some() {
                    map.skip_value()?;
                }
                map.finish()
            }
            Some(byte) => Err(Error::custom(format_args!("unsupported JSON value at byte {:?}", byte as char))),
            None => Err(Error::Incomplete),
        }
    }

    fn is_human_readable(&self) -> bool {
        true
    }
}

/// 编码辅助：把一个值编码到可复用缓冲区。
pub fn encode_into<T: Encode + ?Sized>(
    value: &T,
    buffer: &mut Vec<u8>,
) -> Result<(), Error<JsonError>> {
    if buffer.is_empty() {
        buffer.resize(256, 0);
    }
    loop {
        let capacity = buffer.len();
        let result = {
            let mut encoder = JsonEncoder::new(Output::new(&mut buffer[..]));
            value.encode(&mut encoder).map(|()| encoder.position())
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

/// 把一个值编码成 JSON 字节。
pub fn to_vec<T: Encode + ?Sized>(value: &T) -> Result<Vec<u8>, Error<JsonError>> {
    let mut buffer = Vec::new();
    encode_into(value, &mut buffer)?;
    Ok(buffer)
}
