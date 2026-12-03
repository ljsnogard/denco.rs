//! 手写的 `Sample` 用户类型状态机，用来验证 derive 生成物应当满足的形状。
//!
//! 这里不依赖 derive 宏：`SampleEncoder` / `SampleDecoder` 就是将来宏要生成的
//! 代码的手写等价物。它只引用 `abs_denco` 的用户类型层 trait 与
//! `json_denco` 的格式上下文，不出现任何 JSON 字节写死之外的东西——JSON 字节
//! 只由 `JsonEncodeCtx` / `JsonDecodeCtx` 提供。

mod support;

use abs_buff::{SliceBuffRead, SliceBuffWrite};
use abs_cancel::NonCancellableToken;
use abs_denco::{
    de::{
        DecodeMachineStatus, TrDecodable, TrDecodeCtx, TrDecodeError, TrDecodeMachine,
        TrDecodeValue, TrDecoder,
    },
    en::{
        EncodeMachineStatus, TrEncodable, TrEncodeCtx, TrEncodeMachine, TrEncodeValue, TrEncoder,
    },
};
use abs_str::String;
use json_denco::{de::JsonDecodeCtx, en::JsonEncodeCtx};
use std::{alloc::Global, vec::Vec};

use support::{decode_async_, encode_async_};

/// 探针用的用户类型：字段类型覆盖本轮闭集。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sample {
    id: u64,
    name: String<Global>,
    data: Vec<u8, Global>,
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 编码方向
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EncodeStage {
    Begin,
    Head(usize),
    Value(usize),
    End,
    Done,
}

/// `Sample` 的格式无关编码器；等价于将来 `#[derive(Encode)]` 生成的对象。
struct SampleEncoder<'v, C: TrEncodeCtx> {
    value_: &'v Sample,
    ctx_: C,
    stage_: EncodeStage,
    id_: Option<<C as TrEncodeValue<u64, C::Error>>::Encoder<'v>>,
    name_: Option<<C as TrEncodeValue<String<Global>, C::Error>>::Encoder<'v>>,
    data_: Option<<C as TrEncodeValue<Vec<u8, Global>, C::Error>>::Encoder<'v>>,
    begin_: Option<C::BeginStruct>,
    head_: Option<C::FieldHead>,
    end_: Option<C::EndStruct>,
    total_: usize,
}

impl<'v, C: TrEncodeCtx> SampleEncoder<'v, C> {
    fn new_(value: &'v Sample, ctx: C) -> Self {
        SampleEncoder {
            value_: value,
            ctx_: ctx,
            stage_: EncodeStage::Begin,
            id_: None,
            name_: None,
            data_: None,
            begin_: None,
            head_: None,
            end_: None,
            total_: 0,
        }
    }
}

struct SampleEncodeMachine<'a, 'v, C: TrEncodeCtx> {
    encoder_: &'a mut SampleEncoder<'v, C>,
}

impl<'v, C: TrEncodeCtx> TrEncoder<Sample> for SampleEncoder<'v, C> {
    type Error = C::Error;
    type Machine<'a>
        = SampleEncodeMachine<'a, 'v, C>
    where
        Self: 'a;

    fn machine(&mut self) -> Self::Machine<'_> {
        SampleEncodeMachine { encoder_: self }
    }
}

fn drive_token_<M>(machine: &mut M, tx: &mut [u8]) -> Result<(usize, bool), M::Error>
where
    M: TrEncodeMachine,
{
    match machine.feed(tx)? {
        EncodeMachineStatus::Progress { written, .. } => Ok((written, false)),
        EncodeMachineStatus::Success { written, .. } => Ok((written, true)),
    }
}

fn drive_encoder_<E, T>(encoder: &mut E, tx: &mut [u8]) -> Result<(usize, bool), E::Error>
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

impl<'v, C: TrEncodeCtx> TrEncodeMachine for SampleEncodeMachine<'_, 'v, C> {
    type Error = C::Error;

    fn feed(&mut self, tx: &mut [u8]) -> Result<EncodeMachineStatus, Self::Error> {
        let encoder = &mut *self.encoder_;
        let total_base = encoder.total_;
        let mut written = 0usize;
        loop {
            match encoder.stage_ {
                EncodeStage::Begin => {
                    if encoder.begin_.is_none() {
                        encoder.begin_ = Some(encoder.ctx_.begin_struct(3usize));
                    }
                    let Some(begin) = encoder.begin_.as_mut() else {
                        break;
                    };
                    match drive_token_(begin, &mut tx[written..]) {
                        Ok((count, true)) => {
                            written += count;
                            encoder.begin_ = None;
                            encoder.stage_ = EncodeStage::Head(0usize);
                        }
                        Ok((count, false)) => {
                            written += count;
                            break;
                        }
                        Err(err) => {
                            return Err(encoder.ctx_.rebase_encode(
                                err,
                                written,
                                total_base + written,
                            ));
                        }
                    }
                }
                EncodeStage::Head(index) => {
                    if encoder.head_.is_none() {
                        let name = match index {
                            0usize => "id",
                            1usize => "name",
                            _ => "data",
                        };
                        encoder.head_ = Some(encoder.ctx_.field_head(index, name));
                    }
                    let Some(head) = encoder.head_.as_mut() else {
                        break;
                    };
                    match drive_token_(head, &mut tx[written..]) {
                        Ok((count, true)) => {
                            written += count;
                            encoder.head_ = None;
                            encoder.stage_ = EncodeStage::Value(index);
                        }
                        Ok((count, false)) => {
                            written += count;
                            break;
                        }
                        Err(err) => {
                            return Err(encoder.ctx_.rebase_encode(
                                err,
                                written,
                                total_base + written,
                            ));
                        }
                    }
                }
                EncodeStage::Value(index) => {
                    let outcome = match index {
                        0usize => {
                            if encoder.id_.is_none() {
                                encoder.id_ = Some(<C as TrEncodeValue<u64, C::Error>>::encode(
                                    &encoder.ctx_,
                                    &encoder.value_.id,
                                ));
                            }
                            drive_encoder_(
                                encoder.id_.as_mut().expect("u64 子编码器已创建"),
                                &mut tx[written..],
                            )
                        }
                        1usize => {
                            if encoder.name_.is_none() {
                                encoder.name_ =
                                    Some(<C as TrEncodeValue<String<Global>, C::Error>>::encode(
                                        &encoder.ctx_,
                                        &encoder.value_.name,
                                    ));
                            }
                            drive_encoder_(
                                encoder.name_.as_mut().expect("string 子编码器已创建"),
                                &mut tx[written..],
                            )
                        }
                        _ => {
                            if encoder.data_.is_none() {
                                encoder.data_ =
                                    Some(<C as TrEncodeValue<Vec<u8, Global>, C::Error>>::encode(
                                        &encoder.ctx_,
                                        &encoder.value_.data,
                                    ));
                            }
                            drive_encoder_(
                                encoder.data_.as_mut().expect("bytes 子编码器已创建"),
                                &mut tx[written..],
                            )
                        }
                    };
                    match outcome {
                        Ok((count, true)) => {
                            written += count;
                            match index {
                                0usize => encoder.id_ = None,
                                1usize => encoder.name_ = None,
                                _ => encoder.data_ = None,
                            }
                            encoder.stage_ = if index + 1usize == 3usize {
                                EncodeStage::End
                            } else {
                                EncodeStage::Head(index + 1usize)
                            };
                        }
                        Ok((count, false)) => {
                            written += count;
                            break;
                        }
                        Err(err) => {
                            return Err(encoder.ctx_.rebase_encode(
                                err,
                                written,
                                total_base + written,
                            ));
                        }
                    }
                }
                EncodeStage::End => {
                    if encoder.end_.is_none() {
                        encoder.end_ = Some(encoder.ctx_.end_struct());
                    }
                    let Some(end) = encoder.end_.as_mut() else {
                        break;
                    };
                    match drive_token_(end, &mut tx[written..]) {
                        Ok((count, true)) => {
                            written += count;
                            encoder.end_ = None;
                            encoder.stage_ = EncodeStage::Done;
                        }
                        Ok((count, false)) => {
                            written += count;
                            break;
                        }
                        Err(err) => {
                            return Err(encoder.ctx_.rebase_encode(
                                err,
                                written,
                                total_base + written,
                            ));
                        }
                    }
                }
                EncodeStage::Done => {
                    encoder.total_ += written;
                    return Ok(EncodeMachineStatus::Success {
                        written,
                        sum: encoder.total_,
                    });
                }
            }
        }
        encoder.total_ += written;
        let needed = match encoder.stage_ {
            EncodeStage::Begin | EncodeStage::Head(_) | EncodeStage::End => 1usize,
            EncodeStage::Value(_) | EncodeStage::Done => 0usize,
        };
        Ok(EncodeMachineStatus::Progress { written, needed })
    }
}

impl TrEncodable for Sample {
    type Encoder<'v, C: TrEncodeCtx>
        = SampleEncoder<'v, C>
    where
        Self: 'v;

    fn encode<'v, C: TrEncodeCtx>(value: &'v Self, ctx: C) -> Self::Encoder<'v, C> {
        SampleEncoder::new_(value, ctx)
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 解码方向
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeStage {
    Begin,
    Head(usize),
    Value(usize),
    End,
    Done,
}

/// `Sample` 的格式无关解码器；等价于将来 `#[derive(Decode)]` 生成的对象。
struct SampleDecoder<C: TrDecodeCtx> {
    ctx_: C,
    stage_: DecodeStage,
    id_dec_: Option<<C as TrDecodeValue<u64, C::Error>>::Decoder>,
    name_dec_: Option<<C as TrDecodeValue<String<Global>, C::Error>>::Decoder>,
    data_dec_: Option<<C as TrDecodeValue<Vec<u8, Global>, C::Error>>::Decoder>,
    begin_: Option<C::BeginStruct>,
    head_: Option<C::FieldHead>,
    end_: Option<C::EndStruct>,
    id_: Option<u64>,
    name_: Option<String<Global>>,
    data_: Option<Vec<u8, Global>>,
    total_: usize,
}

impl<C: TrDecodeCtx> SampleDecoder<C> {
    fn new_(ctx: C) -> Self {
        SampleDecoder {
            ctx_: ctx,
            stage_: DecodeStage::Begin,
            id_dec_: None,
            name_dec_: None,
            data_dec_: None,
            begin_: None,
            head_: None,
            end_: None,
            id_: None,
            name_: None,
            data_: None,
            total_: 0,
        }
    }
}

struct SampleDecodeMachine<'a, C: TrDecodeCtx> {
    decoder_: &'a mut SampleDecoder<C>,
}

impl<C: TrDecodeCtx> TrDecoder<Sample> for SampleDecoder<C> {
    type Error = C::Error;
    type Machine<'a>
        = SampleDecodeMachine<'a, C>
    where
        Self: 'a;
    type Output = Sample;

    fn machine(&mut self) -> Self::Machine<'_> {
        SampleDecodeMachine { decoder_: self }
    }

    fn try_into_output(self) -> Result<Self::Output, Self> {
        if self.stage_ != DecodeStage::Done
            || self.id_.is_none()
            || self.name_.is_none()
            || self.data_.is_none()
        {
            return Err(self);
        }
        let SampleDecoder {
            id_, name_, data_, ..
        } = self;
        Ok(Sample {
            id: id_.expect("u64 字段槽已检查"),
            name: name_.expect("string 字段槽已检查"),
            data: data_.expect("bytes 字段槽已检查"),
        })
    }
}

fn drive_decode_token_<M>(machine: &mut M, rx: &[u8]) -> Result<(usize, bool), M::Error>
where
    M: TrDecodeMachine,
{
    match machine.feed(rx)? {
        DecodeMachineStatus::Progress { read, .. } => Ok((read, false)),
        DecodeMachineStatus::Success { read, .. } => Ok((read, true)),
    }
}

fn drive_decoder_<D, T>(decoder: &mut D, rx: &[u8]) -> Result<(usize, bool), D::Error>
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

impl<C: TrDecodeCtx> TrDecodeMachine for SampleDecodeMachine<'_, C> {
    type Error = C::Error;

    fn feed(&mut self, rx: &[u8]) -> Result<DecodeMachineStatus, Self::Error> {
        let decoder = &mut *self.decoder_;
        let total_base = decoder.total_;
        let mut read = 0usize;
        loop {
            match decoder.stage_ {
                DecodeStage::Begin => {
                    if decoder.begin_.is_none() {
                        decoder.begin_ = Some(decoder.ctx_.begin_struct(3usize));
                    }
                    let Some(begin) = decoder.begin_.as_mut() else {
                        break;
                    };
                    match drive_decode_token_(begin, &rx[read..]) {
                        Ok((count, true)) => {
                            read += count;
                            decoder.begin_ = None;
                            decoder.stage_ = DecodeStage::Head(0usize);
                        }
                        Ok((count, false)) => {
                            read += count;
                            break;
                        }
                        Err(err) => {
                            return Err(decoder.ctx_.rebase_decode(err, read, total_base + read));
                        }
                    }
                }
                DecodeStage::Head(index) => {
                    if decoder.head_.is_none() {
                        let name = match index {
                            0usize => "id",
                            1usize => "name",
                            _ => "data",
                        };
                        decoder.head_ = Some(decoder.ctx_.field_head(index, name));
                    }
                    let Some(head) = decoder.head_.as_mut() else {
                        break;
                    };
                    match drive_decode_token_(head, &rx[read..]) {
                        Ok((count, true)) => {
                            read += count;
                            decoder.head_ = None;
                            decoder.stage_ = DecodeStage::Value(index);
                        }
                        Ok((count, false)) => {
                            read += count;
                            break;
                        }
                        Err(err) => {
                            return Err(decoder.ctx_.rebase_decode(err, read, total_base + read));
                        }
                    }
                }
                DecodeStage::Value(index) => {
                    let outcome = match index {
                        0usize => {
                            if decoder.id_dec_.is_none() {
                                decoder.id_dec_ = Some(
                                    <C as TrDecodeValue<u64, C::Error>>::decode(&decoder.ctx_),
                                );
                            }
                            drive_decoder_(
                                decoder.id_dec_.as_mut().expect("u64 子解码器已创建"),
                                &rx[read..],
                            )
                        }
                        1usize => {
                            if decoder.name_dec_.is_none() {
                                decoder.name_dec_ =
                                    Some(<C as TrDecodeValue<String<Global>, C::Error>>::decode(
                                        &decoder.ctx_,
                                    ));
                            }
                            drive_decoder_(
                                decoder.name_dec_.as_mut().expect("string 子解码器已创建"),
                                &rx[read..],
                            )
                        }
                        _ => {
                            if decoder.data_dec_.is_none() {
                                decoder.data_dec_ =
                                    Some(<C as TrDecodeValue<Vec<u8, Global>, C::Error>>::decode(
                                        &decoder.ctx_,
                                    ));
                            }
                            drive_decoder_(
                                decoder.data_dec_.as_mut().expect("bytes 子解码器已创建"),
                                &rx[read..],
                            )
                        }
                    };
                    match outcome {
                        Ok((count, true)) => {
                            read += count;
                            match index {
                                0usize => {
                                    let child = decoder.id_dec_.take().expect("u64 子解码器存在");
                                    decoder.id_ = Some(
                                        child
                                            .try_into_output()
                                            .unwrap_or_else(|_| panic!("u64 输出必须可取")),
                                    );
                                }
                                1usize => {
                                    let child =
                                        decoder.name_dec_.take().expect("string 子解码器存在");
                                    decoder.name_ = Some(
                                        child
                                            .try_into_output()
                                            .unwrap_or_else(|_| panic!("string 输出必须可取")),
                                    );
                                }
                                _ => {
                                    let child =
                                        decoder.data_dec_.take().expect("bytes 子解码器存在");
                                    decoder.data_ = Some(
                                        child
                                            .try_into_output()
                                            .unwrap_or_else(|_| panic!("bytes 输出必须可取")),
                                    );
                                }
                            }
                            decoder.stage_ = if index + 1usize == 3usize {
                                DecodeStage::End
                            } else {
                                DecodeStage::Head(index + 1usize)
                            };
                        }
                        Ok((count, false)) => {
                            read += count;
                            break;
                        }
                        Err(err) => {
                            return Err(decoder.ctx_.rebase_decode(err, read, total_base + read));
                        }
                    }
                }
                DecodeStage::End => {
                    if decoder.end_.is_none() {
                        decoder.end_ = Some(decoder.ctx_.end_struct());
                    }
                    let Some(end) = decoder.end_.as_mut() else {
                        break;
                    };
                    match drive_decode_token_(end, &rx[read..]) {
                        Ok((count, true)) => {
                            read += count;
                            decoder.end_ = None;
                            decoder.stage_ = DecodeStage::Done;
                        }
                        Ok((count, false)) => {
                            read += count;
                            break;
                        }
                        Err(err) => {
                            return Err(decoder.ctx_.rebase_decode(err, read, total_base + read));
                        }
                    }
                }
                DecodeStage::Done => {
                    decoder.total_ += read;
                    return Ok(DecodeMachineStatus::Success {
                        read,
                        sum: decoder.total_,
                    });
                }
            }
        }
        decoder.total_ += read;
        let needed = match decoder.stage_ {
            DecodeStage::Begin | DecodeStage::Head(_) | DecodeStage::End => 1usize,
            DecodeStage::Value(_) | DecodeStage::Done => 0usize,
        };
        Ok(DecodeMachineStatus::Progress { read, needed })
    }
}

impl TrDecodable for Sample {
    type Decoder<C: TrDecodeCtx> = SampleDecoder<C>;

    fn decode<C: TrDecodeCtx>(ctx: C) -> Self::Decoder<C> {
        SampleDecoder::new_(ctx)
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 驱动与测试
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

fn encode_sync_1byte_(sample: &Sample) -> Vec<u8> {
    let mut encoder = Sample::encode(sample, JsonEncodeCtx::new());
    let mut machine = encoder.machine();
    let mut out = Vec::new();
    loop {
        let mut tx = [0u8; 1usize];
        match machine.feed(&mut tx).expect("编码不应失败") {
            EncodeMachineStatus::Progress { written, .. } => {
                assert!(written > 0usize, "1 字节窗口下编码必须前进");
                out.extend_from_slice(&tx[..written]);
            }
            EncodeMachineStatus::Success { written, .. } => {
                out.extend_from_slice(&tx[..written]);
                return out;
            }
        }
    }
}

fn decode_sync_1byte_(bytes: &[u8]) -> Result<Sample, json_denco::JsonDecodeError> {
    let mut decoder = Sample::decode(JsonDecodeCtx::new());
    let mut machine = decoder.machine();
    let mut pos = 0usize;
    loop {
        let end = (pos + 1usize).min(bytes.len());
        match machine.feed(&bytes[pos..end])? {
            DecodeMachineStatus::Progress { read, .. } => {
                if read == 0usize && end < bytes.len() {
                    panic!("输入未耗尽时解码必须前进");
                }
                pos += read;
            }
            DecodeMachineStatus::Success { .. } => {
                return Ok(decoder
                    .try_into_output()
                    .unwrap_or_else(|_| panic!("Success 后必须能取走输出")));
            }
        }
    }
}

fn block_on_<F>(fut: F) -> F::Output
where
    F: core::future::Future,
{
    let mut fut = core::pin::pin!(fut);
    let waker = core::task::Waker::noop();
    let mut cx = core::task::Context::from_waker(waker);
    for _ in 0..1024usize {
        if let core::task::Poll::Ready(output) = fut.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future 在 1024 次轮询内仍未就绪");
}

/// 验证手写 `Sample` 状态机在 1 字节窗口下的 JSON 往返。
/// Verify the handwritten `Sample` machines round-trip JSON with a 1-byte window.
///
/// - 测试目标 / Goal：父状态机按 `Begin -> Head -> Value -> ... -> End` 推进
///   子编码器/子解码器，`JsonEncodeCtx` / `JsonDecodeCtx` 提供全部 JSON 字节。
///   / The parent machine drives children through the field stages while the
///   contexts provide every JSON byte.
/// - 测试手段 / Method：编码窗口与解码窗口都固定为 1 字节；字段值为
///   `id = 42`、`name = "hello"`、`data = [1,2,3]`。
///   / Both encode and decode windows are one byte; the value is `id = 42`,
///   `name = "hello"`, `data = [1,2,3]`.
/// - 判定标准 / Criteria：编码字节等于紧凑 JSON，解码结果等于原值。
///   / The encoded bytes equal compact JSON and decoding returns the original.
#[test]
fn sample_json_roundtrip_1byte_() {
    let sample = Sample {
        id: 42u64,
        name: String::from_str_in("hello", Global),
        data: vec![1u8, 2u8, 3u8],
    };

    let bytes = encode_sync_1byte_(&sample);
    assert_eq!(bytes, br#"{"id":42,"name":"hello","data":[1,2,3]}"#);

    let decoded = decode_sync_1byte_(&bytes).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(decoded, sample);
}

/// 验证结构体尾 token 错误被父机重定位到绝对输入偏移。
/// Verify a struct-end token error is rebased to the absolute input offset.
///
/// - 测试目标 / Goal：子 token machine 的 `read` 是窗口内偏移，父机通过
///   `rebase_decode` 换算为绝对偏移。
///   / The child token reports a window-local `read`; the parent rebases it.
/// - 测试手段 / Method：把合法 JSON 的最后一个 `}` 改成 `x`，用 1 字节窗口解码。
///   / Replace the final `}` with `x` and decode with a 1-byte window.
/// - 判定标准 / Criteria：返回 `Err`，`sum` 等于非法字节之前的总字节数。
///   / The result is `Err` with `sum` equal to the byte count before the bad byte.
#[test]
fn sample_json_end_token_error_is_rebased_() {
    let sample = Sample {
        id: 7u64,
        name: String::from_str_in("x", Global),
        data: vec![9u8],
    };
    let mut bytes = encode_sync_1byte_(&sample);
    let last = bytes.len() - 1usize;
    bytes[last] = b'x';

    let err = decode_sync_1byte_(&bytes).expect_err("非法结尾必须失败");
    assert_eq!(err.sum(), last);
}

/// 验证同一个手写状态机同时服务同步与异步驱动。
/// Verify the same handwritten machines serve sync and async drivers.
///
/// - 测试目标 / Goal：`SampleEncoder` / `SampleDecoder` 不感知 IO 模型；同步
///   1 字节窗口与异步 `TrBuffRead` / `TrBuffWrite` 得到相同字节与相同值。
///   / `SampleEncoder` / `SampleDecoder` are IO-agnostic; the sync 1-byte path
///   and the async buffered path agree on bytes and values.
/// - 测试手段 / Method：同步侧各跑一遍；异步侧用 `SliceBuffWrite` /
///   `SliceBuffRead` 与同一个 `block_on_`。
///   / Run the sync path, then the async path with `SliceBuffWrite` /
///   `SliceBuffRead`.
/// - 判定标准 / Criteria：异步字节等于同步字节，异步解码结果等于原值。
///   / Async bytes equal sync bytes and the async decode returns the original.
#[test]
fn sample_json_sync_async_share_machine_() {
    let sample = Sample {
        id: 5u64,
        name: String::from_str_in("sync", Global),
        data: vec![4u8, 5u8],
    };
    let sync_bytes = encode_sync_1byte_(&sample);

    let mut async_encoder = Sample::encode(&sample, JsonEncodeCtx::new());
    let mut async_buf = [0u8; 64usize];
    let mut async_writer = SliceBuffWrite::new(&mut async_buf[..]);
    let sum = block_on_(encode_async_(
        &mut async_encoder,
        &mut async_writer,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(&async_buf[..sum], sync_bytes.as_slice());

    let mut async_reader = SliceBuffRead::new(sync_bytes.as_slice());
    let decoded = block_on_(decode_async_(
        Sample::decode(JsonDecodeCtx::new()),
        &mut async_reader,
        NonCancellableToken::new(),
    ))
    .unwrap_or_else(|err| panic!("{err:?}"));
    assert_eq!(decoded, sample);
}
