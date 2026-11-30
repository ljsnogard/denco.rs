//! 解码方向：类型层 [`Decode`]、格式层 [`Decoder`]，以及 allocator 投影。
//!
//! 与 v0.1 的关键差异：
//!
//! - 类型层是同步的、无 future、无取消令牌；
//! - 输入是 [`Input`] 字节窗口，格式层不持有 I/O；
//! - 结果只借用 arena（`'a`），不借用输入字节，因此帧缓冲可以在解码完成后
//!   立即复用。

use alloc::{
    alloc::{Allocator, AllocatorClone, Global},
    boxed::Box,
    collections::BTreeMap,
    string::String,
    vec::Vec,
};
use core::fmt;

use crate::{
    buf::Input,
    error::{Error, FormatError},
};

/// 从解码上下文（arena）取得容器 / 字符串 allocator。
///
/// 容器类型里的 `A` 必须是具体类型，而解码上下文只提供 `&'a Ctx`。本 trait
/// 把「如何得到 `A`」抽出来，使同一个容器实现同时覆盖：
///
/// - `A = Global`：容器与 arena 无关；
/// - `A = &'a Ctx`：容器借用同一个 arena。
///
/// 这与 v0.1 的 `TrAllocSource` 目的相同，但上下文是具体的 arena 类型，
/// 不再需要 `TrArena` 抽象。
pub trait AllocFor<'a, A> {
    /// 从 `self` 取得 allocator 实例。
    fn alloc_for(&'a self) -> A;
}

impl<'a, Ctx> AllocFor<'a, Global> for Ctx {
    fn alloc_for(&'a self) -> Global {
        Global
    }
}

impl<'a, Ctx> AllocFor<'a, &'a Ctx> for Ctx {
    fn alloc_for(&'a self) -> &'a Ctx {
        self
    }
}

/// arena 分配失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArenaError;

impl fmt::Display for ArenaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("arena allocation failed")
    }
}

impl core::error::Error for ArenaError {}

/// 能为字节切片 / 字符串划出 arena 空间的分配器。
///
/// 这是 v0.2 对 v0.1 `TrArena` 的收窄：只保留「把字节复制进 arena 并交出
/// 借用结果」这一必要能力，不再抽象「值 → `Ref<T>`」。`&'a str` / `&'a [u8]`
/// 的解码依赖本 trait；`String<&'a A>` / `Vec<T, &'a A>` 则直接通过
/// [`AllocFor`] 拿到 `&'a A`，不需要本 trait。
pub trait ArenaBytes {
    /// 把 `value` 复制进 arena，返回与 arena 同寿命的切片。
    ///
    /// # 编译期约束 / Compile-time requirement
    ///
    /// 没有 arena 的上下文（例如 `()`）不实现本 trait，因此 `&str` / `&[u8]`
    /// 字段在该上下文下没有 `Decode` 实现：
    ///
    /// ```compile_fail
    /// use v02_core::de::Decode;
    ///
    /// fn assert_decodable<'a, T: Decode<'a, ()>>() {}
    ///
    /// assert_decodable::<&'static str>();
    /// ```
    ///
    /// 这使「借用 arena 的字段必须提供 arena」成为编译期契约，而不是运行时错误。
    fn alloc_bytes<'a>(&'a self, value: &[u8]) -> Result<&'a [u8], ArenaError>;

    /// 把 `value` 复制进 arena，返回与 arena 同寿命的字符串。
    fn alloc_str<'a>(&'a self, value: &str) -> Result<&'a str, ArenaError>;
}

/// 可以从格式解码出来的类型。
///
/// `'a` 是结果借用 arena 的寿命；输入寿命 `'i` 是方法级泛型，与 `'a` 无关。
/// 因此结果**不能**借用输入字节，只能拥有数据或借用 arena。这样帧缓冲在
/// 解码结束后可以立即复用，同时保持「一次解码、无中间 DOM」。
pub trait Decode<'a, Ctx>: Sized {
    /// 从 `decoder` / `input` 解出 `Self`。
    ///
    /// # Errors
    ///
    /// 输入不完整、格式不合法或 arena 分配失败时返回错误。
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>>;
}

/// 格式解码器：从 [`Input`] 读取值的 sans-io 状态机。
///
/// 实现者只操作内存窗口，不持有 I/O 句柄。复合值通过 [`SeqDecoder`] /
/// [`MapDecoder`] / [`StructDecoder`] / [`EnumDecoder`] 这些子状态机推进。
pub trait Decoder<'i>: Sized {
    /// 格式自己的错误类型。
    type Error: FormatError;

    /// 解码 `bool`。
    fn decode_bool(&mut self, input: &mut Input<'i>) -> Result<bool, Error<Self::Error>>;

    /// 解码 `u64`。
    fn decode_u64(&mut self, input: &mut Input<'i>) -> Result<u64, Error<Self::Error>>;

    /// 解码 `i64`。
    fn decode_i64(&mut self, input: &mut Input<'i>) -> Result<i64, Error<Self::Error>>;

    /// 解码 `f64`。
    fn decode_f64(&mut self, input: &mut Input<'i>) -> Result<f64, Error<Self::Error>>;

    /// 解码 UTF-8 字符串，返回借用输入窗口的切片。
    fn decode_str(&mut self, input: &mut Input<'i>) -> Result<&'i str, Error<Self::Error>>;

    /// 解码字节串，返回借用输入窗口的切片。
    fn decode_bytes(&mut self, input: &mut Input<'i>) -> Result<&'i [u8], Error<Self::Error>>;

    /// 检查并消费 `None` / null / nil；不是空值时返回 `false` 且不消费。
    fn decode_none(&mut self, input: &mut Input<'i>) -> Result<bool, Error<Self::Error>>;

    /// 解码 `()`。
    fn decode_unit(&mut self, input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        if self.decode_none(input)? {
            Ok(())
        } else {
            Err(Error::custom("expected unit"))
        }
    }

    /// 解码 `u8`；默认从 `u64` 转换并检查范围。
    fn decode_u8(&mut self, input: &mut Input<'i>) -> Result<u8, Error<Self::Error>> {
        let value = self.decode_u64(input)?;
        value
            .try_into()
            .map_err(|_| Error::custom("u8 out of range"))
    }

    /// 解码 `u16`；默认从 `u64` 转换并检查范围。
    fn decode_u16(&mut self, input: &mut Input<'i>) -> Result<u16, Error<Self::Error>> {
        let value = self.decode_u64(input)?;
        value
            .try_into()
            .map_err(|_| Error::custom("u16 out of range"))
    }

    /// 解码 `u32`；默认从 `u64` 转换并检查范围。
    fn decode_u32(&mut self, input: &mut Input<'i>) -> Result<u32, Error<Self::Error>> {
        let value = self.decode_u64(input)?;
        value
            .try_into()
            .map_err(|_| Error::custom("u32 out of range"))
    }

    /// 解码 `i8`；默认从 `i64` 转换并检查范围。
    fn decode_i8(&mut self, input: &mut Input<'i>) -> Result<i8, Error<Self::Error>> {
        let value = self.decode_i64(input)?;
        value
            .try_into()
            .map_err(|_| Error::custom("i8 out of range"))
    }

    /// 解码 `i16`；默认从 `i64` 转换并检查范围。
    fn decode_i16(&mut self, input: &mut Input<'i>) -> Result<i16, Error<Self::Error>> {
        let value = self.decode_i64(input)?;
        value
            .try_into()
            .map_err(|_| Error::custom("i16 out of range"))
    }

    /// 解码 `i32`；默认从 `i64` 转换并检查范围。
    fn decode_i32(&mut self, input: &mut Input<'i>) -> Result<i32, Error<Self::Error>> {
        let value = self.decode_i64(input)?;
        value
            .try_into()
            .map_err(|_| Error::custom("i32 out of range"))
    }

    /// 解码 `f32`；默认从 `f64` 转换。
    fn decode_f32(&mut self, input: &mut Input<'i>) -> Result<f32, Error<Self::Error>> {
        Ok(self.decode_f64(input)? as f32)
    }

    /// 解码 `u128`；默认不支持。
    fn decode_u128(&mut self, _input: &mut Input<'i>) -> Result<u128, Error<Self::Error>> {
        Err(Error::custom("u128 is not supported by this format"))
    }

    /// 解码 `i128`；默认不支持。
    fn decode_i128(&mut self, _input: &mut Input<'i>) -> Result<i128, Error<Self::Error>> {
        Err(Error::custom("i128 is not supported by this format"))
    }

    /// 解码单元结构体。
    fn decode_unit_struct(
        &mut self,
        input: &mut Input<'i>,
        _name: &'static str,
    ) -> Result<(), Error<Self::Error>> {
        self.decode_unit(input)
    }

    /// 解码 newtype 结构体；默认直接解码内层值。
    fn decode_newtype_struct<'a, T: Decode<'a, Ctx>, Ctx>(
        &mut self,
        input: &mut Input<'i>,
        _name: &'static str,
        arena: &'a Ctx,
    ) -> Result<T, Error<Self::Error>> {
        T::decode(self, input, arena)
    }

    /// 开始解码序列。
    fn decode_seq<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
    ) -> Result<SeqDecoder<'d, 'i, Self>, Error<Self::Error>>;

    /// 开始解码映射。
    fn decode_map<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
    ) -> Result<MapDecoder<'d, 'i, Self>, Error<Self::Error>>;

    /// 开始解码结构体。
    fn decode_struct<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
        _name: &'static str,
    ) -> Result<StructDecoder<'d, 'i, Self>, Error<Self::Error>>;

    /// 开始解码枚举。
    fn decode_enum<'d>(
        &'d mut self,
        input: &'d mut Input<'i>,
        _name: &'static str,
    ) -> Result<EnumDecoder<'d, 'i, Self>, Error<Self::Error>>;

    /// 读取结构体字段名 / 枚举变体名（映射键），并消费键值分隔符。
    fn decode_field_name(&mut self, input: &mut Input<'i>) -> Result<&'i str, Error<Self::Error>>;

    /// 消费映射键与值之间的分隔符。
    ///
    /// 默认实现不消费任何字节；JSON 这类需要 `:` 的格式覆盖本方法。
    fn decode_key_separator(&mut self, _input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        Ok(())
    }

    /// 判断序列是否还有元素；仅用于长度未知的格式。
    ///
    /// 默认返回 `true`；定长格式由 [`SeqDecoder`] 自己用长度判断，不会调用
    /// 本方法。
    fn seq_has_next(&mut self, _input: &mut Input<'i>) -> Result<bool, Error<Self::Error>> {
        Ok(true)
    }

    /// 判断映射是否还有键值对；仅用于长度未知的格式。
    fn map_has_next(&mut self, _input: &mut Input<'i>) -> Result<bool, Error<Self::Error>> {
        Ok(true)
    }

    /// 结束序列。
    fn end_seq(&mut self, _input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        Ok(())
    }

    /// 结束映射。
    fn end_map(&mut self, _input: &mut Input<'i>) -> Result<(), Error<Self::Error>> {
        Ok(())
    }

    /// 跳过一个完整的值。
    fn skip_value(&mut self, input: &mut Input<'i>) -> Result<(), Error<Self::Error>>;

    /// 格式是否人类可读；与 serde 的 `is_human_readable` 语义相同。
    fn is_human_readable(&self) -> bool {
        true
    }
}

/// 序列 / 元组解码状态机。
pub struct SeqDecoder<'d, 'i, D: Decoder<'i>> {
    decoder_: &'d mut D,
    input_: &'d mut Input<'i>,
    remaining_: Option<usize>,
}

impl<'d, 'i, D: Decoder<'i>> SeqDecoder<'d, 'i, D> {
    /// 由格式实现构造；`remaining` 是已知元素数（未知时为 `None`）。
    pub fn new(
        decoder: &'d mut D,
        input: &'d mut Input<'i>,
        remaining: Option<usize>,
    ) -> Self {
        Self {
            decoder_: decoder,
            input_: input,
            remaining_: remaining,
        }
    }

    /// 已知元素数；长度未知的格式返回 `None`。
    ///
    /// 容器实现可以用它预分配精确容量，避免增长时的重复分配。
    pub fn size_hint(&self) -> Option<usize> {
        self.remaining_
    }

    /// 解码下一个元素；容器结束时返回 `None`。
    ///
    /// # Errors
    ///
    /// 输入不完整或格式不合法时返回错误。
    pub fn next_element<'a, T: Decode<'a, Ctx>, Ctx>(
        &mut self,
        arena: &'a Ctx,
    ) -> Result<Option<T>, Error<D::Error>> {
        match &mut self.remaining_ {
            Some(0) => return Ok(None),
            Some(remaining) => {
                *remaining -= 1;
            }
            None => {
                if !self.decoder_.seq_has_next(self.input_)? {
                    return Ok(None);
                }
            }
        }
        T::decode(self.decoder_, self.input_, arena).map(Some)
    }

    /// 结束序列。
    ///
    /// # Errors
    ///
    /// 输入不合法时返回错误。
    pub fn finish(self) -> Result<(), Error<D::Error>> {
        self.decoder_.end_seq(self.input_)
    }
}

/// 映射解码状态机。
pub struct MapDecoder<'d, 'i, D: Decoder<'i>> {
    decoder_: &'d mut D,
    input_: &'d mut Input<'i>,
    remaining_: Option<usize>,
    pending_: bool,
}

impl<'d, 'i, D: Decoder<'i>> MapDecoder<'d, 'i, D> {
    /// 由格式实现构造；`remaining` 是已知键值对数（未知时为 `None`）。
    pub fn new(
        decoder: &'d mut D,
        input: &'d mut Input<'i>,
        remaining: Option<usize>,
    ) -> Self {
        Self {
            decoder_: decoder,
            input_: input,
            remaining_: remaining,
            pending_: false,
        }
    }

    /// 解码下一个键；映射结束时返回 `None`。
    ///
    /// # Errors
    ///
    /// 输入不完整或格式不合法时返回错误。
    pub fn next_key<'a, K: Decode<'a, Ctx>, Ctx>(
        &mut self,
        arena: &'a Ctx,
    ) -> Result<Option<K>, Error<D::Error>> {
        if self.pending_ {
            return Err(Error::custom("map value is still pending"));
        }
        match &mut self.remaining_ {
            Some(0) => return Ok(None),
            Some(remaining) => {
                *remaining -= 1;
            }
            None => {
                if !self.decoder_.map_has_next(self.input_)? {
                    return Ok(None);
                }
            }
        }
        self.pending_ = true;
        let key = K::decode(self.decoder_, self.input_, arena)?;
        self.decoder_.decode_key_separator(self.input_)?;
        Ok(Some(key))
    }

    /// 解码当前键对应的值。
    ///
    /// # Errors
    ///
    /// 没有待解码的值、输入不完整或格式不合法时返回错误。
    pub fn next_value<'a, V: Decode<'a, Ctx>, Ctx>(
        &mut self,
        arena: &'a Ctx,
    ) -> Result<V, Error<D::Error>> {
        if !self.pending_ {
            return Err(Error::custom("map value has no pending key"));
        }
        self.pending_ = false;
        V::decode(self.decoder_, self.input_, arena)
    }

    /// 解码一个完整的键值对；映射结束时返回 `None`。
    ///
    /// # Errors
    ///
    /// 键或值不合法、输入不完整时返回错误。
    pub fn next_entry<'a, K: Decode<'a, Ctx>, V: Decode<'a, Ctx>, Ctx>(
        &mut self,
        arena: &'a Ctx,
    ) -> Result<Option<(K, V)>, Error<D::Error>> {
        let Some(key) = self.next_key(arena)? else {
            return Ok(None);
        };
        let value = self.next_value(arena)?;
        Ok(Some((key, value)))
    }

    /// 跳过一个映射条目。
    ///
    /// # Errors
    ///
    /// 没有待跳过的值或输入不合法时返回错误。
    pub fn skip_value(&mut self) -> Result<(), Error<D::Error>> {
        if !self.pending_ {
            return Err(Error::custom("map value has no pending key"));
        }
        self.pending_ = false;
        self.decoder_.skip_value(self.input_)
    }

    /// 结束映射。
    ///
    /// # Errors
    ///
    /// 还有未消费的值或输入不合法时返回错误。
    pub fn finish(self) -> Result<(), Error<D::Error>> {
        if self.pending_ {
            return Err(Error::custom("map has a pending value"));
        }
        self.decoder_.end_map(self.input_)
    }
}

/// 结构体解码状态机。
///
/// 结构体按「字段名 → 值」的顺序推进：先 [`Self::next_field`] 取字段名，
/// 再 [`Self::decode_field`] 或 [`Self::skip_field`] 消费值。
pub struct StructDecoder<'d, 'i, D: Decoder<'i>> {
    decoder_: &'d mut D,
    input_: &'d mut Input<'i>,
    remaining_: Option<usize>,
    pending_: bool,
}

impl<'d, 'i, D: Decoder<'i>> StructDecoder<'d, 'i, D> {
    /// 由格式实现构造；`remaining` 是已知字段数（未知时为 `None`）。
    pub fn new(
        decoder: &'d mut D,
        input: &'d mut Input<'i>,
        remaining: Option<usize>,
    ) -> Self {
        Self {
            decoder_: decoder,
            input_: input,
            remaining_: remaining,
            pending_: false,
        }
    }

    /// 读取下一个字段名；结构体结束时返回 `None`。
    ///
    /// # Errors
    ///
    /// 还有未消费的值、输入不完整或格式不合法时返回错误。
    pub fn next_field(&mut self) -> Result<Option<&'i str>, Error<D::Error>> {
        if self.pending_ {
            return Err(Error::custom("struct field value is still pending"));
        }
        match &mut self.remaining_ {
            Some(0) => return Ok(None),
            Some(remaining) => {
                *remaining -= 1;
            }
            None => {
                if !self.decoder_.map_has_next(self.input_)? {
                    return Ok(None);
                }
            }
        }
        let name = self.decoder_.decode_field_name(self.input_)?;
        self.pending_ = true;
        Ok(Some(name))
    }

    /// 解码当前字段的值。
    ///
    /// # Errors
    ///
    /// 没有待解码的字段、输入不完整或格式不合法时返回错误。
    pub fn decode_field<'a, T: Decode<'a, Ctx>, Ctx>(
        &mut self,
        arena: &'a Ctx,
    ) -> Result<T, Error<D::Error>> {
        if !self.pending_ {
            return Err(Error::custom("struct field has no pending name"));
        }
        self.pending_ = false;
        T::decode(self.decoder_, self.input_, arena)
    }

    /// 跳过当前字段的值。
    ///
    /// # Errors
    ///
    /// 没有待跳过的字段或输入不合法时返回错误。
    pub fn skip_field(&mut self) -> Result<(), Error<D::Error>> {
        if !self.pending_ {
            return Err(Error::custom("struct field has no pending name"));
        }
        self.pending_ = false;
        self.decoder_.skip_value(self.input_)
    }

    /// 结束结构体。
    ///
    /// # Errors
    ///
    /// 还有未消费的字段或输入不合法时返回错误。
    pub fn finish(self) -> Result<(), Error<D::Error>> {
        if self.pending_ {
            return Err(Error::custom("struct has a pending field"));
        }
        self.decoder_.end_map(self.input_)
    }
}

/// 枚举解码状态机。
///
/// 枚举在线路上表示为「标签数组」：第一个元素是变体名，后续元素是负载。
/// 本状态机是 [`SeqDecoder`] 的薄包装：
///
/// - [`Self::variant_name`] 消费第一个元素（字符串）；
/// - [`Self::decode_unit`] 要求没有剩余元素；
/// - [`Self::decode_newtype`] / [`Self::next_value`] 消费一个负载元素；
/// - [`Self::finish`] 结束数组。
///
/// 这样 unit / newtype / tuple 变体都不需要知道具体格式的 map 表示。
pub struct EnumDecoder<'d, 'i, D: Decoder<'i>> {
    sequence_: SeqDecoder<'d, 'i, D>,
}

impl<'d, 'i, D: Decoder<'i>> EnumDecoder<'d, 'i, D> {
    /// 由格式实现构造。
    pub fn new(sequence: SeqDecoder<'d, 'i, D>) -> Self {
        Self { sequence_: sequence }
    }

    /// 读取变体名。
    ///
    /// # Errors
    ///
    /// 数组为空、元素不是字符串或输入不完整时返回错误。
    pub fn variant_name(&mut self) -> Result<&'i str, Error<D::Error>> {
        if let Some(remaining) = &mut self.sequence_.remaining_ {
            if *remaining == 0 {
                return Err(Error::custom("enum is missing a variant name"));
            }
            *remaining -= 1;
        } else if !self
            .sequence_
            .decoder_
            .seq_has_next(self.sequence_.input_)?
        {
            return Err(Error::custom("enum is missing a variant name"));
        }
        self.sequence_
            .decoder_
            .decode_str(self.sequence_.input_)
    }

    /// 读取变体索引（不支持索引的格式应返回错误）。
    ///
    /// # Errors
    ///
    /// 格式不支持索引时返回错误。
    pub fn variant_index(&mut self) -> Result<u32, Error<D::Error>> {
        Err(Error::custom("enum variant index is not supported"))
    }

    /// 解码一个负载元素（newtype 变体）。
    ///
    /// # Errors
    ///
    /// 没有剩余元素或输入不完整时返回错误。
    pub fn decode_newtype<'a, T: Decode<'a, Ctx>, Ctx>(
        &mut self,
        arena: &'a Ctx,
    ) -> Result<T, Error<D::Error>> {
        self.sequence_
            .next_element(arena)?
            .ok_or_else(|| Error::custom("enum variant is missing a payload"))
    }

    /// 解码一个负载元素。
    ///
    /// # Errors
    ///
    /// 没有剩余元素或输入不完整时返回错误。
    pub fn next_value<'a, T: Decode<'a, Ctx>, Ctx>(
        &mut self,
        arena: &'a Ctx,
    ) -> Result<T, Error<D::Error>> {
        self.sequence_
            .next_element(arena)?
            .ok_or_else(|| Error::custom("enum variant is missing a payload"))
    }

    /// 消费 unit 变体：要求没有剩余元素。
    ///
    /// # Errors
    ///
    /// 仍然存在负载元素或输入不完整时返回错误。
    pub fn decode_unit(&mut self) -> Result<(), Error<D::Error>> {
        if self
            .sequence_
            .next_element::<IgnoredAny, ()>(&())?
            .is_some()
        {
            return Err(Error::custom("unit variant unexpectedly has a payload"));
        }
        Ok(())
    }

    /// 跳过一个负载元素。
    ///
    /// # Errors
    ///
    /// 没有剩余元素或输入不完整时返回错误。
    pub fn skip_payload(&mut self) -> Result<(), Error<D::Error>> {
        self.sequence_
            .next_element::<IgnoredAny, ()>(&())?;
        Ok(())
    }

    /// 结束枚举数组。
    ///
    /// # Errors
    ///
    /// 输入不合法时返回错误。
    pub fn finish(self) -> Result<(), Error<D::Error>> {
        self.sequence_.finish()
    }
}

/// 不使用 arena 的解码上下文。
///
/// 它只满足 `AllocFor<'a, Global>`，因此 `Vec<T>` / `String<Global>` 等 owned
/// 类型可用；`&str` / `&[u8]` 需要 [`ArenaBytes`]，在 `NoArena` 下没有
/// `Decode` 实现。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoArena;

/// 表示「跳过这个值」的占位类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IgnoredAny;

impl<'a, Ctx> Decode<'a, Ctx> for IgnoredAny {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        decoder.skip_value(input)?;
        Ok(Self)
    }
}

//-- ---- 基础类型实现 ---------------------------------------------------------

macro_rules! impl_decode_unsigned {
    ($($ty:ty => $method:ident),* $(,)?) => {
        $(
            impl<'a, Ctx> Decode<'a, Ctx> for $ty {
                fn decode<'i, D: Decoder<'i>>(
                    decoder: &mut D,
                    input: &mut Input<'i>,
                    _arena: &'a Ctx,
                ) -> Result<Self, Error<D::Error>> {
                    decoder.$method(input)
                }
            }
        )*
    };
}

impl_decode_unsigned! {
    u8 => decode_u8,
    u16 => decode_u16,
    u32 => decode_u32,
    u64 => decode_u64,
    u128 => decode_u128,
}

macro_rules! impl_decode_signed {
    ($($ty:ty => $method:ident),* $(,)?) => {
        $(
            impl<'a, Ctx> Decode<'a, Ctx> for $ty {
                fn decode<'i, D: Decoder<'i>>(
                    decoder: &mut D,
                    input: &mut Input<'i>,
                    _arena: &'a Ctx,
                ) -> Result<Self, Error<D::Error>> {
                    decoder.$method(input)
                }
            }
        )*
    };
}

impl_decode_signed! {
    i8 => decode_i8,
    i16 => decode_i16,
    i32 => decode_i32,
    i64 => decode_i64,
    i128 => decode_i128,
}

impl<'a, Ctx> Decode<'a, Ctx> for bool {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        decoder.decode_bool(input)
    }
}

impl<'a, Ctx> Decode<'a, Ctx> for f32 {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        decoder.decode_f32(input)
    }
}

impl<'a, Ctx> Decode<'a, Ctx> for f64 {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        decoder.decode_f64(input)
    }
}

impl<'a, Ctx> Decode<'a, Ctx> for () {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        decoder.decode_unit(input)
    }
}

impl<'a, Ctx> Decode<'a, Ctx> for String {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        let value = decoder.decode_str(input)?;
        Ok(String::from(value))
    }
}

impl<'a, Ctx: ArenaBytes> Decode<'a, Ctx> for &'a str {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        let value = decoder.decode_str(input)?;
        arena
            .alloc_str(value)
            .map_err(|_| Error::custom("arena string allocation failed"))
    }
}

impl<'a, Ctx: ArenaBytes> Decode<'a, Ctx> for &'a [u8] {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        let value = decoder.decode_bytes(input)?;
        arena
            .alloc_bytes(value)
            .map_err(|_| Error::custom("arena bytes allocation failed"))
    }
}

impl<'a, Ctx, T: Decode<'a, Ctx>> Decode<'a, Ctx> for Option<T> {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        if decoder.decode_none(input)? {
            Ok(None)
        } else {
            T::decode(decoder, input, arena).map(Some)
        }
    }
}

impl<'a, Ctx, T, A> Decode<'a, Ctx> for Vec<T, A>
where
    A: Allocator,
    Ctx: AllocFor<'a, A>,
    T: Decode<'a, Ctx>,
{
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        let allocator = arena.alloc_for();
        let mut decoder = decoder.decode_seq(input)?;
        let mut values = match decoder.size_hint() {
            Some(capacity) => Vec::with_capacity_in(capacity, allocator),
            None => Vec::new_in(allocator),
        };
        while let Some(value) = decoder.next_element(arena)? {
            values.push(value);
        }
        decoder.finish()?;
        Ok(values)
    }
}

impl<'a, Ctx, T, A> Decode<'a, Ctx> for Box<T, A>
where
    A: Allocator,
    Ctx: AllocFor<'a, A>,
    T: Decode<'a, Ctx>,
{
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        let value = T::decode(decoder, input, arena)?;
        let allocator = arena.alloc_for();
        Ok(Box::new_in(value, allocator))
    }
}

impl<'a, Ctx, A> Decode<'a, Ctx> for abs_str::str_alloc::String<A>
where
    A: Allocator,
    Ctx: AllocFor<'a, A>,
{
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        let value = decoder.decode_str(input)?;
        let allocator = arena.alloc_for();
        Ok(abs_str::str_alloc::String::from_str_in(value, allocator))
    }
}

impl<'a, Ctx, T> Decode<'a, Ctx> for core::marker::PhantomData<T> {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        decoder.decode_unit(input)?;
        Ok(core::marker::PhantomData)
    }
}

macro_rules! impl_decode_tuple {
    ($($name:ident),+) => {
        #[allow(non_snake_case)]
        impl<'a, Ctx, $($name: Decode<'a, Ctx>),+> Decode<'a, Ctx> for ($($name,)+) {
            #[allow(non_snake_case)]
            fn decode<'i, __D: Decoder<'i>>(
                decoder: &mut __D,
                input: &mut Input<'i>,
                arena: &'a Ctx,
            ) -> Result<Self, Error<__D::Error>> {
                let mut sequence = decoder.decode_seq(input)?;
                $(
                    let $name = sequence
                        .next_element(arena)?
                        .ok_or_else(|| Error::custom("tuple has too few elements"))?;
                )+
                sequence.finish()?;
                Ok(($($name,)+))
            }
        }
    };
}

impl_decode_tuple!(A);
impl_decode_tuple!(A, B);
impl_decode_tuple!(A, B, C);
impl_decode_tuple!(A, B, C, D);


impl<'a, Ctx, K, V, A> Decode<'a, Ctx> for BTreeMap<K, V, A>
where
    A: Allocator + AllocatorClone,
    Ctx: AllocFor<'a, A>,
    K: Decode<'a, Ctx> + Ord,
    V: Decode<'a, Ctx>,
{
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        let allocator = arena.alloc_for();
        let mut map = BTreeMap::new_in(allocator);
        let mut decoder = decoder.decode_map(input)?;
        while let Some((key, value)) = decoder.next_entry(arena)? {
            map.insert(key, value);
        }
        decoder.finish()?;
        Ok(map)
    }
}

impl<'a, Ctx> Decode<'a, Ctx> for char {
    fn decode<'i, D: Decoder<'i>>(
        decoder: &mut D,
        input: &mut Input<'i>,
        _arena: &'a Ctx,
    ) -> Result<Self, Error<D::Error>> {
        let text = decoder.decode_str(input)?;
        let mut characters = text.chars();
        match (characters.next(), characters.next()) {
            (Some(character), None) => Ok(character),
            _ => Err(Error::custom("expected exactly one character")),
        }
    }
}
