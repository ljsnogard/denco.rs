//! 临时探针：验证格式上下文能否用「按字段类型泛型」的 `TrEncodeValue<T>` /
//! `TrDecodeValue<T>` 提供子对象，而 derive 只写字段类型、不写格式类型。
//!
//! 编译：rustc --edition 2024 value_trait_probe.rs -o out/value_trait_probe

#![allow(dead_code)]

use core::{borrow::Borrow, fmt};

#[derive(Debug)]
struct MiniErr;

impl fmt::Display for MiniErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("mini")
    }
}

impl std::error::Error for MiniErr {}

trait TrEncodeError: std::error::Error {}
impl TrEncodeError for MiniErr {}

trait TrDecodeError: std::error::Error {}
impl TrDecodeError for MiniErr {}

#[derive(Clone, Copy)]
enum EncodeMachineStatus {
    Progress,
    Success,
}

#[derive(Clone, Copy)]
enum DecodeMachineStatus {
    Progress,
    Success,
}

trait TrEncodeMachine {
    type Error: TrEncodeError;
    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error>;
}

trait TrDecodeMachine {
    type Error: TrDecodeError;
    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error>;
}

trait TrEncoder<T: ?Sized> {
    type Error: TrEncodeError;
    type Machine<'a>: TrEncodeMachine<Error = Self::Error>
    where
        Self: 'a;
    fn machine(&mut self) -> Self::Machine<'_>;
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
// 按字段类型泛型的值级工厂
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

trait TrEncodeValue<T: ?Sized, E: TrEncodeError> {
    type Packer<'v>: TrEncoder<T, Error = E>
    where
        T: 'v;
    fn packer<'v>(&self, value: &'v T) -> Self::Packer<'v>;
}

trait TrDecodeValue<T: Sized, E: TrDecodeError> {
    type Decoder: TrDecoder<T, Error = E, Output = T>;
    fn decoder(&self) -> Self::Decoder;
}

trait TrPackCtx: Sized
where
    Self: TrEncodeValue<u64, <Self as TrPackCtx>::Error>
        + TrEncodeValue<String, <Self as TrPackCtx>::Error>
        + TrEncodeValue<Vec<u8>, <Self as TrPackCtx>::Error>,
{
    type Error: TrEncodeError;
    type StructBegin: TrEncodeMachine<Error = Self::Error>;
    fn struct_begin(&self) -> Self::StructBegin;
}

trait TrReformCtx: Sized
where
    Self: TrDecodeValue<u64, <Self as TrReformCtx>::Error>
        + TrDecodeValue<String, <Self as TrReformCtx>::Error>
        + TrDecodeValue<Vec<u8>, <Self as TrReformCtx>::Error>,
{
    type Error: TrDecodeError;
    type StructBegin: TrDecodeMachine<Error = Self::Error>;
    fn struct_begin(&self) -> Self::StructBegin;
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 叶子 Packer/Decoder 的占位实现
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct LeafPackM;

impl TrEncodeMachine for LeafPackM {
    type Error = MiniErr;
    fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        Ok(EncodeMachineStatus::Success)
    }
}

struct U64Packer;
struct StrPacker;
struct BytesPacker;

impl TrEncoder<u64> for U64Packer {
    type Error = MiniErr;
    type Machine<'a> = LeafPackM where Self: 'a;
    fn machine(&mut self) -> Self::Machine<'_> {
        LeafPackM
    }
}
impl TrEncoder<String> for StrPacker {
    type Error = MiniErr;
    type Machine<'a> = LeafPackM where Self: 'a;
    fn machine(&mut self) -> Self::Machine<'_> {
        LeafPackM
    }
}
impl TrEncoder<Vec<u8>> for BytesPacker {
    type Error = MiniErr;
    type Machine<'a> = LeafPackM where Self: 'a;
    fn machine(&mut self) -> Self::Machine<'_> {
        LeafPackM
    }
}

struct LeafDecM;

impl TrDecodeMachine for LeafDecM {
    type Error = MiniErr;
    fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        Ok(DecodeMachineStatus::Success)
    }
}

struct U64Decoder;
struct StringDecoder;
struct BytesDecoder;

impl TrDecoder<u64> for U64Decoder {
    type Error = MiniErr;
    type Machine<'a> = LeafDecM where Self: 'a;
    type Output = u64;
    fn machine(&mut self) -> Self::Machine<'_> {
        LeafDecM
    }
    fn try_into_output(self) -> Result<Self::Output, Self> {
        Ok(0u64)
    }
}
impl TrDecoder<String> for StringDecoder {
    type Error = MiniErr;
    type Machine<'a> = LeafDecM where Self: 'a;
    type Output = String;
    fn machine(&mut self) -> Self::Machine<'_> {
        LeafDecM
    }
    fn try_into_output(self) -> Result<Self::Output, Self> {
        Ok(String::new())
    }
}
impl TrDecoder<Vec<u8>> for BytesDecoder {
    type Error = MiniErr;
    type Machine<'a> = LeafDecM where Self: 'a;
    type Output = Vec<u8>;
    fn machine(&mut self) -> Self::Machine<'_> {
        LeafDecM
    }
    fn try_into_output(self) -> Result<Self::Output, Self> {
        Ok(Vec::new())
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 格式上下文：为每个字段类型实现 TrEncodeValue / TrDecodeValue
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct FakeCtx;

impl TrEncodeValue<u64, MiniErr> for FakeCtx {
    type Packer<'v> = U64Packer;
    fn packer<'v>(&self, _value: &'v u64) -> Self::Packer<'v> {
        U64Packer
    }
}
impl TrEncodeValue<String, MiniErr> for FakeCtx {
    type Packer<'v> = StrPacker;
    fn packer<'v>(&self, _value: &'v String) -> Self::Packer<'v> {
        StrPacker
    }
}
impl TrEncodeValue<Vec<u8>, MiniErr> for FakeCtx {
    type Packer<'v> = BytesPacker;
    fn packer<'v>(&self, _value: &'v Vec<u8>) -> Self::Packer<'v> {
        BytesPacker
    }
}

impl TrDecodeValue<u64, MiniErr> for FakeCtx {
    type Decoder = U64Decoder;
    fn decoder(&self) -> Self::Decoder {
        U64Decoder
    }
}
impl TrDecodeValue<String, MiniErr> for FakeCtx {
    type Decoder = StringDecoder;
    fn decoder(&self) -> Self::Decoder {
        StringDecoder
    }
}
impl TrDecodeValue<Vec<u8>, MiniErr> for FakeCtx {
    type Decoder = BytesDecoder;
    fn decoder(&self) -> Self::Decoder {
        BytesDecoder
    }
}

struct BeginPackM;
impl TrEncodeMachine for BeginPackM {
    type Error = MiniErr;
    fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        Ok(EncodeMachineStatus::Success)
    }
}
struct BeginDecM;
impl TrDecodeMachine for BeginDecM {
    type Error = MiniErr;
    fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        Ok(DecodeMachineStatus::Success)
    }
}

impl TrPackCtx for FakeCtx {
    type Error = MiniErr;
    type StructBegin = BeginPackM;
    fn struct_begin(&self) -> Self::StructBegin {
        BeginPackM
    }
}
impl TrReformCtx for FakeCtx {
    type Error = MiniErr;
    type StructBegin = BeginDecM;
    fn struct_begin(&self) -> Self::StructBegin {
        BeginDecM
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 手写「derive 生成物」的字段存储：只写字段类型，不写格式类型
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

struct Sample {
    id: u64,
    name: String,
    data: Vec<u8>,
}

struct SamplePacker<'v, C: TrPackCtx> {
    ctx: C,
    id_: Option<<C as TrEncodeValue<u64, C::Error>>::Packer<'v>>,
    name_: Option<<C as TrEncodeValue<String, C::Error>>::Packer<'v>>,
    data_: Option<<C as TrEncodeValue<Vec<u8>, C::Error>>::Packer<'v>>,
}

struct SampleReformer<C: TrReformCtx> {
    ctx: C,
    id_: Option<<C as TrDecodeValue<u64, C::Error>>::Decoder>,
    name_: Option<<C as TrDecodeValue<String, C::Error>>::Decoder>,
    data_: Option<<C as TrDecodeValue<Vec<u8>, C::Error>>::Decoder>,
}

struct SamplePackM<'a, 'v, C: TrPackCtx> {
    p: &'a mut SamplePacker<'v, C>,
}

impl<'v, C: TrPackCtx> TrEncoder<Sample> for SamplePacker<'v, C> {
    type Error = C::Error;
    type Machine<'a> = SamplePackM<'a, 'v, C> where Self: 'a;
    fn machine(&mut self) -> Self::Machine<'_> {
        SamplePackM { p: self }
    }
}

impl<'v, C: TrPackCtx> TrEncodeMachine for SamplePackM<'_, 'v, C> {
    type Error = C::Error;
    fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let p = &mut *self.p;
        if p.id_.is_none() {
            p.id_ = Some(<C as TrEncodeValue<u64, C::Error>>::packer(&p.ctx, &0u64));
        }
        Ok(EncodeMachineStatus::Success)
    }
}

struct SampleReformM<'a, C: TrReformCtx> {
    p: &'a mut SampleReformer<C>,
}

impl<C: TrReformCtx> TrDecoder<Sample> for SampleReformer<C> {
    type Error = C::Error;
    type Machine<'a> = SampleReformM<'a, C> where Self: 'a;
    type Output = Sample;
    fn machine(&mut self) -> Self::Machine<'_> {
        SampleReformM { p: self }
    }
    fn try_into_output(self) -> Result<Self::Output, Self> {
        Ok(Sample {
            id: 0u64,
            name: String::new(),
            data: Vec::new(),
        })
    }
}

impl<C: TrReformCtx> TrDecodeMachine for SampleReformM<'_, C> {
    type Error = C::Error;
    fn feed(&mut self, _rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let p = &mut *self.p;
        if p.id_.is_none() {
            p.id_ = Some(<C as TrDecodeValue<u64, C::Error>>::decoder(&p.ctx));
        }
        Ok(DecodeMachineStatus::Success)
    }
}

fn main() {
    let mut packer = SamplePacker::<FakeCtx> {
        ctx: FakeCtx,
        id_: None,
        name_: None,
        data_: None,
    };
    let mut machine = packer.machine();
    let _ = machine.feed(&mut []);
    let reformer = SampleReformer::<FakeCtx> {
        ctx: FakeCtx,
        id_: None,
        name_: None,
        data_: None,
    };
    let _ = reformer.try_into_output();
    println!("value trait probe ok");
}
