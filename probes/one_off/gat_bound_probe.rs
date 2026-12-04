//! 临时探针：验证「字段类型约束放在生成代码的 where 子句里」是否可行，
//! 即 `TrPackable` 的 GAT 在 impl 里加额外约束、生成的 Packer 结构体也带
//! 同样的约束。
//!
//! 编译：rustc --edition 2024 gat_bound_probe.rs -o out/gat_bound_probe

#![allow(dead_code)]

use core::borrow::Borrow;

#[derive(Debug)]
struct MiniErr;

impl core::fmt::Display for MiniErr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("mini")
    }
}

impl std::error::Error for MiniErr {}

trait TrEncodeError: std::error::Error {}
impl TrEncodeError for MiniErr {}
trait TrDecodeError: std::error::Error {}
impl TrDecodeError for MiniErr {}

enum EncodeMachineStatus {
    Progress,
    Success,
}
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

trait TrPackCtx: Sized {
    type Error: TrEncodeError;
    type StructBegin: TrEncodeMachine<Error = Self::Error>;
    fn struct_begin(&self) -> Self::StructBegin;
}
trait TrReformCtx: Sized {
    type Error: TrDecodeError;
    type StructBegin: TrDecodeMachine<Error = Self::Error>;
    fn struct_begin(&self) -> Self::StructBegin;
}

trait TrPackable: Sized {
    type Packer<'v, C: TrPackCtx>: TrEncoder<Self>
    where
        Self: 'v;
    fn packer<'v, C: TrPackCtx>(value: &'v Self, ctx: C) -> Self::Packer<'v, C>;
}

struct Sample {
    id: u64,
    name: String,
}

struct SamplePacker<'v, C: TrPackCtx>
where
    C: TrEncodeValue<u64, C::Error>,
    C: TrEncodeValue<String, C::Error>,
{
    ctx: C,
    id_: Option<<C as TrEncodeValue<u64, C::Error>>::Packer<'v>>,
    name_: Option<<C as TrEncodeValue<String, C::Error>>::Packer<'v>>,
}

struct SamplePackM<'a, 'v, C: TrPackCtx>
where
    C: TrEncodeValue<u64, C::Error>,
    C: TrEncodeValue<String, C::Error>,
{
    p: &'a mut SamplePacker<'v, C>,
}

impl<'v, C: TrPackCtx> TrEncoder<Sample> for SamplePacker<'v, C>
where
    C: TrEncodeValue<u64, C::Error>,
    C: TrEncodeValue<String, C::Error>,
{
    type Error = C::Error;
    type Machine<'a> = SamplePackM<'a, 'v, C> where Self: 'a;
    fn machine(&mut self) -> Self::Machine<'_> {
        SamplePackM { p: self }
    }
}

impl<'v, C: TrPackCtx> TrEncodeMachine for SamplePackM<'_, 'v, C>
where
    C: TrEncodeValue<u64, C::Error>,
    C: TrEncodeValue<String, C::Error>,
{
    type Error = C::Error;
    fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        Ok(EncodeMachineStatus::Success)
    }
}

impl TrPackable for Sample {
    type Packer<'v, C: TrPackCtx>
        = SamplePacker<'v, C>
    where
        Self: 'v,
        C: TrEncodeValue<u64, C::Error>,
        C: TrEncodeValue<String, C::Error>;

    fn packer<'v, C: TrPackCtx>(value: &'v Self, ctx: C) -> Self::Packer<'v, C>
    where
        C: TrEncodeValue<u64, C::Error>,
        C: TrEncodeValue<String, C::Error>,
    {
        let _ = value;
        SamplePacker {
            ctx,
            id_: None,
            name_: None,
        }
    }
}

// ---- 格式侧 ----

struct LeafPackM;
impl TrEncodeMachine for LeafPackM {
    type Error = MiniErr;
    fn feed(&mut self, _tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        Ok(EncodeMachineStatus::Success)
    }
}
struct U64Packer;
struct StrPacker;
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
impl TrPackCtx for FakeCtx {
    type Error = MiniErr;
    type StructBegin = LeafPackM;
    fn struct_begin(&self) -> Self::StructBegin {
        LeafPackM
    }
}

fn main() {
    let sample = Sample {
        id: 7,
        name: String::new(),
    };
    let mut packer = Sample::packer::<FakeCtx>(&sample, FakeCtx);
    let mut machine = packer.machine();
    let _ = machine.feed(&mut []);
    println!("gat bound probe ok");
}
