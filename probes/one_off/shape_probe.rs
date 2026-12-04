//! 临时探针：验证 derive 生成物所需的 trait 形状能否编译，并能否用 1 字节
//! 窗口驱动。这里用一个人造的极简格式（`[ #` 开头、`]` 结尾、u64 定长 8 字节、
//! 字符串/字节串为「长度字节 + 正文」）代替 JSON/MP，只验证类型形状与状态机
//! 组合，不验证真实格式。
//!
//! 编译：rustc --edition 2024 shape_probe.rs -o out/shape_probe

use core::{
    borrow::Borrow,
    fmt,
    marker::PhantomData,
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// abs_denco 基础 trait 的最小复刻
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Debug, PartialEq, Eq)]
struct MiniErr {
    written: usize,
    sum: usize,
}

impl fmt::Display for MiniErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mini error written={} sum={}", self.written, self.sum)
    }
}

impl std::error::Error for MiniErr {}

trait TrEncodeError: std::error::Error {
    fn written(&self) -> usize;
    fn sum(&self) -> usize;
}

impl TrEncodeError for MiniErr {
    fn written(&self) -> usize {
        self.written
    }

    fn sum(&self) -> usize {
        self.sum
    }
}

#[derive(Clone, Copy, Debug)]
enum EncodeMachineStatus {
    Progress { written: usize, needed: usize },
    Success { written: usize, sum: usize },
}

trait TrEncodeMachine {
    type Error: TrEncodeError;
    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error>;
}

trait TrEncoder<T: ?Sized> {
    type Error: TrEncodeError;
    type Machine<'a>: TrEncodeMachine<Error = Self::Error>
    where
        Self: 'a;
    fn machine(&mut self) -> Self::Machine<'_>;
}

trait TrDecodeError: std::error::Error {
    fn read(&self) -> usize;
    fn sum(&self) -> usize;
}

impl TrDecodeError for MiniErr {
    fn read(&self) -> usize {
        self.written
    }

    fn sum(&self) -> usize {
        self.sum
    }
}

#[derive(Clone, Copy, Debug)]
enum DecodeMachineStatus {
    Progress { read: usize, needed: usize },
    Success { read: usize, sum: usize },
}

trait TrDecodeMachine {
    type Error: TrDecodeError;
    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error>;
}

trait TrDecoder<T: ?Sized> {
    type Error: TrDecodeError;
    type Machine<'a>: TrDecodeMachine<Error = Self::Error>
    where
        Self: 'a;
    type Output: Borrow<T>;
    fn machine(&mut self) -> Self::Machine<'_>;
    fn try_into_output(self) -> Result<Self::Output, Self>
    where
        Self: Sized;
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 用户类型层 trait（候选 2 的形状）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

trait TrPackable: Sized {
    type Packer<'v, C: TrPackCtx>: TrEncoder<Self>
    where
        Self: 'v;
    fn packer<'v, C: TrPackCtx>(value: &'v Self, ctx: C) -> Self::Packer<'v, C>;
}

trait TrReformable: Sized {
    type Reformer<C: TrReformCtx>: TrDecoder<Self>;
    fn reformer<C: TrReformCtx>(ctx: C) -> Self::Reformer<C>;
}

/// 格式上下文：结构体 token 机器 + 叶子子对象工厂 + 错误重定位。
trait TrPackCtx: Sized {
    type Error: TrEncodeError;

    type U64Packer<'v>: TrEncoder<u64, Error = Self::Error>;
    fn u64_packer<'v>(&self, value: &'v u64) -> Self::U64Packer<'v>;

    type StrPacker<'v>: TrEncoder<str, Error = Self::Error>;
    fn str_packer<'v>(&self, value: &'v str) -> Self::StrPacker<'v>;

    type BytesPacker<'v>: TrEncoder<[u8], Error = Self::Error>;
    fn bytes_packer<'v>(&self, value: &'v [u8]) -> Self::BytesPacker<'v>;

    type StructBegin: TrEncodeMachine<Error = Self::Error>;
    fn struct_begin(&self, fields: usize) -> Self::StructBegin;

    type FieldHead: TrEncodeMachine<Error = Self::Error>;
    fn field_head(&self, index: usize, name: &'static str) -> Self::FieldHead;

    type StructEnd: TrEncodeMachine<Error = Self::Error>;
    fn struct_end(&self) -> Self::StructEnd;

    fn sub_ctx(&self) -> Self;

    fn rebase_encode(&self, err: Self::Error, parent_written: usize, parent_sum: usize)
    -> Self::Error;
}

trait TrReformCtx: Sized {
    type Error: TrDecodeError;

    type U64Decoder: TrDecoder<u64, Error = Self::Error, Output = u64>;
    fn u64_decoder(&self) -> Self::U64Decoder;

    /// 输出恰为 `String`，转换由适配器完成。
    type StringDecoder: TrDecoder<String, Error = Self::Error, Output = String>;
    fn string_decoder(&self) -> Self::StringDecoder;

    type BytesDecoder: TrDecoder<Vec<u8>, Error = Self::Error, Output = Vec<u8>>;
    fn bytes_decoder(&self) -> Self::BytesDecoder;

    type StructBegin: TrDecodeMachine<Error = Self::Error>;
    fn struct_begin(&self, fields: usize) -> Self::StructBegin;

    type FieldHead: TrDecodeMachine<Error = Self::Error>;
    fn field_head(&self, index: usize, name: &'static str) -> Self::FieldHead;

    type StructEnd: TrDecodeMachine<Error = Self::Error>;
    fn struct_end(&self) -> Self::StructEnd;

    fn sub_ctx(&self) -> Self;

    fn rebase_decode(&self, err: Self::Error, parent_read: usize, parent_sum: usize)
    -> Self::Error;
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 通用 Output -> 字段类型适配器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// 把 `D: TrDecoder<V>` 的 `Output` 转成 `T`，使 `TrDecoder<T>` 的 Output 恰为
/// `T`。derive 生成的父机因此不需要知道字段输出句柄类型。
struct TrDecodeInto<D, V: ?Sized, T> {
    inner: D,
    out: Option<T>,
    _v: PhantomData<fn(&V)>,
}

impl<D, V: ?Sized, T> TrDecodeInto<D, V, T> {
    fn new_(inner: D) -> Self {
        TrDecodeInto {
            inner,
            out: None,
            _v: PhantomData,
        }
    }
}

struct TrDecodeIntoM<'a, D, V: ?Sized, T> {
    inner: &'a mut D,
    out: &'a mut Option<T>,
    _v: PhantomData<fn(&V)>,
}

impl<D, V: ?Sized, T> TrDecoder<T> for TrDecodeInto<D, V, T>
where
    D: TrDecoder<V>,
    D::Output: Into<T>,
{
    type Error = D::Error;
    type Machine<'a>
        = TrDecodeIntoM<'a, D, V, T>
    where
        Self: 'a;
    type Output = T;

    fn machine(&mut self) -> Self::Machine<'_> {
        TrDecodeIntoM {
            inner: &mut self.inner,
            out: &mut self.out,
            _v: PhantomData,
        }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        let TrDecodeInto { inner, _v, .. } = self;
        match inner.try_into_output() {
            Ok(out) => Ok(out.into()),
            Err(inner) => Err(TrDecodeInto {
                inner,
                out: None,
                _v: PhantomData,
            }),
        }
    }
}

impl<D, V: ?Sized, T> TrDecodeMachine for TrDecodeIntoM<'_, D, V, T>
where
    D: TrDecoder<V>,
    D::Output: Into<T>,
{
    type Error = D::Error;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut m = self.inner.machine();
        m.feed(rx)
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 人造格式的叶子编解码器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct U64Packer<'v> {
    value: &'v u64,
    pos: usize,
    total: usize,
}

impl<'v> U64Packer<'v> {
    fn new_(value: &'v u64) -> Self {
        U64Packer {
            value,
            pos: 0,
            total: 0,
        }
    }
}

struct U64PackM<'a, 'v> {
    p: &'a mut U64Packer<'v>,
}

impl TrEncodeMachine for U64PackM<'_, '_> {
    type Error = MiniErr;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let bytes = self.p.value.to_be_bytes();
        let mut written = 0usize;
        while written < tx.len() && self.p.pos < 8usize {
            tx[written] = bytes[self.p.pos];
            written += 1;
            self.p.pos += 1;
        }
        self.p.total += written;
        if self.p.pos == 8usize {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: self.p.total,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: 8usize - self.p.pos,
            })
        }
    }
}

impl<'v> TrEncoder<u64> for U64Packer<'v> {
    type Error = MiniErr;
    type Machine<'a>
        = U64PackM<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64PackM { p: self }
    }
}

/// 长度字节 + 正文的编码器，用于 `str` 与 `[u8]`。
struct RawPacker<'v> {
    value: &'v [u8],
    pos: usize,
    total: usize,
    wrote_len: bool,
}

impl<'v> RawPacker<'v> {
    fn new_(value: &'v [u8]) -> Self {
        RawPacker {
            value,
            pos: 0,
            total: 0,
            wrote_len: false,
        }
    }
}

struct RawPackM<'a, 'v> {
    p: &'a mut RawPacker<'v>,
}

impl TrEncodeMachine for RawPackM<'_, '_> {
    type Error = MiniErr;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let mut written = 0usize;
        if !self.p.wrote_len {
            if written < tx.len() {
                tx[written] = self.p.value.len() as u8;
                written += 1;
                self.p.wrote_len = true;
            }
        }
        while written < tx.len() && self.p.pos < self.p.value.len() {
            tx[written] = self.p.value[self.p.pos];
            written += 1;
            self.p.pos += 1;
        }
        self.p.total += written;
        if self.p.wrote_len && self.p.pos == self.p.value.len() {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: self.p.total,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: 0,
            })
        }
    }
}

impl<'v> TrEncoder<str> for RawPacker<'v> {
    type Error = MiniErr;
    type Machine<'a>
        = RawPackM<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        RawPackM { p: self }
    }
}

impl<'v> TrEncoder<[u8]> for RawPacker<'v> {
    type Error = MiniErr;
    type Machine<'a>
        = RawPackM<'a, 'v>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        RawPackM { p: self }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 人造格式的结构体 token 机器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct BeginPack {
    pos: usize,
    total: usize,
}

impl TrEncodeMachine for BeginPack {
    type Error = MiniErr;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let bytes = [b'[', b'#'];
        let mut written = 0usize;
        while written < tx.len() && self.pos < bytes.len() {
            tx[written] = bytes[self.pos];
            written += 1;
            self.pos += 1;
        }
        self.total += written;
        if self.pos == bytes.len() {
            Ok(EncodeMachineStatus::Success {
                written,
                sum: self.total,
            })
        } else {
            Ok(EncodeMachineStatus::Progress {
                written,
                needed: bytes.len() - self.pos,
            })
        }
    }
}

struct HeadPack;

impl TrEncodeMachine for HeadPack {
    type Error = MiniErr;

    fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        Ok(EncodeMachineStatus::Success { written: 0, sum: 0 })
    }
}

struct EndPack;

impl TrEncodeMachine for EndPack {
    type Error = MiniErr;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        if tx.is_empty() {
            return Ok(EncodeMachineStatus::Progress {
                written: 0,
                needed: 1,
            });
        }
        tx[0] = b']';
        Ok(EncodeMachineStatus::Success { written: 1, sum: 1 })
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 人造格式的叶子解码器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct U64Decoder {
    buf: [u8; 8],
    pos: usize,
    total: usize,
}

impl U64Decoder {
    fn new_() -> Self {
        U64Decoder {
            buf: [0u8; 8],
            pos: 0,
            total: 0,
        }
    }
}

struct U64DecM<'a> {
    d: &'a mut U64Decoder,
}

impl TrDecodeMachine for U64DecM<'_> {
    type Error = MiniErr;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        while read < rx.len() && self.d.pos < 8usize {
            self.d.buf[self.d.pos] = rx[read];
            self.d.pos += 1;
            read += 1;
        }
        self.d.total += read;
        if self.d.pos == 8usize {
            Ok(DecodeMachineStatus::Success {
                read,
                sum: self.d.total,
            })
        } else {
            Ok(DecodeMachineStatus::Progress {
                read,
                needed: 8usize - self.d.pos,
            })
        }
    }
}

impl TrDecoder<u64> for U64Decoder {
    type Error = MiniErr;
    type Machine<'a>
        = U64DecM<'a>
    where
        Self: 'a;
    type Output = u64;

    fn machine(&mut self) -> Self::Machine<'_> {
        U64DecM { d: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.pos == 8usize {
            Ok(u64::from_be_bytes(self.buf))
        } else {
            Err(self)
        }
    }
}

/// 一个非 `String` 的字符串输出，用来验证 `TrDecodeInto` 适配器。
struct MiniAbsString(Vec<u8>);

impl Borrow<str> for MiniAbsString {
    fn borrow(&self) -> &str {
        core::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl From<MiniAbsString> for String {
    fn from(value: MiniAbsString) -> Self {
        core::str::from_utf8(&value.0)
            .unwrap_or("")
            .to_string()
    }
}

struct RawDecoder {
    len: Option<usize>,
    buf: Vec<u8>,
    total: usize,
}

impl RawDecoder {
    fn new_() -> Self {
        RawDecoder {
            len: None,
            buf: Vec::new(),
            total: 0,
        }
    }
}

struct RawDecM<'a> {
    d: &'a mut RawDecoder,
}

impl TrDecodeMachine for RawDecM<'_> {
    type Error = MiniErr;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let mut read = 0usize;
        if self.d.len.is_none() {
            if read < rx.len() {
                self.d.len = Some(rx[read] as usize);
                read += 1;
            }
        }
        if let Some(len) = self.d.len {
            while read < rx.len() && self.d.buf.len() < len {
                self.d.buf.push(rx[read]);
                read += 1;
            }
            if self.d.buf.len() == len {
                self.d.total += read;
                return Ok(DecodeMachineStatus::Success {
                    read,
                    sum: self.d.total,
                });
            }
        }
        self.d.total += read;
        Ok(DecodeMachineStatus::Progress { read, needed: 0 })
    }
}

impl TrDecoder<str> for RawDecoder {
    type Error = MiniErr;
    type Machine<'a>
        = RawDecM<'a>
    where
        Self: 'a;
    type Output = MiniAbsString;

    fn machine(&mut self) -> Self::Machine<'_> {
        RawDecM { d: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.len.is_some() {
            Ok(MiniAbsString(self.buf))
        } else {
            Err(self)
        }
    }
}

impl TrDecoder<[u8]> for RawDecoder {
    type Error = MiniErr;
    type Machine<'a>
        = RawDecM<'a>
    where
        Self: 'a;
    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        RawDecM { d: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.len.is_some() {
            Ok(self.buf)
        } else {
            Err(self)
        }
    }
}

impl TrDecoder<Vec<u8>> for RawDecoder {
    type Error = MiniErr;
    type Machine<'a>
        = RawDecM<'a>
    where
        Self: 'a;
    type Output = Vec<u8>;

    fn machine(&mut self) -> Self::Machine<'_> {
        RawDecM { d: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.len.is_some() {
            Ok(self.buf)
        } else {
            Err(self)
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 人造格式的结构体 token 解码机器
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct BeginDec {
    pos: usize,
    total: usize,
}

impl TrDecodeMachine for BeginDec {
    type Error = MiniErr;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let expect = [b'[', b'#'];
        let mut read = 0usize;
        while read < rx.len() && self.pos < expect.len() {
            if rx[read] != expect[self.pos] {
                return Err(MiniErr {
                    written: self.total + read,
                    sum: self.total + read,
                });
            }
            read += 1;
            self.pos += 1;
        }
        self.total += read;
        if self.pos == expect.len() {
            Ok(DecodeMachineStatus::Success {
                read,
                sum: self.total,
            })
        } else {
            Ok(DecodeMachineStatus::Progress { read, needed: 1 })
        }
    }
}

struct HeadDec;

impl TrDecodeMachine for HeadDec {
    type Error = MiniErr;

    fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        Ok(DecodeMachineStatus::Success { read: 0, sum: 0 })
    }
}

struct EndDec;

impl TrDecodeMachine for EndDec {
    type Error = MiniErr;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        match rx.first() {
            Some(&b']') => Ok(DecodeMachineStatus::Success { read: 1, sum: 1 }),
            Some(_) => Err(MiniErr {
                written: 0,
                sum: 0,
            }),
            None => Ok(DecodeMachineStatus::Progress { read: 0, needed: 1 }),
        }
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 格式上下文实现
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone)]
struct FakeCtx;

impl TrPackCtx for FakeCtx {
    type Error = MiniErr;

    type U64Packer<'v> = U64Packer<'v>;
    fn u64_packer<'v>(&self, value: &'v u64) -> Self::U64Packer<'v> {
        U64Packer::new_(value)
    }

    type StrPacker<'v> = RawPacker<'v>;
    fn str_packer<'v>(&self, value: &'v str) -> Self::StrPacker<'v> {
        RawPacker::new_(value.as_bytes())
    }

    type BytesPacker<'v> = RawPacker<'v>;
    fn bytes_packer<'v>(&self, value: &'v [u8]) -> Self::BytesPacker<'v> {
        RawPacker::new_(value)
    }

    type StructBegin = BeginPack;
    fn struct_begin(&self, _fields: usize) -> Self::StructBegin {
        BeginPack { pos: 0, total: 0 }
    }

    type FieldHead = HeadPack;
    fn field_head(&self, _index: usize, _name: &'static str) -> Self::FieldHead {
        HeadPack
    }

    type StructEnd = EndPack;
    fn struct_end(&self) -> Self::StructEnd {
        EndPack
    }

    fn sub_ctx(&self) -> Self {
        self.clone()
    }

    fn rebase_encode(
        &self,
        mut err: Self::Error,
        parent_written: usize,
        parent_sum: usize,
    ) -> Self::Error {
        err.sum = parent_sum + err.written;
        err.written += parent_written;
        err
    }
}

impl TrReformCtx for FakeCtx {
    type Error = MiniErr;

    type U64Decoder = U64Decoder;
    fn u64_decoder(&self) -> Self::U64Decoder {
        U64Decoder::new_()
    }

    type StringDecoder = TrDecodeInto<RawDecoder, str, String>;
    fn string_decoder(&self) -> Self::StringDecoder {
        TrDecodeInto::new_(RawDecoder::new_())
    }

    type BytesDecoder = RawDecoder;
    fn bytes_decoder(&self) -> Self::BytesDecoder {
        RawDecoder::new_()
    }

    type StructBegin = BeginDec;
    fn struct_begin(&self, _fields: usize) -> Self::StructBegin {
        BeginDec { pos: 0, total: 0 }
    }

    type FieldHead = HeadDec;
    fn field_head(&self, _index: usize, _name: &'static str) -> Self::FieldHead {
        HeadDec
    }

    type StructEnd = EndDec;
    fn struct_end(&self) -> Self::StructEnd {
        EndDec
    }

    fn sub_ctx(&self) -> Self {
        self.clone()
    }

    fn rebase_decode(
        &self,
        mut err: Self::Error,
        parent_read: usize,
        parent_sum: usize,
    ) -> Self::Error {
        err.sum = parent_sum + err.written;
        err.written += parent_read;
        err
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 手写的「derive 生成物」：Sample
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Debug, PartialEq, Eq)]
struct Sample {
    id: u64,
    name: String,
    data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackStage {
    Begin,
    Head(usize),
    Value(usize),
    End,
    Done,
}

struct SamplePacker<'v, C: TrPackCtx> {
    value: &'v Sample,
    ctx: C,
    stage: PackStage,
    id_: Option<C::U64Packer<'v>>,
    name_: Option<C::StrPacker<'v>>,
    data_: Option<C::BytesPacker<'v>>,
    begin_: Option<C::StructBegin>,
    head_: Option<C::FieldHead>,
    end_: Option<C::StructEnd>,
    total: usize,
}

impl<'v, C: TrPackCtx> SamplePacker<'v, C> {
    fn new_(value: &'v Sample, ctx: C) -> Self {
        SamplePacker {
            value,
            ctx,
            stage: PackStage::Begin,
            id_: None,
            name_: None,
            data_: None,
            begin_: None,
            head_: None,
            end_: None,
            total: 0,
        }
    }
}

struct SamplePackM<'a, 'v, C: TrPackCtx> {
    p: &'a mut SamplePacker<'v, C>,
}

impl<'v, C: TrPackCtx> TrEncoder<Sample> for SamplePacker<'v, C> {
    type Error = C::Error;
    type Machine<'a>
        = SamplePackM<'a, 'v, C>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        SamplePackM { p: self }
    }
}

/// 驱动一个子编码器对象，返回 `(written, done)`。
fn drive_encode_child<E, T>(encoder: &mut E, tx: &mut [u8]) -> Result<(usize, bool), E::Error>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut machine = encoder.machine();
    match machine.feed(tx)? {
        EncodeMachineStatus::Progress { written, .. } => Ok((written, false)),
        EncodeMachineStatus::Success { written, .. } => Ok((written, true)),
    }
}

impl<'v, C: TrPackCtx> TrEncodeMachine for SamplePackM<'_, 'v, C> {
    type Error = C::Error;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let p = &mut *self.p;
        let total_base = p.total;
        let mut written = 0usize;
        loop {
            match p.stage {
                PackStage::Begin => {
                    if p.begin_.is_none() {
                        p.begin_ = Some(p.ctx.struct_begin(3usize));
                    }
                    let Some(begin) = p.begin_.as_mut() else {
                        break;
                    };
                    match drive_encode_machine(begin, &mut tx[written..]) {
                        Ok((w, true)) => {
                            written += w;
                            p.begin_ = None;
                            p.stage = PackStage::Head(0usize);
                        }
                        Ok((w, false)) => {
                            written += w;
                            break;
                        }
                        Err(err) => {
                            return Err(p.ctx.rebase_encode(err, written, total_base + written));
                        }
                    }
                }
                PackStage::Head(index) => {
                    if p.head_.is_none() {
                        let name = match index {
                            0usize => "id",
                            1usize => "name",
                            _ => "data",
                        };
                        p.head_ = Some(p.ctx.field_head(index, name));
                    }
                    let Some(head) = p.head_.as_mut() else {
                        break;
                    };
                    match drive_encode_machine(head, &mut tx[written..]) {
                        Ok((w, true)) => {
                            written += w;
                            p.head_ = None;
                            p.stage = PackStage::Value(index);
                        }
                        Ok((w, false)) => {
                            written += w;
                            break;
                        }
                        Err(err) => {
                            return Err(p.ctx.rebase_encode(err, written, total_base + written));
                        }
                    }
                }
                PackStage::Value(index) => {
                    let outcome = match index {
                        0usize => {
                            if p.id_.is_none() {
                                p.id_ = Some(p.ctx.u64_packer(&p.value.id));
                            }
                            let child = p.id_.as_mut().unwrap();
                            match drive_encode_child(child, &mut tx[written..]) {
                                Ok(out) => Ok(out),
                                Err(err) => Err(err),
                            }
                        }
                        1usize => {
                            if p.name_.is_none() {
                                p.name_ = Some(p.ctx.str_packer(p.value.name.as_str()));
                            }
                            let child = p.name_.as_mut().unwrap();
                            match drive_encode_child(child, &mut tx[written..]) {
                                Ok(out) => Ok(out),
                                Err(err) => Err(err),
                            }
                        }
                        _ => {
                            if p.data_.is_none() {
                                p.data_ = Some(p.ctx.bytes_packer(p.value.data.as_slice()));
                            }
                            let child = p.data_.as_mut().unwrap();
                            match drive_encode_child(child, &mut tx[written..]) {
                                Ok(out) => Ok(out),
                                Err(err) => Err(err),
                            }
                        }
                    };
                    match outcome {
                        Ok((w, true)) => {
                            written += w;
                            match index {
                                0usize => p.id_ = None,
                                1usize => p.name_ = None,
                                _ => p.data_ = None,
                            }
                            p.stage = if index + 1usize == 3usize {
                                PackStage::End
                            } else {
                                PackStage::Head(index + 1usize)
                            };
                        }
                        Ok((w, false)) => {
                            written += w;
                            break;
                        }
                        Err(err) => {
                            return Err(p.ctx.rebase_encode(err, written, total_base + written));
                        }
                    }
                }
                PackStage::End => {
                    if p.end_.is_none() {
                        p.end_ = Some(p.ctx.struct_end());
                    }
                    let Some(end) = p.end_.as_mut() else {
                        break;
                    };
                    match drive_encode_machine(end, &mut tx[written..]) {
                        Ok((w, true)) => {
                            written += w;
                            p.end_ = None;
                            p.stage = PackStage::Done;
                        }
                        Ok((w, false)) => {
                            written += w;
                            break;
                        }
                        Err(err) => {
                            return Err(p.ctx.rebase_encode(err, written, total_base + written));
                        }
                    }
                }
                PackStage::Done => {
                    p.total += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: p.total,
                    });
                }
            }
        }
        p.total += written;
        let needed = match p.stage {
            PackStage::Begin | PackStage::Head(_) | PackStage::End => 1usize,
            PackStage::Value(_) | PackStage::Done => 0usize,
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl TrPackable for Sample {
    type Packer<'v, C: TrPackCtx>
        = SamplePacker<'v, C>
    where
        Self: 'v;

    fn packer<'v, C: TrPackCtx>(value: &'v Self, ctx: C) -> Self::Packer<'v, C> {
        SamplePacker::new_(value, ctx)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReformStage {
    Begin,
    Head(usize),
    Value(usize),
    End,
    Done,
}

struct SampleReformer<C: TrReformCtx> {
    ctx: C,
    stage: ReformStage,
    id_dec_: Option<C::U64Decoder>,
    name_dec_: Option<C::StringDecoder>,
    data_dec_: Option<C::BytesDecoder>,
    begin_: Option<C::StructBegin>,
    head_: Option<C::FieldHead>,
    end_: Option<C::StructEnd>,
    id: Option<u64>,
    name: Option<String>,
    data: Option<Vec<u8>>,
    total: usize,
}

impl<C: TrReformCtx> SampleReformer<C> {
    fn new_(ctx: C) -> Self {
        SampleReformer {
            ctx,
            stage: ReformStage::Begin,
            id_dec_: None,
            name_dec_: None,
            data_dec_: None,
            begin_: None,
            head_: None,
            end_: None,
            id: None,
            name: None,
            data: None,
            total: 0,
        }
    }
}

struct SampleReformM<'a, C: TrReformCtx> {
    p: &'a mut SampleReformer<C>,
}

impl<C: TrReformCtx> TrDecoder<Sample> for SampleReformer<C> {
    type Error = C::Error;
    type Machine<'a>
        = SampleReformM<'a, C>
    where
        Self: 'a;
    type Output = Sample;

    fn machine(&mut self) -> Self::Machine<'_> {
        SampleReformM { p: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.stage != ReformStage::Done {
            return Err(self);
        }
        let SampleReformer {
            id,
            name,
            data,
            ..
        } = self;
        match (id, name, data) {
            (Some(id), Some(name), Some(data)) => Ok(Sample { id, name, data }),
            _ => panic!("字段槽不完整"),
        }
    }
}

/// 驱动一个子解码器对象，返回 `(read, done)`。
fn drive_decode_child<D, T>(decoder: &mut D, rx: &[u8]) -> Result<(usize, bool), D::Error>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    let mut machine = decoder.machine();
    match machine.feed(rx)? {
        DecodeMachineStatus::Progress { read, .. } => Ok((read, false)),
        DecodeMachineStatus::Success { read, .. } => Ok((read, true)),
    }
}

/// 驱动一个 token 状态机（它本身就是 machine），返回 `(written, done)`。
fn drive_encode_machine<M: TrEncodeMachine>(
    machine: &mut M,
    tx: &mut [u8],
) -> Result<(usize, bool), M::Error> {
    match machine.feed(tx)? {
        EncodeMachineStatus::Progress { written, .. } => Ok((written, false)),
        EncodeMachineStatus::Success { written, .. } => Ok((written, true)),
    }
}

/// 驱动一个 token 状态机（它本身就是 machine），返回 `(read, done)`。
fn drive_decode_machine<M: TrDecodeMachine>(
    machine: &mut M,
    rx: &[u8],
) -> Result<(usize, bool), M::Error> {
    match machine.feed(rx)? {
        DecodeMachineStatus::Progress { read, .. } => Ok((read, false)),
        DecodeMachineStatus::Success { read, .. } => Ok((read, true)),
    }
}

impl<C: TrReformCtx> TrDecodeMachine for SampleReformM<'_, C> {
    type Error = C::Error;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let p = &mut *self.p;
        let total_base = p.total;
        let mut read = 0usize;
        loop {
            match p.stage {
                ReformStage::Begin => {
                    if p.begin_.is_none() {
                        p.begin_ = Some(p.ctx.struct_begin(3usize));
                    }
                    let Some(begin) = p.begin_.as_mut() else {
                        break;
                    };
                    match drive_decode_machine(begin, &rx[read..]) {
                        Ok((r, true)) => {
                            read += r;
                            p.begin_ = None;
                            p.stage = ReformStage::Head(0usize);
                        }
                        Ok((r, false)) => {
                            read += r;
                            break;
                        }
                        Err(err) => {
                            return Err(p.ctx.rebase_decode(err, read, total_base + read));
                        }
                    }
                }
                ReformStage::Head(index) => {
                    if p.head_.is_none() {
                        let name = match index {
                            0usize => "id",
                            1usize => "name",
                            _ => "data",
                        };
                        p.head_ = Some(p.ctx.field_head(index, name));
                    }
                    let Some(head) = p.head_.as_mut() else {
                        break;
                    };
                    match drive_decode_machine(head, &rx[read..]) {
                        Ok((r, true)) => {
                            read += r;
                            p.head_ = None;
                            p.stage = ReformStage::Value(index);
                        }
                        Ok((r, false)) => {
                            read += r;
                            break;
                        }
                        Err(err) => {
                            return Err(p.ctx.rebase_decode(err, read, total_base + read));
                        }
                    }
                }
                ReformStage::Value(index) => {
                    let outcome = match index {
                        0usize => {
                            if p.id_dec_.is_none() {
                                p.id_dec_ = Some(p.ctx.u64_decoder());
                            }
                            let child = p.id_dec_.as_mut().unwrap();
                            match drive_decode_child(child, &rx[read..]) {
                                Ok(out) => Ok(out),
                                Err(err) => Err(err),
                            }
                        }
                        1usize => {
                            if p.name_dec_.is_none() {
                                p.name_dec_ = Some(p.ctx.string_decoder());
                            }
                            let child = p.name_dec_.as_mut().unwrap();
                            match drive_decode_child(child, &rx[read..]) {
                                Ok(out) => Ok(out),
                                Err(err) => Err(err),
                            }
                        }
                        _ => {
                            if p.data_dec_.is_none() {
                                p.data_dec_ = Some(p.ctx.bytes_decoder());
                            }
                            let child = p.data_dec_.as_mut().unwrap();
                            match drive_decode_child(child, &rx[read..]) {
                                Ok(out) => Ok(out),
                                Err(err) => Err(err),
                            }
                        }
                    };
                    match outcome {
                        Ok((r, true)) => {
                            read += r;
                            match index {
                                0usize => {
                                    let child = p.id_dec_.take().unwrap();
                                    p.id = Some(child.try_into_output().ok().unwrap());
                                }
                                1usize => {
                                    let child = p.name_dec_.take().unwrap();
                                    p.name = Some(child.try_into_output().ok().unwrap());
                                }
                                _ => {
                                    let child = p.data_dec_.take().unwrap();
                                    p.data = Some(child.try_into_output().ok().unwrap());
                                }
                            }
                            p.stage = if index + 1usize == 3usize {
                                ReformStage::End
                            } else {
                                ReformStage::Head(index + 1usize)
                            };
                        }
                        Ok((r, false)) => {
                            read += r;
                            break;
                        }
                        Err(err) => {
                            return Err(p.ctx.rebase_decode(err, read, total_base + read));
                        }
                    }
                }
                ReformStage::End => {
                    if p.end_.is_none() {
                        p.end_ = Some(p.ctx.struct_end());
                    }
                    let Some(end) = p.end_.as_mut() else {
                        break;
                    };
                    match drive_decode_machine(end, &rx[read..]) {
                        Ok((r, true)) => {
                            read += r;
                            p.end_ = None;
                            p.stage = ReformStage::Done;
                        }
                        Ok((r, false)) => {
                            read += r;
                            break;
                        }
                        Err(err) => {
                            return Err(p.ctx.rebase_decode(err, read, total_base + read));
                        }
                    }
                }
                ReformStage::Done => {
                    p.total += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: p.total,
                    });
                }
            }
        }
        p.total += read;
        let needed = match p.stage {
            ReformStage::Begin | ReformStage::Head(_) | ReformStage::End => 1usize,
            ReformStage::Value(_) | ReformStage::Done => 0usize,
        };
        Ok(DecodeMachineStatus::Progress { read, needed })
    }
}

impl TrReformable for Sample {
    type Reformer<C: TrReformCtx> = SampleReformer<C>;

    fn reformer<C: TrReformCtx>(ctx: C) -> Self::Reformer<C> {
        SampleReformer::new_(ctx)
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 1 字节窗口驱动
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn encode_all_<E, T>(encoder: &mut E) -> Result<Vec<u8>, E::Error>
where
    E: TrEncoder<T>,
    T: ?Sized,
{
    let mut out = Vec::new();
    let mut machine = encoder.machine();
    loop {
        let mut tx = [0u8; 1usize];
        match machine.feed(&mut tx) {
            Ok(EncodeMachineStatus::Progress { written, needed }) => {
                if written == 0usize {
                    panic!("编码无进展，needed={needed}");
                }
                out.extend_from_slice(&tx[..written]);
            }
            Ok(EncodeMachineStatus::Success { written, .. }) => {
                out.extend_from_slice(&tx[..written]);
                return Ok(out);
            }
            Err(err) => {
                let w = err.written();
                out.extend_from_slice(&tx[..w.min(1usize)]);
                return Err(err);
            }
        }
    }
}

fn decode_all_<D, T>(mut decoder: D, input: &[u8]) -> Result<D::Output, D::Error>
where
    D: TrDecoder<T>,
    T: ?Sized,
{
    let mut pos = 0usize;
    let mut machine = decoder.machine();
    loop {
        let end = (pos + 1usize).min(input.len());
        let rx = &input[pos..end];
        match machine.feed(rx) {
            Ok(DecodeMachineStatus::Progress { read, needed }) => {
                if read == 0usize && end < input.len() {
                    panic!("解码无进展，needed={needed}");
                }
                pos += read;
                if read == 0usize && end == input.len() {
                    panic!("输入耗尽但未完成，needed={needed}");
                }
            }
            Ok(DecodeMachineStatus::Success { read, .. }) => {
                pos += read;
                drop(machine);
                return decoder
                    .try_into_output()
                    .map_err(|_| panic!("Success 后取结果失败"));
            }
            Err(err) => {
                let r = err.read();
                pos += r;
                let _ = pos;
                return Err(err);
            }
        }
    }
}

fn main() {
    let sample = Sample {
        id: 42u64,
        name: "hello".to_string(),
        data: vec![1u8, 2u8, 3u8],
    };

    let mut packer = Sample::packer(&sample, FakeCtx);
    let bytes = encode_all_(&mut packer).expect("编码应当成功");
    println!("encoded = {bytes:?}");

    let reformer = Sample::reformer(FakeCtx);
    let decoded = decode_all_(reformer, &bytes).expect("解码应当成功");
    assert_eq!(decoded, sample);

    // 错误路径：把结尾 `]` 改成 `x`，检查 rebase 后的绝对偏移。
    let mut bad = bytes.clone();
    *bad.last_mut().unwrap() = b'x';
    let reformer = Sample::reformer(FakeCtx);
    let err = decode_all_(reformer, &bad).expect_err("错误输入必须失败");
    println!(
        "error: read={} sum={} (bad.len={})",
        err.read(),
        TrDecodeError::sum(&err),
        bad.len()
    );
    assert_eq!(TrDecodeError::sum(&err), bad.len() - 1usize);

    println!("shape probe ok");
}
