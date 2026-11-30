//! 编码方向：类型层 [`Encode`] 与格式层 [`Encoder`]。
//!
//! [`Encoder`] 是 sans-io 的格式状态机：它只向 [`Output`] 写字节，不持有
//! 任何 I/O 句柄。复合值通过 [`SeqEncoder`] / [`MapEncoder`] / [`StructEncoder`]
//! 这些子状态机推进；它们同样是纯内存的同步对象。

use alloc::{collections::BTreeMap, string::String};

use crate::{
    buf::Output,
    error::{Error, FormatError},
};

/// 一个可以被编码到任意格式的值。
///
/// 实现者只依赖 [`Encoder`] 的语义方法，不知道目标格式、输出设备或异步运行时。
pub trait Encode {
    /// 把 `self` 编码到 `encoder`。
    ///
    /// # Errors
    ///
    /// 输出窗口不足时返回 [`Error::OutputFull`]；格式拒绝该值时返回
    /// [`Error::Format`]。
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>>;
}

/// 格式编码器：把值写成字节的 sans-io 状态机。
///
/// `'o` 是输出窗口的寿命。实现者持有 [`Output`]，所有写入都是同步的；
/// 输出满时返回 [`Error::OutputFull`]，由驱动层扩容后重试。
///
/// # Errors
///
/// 所有方法在输出窗口不足或格式拒绝该值时返回 [`Error`]。
pub trait Encoder<'o>: Sized {
    /// 格式自己的错误类型。
    type Error: FormatError;

    /// 访问输出窗口。
    fn output(&mut self) -> &mut Output<'o>;

    /// 编码 `bool`。
    fn encode_bool(&mut self, value: bool) -> Result<(), Error<Self::Error>>;

    /// 编码 `u64`。
    fn encode_u64(&mut self, value: u64) -> Result<(), Error<Self::Error>>;

    /// 编码 `i64`。
    fn encode_i64(&mut self, value: i64) -> Result<(), Error<Self::Error>>;

    /// 编码 `f64`。
    fn encode_f64(&mut self, value: f64) -> Result<(), Error<Self::Error>>;

    /// 编码 UTF-8 字符串。
    fn encode_str(&mut self, value: &str) -> Result<(), Error<Self::Error>>;

    /// 编码字节串。
    fn encode_bytes(&mut self, value: &[u8]) -> Result<(), Error<Self::Error>>;

    /// 编码 `None` / null / nil。
    fn encode_none(&mut self) -> Result<(), Error<Self::Error>>;

    /// 编码 `()`。
    fn encode_unit(&mut self) -> Result<(), Error<Self::Error>> {
        self.encode_none()
    }

    /// 编码 `u8`；默认转发到 `u64`。
    fn encode_u8(&mut self, value: u8) -> Result<(), Error<Self::Error>> {
        self.encode_u64(u64::from(value))
    }

    /// 编码 `u16`；默认转发到 `u64`。
    fn encode_u16(&mut self, value: u16) -> Result<(), Error<Self::Error>> {
        self.encode_u64(u64::from(value))
    }

    /// 编码 `u32`；默认转发到 `u64`。
    fn encode_u32(&mut self, value: u32) -> Result<(), Error<Self::Error>> {
        self.encode_u64(u64::from(value))
    }

    /// 编码 `i8`；默认转发到 `i64`。
    fn encode_i8(&mut self, value: i8) -> Result<(), Error<Self::Error>> {
        self.encode_i64(i64::from(value))
    }

    /// 编码 `i16`；默认转发到 `i64`。
    fn encode_i16(&mut self, value: i16) -> Result<(), Error<Self::Error>> {
        self.encode_i64(i64::from(value))
    }

    /// 编码 `i32`；默认转发到 `i64`。
    fn encode_i32(&mut self, value: i32) -> Result<(), Error<Self::Error>> {
        self.encode_i64(i64::from(value))
    }

    /// 编码 `f32`；默认转发到 `f64`。
    fn encode_f32(&mut self, value: f32) -> Result<(), Error<Self::Error>> {
        self.encode_f64(f64::from(value))
    }

    /// 编码 `u128`；默认不支持。
    fn encode_u128(&mut self, _value: u128) -> Result<(), Error<Self::Error>> {
        Err(Error::custom("u128 is not supported by this format"))
    }

    /// 编码 `i128`；默认不支持。
    fn encode_i128(&mut self, _value: i128) -> Result<(), Error<Self::Error>> {
        Err(Error::custom("i128 is not supported by this format"))
    }

    /// 编码单元结构体。
    fn encode_unit_struct(&mut self, _name: &'static str) -> Result<(), Error<Self::Error>> {
        self.encode_unit()
    }

    /// 编码 newtype 结构体；默认直接编码内层值。
    fn encode_newtype_struct<T: Encode + ?Sized>(
        &mut self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Error<Self::Error>> {
        value.encode(self)
    }

    /// 开始编码序列；`len` 是已知长度（可为 `None`）。
    fn encode_seq(
        &mut self,
        len: Option<usize>,
    ) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>>;

    /// 开始编码定长元组。
    fn encode_tuple(&mut self, len: usize) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>>;

    /// 开始编码元组结构体。
    fn encode_tuple_struct(
        &mut self,
        _name: &'static str,
        len: usize,
    ) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>> {
        self.encode_tuple(len)
    }

    /// 开始编码映射。
    fn encode_map(
        &mut self,
        len: Option<usize>,
    ) -> Result<MapEncoder<'_, 'o, Self>, Error<Self::Error>>;

    /// 开始编码结构体。
    fn encode_struct(
        &mut self,
        _name: &'static str,
        len: usize,
    ) -> Result<StructEncoder<'_, 'o, Self>, Error<Self::Error>>;

    /// 编码单元枚举变体。
    fn encode_unit_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
    ) -> Result<(), Error<Self::Error>> {
        Err(Error::custom("unit variants are not supported by this format"))
    }

    /// 编码 newtype 枚举变体。
    fn encode_newtype_variant<T: Encode + ?Sized>(
        &mut self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<(), Error<Self::Error>> {
        Err(Error::custom("newtype variants are not supported by this format"))
    }

    /// 开始编码元组枚举变体。
    fn encode_tuple_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<SeqEncoder<'_, 'o, Self>, Error<Self::Error>> {
        Err(Error::custom("tuple variants are not supported by this format"))
    }

    /// 开始编码结构体枚举变体。
    fn encode_struct_variant(
        &mut self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<StructEncoder<'_, 'o, Self>, Error<Self::Error>> {
        Err(Error::custom("struct variants are not supported by this format"))
    }

    /// 写容器元素之间的分隔符。
    fn write_separator(&mut self) -> Result<(), Error<Self::Error>>;

    /// 写映射键与值之间的分隔符。
    fn write_key_separator(&mut self) -> Result<(), Error<Self::Error>>;

    /// 写结构体字段名（包含字段名与值之间的分隔）。
    fn write_field_name(&mut self, name: &'static str) -> Result<(), Error<Self::Error>>;

    /// 结束序列。
    fn end_seq(&mut self) -> Result<(), Error<Self::Error>>;

    /// 结束映射。
    fn end_map(&mut self) -> Result<(), Error<Self::Error>>;

    /// 结束结构体；默认等同结束映射。
    fn end_struct(&mut self) -> Result<(), Error<Self::Error>> {
        self.end_map()
    }
}

/// 序列 / 元组编码状态机。
pub struct SeqEncoder<'a, 'o, E: Encoder<'o>> {
    encoder_: &'a mut E,
    first_: bool,
    marker_: core::marker::PhantomData<&'o ()>,
}

impl<'a, 'o, E: Encoder<'o>> SeqEncoder<'a, 'o, E> {
    /// 由格式实现构造；`first` 表示当前是否还没有写过元素。
    pub fn new(encoder: &'a mut E, first: bool) -> Self {
        Self {
            encoder_: encoder,
            first_: first,
            marker_: core::marker::PhantomData,
        }
    }

    /// 编码一个元素。
    ///
    /// # Errors
    ///
    /// 输出不足或格式拒绝该值时返回错误。
    pub fn encode_element<T: Encode + ?Sized>(
        &mut self,
        value: &T,
    ) -> Result<(), Error<E::Error>> {
        if !self.first_ {
            self.encoder_.write_separator()?;
        }
        self.first_ = false;
        value.encode(self.encoder_)
    }

    /// 结束序列。
    ///
    /// # Errors
    ///
    /// 输出不足或格式拒绝收尾时返回错误。
    pub fn finish(self) -> Result<(), Error<E::Error>> {
        self.encoder_.end_seq()
    }
}

/// 映射编码状态机。
pub struct MapEncoder<'a, 'o, E: Encoder<'o>> {
    encoder_: &'a mut E,
    first_: bool,
    marker_: core::marker::PhantomData<&'o ()>,
}

impl<'a, 'o, E: Encoder<'o>> MapEncoder<'a, 'o, E> {
    /// 由格式实现构造；`first` 表示当前是否还没有写过键值对。
    pub fn new(encoder: &'a mut E, first: bool) -> Self {
        Self {
            encoder_: encoder,
            first_: first,
            marker_: core::marker::PhantomData,
        }
    }

    /// 编码一个键值对。
    ///
    /// # Errors
    ///
    /// 输出不足或格式拒绝该值时返回错误。
    pub fn encode_entry<K: Encode + ?Sized, V: Encode + ?Sized>(
        &mut self,
        key: &K,
        value: &V,
    ) -> Result<(), Error<E::Error>> {
        if !self.first_ {
            self.encoder_.write_separator()?;
        }
        self.first_ = false;
        key.encode(self.encoder_)?;
        self.encoder_.write_key_separator()?;
        value.encode(self.encoder_)
    }

    /// 结束映射。
    ///
    /// # Errors
    ///
    /// 输出不足或格式拒绝收尾时返回错误。
    pub fn finish(self) -> Result<(), Error<E::Error>> {
        self.encoder_.end_map()
    }
}

/// 结构体编码状态机。
pub struct StructEncoder<'a, 'o, E: Encoder<'o>> {
    encoder_: &'a mut E,
    first_: bool,
    marker_: core::marker::PhantomData<&'o ()>,
}

impl<'a, 'o, E: Encoder<'o>> StructEncoder<'a, 'o, E> {
    /// 由格式实现构造；`first` 表示当前是否还没有写过字段。
    pub fn new(encoder: &'a mut E, first: bool) -> Self {
        Self {
            encoder_: encoder,
            first_: first,
            marker_: core::marker::PhantomData,
        }
    }

    /// 编码一个字段。
    ///
    /// # Errors
    ///
    /// 输出不足或格式拒绝该值时返回错误。
    pub fn encode_field<T: Encode + ?Sized>(
        &mut self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Error<E::Error>> {
        if !self.first_ {
            self.encoder_.write_separator()?;
        }
        self.first_ = false;
        self.encoder_.write_field_name(name)?;
        value.encode(self.encoder_)
    }

    /// 结束结构体。
    ///
    /// # Errors
    ///
    /// 输出不足或格式拒绝收尾时返回错误。
    pub fn finish(self) -> Result<(), Error<E::Error>> {
        self.encoder_.end_struct()
    }
}

//-- ---- 基础类型实现 ---------------------------------------------------------

macro_rules! impl_encode_unsigned {
    ($($ty:ty => $method:ident),* $(,)?) => {
        $(
            impl Encode for $ty {
                fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
                    encoder.$method(*self)
                }
            }
        )*
    };
}

impl_encode_unsigned! {
    u8 => encode_u8,
    u16 => encode_u16,
    u32 => encode_u32,
    u64 => encode_u64,
    u128 => encode_u128,
}

macro_rules! impl_encode_signed {
    ($($ty:ty => $method:ident),* $(,)?) => {
        $(
            impl Encode for $ty {
                fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
                    encoder.$method(*self)
                }
            }
        )*
    };
}

impl_encode_signed! {
    i8 => encode_i8,
    i16 => encode_i16,
    i32 => encode_i32,
    i64 => encode_i64,
    i128 => encode_i128,
}

impl Encode for bool {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_bool(*self)
    }
}

impl Encode for f32 {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_f32(*self)
    }
}

impl Encode for f64 {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_f64(*self)
    }
}

impl Encode for str {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_str(self)
    }
}

impl Encode for String {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_str(self.as_str())
    }
}

impl Encode for [u8] {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_bytes(self)
    }
}

impl Encode for () {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_unit()
    }
}

impl<T: Encode + ?Sized> Encode for &T {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        (*self).encode(encoder)
    }
}

impl<T: Encode> Encode for Option<T> {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        match self {
            Some(value) => value.encode(encoder),
            None => encoder.encode_none(),
        }
    }
}

impl<T: Encode, A: alloc::alloc::Allocator> Encode for alloc::vec::Vec<T, A> {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        let mut seq = encoder.encode_seq(Some(self.len()))?;
        for item in self {
            seq.encode_element(item)?;
        }
        seq.finish()
    }
}

impl<A: alloc::alloc::Allocator> Encode for abs_str::str_alloc::String<A> {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_str(self.as_ref())
    }
}

macro_rules! impl_encode_tuple {
    ($($name:ident),+) => {
        impl<$($name: Encode),+> Encode for ($($name,)+) {
            fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
                #[allow(non_snake_case)]
                let ($($name,)+) = self;
                let mut seq_encoder = encoder.encode_tuple(impl_encode_tuple!(@count $($name),+))?;
                $(seq_encoder.encode_element($name)?;)+
                seq_encoder.finish()
            }
        }
    };
    (@count $($name:ident),+) => {
        <[()]>::len(&[$(impl_encode_tuple!(@unit $name)),+])
    };
    (@unit $name:ident) => { () };
}

impl_encode_tuple!(A);
impl_encode_tuple!(A, B);
impl_encode_tuple!(A, B, C);
impl_encode_tuple!(A, B, C, D);

impl<T> Encode for core::marker::PhantomData<T> {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        encoder.encode_unit()
    }
}


impl<K: Encode, V: Encode, A: alloc::alloc::Allocator + alloc::alloc::AllocatorClone> Encode for BTreeMap<K, V, A> {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        let mut map = encoder.encode_map(Some(self.len()))?;
        for (key, value) in self {
            map.encode_entry(key, value)?;
        }
        map.finish()
    }
}

impl Encode for char {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        let mut buffer = [0u8; 4];
        encoder.encode_str(self.encode_utf8(&mut buffer))
    }
}

impl<T: Encode + ?Sized, A: alloc::alloc::Allocator> Encode for alloc::boxed::Box<T, A> {
    fn encode<'o, E: Encoder<'o>>(&self, encoder: &mut E) -> Result<(), Error<E::Error>> {
        (**self).encode(encoder)
    }
}
