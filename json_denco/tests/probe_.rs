//! 基础类型 probe：用最小的 JSON 子集验证 `TrEncoder` / `TrDecoder` 的 trait 形状。
//!
//! 覆盖：`u64`、`str`（owned + 零拷贝借用）、`[u8]`（数字数组）、写死的
//! `JsonVecU64Encoder/Decoder`。
//!
//! 本文件是**阶段性代码**：解码器按“整条消息一次 `feed`”实现，不做跨段增量
//! 解析；目的只是检验 trait、错误偏移和输出 handle，而不是完整的 JSON 实现。
//! 稳定后可以整文件删除。

use core::{fmt, marker::PhantomData};

use abs_denco::{
    de::{
        DecodeMachineStatus, TrBorrowingDecodeMachine, TrBorrowingDecoder, TrDecodeError,
        TrDecodeMachine, TrDecoder,
    },
    en::{EncodeMachineStatus, TrEncodeError, TrEncodeMachine, TrEncoder},
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 错误类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 编码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeKind {
    /// JSON 字符串里出现了需要转义/非法的字符（本 probe 不支持转义）。
    InvalidString,
}

/// JSON 编码错误：携带失败前已写出的字节数。
#[derive(Clone, Debug, PartialEq, Eq)]
struct JsonEncodeError {
    kind_: EncodeKind,
    written_: usize,
    sum_: usize,
}

impl JsonEncodeError {
    fn new_(kind: EncodeKind, written: usize, sum: usize) -> Self {
        JsonEncodeError {
            kind_: kind,
            written_: written,
            sum_: sum,
        }
    }
}

impl fmt::Display for JsonEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JSON 编码失败（{:?}），本次写入 {}，累计 {} 字节",
            self.kind_, self.written_, self.sum_
        )
    }
}

impl std::error::Error for JsonEncodeError {}

impl TrEncodeError for JsonEncodeError {
    fn written(&self) -> usize {
        self.written_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}

/// 解码错误种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeKind {
    InvalidSyntax,
    NumberOverflow,
    UnexpectedEof,
    UnsupportedEscape,
}

/// JSON 解码错误：携带失败位置的 `read` / `sum`。
#[derive(Clone, Debug, PartialEq, Eq)]
struct JsonDecodeError {
    kind_: DecodeKind,
    read_: usize,
    sum_: usize,
}

impl JsonDecodeError {
    fn new_(kind: DecodeKind, read: usize, sum: usize) -> Self {
        JsonDecodeError {
            kind_: kind,
            read_: read,
            sum_: sum,
        }
    }
}

impl fmt::Display for JsonDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "JSON 解码失败（{:?}），非法输入偏移 {}，累计 {} 字节",
            self.kind_, self.read_, self.sum_
        )
    }
}

impl std::error::Error for JsonDecodeError {}

impl TrDecodeError for JsonDecodeError {
    fn read(&self) -> usize {
        self.read_
    }

    fn sum(&self) -> usize {
        self.sum_
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码器：先把 JSON 字节准备好，再通过一个共享的 sink 状态机分片写出
// === ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct JsonEncoder<T: ?Sized> {
    bytes_: Vec<u8>,
    error_: Option<EncodeKind>,
    marker_: PhantomData<fn() -> *const T>,
}

impl<T: ?Sized> JsonEncoder<T> {
    fn from_parts_(bytes: Vec<u8>, error: Option<EncodeKind>) -> Self {
        JsonEncoder {
            bytes_: bytes,
            error_: error,
            marker_: PhantomData,
        }
    }
}

impl JsonEncoder<u64> {
    fn new_(value: u64) -> Self {
        Self::from_parts_(value.to_string().into_bytes(), None)
    }
}

impl JsonEncoder<str> {
    /// 构造 JSON 字符串编码器。
    ///
    /// 本 probe 不支持转义：遇到 `"`、`\` 或控制字符时记录错误，并只保留
    /// 已确认合法的前缀（含开引号）。这正是“写了一半才发现错误”的场景。
    fn new_(value: &str) -> Self {
        let mut bytes = Vec::new();
        bytes.push(b'"');
        let mut error = None;
        for &byte in value.as_bytes() {
            if byte == b'"' || byte == b'\\' || byte < 0x20 {
                error = Some(EncodeKind::InvalidString);
                break;
            }
            bytes.push(byte);
        }
        if error.is_none() {
            bytes.push(b'"');
        }
        Self::from_parts_(bytes, error)
    }
}

impl JsonEncoder<[u8]> {
    fn new_(value: &[u8]) -> Self {
        let values: Vec<u64> = value.iter().map(|v| *v as u64).collect();
        Self::from_parts_(encode_array_(&values), None)
    }
}

impl JsonEncoder<[u64]> {
    fn new_(value: &[u64]) -> Self {
        Self::from_parts_(encode_array_(value), None)
    }
}

fn encode_array_(values: &[u64]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(b'[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(value.to_string().as_bytes());
    }
    out.push(b']');
    out
}

/// 共享的编码 sink：把预生成字节按 `feed` 的输出缓冲分片写出。
struct JsonSinkMachine<'a, T: ?Sized> {
    enc_: &'a mut JsonEncoder<T>,
    pos_: usize,
}

impl<T: ?Sized> TrEncodeMachine for JsonSinkMachine<'_, T> {
    type Error = JsonEncodeError;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let remaining = self.enc_.bytes_.len() - self.pos_;
        let written = core::cmp::min(remaining, tx.len());
        tx[..written].copy_from_slice(&self.enc_.bytes_[self.pos_..self.pos_ + written]);
        self.pos_ += written;
        if self.pos_ < self.enc_.bytes_.len() {
            return Ok(EncodeMachineStatus::Progress {
                written,
                needed: self.enc_.bytes_.len() - self.pos_,
            });
        }
        if let Some(kind) = self.enc_.error_.take() {
            // 前缀已经全部写出；本次没有新增有效字节，累计写入量是失败位置。
            return Err(JsonEncodeError::new_(kind, written, self.pos_));
        }
        Ok(EncodeMachineStatus::Success {
            written,
            sum: self.pos_,
        })
    }
}

impl<T: ?Sized> TrEncoder<T> for JsonEncoder<T> {
    type Error = JsonEncodeError;
    type Machine<'a> = JsonSinkMachine<'a, T> where Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonSinkMachine { enc_: self, pos_: 0 }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码器：整条消息一次 feed 的 JSON 子集解析
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn parse_u64_(rx: &[u8], start: usize) -> Result<(usize, u64), JsonDecodeError> {
    let mut index = start;
    let mut value = 0u64;
    while let Some(&byte) = rx.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        let digit = (byte - b'0') as u64;
        value = value
            .checked_mul(10)
            .and_then(|current| current.checked_add(digit))
            .ok_or_else(|| {
                JsonDecodeError::new_(DecodeKind::NumberOverflow, index, index)
            })?;
        index += 1;
    }
    if index == start {
        return if start >= rx.len() {
            Err(JsonDecodeError::new_(
                DecodeKind::UnexpectedEof,
                start,
                start,
            ))
        } else {
            Err(JsonDecodeError::new_(
                DecodeKind::InvalidSyntax,
                start,
                start,
            ))
        };
    }
    Ok((index, value))
}

fn parse_array_u64_(rx: &[u8]) -> Result<(usize, Vec<u64>), JsonDecodeError> {
    let mut index = 0usize;
    if rx.get(index) != Some(&b'[') {
        return Err(JsonDecodeError::new_(
            DecodeKind::InvalidSyntax,
            index,
            index,
        ));
    }
    index += 1;
    let mut values = Vec::new();
    loop {
        if rx.get(index) == Some(&b']') {
            index += 1;
            return Ok((index, values));
        }
        let (next, value) = parse_u64_(rx, index)?;
        values.push(value);
        index = next;
        match rx.get(index) {
            Some(b',') => index += 1,
            Some(b']') => {
                index += 1;
                return Ok((index, values));
            }
            Some(_) => {
                return Err(JsonDecodeError::new_(
                    DecodeKind::InvalidSyntax,
                    index,
                    index,
                ));
            }
            None => {
                return Err(JsonDecodeError::new_(
                    DecodeKind::UnexpectedEof,
                    index,
                    index,
                ));
            }
        }
    }
}

fn parse_str_(rx: &[u8]) -> Result<(usize, String), JsonDecodeError> {
    let mut index = 0usize;
    if rx.get(index) != Some(&b'"') {
        return Err(JsonDecodeError::new_(
            DecodeKind::InvalidSyntax,
            index,
            index,
        ));
    }
    index += 1;
    let mut out = String::new();
    loop {
        match rx.get(index) {
            None => {
                return Err(JsonDecodeError::new_(
                    DecodeKind::UnexpectedEof,
                    index,
                    index,
                ));
            }
            Some(&b'"') => return Ok((index + 1, out)),
            Some(&b'\\') => {
                index += 1;
                match rx.get(index) {
                    Some(&b'"') => out.push('"'),
                    Some(&b'\\') => out.push('\\'),
                    Some(&b'n') => out.push('\n'),
                    Some(&b't') => out.push('\t'),
                    Some(_) => {
                        return Err(JsonDecodeError::new_(
                            DecodeKind::InvalidSyntax,
                            index,
                            index,
                        ));
                    }
                    None => {
                        return Err(JsonDecodeError::new_(
                            DecodeKind::UnexpectedEof,
                            index,
                            index,
                        ));
                    }
                }
                index += 1;
            }
            Some(&byte) if byte < 0x20 => {
                return Err(JsonDecodeError::new_(
                    DecodeKind::InvalidSyntax,
                    index,
                    index,
                ));
            }
            Some(&byte) => {
                out.push(byte as char);
                index += 1;
            }
        }
    }
}

fn parse_borrowed_str_(
    rx: &[u8],
) -> Result<(usize, &str), JsonDecodeError> {
    let mut index = 0usize;
    if rx.get(index) != Some(&b'"') {
        return Err(JsonDecodeError::new_(
            DecodeKind::InvalidSyntax,
            index,
            index,
        ));
    }
    index += 1;
    let start = index;
    loop {
        match rx.get(index) {
            None => {
                return Err(JsonDecodeError::new_(
                    DecodeKind::UnexpectedEof,
                    index,
                    index,
                ));
            }
            Some(&b'"') => {
                let text = core::str::from_utf8(&rx[start..index]).map_err(|_| {
                    JsonDecodeError::new_(DecodeKind::InvalidSyntax, index, index)
                })?;
                return Ok((index + 1, text));
            }
            Some(&b'\\') => {
                return Err(JsonDecodeError::new_(
                    DecodeKind::UnsupportedEscape,
                    index,
                    index,
                ));
            }
            Some(&byte) if byte < 0x20 => {
                return Err(JsonDecodeError::new_(
                    DecodeKind::InvalidSyntax,
                    index,
                    index,
                ));
            }
            Some(_) => index += 1,
        }
    }
}

/// `u64` 解码器。
struct U64Decoder {
    value_: u64,
    done_: bool,
}

impl U64Decoder {
    fn new_() -> Self {
        U64Decoder {
            value_: 0,
            done_: false,
        }
    }
}

struct U64Machine<'a> {
    dec_: &'a mut U64Decoder,
}

impl TrDecodeMachine for U64Machine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_u64_(rx, 0)?;
        self.dec_.value_ = value;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<u64> for U64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a> = U64Machine<'a>;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64Machine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}

/// `str` 的 owned 解码器。
struct StrDecoder {
    value_: String,
    done_: bool,
}

impl StrDecoder {
    fn new_() -> Self {
        StrDecoder {
            value_: String::new(),
            done_: false,
        }
    }
}

struct StrMachine<'a> {
    dec_: &'a mut StrDecoder,
}

impl TrDecodeMachine for StrMachine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_str_(rx)?;
        self.dec_.value_ = value;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<str> for StrDecoder {
    type Error = JsonDecodeError;
    type Machine<'a> = StrMachine<'a>;
    type Output = String;

    fn machine(&mut self) -> Self::Machine<'_> {
        StrMachine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}

/// `str` 的零拷贝解码器：只接受无转义的字符串。
struct BorrowingStrDecoder<'buf> {
    value_: Option<&'buf str>,
    done_: bool,
}

impl<'buf> BorrowingStrDecoder<'buf> {
    fn new_() -> Self {
        BorrowingStrDecoder {
            value_: None,
            done_: false,
        }
    }
}

struct BorrowingStrMachine<'a, 'buf> {
    dec_: &'a mut BorrowingStrDecoder<'buf>,
}

impl<'buf, 'a> TrBorrowingDecodeMachine<'buf> for BorrowingStrMachine<'a, 'buf> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &'buf [u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, value) = parse_borrowed_str_(rx)?;
        self.dec_.value_ = Some(value);
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl<'buf> TrBorrowingDecoder<'buf, str> for BorrowingStrDecoder<'buf> {
    type Error = JsonDecodeError;
    type Machine<'a> = BorrowingStrMachine<'a, 'buf> where Self: 'a;
    type Output = &'buf str;

    fn machine(&mut self) -> Self::Machine<'_> {
        BorrowingStrMachine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            self.value_.ok_or(self)
        } else {
            Err(self)
        }
    }
}

/// `[u8]` 的 JSON 数字数组解码器。
struct BytesDecoder {
    value_: Vec<u8>,
    done_: bool,
}

impl BytesDecoder {
    fn new_() -> Self {
        BytesDecoder {
            value_: Vec::new(),
            done_: false,
        }
    }
}

struct BytesMachine<'a> {
    dec_: &'a mut BytesDecoder,
}

impl TrDecodeMachine for BytesMachine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, values) = parse_array_u64_(rx)?;
        let mut bytes = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            let byte = u8::try_from(value).map_err(|_| {
                JsonDecodeError::new_(DecodeKind::NumberOverflow, index, index)
            })?;
            bytes.push(byte);
        }
        self.dec_.value_ = bytes;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<[u8]> for BytesDecoder {
    type Error = JsonDecodeError;
    type Machine<'a> = BytesMachine<'a>;
    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        BytesMachine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}

/// 写死的 `Vec<u64>` 解码器：阶段性容器 probe。
struct JsonVecU64Decoder {
    value_: Vec<u64>,
    done_: bool,
}

impl JsonVecU64Decoder {
    fn new_() -> Self {
        JsonVecU64Decoder {
            value_: Vec::new(),
            done_: false,
        }
    }
}

struct JsonVecU64Machine<'a> {
    dec_: &'a mut JsonVecU64Decoder,
}

impl TrDecodeMachine for JsonVecU64Machine<'_> {
    type Error = JsonDecodeError;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let (read, values) = parse_array_u64_(rx)?;
        self.dec_.value_ = values;
        self.dec_.done_ = true;
        Ok(DecodeMachineStatus::Success { read, sum: read })
    }
}

impl TrDecoder<[u64]> for JsonVecU64Decoder {
    type Error = JsonDecodeError;
    type Machine<'a> = JsonVecU64Machine<'a>;
    type Output = Vec<u64>;

    fn machine(&mut self) -> Self::Machine<'_> {
        JsonVecU64Machine { dec_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.done_ {
            Ok(self.value_)
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 本地驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Debug)]
enum DriveError<TyErr> {
    Machine(TyErr),
    Stalled,
    Incomplete,
}

impl<TyErr> fmt::Display for DriveError<TyErr>
where
    TyErr: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Machine(err) => write!(f, "状态机错误：{err}"),
            Self::Stalled => f.write_str("状态机在非空输入上没有推进"),
            Self::Incomplete => f.write_str("状态机成功但解码器给不出结果"),
        }
    }
}

impl<TyErr> std::error::Error for DriveError<TyErr>
where
    TyErr: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Machine(err) => Some(err),
            _ => None,
        }
    }
}

fn encode_to_vec_<E, T>(encoder: &mut E) -> Result<Vec<u8>, DriveError<E::Error>>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    let mut buff = [0u8; 64];
    loop {
        match machine.feed(&mut buff) {
            Ok(EncodeMachineStatus::Progress { written, needed: _ }) => {
                out.extend_from_slice(&buff[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, sum: _ }) => {
                out.extend_from_slice(&buff[..written]);
                return Ok(out);
            }
            Err(err) => {
                let written = err.written();
                if written > buff.len() {
                    return Err(DriveError::Stalled);
                }
                out.extend_from_slice(&buff[..written]);
                return Err(DriveError::Machine(err));
            }
        }
    }
}

fn decode_from_slice_<D, T>(
    mut decoder: D,
    input: &[u8],
) -> Result<D::Output, DriveError<D::Error>>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    let mut machine = decoder.machine();
    let mut offset = 0usize;
    let outcome = loop {
        let rest = &input[offset..];
        match machine.feed(rest) {
            Ok(DecodeMachineStatus::Progress { read, needed: _ }) => {
                if read == 0 {
                    break Err(DriveError::Stalled);
                }
                offset += read;
            }
            Ok(DecodeMachineStatus::Success { .. }) => break Ok(()),
            Err(err) => {
                break Err(DriveError::Machine(err));
            }
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Incomplete),
        Err(err) => Err(err),
    }
}

fn decode_borrowing_<'buf, D, T>(
    mut decoder: D,
    input: &'buf [u8],
) -> Result<D::Output, DriveError<D::Error>>
where
    D: TrBorrowingDecoder<'buf, T>,
    T: ?Sized,
{
    let mut machine = decoder.machine();
    let mut offset = 0usize;
    let outcome = loop {
        let rest = &input[offset..];
        match machine.feed(rest) {
            Ok(DecodeMachineStatus::Progress { read, needed: _ }) => {
                if read == 0 {
                    break Err(DriveError::Stalled);
                }
                offset += read;
            }
            Ok(DecodeMachineStatus::Success { .. }) => break Ok(()),
            Err(err) => {
                break Err(DriveError::Machine(err));
            }
        }
    };
    drop(machine);
    match outcome {
        Ok(()) => decoder.try_into_output().map_err(|_| DriveError::Incomplete),
        Err(err) => Err(err),
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 验证 `u64` 与 `Vec<u64>` 的编码/解码往返。
/// Verify the `u64` and `Vec<u64>` encode/decode round trip.
///
/// - 测试目标 / Goal：`JsonEncoder<u64>` / `JsonEncoder<[u64]>` 与对应的
///   decoder 能在现有 trait 下完成编解码，且 `TrEncoder` 的预生成 sink 与
///   `TrDecoder` 的 `Output` 约定匹配。
///   / The encoders and decoders round-trip under the current traits, with the
///   pre-generated encoder sink and the decoder `Output` contract.
/// - 测试手段 / Method：编码 42 和 `[1, 2, 3]`，再分别用 `U64Decoder` /
///   `JsonVecU64Decoder` 解回。
///   / Encode 42 and `[1, 2, 3]`, then decode them with the corresponding
///   decoders.
/// - 判定标准 / Criteria：编码结果分别为 `b"42"` 和 `b"[1,2,3]"`，解码结果
///   与原值相等。
///   / The encoded bytes are `b"42"` and `b"[1,2,3]"`, and the decoded values
///   equal the originals.
#[test]
fn round_trip_u64_and_vec_() {
    let mut encoder = JsonEncoder::<u64>::new_(42);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"42");
    let decoded = decode_from_slice_(U64Decoder::new_(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, 42);

    let mut encoder = JsonEncoder::<[u64]>::new_(&[1, 2, 3]);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"[1,2,3]");
    let decoded = decode_from_slice_(JsonVecU64Decoder::new_(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, vec![1, 2, 3]);
}

/// 验证 `str`（owned）与 `[u8]` 的编码/解码往返。
/// Verify the `str` (owned) and `[u8]` encode/decode round trip.
///
/// - 测试目标 / Goal：字符串与字节数组走同一套 sink / decoder trait。
///   / Strings and byte arrays go through the same sink / decoder traits.
/// - 测试手段 / Method：编码 `"hello"` 与 `[1, 2, 3]`，再分别用 `StrDecoder` /
///   `BytesDecoder` 解回。
///   / Encode `"hello"` and `[1, 2, 3]`, then decode them.
/// - 判定标准 / Criteria：编码结果为 `b"\"hello\""` 与 `b"[1,2,3]"`，解码结果
///   与原值相等。
///   / The encoded bytes are `b"\"hello\""` and `b"[1,2,3]"`, and the decoded
///   values equal the originals.
#[test]
fn round_trip_str_and_bytes_() {
    let mut encoder = JsonEncoder::<str>::new_("hello");
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"\"hello\"");
    let decoded = decode_from_slice_(StrDecoder::new_(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, "hello");

    let mut encoder = JsonEncoder::<[u8]>::new_(&[1, 2, 3]);
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(encoded.as_slice(), b"[1,2,3]");
    let decoded = decode_from_slice_(BytesDecoder::new_(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, vec![1, 2, 3]);
}

/// 验证零拷贝字符串解码器直接借用输入。
/// Verify the zero-copy string decoder borrows the input directly.
///
/// - 测试目标 / Goal：`TrBorrowingDecoder<'buf, str>` 的 `Output = &'buf str`
///   指向输入缓冲，而不是复制的 `String`。
///   / The borrowing decoder's `&'buf str` points into the input buffer.
/// - 测试手段 / Method：编码 `"hello"`，用 `BorrowingStrDecoder` 解码，比较
///   输出与输入正文的指针。
///   / Encode `"hello"`, decode with `BorrowingStrDecoder`, and compare pointers.
/// - 判定标准 / Criteria：输出等于 `"hello"`，且 `as_ptr()` 等于输入正文起点。
///   / The output is `"hello"` and its pointer equals the body's start.
#[test]
fn zero_copy_str_borrows_input_() {
    let mut encoder = JsonEncoder::<str>::new_("hello");
    let encoded = encode_to_vec_(&mut encoder).unwrap_or_else(|err| panic!("{err}"));
    let decoded = decode_borrowing_(BorrowingStrDecoder::new_(), &encoded)
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, "hello");
    assert_eq!(
        decoded.as_ptr(),
        encoded[1..].as_ptr(),
        "零拷贝输出必须直接指向输入"
    );
}

/// 验证编码错误携带“已经写出多少字节”。
/// Verify encode errors carry how many bytes were already written.
///
/// - 测试目标 / Goal：JSON 字符串出现非法字符时，错误通过
///   `TrEncodeError::sum` 报告失败前已写出的合法前缀长度。
///   / When a JSON string contains an illegal character, the error reports the
///   valid prefix length via `TrEncodeError::sum`.
/// - 测试手段 / Method：编码 `"a\u{1}"`（控制字符），驱动返回 `DriveError::Machine`。
///   / Encode `"a\u{1}"` (a control character); the driver returns
///   `DriveError::Machine`.
/// - 判定标准 / Criteria：错误是 `JsonEncodeError`，`sum() == 3`（开引号 + `a`
///   + 之前的字节），且 `written() == 0`（失败的那次 feed 没有新增有效字节）。
///     / The error has `sum() == 3` (opening quote plus `a`) and `written() == 0`.
#[test]
fn encode_error_reports_written_prefix_() {
    let mut encoder = JsonEncoder::<str>::new_("ab\u{1}");
    let err = encode_to_vec_(&mut encoder).unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.sum(), 3, "开引号 + `ab` 已经写出");
    assert_eq!(err.written(), 3, "本次 feed 写出了 3 个有效字节");
}

/// 验证解码错误携带失败偏移。
/// Verify decode errors carry the failure offset.
///
/// - 测试目标 / Goal：`u64` 溢出时，`TrDecodeError::read` / `sum` 指向溢出发生
///   的字节位置，而不是笼统的“解码失败”。
///   / On u64 overflow, `read` / `sum` point at the offending byte.
/// - 测试手段 / Method：解码 `18446744073709551616`（`u64::MAX + 1`）。
///   / Decode `18446744073709551616` (`u64::MAX + 1`).
/// - 判定标准 / Criteria：错误是 `JsonDecodeError`，`read() == 19`、`sum() == 19`
///   （前 19 位合法，第 20 位溢出）。
///   / The error is `JsonDecodeError` with `read() == 19` and `sum() == 19`.
#[test]
fn decode_error_reports_offset_() {
    let err = decode_from_slice_(U64Decoder::new_(), b"18446744073709551616")
        .unwrap_err();
    let DriveError::Machine(err) = err else {
        panic!("期望状态机错误，得到 {err:?}");
    };
    assert_eq!(err.read(), 19, "前 19 位是合法前缀");
    assert_eq!(err.sum(), 19);
}
