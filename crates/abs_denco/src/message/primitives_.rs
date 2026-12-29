//! 复合层原语：跨格式共享的语义 token、动作与借用引用类型。
//!
//! 本文件只定义与 wire 格式无关的公共类型。`ValueRef` / `TokenEvent` 借用
//! token 层在本次调用内解析出的临时值，生命周期契约见各类型文档；消息层必须
//! 在 `on_event` 内把需要保留的值拷贝到自己的槽里。

use alloc::{string::String, vec::Vec};

use super::TrMessageError;

/// tag / key 的固定宽度。
///
/// 宽度是类型 schema 的属性（`TrMessageDecoder::TAG_WIDTH` /
/// `TrMessageEncoder::TAG_WIDTH`），随动作与容器帧流动；token 层只据此读写固定
/// 宽度 uint，不参与「哪个名字对应哪个 tag」的判断。
///
/// # 语义范围（本次收窄）
///
/// 引入 enum union 级原语后，本宽度只描述**固定宽度**写法：MP `MapTag` 布局的
/// 字段 key 与 `Tagged` variant 标识。产品机在其它 variant 标识表示下
/// （`NameArray` 的 MP `str`、`IndexMin` 的最小宽度整数索引）**不使用**该宽度；
/// 此时 [`DecodeAction::NeedVariantTag`] / [`EncodeAction::WriteVariantTag`]
/// 携带的 `tag_width` 只是 schema 的声明属性，不代表 wire 上的字节宽度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TagWidth {
    /// 16 位固定宽度（MP wire 写作 `0xcd` + 2 字节）。
    U16,
    /// 32 位固定宽度（MP wire 写作 `0xce` + 4 字节）。
    U32,
}

impl TagWidth {
    /// 该宽度在 wire 上占用的字节数。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::TagWidth;
    ///
    /// assert_eq!(TagWidth::U16.bytes(), 2);
    /// assert_eq!(TagWidth::U32.bytes(), 4);
    /// ```
    pub const fn bytes(self) -> usize {
        match self {
            TagWidth::U16 => 2usize,
            TagWidth::U32 => 4usize,
        }
    }

    /// 该宽度对应的 tag 值掩码，用于把哈希截断到该宽度。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::TagWidth;
    ///
    /// assert_eq!(0x1234_5678u32 & TagWidth::U16.mask(), 0x5678u32);
    /// assert_eq!(0x1234_5678u32 & TagWidth::U32.mask(), 0x1234_5678u32);
    /// ```
    pub const fn mask(self) -> u32 {
        match self {
            TagWidth::U16 => 0xffffu32,
            TagWidth::U32 => 0xffff_ffffu32,
        }
    }
}

/// 叶子值的语义种类。
///
/// P1 为每个 Rust 标量类型提供一个独立变体（`u8`..=`u128`、`i8`..=`i128`、
/// `f32`/`f64`、`bool`、`char`、`()`），parser 按 schema 的 kind 精确匹配，
/// token 层直接产出目标类型并做范围检查，因此 parser 不需要做数值转换。
/// `String` 与 `Bytes` 保持既有语义（JSON 字符串 / 数字数组、MP str / bin）。
///
/// 新增变体视为 breaking（公共枚举封闭）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// 无符号 8 位整数。
    U8,
    /// 无符号 16 位整数。
    U16,
    /// 无符号 32 位整数。
    U32,
    /// 无符号 64 位整数。
    U64,
    /// 无符号 128 位整数（MP `bin(16)` 大端 / JSON 十进制）。
    U128,
    /// 有符号 8 位整数。
    I8,
    /// 有符号 16 位整数。
    I16,
    /// 有符号 32 位整数。
    I32,
    /// 有符号 64 位整数。
    I64,
    /// 有符号 128 位整数（MP `bin(16)` 补码大端 / JSON 十进制）。
    I128,
    /// 32 位浮点数。
    F32,
    /// 64 位浮点数。
    F64,
    /// 布尔值。
    Bool,
    /// 单个 Unicode 标量（wire 上是恰好一个标量的字符串）。
    Char,
    /// 空值（`()` 与 unit variant 的 nil payload）。
    Unit,
    /// UTF-8 字符串。
    String,
    /// 字节串。
    Bytes,
}

/// 叶子值 kind 的显式集合（bitmask）。
///
/// 只覆盖 [`TokenKind`] 的 17 个变体：bit 0..=16 依次对应 `U8`..=`Bytes` 的声明
/// 顺序，bit 17..=31 保留。字段私有，只能通过具名常量、
/// [`TokenKindMask::from_kind`] 与 [`TokenKindMask::union`] 组合。
///
/// # 稳定性
///
/// bit 值是公开契约的隐式部分：**新增 `TokenKind` 只追加 bit，不改变旧 bit**
/// （`from_kind` 用穷尽 `match`，新增变体时编译器强制补位）。
///
/// # 候选重叠与收敛
///
/// token 层按 wire 族把候选集收敛到唯一 `TokenKind`：
///
/// * **整数族**：同一数值可能被多个整数 kind 表示（`u16` 的 300 与 `u32` 的 300
///   是同一段 MP wire；JSON 数字也没有宽度标记）。MP tag 编码了宽度与符号，
///   JSON 的整数值是精确的，因此 token 层先按族内最宽 codec 解码一次，再按
///   [`TokenKind`] 声明顺序取首个能表示该值的候选。`U16 | U32` 由此可用：
///   300 → `U16`、70000 → `U32`；这与 serde untagged 的「按声明顺序
///   first-fit」等价，但不需要 `Content` 式的整值缓冲与回溯。
/// * **非整数族**：`String | Char`、`Bytes | U128 | I128`、多个浮点 kind 在
///   wire 上仍有歧义且没有可逆的宽度信息，v1 仍要求 wire-disjoint，否则 token
///   层按格式错误处理（见 issue #10）。
///
/// 收敛只依赖「一次宽解码 + 值域检查」，不消费额外字节、不缓冲、不回溯，1 字节
/// 窗口下同样成立。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{TokenKind, TokenKindMask};
///
/// let kinds = TokenKindMask::U16.union(TokenKindMask::STRING);
/// assert!(kinds.contains(TokenKind::U16));
/// assert!(kinds.contains(TokenKind::String));
/// assert!(!kinds.contains(TokenKind::U32));
/// assert_eq!(TokenKindMask::from_kind(TokenKind::Bool), TokenKindMask::BOOL);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenKindMask(u32);

impl TokenKindMask {
    /// 无符号 8 位整数（bit 0）。
    pub const U8: Self = TokenKindMask(1u32 << 0);
    /// 无符号 16 位整数（bit 1）。
    pub const U16: Self = TokenKindMask(1u32 << 1);
    /// 无符号 32 位整数（bit 2）。
    pub const U32: Self = TokenKindMask(1u32 << 2);
    /// 无符号 64 位整数（bit 3）。
    pub const U64: Self = TokenKindMask(1u32 << 3);
    /// 无符号 128 位整数（bit 4）。
    pub const U128: Self = TokenKindMask(1u32 << 4);
    /// 有符号 8 位整数（bit 5）。
    pub const I8: Self = TokenKindMask(1u32 << 5);
    /// 有符号 16 位整数（bit 6）。
    pub const I16: Self = TokenKindMask(1u32 << 6);
    /// 有符号 32 位整数（bit 7）。
    pub const I32: Self = TokenKindMask(1u32 << 7);
    /// 有符号 64 位整数（bit 8）。
    pub const I64: Self = TokenKindMask(1u32 << 8);
    /// 有符号 128 位整数（bit 9）。
    pub const I128: Self = TokenKindMask(1u32 << 9);
    /// 32 位浮点数（bit 10）。
    pub const F32: Self = TokenKindMask(1u32 << 10);
    /// 64 位浮点数（bit 11）。
    pub const F64: Self = TokenKindMask(1u32 << 11);
    /// 布尔值（bit 12）。
    pub const BOOL: Self = TokenKindMask(1u32 << 12);
    /// 单个 Unicode 标量（bit 13）。
    pub const CHAR: Self = TokenKindMask(1u32 << 13);
    /// 空值 / 显式 null（bit 14）。
    pub const UNIT: Self = TokenKindMask(1u32 << 14);
    /// UTF-8 字符串（bit 15）。
    pub const STRING: Self = TokenKindMask(1u32 << 15);
    /// 字节串（bit 16）。
    pub const BYTES: Self = TokenKindMask(1u32 << 16);

    /// 全部 17 个叶子 kind（bit 0..=16）。
    pub const ALL: Self = TokenKindMask(0x0001_ffffu32);

    /// 并集。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{TokenKind, TokenKindMask};
    ///
    /// let kinds = TokenKindMask::U16.union(TokenKindMask::STRING);
    /// assert!(kinds.contains(TokenKind::String));
    /// assert_eq!(
    ///     kinds,
    ///     TokenKindMask::STRING.union(TokenKindMask::U16),
    /// );
    /// ```
    pub const fn union(self, other: Self) -> Self {
        TokenKindMask(self.0 | other.0)
    }

    /// 集合是否包含某个 kind。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{TokenKind, TokenKindMask};
    ///
    /// let kinds = TokenKindMask::U16.union(TokenKindMask::STRING);
    /// assert!(kinds.contains(TokenKind::U16));
    /// assert!(!kinds.contains(TokenKind::I32));
    /// assert!(TokenKindMask::ALL.contains(TokenKind::Bytes));
    /// ```
    pub const fn contains(self, kind: TokenKind) -> bool {
        self.0 & TokenKindMask::from_kind(kind).0 != 0u32
    }

    /// 单个 kind 对应的集合。
    ///
    /// 用穷尽 `match` 而不是 enum discriminant：新增 `TokenKind` 时编译器强制
    /// 在这里补 bit，避免重排风险。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{TokenKind, TokenKindMask};
    ///
    /// assert_eq!(
    ///     TokenKindMask::from_kind(TokenKind::F64),
    ///     TokenKindMask::F64,
    /// );
    /// assert_eq!(TokenKindMask::ALL.contains(TokenKind::Unit), true);
    /// ```
    pub const fn from_kind(kind: TokenKind) -> Self {
        match kind {
            TokenKind::U8 => TokenKindMask::U8,
            TokenKind::U16 => TokenKindMask::U16,
            TokenKind::U32 => TokenKindMask::U32,
            TokenKind::U64 => TokenKindMask::U64,
            TokenKind::U128 => TokenKindMask::U128,
            TokenKind::I8 => TokenKindMask::I8,
            TokenKind::I16 => TokenKindMask::I16,
            TokenKind::I32 => TokenKindMask::I32,
            TokenKind::I64 => TokenKindMask::I64,
            TokenKind::I128 => TokenKindMask::I128,
            TokenKind::F32 => TokenKindMask::F32,
            TokenKind::F64 => TokenKindMask::F64,
            TokenKind::Bool => TokenKindMask::BOOL,
            TokenKind::Char => TokenKindMask::CHAR,
            TokenKind::Unit => TokenKindMask::UNIT,
            TokenKind::String => TokenKindMask::STRING,
            TokenKind::Bytes => TokenKindMask::BYTES,
        }
    }
}

/// 解码侧的容器 / 字段 key。
///
/// 数字 tag（MP MapTag）与字符串名字（JSON 对象 key）是同一字段/variant 的两种
/// wire 表示；parser/schema 同时持有 tag 与 name，两种事件都应接受。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKey<'k> {
    /// JSON 对象 key；借用 token 层本次解析出的名字。
    Name(&'k str),
    /// MP MapTag。
    Tag(u32),
    /// 位置容器（数组下标）key。
    Index(usize),
}

/// 编码侧字段身份：同时给出 index / name / tag。
///
/// token 层按 layout 选用其中一项（MP 用 `tag`、JSON 用 `name`、位置容器用
/// `index`），复合层不感知具体 layout。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldRef {
    /// 字段在声明顺序中的下标。
    pub index: usize,
    /// 字段名（Rust 标识符）。
    pub name: &'static str,
    /// 字段 tag。
    pub tag: u32,
}

/// enum 外层包裹形状（枚举原语的「包裹维度」）。
///
/// 本类型只描述**语义形状**，不含任何具体 wire 字节：真实编码由 format 产品机
/// 决定（MP 的 `fixarray(2)` / `fixmap(1)` / 裸标识，JSON 的 `[`）。同一
/// [`EnumWrap`] 在不同格式下可以有不同字节表示。
///
/// payload 携带的 variant 与 unit variant 共用同一维度；unit variant 的 payload
/// 具体表示（`nil` / 空数组 / 裸标识）由产品机的 unit 策略决定，不进入本类型。
///
/// 公共枚举封闭：新增变体视为 breaking（derive 生成物可以穷尽 `match`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnumWrap {
    /// `[identifier, payload]` 二元数组（denco 现状、JSON enum、C1/C3b）。
    Array2,
    /// `{identifier: payload}` 单 entry map（rmp-serde 的带 payload variant）。
    Map1,
    /// 裸标识，payload 直接跟在标识之后（C3/C4；rmp-serde 的 unit variant）。
    ///
    /// 该形状不是单个自定界对象：调用方必须按 schema 顺序继续读 payload。
    Bare,
}

/// 事件里借出的叶子值。
///
/// 每个 [`TokenKind`] 标量变体对应一个同值载荷变体；`String`/`Bytes` 借用
/// token 层本次解析出的临时值，`Null` 表示显式 null（leaf `Option<T>` 的
/// `None` 或 unit payload）。
///
/// # 生命周期契约
///
/// `'k` 只在本次 `TrMessageDecoder::on_event` 调用内有效；parser 不得把借用
/// 保存进状态或槽。需要保留时必须在 `on_event` 内拷贝。
///
/// 因含 `f32`/`f64`，本类型只实现 `PartialEq`，不再实现 `Eq`（0.x 的 breaking
/// trait impl 变化）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ValueRef<'k> {
    /// 无符号 8 位整数。
    U8(u8),
    /// 无符号 16 位整数。
    U16(u16),
    /// 无符号 32 位整数。
    U32(u32),
    /// 无符号 64 位整数。
    U64(u64),
    /// 无符号 128 位整数。
    U128(u128),
    /// 有符号 8 位整数。
    I8(i8),
    /// 有符号 16 位整数。
    I16(i16),
    /// 有符号 32 位整数。
    I32(i32),
    /// 有符号 64 位整数。
    I64(i64),
    /// 有符号 128 位整数。
    I128(i128),
    /// 32 位浮点数。
    F32(f32),
    /// 64 位浮点数。
    F64(f64),
    /// 布尔值。
    Bool(bool),
    /// 单个 Unicode 标量。
    Char(char),
    /// 借用的 UTF-8 字符串。
    String(&'k str),
    /// 借用的字节串。
    Bytes(&'k [u8]),
    /// 空值（`()` 或 leaf `Option<T>` 的显式 null）。
    Null,
}

/// 编码动作里携带的叶子值。
///
/// 与解码事件里的 [`ValueRef`] 对称，但多出**owned** 变体：适配器（如
/// `DisplayFromStr` / `FromInto`）合成的临时字符串或字节串可以放进动作，由
/// format 产品机持有到写入完成，因此不受 `'v` 源值借用限制。
///
/// 标量、显式 null 与可借用切片仍是借用 / 值语义；`Clone` 但非 `Copy`（owned
/// 变体持有分配）。
///
/// # Examples
///
/// ```
/// use abs_denco::message::{EncodeValue, TokenKind, ValueRef};
///
/// let borrowed = EncodeValue::from(ValueRef::String("hi"));
/// assert_eq!(borrowed.kind(), TokenKind::String);
/// let owned = EncodeValue::OwnedString(std::string::String::from("hi"));
/// assert_eq!(borrowed.into_owned(), owned);
/// ```
#[derive(Clone, Debug, PartialEq)]
pub enum EncodeValue<'v> {
    /// 无符号 8 位整数。
    U8(u8),
    /// 无符号 16 位整数。
    U16(u16),
    /// 无符号 32 位整数。
    U32(u32),
    /// 无符号 64 位整数。
    U64(u64),
    /// 无符号 128 位整数。
    U128(u128),
    /// 有符号 8 位整数。
    I8(i8),
    /// 有符号 16 位整数。
    I16(i16),
    /// 有符号 32 位整数。
    I32(i32),
    /// 有符号 64 位整数。
    I64(i64),
    /// 有符号 128 位整数。
    I128(i128),
    /// 32 位浮点数。
    F32(f32),
    /// 64 位浮点数。
    F64(f64),
    /// 布尔值。
    Bool(bool),
    /// 单个 Unicode 标量。
    Char(char),
    /// 借用的 UTF-8 字符串。
    String(&'v str),
    /// 借用的字节串。
    Bytes(&'v [u8]),
    /// owned UTF-8 字符串（适配器合成）。
    OwnedString(String),
    /// owned 字节串（适配器合成）。
    OwnedBytes(Vec<u8>),
    /// 空值（`()` 或 leaf `Option<T>` 的显式 null）。
    Null,
}

impl<'v> EncodeValue<'v> {
    /// 返回值的语义种类。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{EncodeValue, TokenKind};
    ///
    /// assert_eq!(EncodeValue::Null.kind(), TokenKind::Unit);
    /// assert_eq!(EncodeValue::OwnedBytes(vec![1u8]).kind(), TokenKind::Bytes);
    /// ```
    pub fn kind(&self) -> TokenKind {
        match self {
            EncodeValue::U8(_) => TokenKind::U8,
            EncodeValue::U16(_) => TokenKind::U16,
            EncodeValue::U32(_) => TokenKind::U32,
            EncodeValue::U64(_) => TokenKind::U64,
            EncodeValue::U128(_) => TokenKind::U128,
            EncodeValue::I8(_) => TokenKind::I8,
            EncodeValue::I16(_) => TokenKind::I16,
            EncodeValue::I32(_) => TokenKind::I32,
            EncodeValue::I64(_) => TokenKind::I64,
            EncodeValue::I128(_) => TokenKind::I128,
            EncodeValue::F32(_) => TokenKind::F32,
            EncodeValue::F64(_) => TokenKind::F64,
            EncodeValue::Bool(_) => TokenKind::Bool,
            EncodeValue::Char(_) => TokenKind::Char,
            EncodeValue::String(_) | EncodeValue::OwnedString(_) => TokenKind::String,
            EncodeValue::Bytes(_) | EncodeValue::OwnedBytes(_) => TokenKind::Bytes,
            EncodeValue::Null => TokenKind::Unit,
        }
    }

    /// 把所有借用数据转成 owned，得到 `'static` 动作值（用于 owned 动作缓冲/重放）。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::EncodeValue;
    ///
    /// let text = std::string::String::from("borrowed");
    /// let value = EncodeValue::String(text.as_str());
    /// assert_eq!(value.into_owned(), EncodeValue::OwnedString("borrowed".into()));
    /// ```
    pub fn into_owned(self) -> EncodeValue<'static> {
        match self {
            EncodeValue::U8(value) => EncodeValue::U8(value),
            EncodeValue::U16(value) => EncodeValue::U16(value),
            EncodeValue::U32(value) => EncodeValue::U32(value),
            EncodeValue::U64(value) => EncodeValue::U64(value),
            EncodeValue::U128(value) => EncodeValue::U128(value),
            EncodeValue::I8(value) => EncodeValue::I8(value),
            EncodeValue::I16(value) => EncodeValue::I16(value),
            EncodeValue::I32(value) => EncodeValue::I32(value),
            EncodeValue::I64(value) => EncodeValue::I64(value),
            EncodeValue::I128(value) => EncodeValue::I128(value),
            EncodeValue::F32(value) => EncodeValue::F32(value),
            EncodeValue::F64(value) => EncodeValue::F64(value),
            EncodeValue::Bool(value) => EncodeValue::Bool(value),
            EncodeValue::Char(value) => EncodeValue::Char(value),
            EncodeValue::String(value) => EncodeValue::OwnedString(String::from(value)),
            EncodeValue::Bytes(value) => EncodeValue::OwnedBytes(Vec::from(value)),
            EncodeValue::OwnedString(value) => EncodeValue::OwnedString(value),
            EncodeValue::OwnedBytes(value) => EncodeValue::OwnedBytes(value),
            EncodeValue::Null => EncodeValue::Null,
        }
    }
}

impl<'v> From<ValueRef<'v>> for EncodeValue<'v> {
    fn from(value: ValueRef<'v>) -> Self {
        match value {
            ValueRef::U8(value) => EncodeValue::U8(value),
            ValueRef::U16(value) => EncodeValue::U16(value),
            ValueRef::U32(value) => EncodeValue::U32(value),
            ValueRef::U64(value) => EncodeValue::U64(value),
            ValueRef::U128(value) => EncodeValue::U128(value),
            ValueRef::I8(value) => EncodeValue::I8(value),
            ValueRef::I16(value) => EncodeValue::I16(value),
            ValueRef::I32(value) => EncodeValue::I32(value),
            ValueRef::I64(value) => EncodeValue::I64(value),
            ValueRef::I128(value) => EncodeValue::I128(value),
            ValueRef::F32(value) => EncodeValue::F32(value),
            ValueRef::F64(value) => EncodeValue::F64(value),
            ValueRef::Bool(value) => EncodeValue::Bool(value),
            ValueRef::Char(value) => EncodeValue::Char(value),
            ValueRef::String(value) => EncodeValue::String(value),
            ValueRef::Bytes(value) => EncodeValue::Bytes(value),
            ValueRef::Null => EncodeValue::Null,
        }
    }
}

/// 字节层 → 复合层：一个语义 token。
///
/// # 生命周期契约
///
/// `'k` 的借用（`VariantName` / `FieldKey::Name` / `ValueRef`）只在本次
/// `on_event` 调用内有效；parser 生成物不得把它们存进状态。
///
/// `StructBegin` / `SeqBegin` 的 `count` 表达格式是否提供长度头：JSON 为
/// `None`，MP 为 `Some(len)`。
///
/// 公共枚举封闭：新增变体视为 breaking（derive 生成物与手写产品机可以穷尽
/// `match`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TokenEvent<'k> {
    /// 进入 struct / map；`count` 为声明的字段数（未知时为 `None`）。
    StructBegin {
        /// 声明的字段数；格式没有长度头时为 `None`。
        count: Option<usize>,
    },
    /// 离开 struct / map。
    StructEnd,
    /// 进入序列 / 数组；`count` 为声明的元素数（未知时为 `None`）。
    SeqBegin {
        /// 声明的元素数；格式没有长度头时为 `None`。
        count: Option<usize>,
    },
    /// 离开序列 / 数组。
    SeqEnd,
    /// 进入自由 map（运行时任意 key 的 map）；`count` 为声明的 entry 数
    /// （未知时为 `None`）。
    ///
    /// 自由 map 与 struct 的 wire 布局无关：MP 下它永远读普通 MP map 头
    /// （fixmap/map16/map32），不受 `MpStructLayout` 影响；JSON 下是对象 `{`。
    MapBegin {
        /// 声明的 entry 数；格式没有长度头时为 `None`。
        count: Option<usize>,
    },
    /// 离开自由 map。
    ///
    /// MP 由 `entries == count` 合成，JSON 由 `}` 合成。之后 parser 应重新
    /// 回到外层容器（字段位置 / entry 位置 / 元素位置）的析取动作。
    MapEnd,
    /// MP union 的 variant tag。
    VariantTag(u32),
    /// JSON union 的 variant 名字；借用本次 token 解析出的字符串。
    VariantName(&'k str),
    /// 进入 enum union 头（token 层已完成 wire 探测/按配置读取）。
    ///
    /// 与 [`TokenEvent::StructBegin`] / [`TokenEvent::SeqBegin`] 并列：enum 的外层
    /// 容器由 token 层吸收，parser 只知道「这里是一个 enum」以及 token 层实际选择
    /// 的包裹形状。随后 parser 请求 variant 标识
    /// （[`DecodeAction::NeedVariantTag`]），再按 variant 形状请求 payload。
    ///
    /// 调用方**不应**依赖 `wrap` 做 wire 判断（它是 token 层的诊断信息）；正常
    /// 组合层只把它当「enum 开始」。
    EnumBegin {
        /// token 层实际使用的包裹形状。
        wrap: EnumWrap,
    },
    /// 离开 enum union（token 层按 `wrap` 结账：数组/map 计数或裸标识后的等长读取）。
    EnumEnd,
    /// 容器内的 key（字段或位置）。
    FieldKey(FieldKey<'k>),
    /// 一个叶子值。
    Value {
        /// 值的语义种类。
        kind: TokenKind,
        /// 借出的值。
        value: ValueRef<'k>,
    },
    /// 容器位置的显式 null（容器型 `Option`，如 `Option<Inner>` /
    /// `Option<Vec<T>>` / `Option<Map<K, V>>`）。
    ///
    /// 与 [`TokenEvent::Value`] 携带 `ValueRef::Null` 的区别：leaf 的
    /// `Option<T>` 仍发 `Value { kind, value: Null }`（`kind` 是 `T` 的类型
    /// 信息）；本事件**没有 kind**，仅表示「此容器位置是显式 null」。token 层
    /// 在 [`DecodeAction::NeedStructBeginOrNull`] /
    /// [`DecodeAction::NeedSeqBeginOrNull`] /
    /// [`DecodeAction::NeedMapBeginOrNull`] 下探测到 null 时发出；序列元素位置
    /// 则由 [`DecodeAction::NeedElemOrEnd`] 的 `allow_null` + 容器型
    /// [`ElemKind`]（`Struct` / `Seq` / `Map`）决定。
    Null,
    /// 格式源位置元数据（**仅动态动作**下发出）。
    ///
    /// 出现在它描述的值事件（[`TokenEvent::Value`] / [`TokenEvent::Null`] /
    /// [`TokenEvent::SeqBegin`] / [`TokenEvent::MapBegin`]）之前：`start` 是该值
    /// 在输入中的起始累计字节偏移；容器开始时结束偏移未知，`end == start`。
    /// 容器结束事件（[`TokenEvent::SeqEnd`] / [`TokenEvent::MapEnd`]）之前会再
    /// 发一次 `SourceSpan { start: end_offset, end: end_offset }`，动态记录器据此
    /// 更新容器节点的结束位置。
    ///
    /// typed parser 不会请求动态动作，因此不会收到本事件；生成物只需在子机转发
    /// 路径上机械转发。
    SourceSpan {
        /// 值在输入中的起始累计字节偏移。
        start: usize,
        /// 值的结束累计字节偏移（容器 begin 时等于 `start`）。
        end: usize,
    },
}

/// 未知长度序列的元素形态。
///
/// [`DecodeAction::NeedElemOrEnd`] 用它表达「元素位置下一个 token 是什么」：
/// leaf 值、嵌套 struct 头、嵌套 array/union 头、嵌套自由 map 头。元素形状由
/// parser 从子机 `start()` 得到（token 层不感知 schema）。
///
/// 公共枚举封闭：新增变体视为 breaking（derive 生成物可以穷尽 `match`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElemKind {
    /// leaf 元素：token 层直接解码该标量。
    Value(TokenKind),
    /// leaf 元素，接受 mask 内任一 kind（无 tag 联合）。
    ///
    /// token 层 peek 元素首字节（MP tag）/ 首字符（JSON），在 mask 内收敛到
    /// 唯一 `TokenKind` 后复用 leaf codec；整数族多候选按值收敛，非整数族仍要求
    /// wire-disjoint（见 [`TokenKindMask`] 的「候选重叠与收敛」）。
    /// 与 [`DecodeAction::NeedElemOrEnd`] 的 `allow_null` 组合时，显式 null 记为
    /// `Value { kind: Unit, value: Null }`（nil 的 concrete kind，不做候选间的
    /// 隐式选择）。
    ValueOneOf(TokenKindMask),
    /// 嵌套 struct：token 层按 layout 读 map/array 头，push Struct 帧并发出
    /// [`TokenEvent::StructBegin`]。
    Struct {
        /// struct 字段 key 的固定宽度。
        key_width: TagWidth,
    },
    /// 嵌套序列 / enum union：token 层读 array 头，push Seq 帧并发出
    /// [`TokenEvent::SeqBegin`]。
    Seq,
    /// 嵌套自由 map（如 `Vec<BTreeMap<K, V>>` 的元素）：token 层按
    /// [`DecodeAction::NeedMapBegin`] 相同的 wire 读 map 头（MP fixmap/map16/
    /// map32，与 `MpStructLayout` 无关；JSON `{`），push Map 帧并发
    /// [`TokenEvent::MapBegin`]，entry 读取沿用 [`DecodeAction::NeedEntryOrEnd`]。
    Map,
    /// 嵌套 enum union：token 层按配置/探测读 enum 头（array2 / map1 / 裸标识），
    /// push 自己的 union 帧并发 [`TokenEvent::EnumBegin`]；随后 parser 会请求
    /// variant 标识与 payload，最后由 [`DecodeAction::NeedEnumEnd`] 结账。
    ///
    /// 该变体让「enum 作为序列元素」（`Vec<Enum>` / `Vec<Option<Enum>>`）与
    /// 普通 seq/struct 元素区分开：枚举允许的 wire 形状是配置决定的，token 层
    /// 不能把它当普通 array 处理。
    Enum,
}

/// 复合层 → 字节层：下一步读什么。
///
/// 公共枚举封闭：新增变体视为 breaking（derive 生成物可以穷尽 `match`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeAction {
    /// 读一个 struct / map 头；字段 key 宽度为 `key_width`。
    NeedStructBegin {
        /// 字段 key 的固定宽度。
        key_width: TagWidth,
    },
    /// 读一个 struct / map 头，**或**该位置是显式 null（容器型 `Option`）。
    ///
    /// token 层先探测下一个 token 是否为格式的显式 null（MP nil `0xc0`、
    /// JSON `null`）：是则消费并发出 [`TokenEvent::Null`]；否则按
    /// [`DecodeAction::NeedStructBegin`] 继续读 map 头。与
    /// [`DecodeAction::NeedFieldOrEnd`] 同属「命名析取」，不引入动作集合。
    NeedStructBeginOrNull {
        /// 字段 key 的固定宽度。
        key_width: TagWidth,
    },
    /// 读 struct 结束。
    ///
    /// v1 不构造：MP 由 token 层在 `entries == count` 时合成 `StructEnd`，
    /// JSON 由 token 层按 `}` 合成；保留该动作给未来的严格校验扩展。
    NeedStructEnd,
    /// 读一个序列 / 数组头。
    NeedSeqBegin,
    /// 读一个序列 / 数组头，**或**该位置是显式 null（容器型 `Option`）。
    ///
    /// token 层先探测下一个 token 是否为格式的显式 null：是则消费并发出
    /// [`TokenEvent::Null`]；否则按 [`DecodeAction::NeedSeqBegin`] 继续读数组
    /// 头。与 [`DecodeAction::NeedElemOrEnd`] 同属「命名析取」。
    NeedSeqBeginOrNull,
    /// 读序列结束。
    NeedSeqEnd,
    /// 读 union 的 variant tag；tag 宽度为 `tag_width`。
    ///
    /// 解码侧语义是「读 variant 标识」：format 产品机按配置读固定宽度 tag /
    /// 字符串名 / 最小宽度整数索引，并分别发
    /// [`TokenEvent::VariantTag`] / [`TokenEvent::VariantName`]。
    NeedVariantTag {
        /// variant tag 的固定宽度。
        tag_width: TagWidth,
    },
    /// 读一个 enum 头：token 层按配置（或自动探测）选择 array2 / map1 / 裸标识，
    /// 消费相应头字节后发 [`TokenEvent::EnumBegin`]。
    ///
    /// 与 [`DecodeAction::NeedSeqBegin`] 的区别：enum 的外层形状是**可配置的**，
    /// 不能假定 array 头；token 层需要把「这是一个 enum」的语义带进自己的状态
    /// （结账方式也不同）。
    NeedEnumHead,
    /// 读一个 enum 头，**或**该位置是格式的显式 null（容器型 `Option<Enum>`）。
    ///
    /// token 层先探测显式 null（MP nil `0xc0`）：是则消费并发
    /// [`TokenEvent::Null`]；否则按 [`DecodeAction::NeedEnumHead`] 继续。
    NeedEnumHeadOrNull,
    /// 读 enum 结束：token 层按 [`EnumWrap`] 结账（数组/map 计数校验或裸标识
    /// 的收尾），并发 [`TokenEvent::EnumEnd`]。
    NeedEnumEnd,
    /// 未知长度 struct 的字段位置：下一 token 可能是字段 key，也可能是
    /// struct 结束（MP 无 end tag 时由 token 层按 count 合成，JSON 按 `}` 合成）。
    NeedFieldOrEnd,
    /// 未知长度序列的元素位置：下一 token 可能是元素、显式 null（当
    /// `allow_null == true` 时），也可能是序列结束。
    ///
    /// `elem` 描述元素形态（leaf / 嵌套 struct / 嵌套 seq / 嵌套 map）；结束判定
    /// 与元素形态无关（MP 由 Seq 帧 `entries >= count` 合成，JSON peek `]`/`,`）。
    ///
    /// `allow_null` 的 null 事件按 `elem` 分流（用于 `Vec<Option<T>>` /
    /// `Vec<Option<Inner>>` / `Vec<Option<Map<K, V>>>`）：
    /// - `ElemKind::Value(kind)`：发 `Value { kind, value: ValueRef::Null }`
    ///   （与字段位置 leaf `Option<T>` 一致）；
    /// - `ElemKind::ValueOneOf(mask)`：发 `Value { kind: Unit, value: Null }`
    ///   （nil 的 concrete kind；不做候选间的隐式选择）；
    /// - `ElemKind::Struct` / `ElemKind::Seq` / `ElemKind::Map`：发
    ///   [`TokenEvent::Null`]（与字段位置容器型 Option 一致，无 kind）。
    NeedElemOrEnd {
        /// 元素形态。
        elem: ElemKind,
        /// 元素位置是否接受显式 null。
        allow_null: bool,
    },
    /// 读一个已知种类的叶子值。
    ///
    /// 只接受单个 kind；需要「u16 或 str」这类无 tag 联合时返回
    /// [`DecodeAction::NeedValueOneOf`]。
    NeedValue {
        /// 叶子值的语义种类。
        kind: TokenKind,
    },
    /// 读一个叶子值，接受 mask 内任一 kind（无 tag 联合）。
    ///
    /// token 层 peek 当前位置的首字节（MP tag）/ 首字符（JSON），把它映射到一组
    /// wire 兼容的 `TokenKind`，再与 `kinds` 求交：
    ///
    /// * 恰好一个 wire 兼容候选：按该 kind 走既有 leaf codec；
    /// * 整数族有多个候选：先解码一次，再按值收敛（见 [`TokenKindMask`] 的
    ///   「候选重叠与收敛」），发 [`TokenEvent::Value`] 时 `kind` 是收敛后的
    ///   concrete kind；
    /// * 零个候选，或非整数族有多个 wire 歧义候选：报
    ///   [`TrMessageError::UnexpectedToken`](crate::message::TrMessageError::UnexpectedToken)
    ///   （不做隐式 canonical 选择）。
    ///
    /// 分类只 peek、不消费，1 字节窗口下不需要预喂首字节，也不需要整值缓冲。
    /// `Unit` 候选表示显式 null（MP nil / JSON `null`），事件为
    /// `Value { kind: Unit, value: Null }`，处理与
    /// [`DecodeAction::NeedValue`] 的 `Unit` 一致（含 MP enum 包裹形状的 unit
    /// payload 合成）。本动作**不**读取 [`OptionRepr`]；字段位置需要接受 null 时
    /// 把 [`TokenKindMask::UNIT`] 放进 mask，元素位置则用
    /// [`DecodeAction::NeedElemOrEnd`] 的 `allow_null`。
    ///
    /// [`OptionRepr`]: crate::message::OptionRepr
    NeedValueOneOf {
        /// 允许的叶子 kind 集合（整数族允许重叠，其他族要求 wire-disjoint）。
        kinds: TokenKindMask,
    },
    /// 读一个自由 map 头：MP fixmap/map16/map32 头、JSON `{`。
    ///
    /// 自由 map 与 struct 布局无关（MP 下永远是普通 MP map，不受
    /// `MpStructLayout` 影响）。token 层读头后 push Map 帧并发
    /// [`TokenEvent::MapBegin`]；空 map 的 `MapEnd` 由随后的
    /// [`DecodeAction::NeedEntryOrEnd`] 立即合成。
    NeedMapBegin,
    /// 读一个自由 map 头，**或**该位置是显式 null（容器型 `Option<map>`）。
    ///
    /// token 层先探测下一个 token 是否为格式的显式 null（MP nil `0xc0`、
    /// JSON `null`）：是则消费并发出 [`TokenEvent::Null`]；否则按
    /// [`DecodeAction::NeedMapBegin`] 继续读自由 map 头。与
    /// [`DecodeAction::NeedEntryOrEnd`] 同属「命名析取」，不引入动作集合。
    NeedMapBeginOrNull,
    /// 自由 map 的 entry 位置：下一个 token 可能是 map 结束，也可能是下一个
    /// entry 的 key。
    ///
    /// `key` 是该位置可接受的元素形状，复用 [`ElemKind`]：
    ///
    /// - [`ElemKind::Value`]：单个叶子 kind（String 与整数族）；
    /// - [`ElemKind::ValueOneOf`]：叶子级无 tag 联合（自定义 key 类型，如
    ///   `u16 | str`），token 层按首 tag 收敛到 concrete kind 后发
    ///   [`TokenEvent::Value`]；
    /// - 其它容器形状（`Struct` / `Seq` / `Map` / `Enum`）在 key 位置不受支持，
    ///   由 token 层报格式错误。
    ///
    /// parser 收到 key 的 [`TokenEvent::Value`]（`kind` 是 concrete kind）后返回
    /// 该 entry **value** 的动作（[`DecodeAction::NeedValue`] /
    /// [`DecodeAction::NeedSeqBegin`] / [`DecodeAction::NeedStructBegin`] /
    /// [`DecodeAction::NeedMapBegin`] ...）。value 完成后 parser 再次返回本动作；
    /// token 层据此推进 entry 计数，计数用尽（MP）或 peek `}`（JSON）时发
    /// [`TokenEvent::MapEnd`]。
    ///
    /// key 的 concrete kind 只支持 [`TokenKind::String`] 与整数 kind
    /// （`U8`..`U128`、`I8`..`I128`）；bool / char / float / unit / `Bytes`
    /// 由 token 层报格式错误（JSON 与 MP 一致）。
    NeedEntryOrEnd {
        /// key 的元素形状（单叶子或叶子级无 tag 联合）。
        key: ElemKind,
    },
    /// 动态协议：读任意一个值。
    ///
    /// 由手写动态状态机（`Value` / `Recording` / 回溯适配器）使用；**typed
    /// parser 不构造本动作**。token 层 peek 下一个 token：
    ///
    /// - 标量 → [`TokenEvent::Value`]（kind 为该标量的 concrete kind）；
    /// - 显式 null → [`TokenEvent::Null`]；
    /// - 数组/序列 → [`TokenEvent::SeqBegin`]；
    /// - 对象/map → [`TokenEvent::MapBegin`]。
    ///
    /// 在动态动作下，token 层会在上述事件前发出 [`TokenEvent::SourceSpan`]。
    /// 非自描述格式（如 Postcard）应报 [`TrMessageError::unsupported`]。
    ///
    /// [`TrMessageError::unsupported`]: crate::message::TrMessageError::unsupported
    NeedAny,
    /// 动态协议：动态序列的元素位置——下一 token 可能是任意元素，也可能是
    /// [`TokenEvent::SeqEnd`]。
    ///
    /// 任意元素按 [`DecodeAction::NeedAny`] 的规则开始；元素完成后 parser 再次
    /// 返回本动作。typed parser 不构造本动作。
    NeedAnyElemOrEnd,
    /// 动态协议：动态 map 的 entry 位置——下一 token 可能是标量 key，也可能是
    /// [`TokenEvent::MapEnd`]。
    ///
    /// key 必须是标量（String 或整数等单个叶子；JSON 对象 key 恒为字符串）：
    /// token 层发 [`TokenEvent::Value`]；复合 key（struct/seq/map）报格式错误。
    /// parser 收到 key 后返回读取 value 的动作（通常再次 [`DecodeAction::NeedAny`]），
    /// value 完成后 parser 再次返回本动作。typed parser 不构造本动作。
    NeedAnyEntryOrEnd,
    /// 解码完成。
    Done,
    /// 跳过当前位置的值。
    ///
    /// 由 [`UnknownPolicy::Skip`](crate::message::UnknownPolicy::Skip)（未知字段）
    /// 与 `DuplicatePolicy::{First,Last}`（重复字段）触发；token 层跨 feed 跳过
    /// 恰好一个完整值后把动作回到字段循环（JSON / MP 产品机均已实现）。
    ///
    /// 只适用于**单个自定界值**；非自定界的复合 wire（例如 MP `wrap = Bare` 的
    /// enum payload variant）不能安全跳过，应由格式层的配置约定避免。
    SkipValue,
}

impl DecodeAction {
    /// 把「容器开始」动作映射为序列元素形态；非容器开始动作返回 `None`。
    ///
    /// 组合层（derive 生成物）用它在 `NeedElemOrEnd` 里向 token 层声明元素形状。
    /// 集中成一个方法可以避免各容器生成点重复实现「动作 → [`ElemKind`]」映射。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{DecodeAction, ElemKind, TagWidth, TokenKind, TokenKindMask};
    ///
    /// assert_eq!(
    ///     DecodeAction::NeedEnumHead.elem_kind(),
    ///     Some(ElemKind::Enum)
    /// );
    /// assert_eq!(
    ///     DecodeAction::NeedSeqBegin.elem_kind(),
    ///     Some(ElemKind::Seq)
    /// );
    /// assert_eq!(
    ///     DecodeAction::NeedStructBegin {
    ///         key_width: TagWidth::U16,
    ///     }
    ///     .elem_kind(),
    ///     Some(ElemKind::Struct {
    ///         key_width: TagWidth::U16,
    ///     })
    /// );
    /// assert_eq!(
    ///     DecodeAction::NeedValue {
    ///         kind: TokenKind::U8,
    ///     }
    ///     .elem_kind(),
    ///     None
    /// );
    /// assert_eq!(
    ///     DecodeAction::NeedValueOneOf {
    ///         kinds: TokenKindMask::U16.union(TokenKindMask::STRING),
    ///     }
    ///     .elem_kind(),
    ///     None
    /// );
    /// ```
    pub const fn elem_kind(self) -> Option<ElemKind> {
        match self {
            DecodeAction::NeedStructBegin { key_width } => Some(ElemKind::Struct { key_width }),
            DecodeAction::NeedSeqBegin => Some(ElemKind::Seq),
            DecodeAction::NeedMapBegin => Some(ElemKind::Map),
            DecodeAction::NeedEnumHead => Some(ElemKind::Enum),
            _ => None,
        }
    }

    /// 把「容器开始」动作换成同一位置的「或显式 null」析取动作。
    ///
    /// 用于容器型 `Option<T>` 字段：parser 不知道 wire 上是 null 还是容器头，
    /// 因此让 token 层探测。非容器开始动作原样返回（与既有生成物的
    /// `__other => __other` 行为一致）。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{DecodeAction, TagWidth, TokenKindMask};
    ///
    /// assert_eq!(
    ///     DecodeAction::NeedEnumHead.or_null(),
    ///     DecodeAction::NeedEnumHeadOrNull
    /// );
    /// assert_eq!(
    ///     DecodeAction::NeedSeqBegin.or_null(),
    ///     DecodeAction::NeedSeqBeginOrNull
    /// );
    /// assert_eq!(
    ///     DecodeAction::NeedMapBegin.or_null(),
    ///     DecodeAction::NeedMapBeginOrNull
    /// );
    /// assert_eq!(
    ///     DecodeAction::NeedStructBegin {
    ///         key_width: TagWidth::U32,
    ///     }
    ///     .or_null(),
    ///     DecodeAction::NeedStructBeginOrNull {
    ///         key_width: TagWidth::U32,
    ///     }
    /// );
    /// assert_eq!(DecodeAction::Done.or_null(), DecodeAction::Done);
    /// assert_eq!(
    ///     DecodeAction::NeedValueOneOf {
    ///         kinds: TokenKindMask::U16.union(TokenKindMask::STRING),
    ///     }
    ///     .or_null(),
    ///     DecodeAction::NeedValueOneOf {
    ///         kinds: TokenKindMask::U16.union(TokenKindMask::STRING),
    ///     }
    /// );
    /// ```
    pub const fn or_null(self) -> DecodeAction {
        match self {
            DecodeAction::NeedStructBegin { key_width } => {
                DecodeAction::NeedStructBeginOrNull { key_width }
            }
            DecodeAction::NeedSeqBegin => DecodeAction::NeedSeqBeginOrNull,
            DecodeAction::NeedMapBegin => DecodeAction::NeedMapBeginOrNull,
            DecodeAction::NeedEnumHead => DecodeAction::NeedEnumHeadOrNull,
            other => other,
        }
    }
}

/// 复合层 → 字节层：下一步写什么。
///
/// `count` 用 `usize`：写出方永远知道实际数量；解码事件才用
/// `Option<usize>`（格式可能没有长度头）。
///
/// 叶子值统一用 [`EncodeValue`] 携带借用或 owned 数据；因此本枚举 `Clone` 但
/// **不再 `Copy`**。generator 侧错误（适配器转换失败、校验失败等）通过
/// [`EncodeAction::Fail`] 上报。
///
/// 公共枚举封闭：新增变体视为 breaking（generator 生成物与手写协议机可以穷尽
/// `match`）。
#[derive(Clone, Debug, PartialEq)]
pub enum EncodeAction<'v> {
    /// 写一个 struct / map 头。
    WriteStructBegin {
        /// 字段数。
        count: usize,
        /// 字段 key 的固定宽度。
        key_width: TagWidth,
    },
    /// 写 struct 结束。
    WriteStructEnd,
    /// 写一个序列 / 数组头。
    WriteSeqBegin {
        /// 元素数。
        count: usize,
    },
    /// 写序列结束。
    WriteSeqEnd,
    /// 写一个自由 map 头（entry 数 + 头字节）。
    ///
    /// 自由 map 与 struct 布局无关：MP 下永远是普通 MP map 头
    /// （fixmap/map16/map32），JSON 下是 `{`。
    WriteMapBegin {
        /// entry 数。
        count: usize,
    },
    /// 写自由 map 结束；JSON 写 `}`，MP 无字节输出（仅 ack 推进）。
    WriteMapEnd,
    /// 写 entry 的 key（值容器随后由 `WriteSeq*` / `WriteStruct*` /
    /// `WriteMap*` 等动作写出，最后用 [`EncodeAction::WriteEntryEnd`] 收尾）。
    ///
    /// `kind` / `value` 是 **key** 的语义种类与借用值；token 层用 `value` 的
    /// [`ValueRef`] 变体决定 wire 写法，`kind` 用于 JSON key 策略与「不支持
    /// 的 key kind」校验（只有 `String` 与整数 kind 可用作 key）。
    WriteEntryBegin {
        /// key 的叶子语义种类。
        kind: TokenKind,
        /// 借出的 key 值。
        value: EncodeValue<'v>,
    },
    /// 写 entry 的 key（叶子级无 tag 联合形状）。
    ///
    /// 与 [`EncodeAction::WriteEntryBegin`] 一样写 key，额外用 `keys` 声明该 key
    /// 在 wire 上可能的 concrete kind 集合（`kind` 必须属于 `keys`）。token 层用
    /// `keys` 判断 key 形状是否被格式支持：JSON 对象 key 恒为字符串，无 tag 联合
    /// 无法双向区分，因此 JSON 报 `UnsupportedMapKey`；MP 按 `kind` / `value`
    /// 写出该叶子。value 容器随后写出，最后用
    /// [`EncodeAction::WriteEntryEnd`] 收尾，完成时回报
    /// [`EncodeAck::EntryBegin`]（与 [`EncodeAction::WriteEntryBegin`] 共用）。
    WriteEntryBeginOneOf {
        /// key 可能出现的 concrete kind 集合。
        keys: TokenKindMask,
        /// 本次 key 的 concrete kind（必须属于 `keys`）。
        kind: TokenKind,
        /// 借出的 key 值。
        value: EncodeValue<'v>,
    },
    /// 结束一个 `WriteEntryBegin` 开始的 entry。
    ///
    /// JSON / MP 都无字节输出，仅用于把 ack 推进到 generator（generator 据此
    /// 回到 entry 循环）。
    WriteEntryEnd,
    /// 一次写 entry 的 key 与 leaf value。
    ///
    /// `key_kind` / `key` 是 key 的语义种类与借用值；`value_kind` / `value` 是
    /// leaf value 的语义种类与借用值。value 是容器时改用
    /// [`EncodeAction::WriteEntryBegin`] + 容器动作 + `WriteEntryEnd`。
    WriteEntry {
        /// key 的叶子语义种类。
        key_kind: TokenKind,
        /// 借出的 key 值。
        key: EncodeValue<'v>,
        /// leaf value 的语义种类。
        value_kind: TokenKind,
        /// 借出的 leaf value。
        value: EncodeValue<'v>,
    },
    /// 写 union 的 variant 标识。
    ///
    /// `tag` / `width` 供 MP token 层写固定宽度 uint，`name` 供 JSON token 层写
    /// 字符串；两侧都忽略对方需要的字段。enum 的 variant 标识也复用本动作：
    /// 外层包裹由 [`EncodeAction::WriteEnumHead`] 先写，本动作只写标识本身
    /// （名字 / 整数 tag / 最小宽度索引由产品机按配置选择）。
    WriteVariantTag {
        /// variant tag。
        tag: u32,
        /// tag 的固定宽度。
        width: TagWidth,
        /// variant 名（Rust 标识符）。
        name: &'static str,
    },
    /// 写 enum union 头（外层包裹形状由产品机按配置决定）。
    ///
    /// `has_payload` 是该 variant 是否携带 payload（unit variant 为 `false`）：
    /// 产品机据此决定 unit variant 的包裹/裸标识策略，以及是否需要吞掉随后的
    /// unit payload 动作。随后 generator 会发 [`EncodeAction::WriteVariantTag`]，
    /// 再发 payload 动作，最后以 [`EncodeAction::WriteEnumEnd`] 收尾。
    WriteEnumHead {
        /// 该 variant 是否携带 payload。
        has_payload: bool,
    },
    /// 写 enum union 结束（产品机按 `WriteEnumHead` 时选择的包裹形状收尾）。
    WriteEnumEnd,
    /// 写字段 key，字段值的容器随后写出。
    WriteFieldBegin {
        /// 字段身份。
        field: FieldRef,
        /// 字段 key 的固定宽度。
        key_width: TagWidth,
    },
    /// 结束一个 `WriteFieldBegin` 开始的字段。
    WriteFieldEnd,
    /// 一次写字段 key 与叶子值。
    WriteField {
        /// 字段身份。
        field: FieldRef,
        /// 字段 key 的固定宽度。
        key_width: TagWidth,
        /// 叶子值的语义种类。
        kind: TokenKind,
        /// 借出的叶子值。
        value: EncodeValue<'v>,
    },
    /// 写一个叶子值（容器元素 / union payload）。
    WriteValue {
        /// 叶子值的语义种类。
        kind: TokenKind,
        /// 借出的叶子值。
        value: EncodeValue<'v>,
    },
    /// 编码失败：适配器转换失败、校验失败、格式能力不支持等。
    ///
    /// generator 的 `next()` 不能返回 `Result`，因此错误经本动作上报；format
    /// 产品机把它转换成自己的编码错误（并保留附件/路径）。
    Fail(TrMessageError),
    /// 编码完成。
    Done,
}

impl EncodeAction<'_> {
    /// 把所有借用数据转成 owned，得到 `'static` 动作（用于 owned 动作缓冲与重放）。
    ///
    /// `FromInto` / `TryFromInto` 等适配器先驱动临时表示的子 generator 到
    /// `Done`，把动作全部 `into_owned()` 缓冲后再重放。
    ///
    /// # Examples
    ///
    /// ```
    /// use abs_denco::message::{EncodeAction, EncodeValue};
    ///
    /// let text = std::string::String::from("owned");
    /// let action = EncodeAction::WriteValue {
    ///     kind: abs_denco::message::TokenKind::String,
    ///     value: EncodeValue::String(text.as_str()),
    /// };
    /// let owned = action.into_owned();
    /// assert_eq!(
    ///     owned,
    ///     EncodeAction::WriteValue {
    ///         kind: abs_denco::message::TokenKind::String,
    ///         value: EncodeValue::OwnedString("owned".into()),
    ///     }
    /// );
    /// ```
    pub fn into_owned(self) -> EncodeAction<'static> {
        match self {
            EncodeAction::WriteStructBegin { count, key_width } => {
                EncodeAction::WriteStructBegin { count, key_width }
            }
            EncodeAction::WriteStructEnd => EncodeAction::WriteStructEnd,
            EncodeAction::WriteSeqBegin { count } => EncodeAction::WriteSeqBegin { count },
            EncodeAction::WriteSeqEnd => EncodeAction::WriteSeqEnd,
            EncodeAction::WriteMapBegin { count } => EncodeAction::WriteMapBegin { count },
            EncodeAction::WriteMapEnd => EncodeAction::WriteMapEnd,
            EncodeAction::WriteEntryBegin { kind, value } => EncodeAction::WriteEntryBegin {
                kind,
                value: value.into_owned(),
            },
            EncodeAction::WriteEntryBeginOneOf { keys, kind, value } => {
                EncodeAction::WriteEntryBeginOneOf {
                    keys,
                    kind,
                    value: value.into_owned(),
                }
            }
            EncodeAction::WriteEntryEnd => EncodeAction::WriteEntryEnd,
            EncodeAction::WriteEntry {
                key_kind,
                key,
                value_kind,
                value,
            } => EncodeAction::WriteEntry {
                key_kind,
                key: key.into_owned(),
                value_kind,
                value: value.into_owned(),
            },
            EncodeAction::WriteVariantTag { tag, width, name } => {
                EncodeAction::WriteVariantTag { tag, width, name }
            }
            EncodeAction::WriteEnumHead { has_payload } => {
                EncodeAction::WriteEnumHead { has_payload }
            }
            EncodeAction::WriteEnumEnd => EncodeAction::WriteEnumEnd,
            EncodeAction::WriteFieldBegin { field, key_width } => {
                EncodeAction::WriteFieldBegin { field, key_width }
            }
            EncodeAction::WriteFieldEnd => EncodeAction::WriteFieldEnd,
            EncodeAction::WriteField {
                field,
                key_width,
                kind,
                value,
            } => EncodeAction::WriteField {
                field,
                key_width,
                kind,
                value: value.into_owned(),
            },
            EncodeAction::WriteValue { kind, value } => EncodeAction::WriteValue {
                kind,
                value: value.into_owned(),
            },
            EncodeAction::Fail(error) => EncodeAction::Fail(error),
            EncodeAction::Done => EncodeAction::Done,
        }
    }
}

/// 字节层 → 复合层：上一个写动作已经完成。
///
/// generator 据此推进 cursor；每个 `EncodeAction` 对应一个 ack。
///
/// 公共枚举封闭：新增变体视为 breaking（generator 生成物与手写产品机可以穷尽
/// `match`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeAck {
    /// `WriteStructBegin` 完成。
    StructBegin,
    /// `WriteStructEnd` 完成。
    StructEnd,
    /// `WriteSeqBegin` 完成。
    SeqBegin,
    /// `WriteSeqEnd` 完成。
    SeqEnd,
    /// `WriteMapBegin` 完成。
    MapBegin,
    /// `WriteMapEnd` 完成。
    MapEnd,
    /// `WriteEntryBegin` / `WriteEntryBeginOneOf` 完成（key 已写出）。
    EntryBegin,
    /// `WriteEntryEnd` 完成。
    EntryEnd,
    /// `WriteEntry` 完成（key 与 leaf value 都已写出）。
    Entry,
    /// `WriteVariantTag` 完成。
    VariantTag,
    /// `WriteEnumHead` 完成。
    EnumHead,
    /// `WriteEnumEnd` 完成。
    EnumEnd,
    /// `WriteFieldBegin` 完成。
    FieldBegin,
    /// `WriteFieldEnd` 完成。
    FieldEnd,
    /// `WriteField` 完成。
    Field,
    /// `WriteValue` 完成。
    Value,
}

#[cfg(test)]
mod tests_ {
    use super::{
        DecodeAction, ElemKind, EncodeAck, EncodeAction, EncodeValue, EnumWrap, TagWidth,
        TokenEvent, TokenKind, TokenKindMask,
    };

    /// 验证 `TagWidth` 的 wire 字节数与掩码。
    /// Verify `TagWidth` byte width and mask.
    ///
    /// - 目标 / Goal：U16 为 2 字节 / `0xffff`，U32 为 4 字节 / `0xffff_ffff`。
    ///   / U16 is 2 bytes / `0xffff`; U32 is 4 bytes / `0xffff_ffff`.
    /// - 手段 / Method：分别对两个变体调用 `bytes()` 与 `mask()`。
    ///   / Call `bytes()` and `mask()` on both variants.
    /// - 判定 / Criteria：返回值等于预期常量。
    ///   / The results equal the expected constants.
    #[test]
    fn tag_width_bytes_and_mask_() {
        assert_eq!(TagWidth::U16.bytes(), 2usize);
        assert_eq!(TagWidth::U32.bytes(), 4usize);
        assert_eq!(TagWidth::U16.mask(), 0xffffu32);
        assert_eq!(TagWidth::U32.mask(), 0xffff_ffffu32);
    }

    /// 验证 `TagWidth` 掩码能按宽度截断 tag 值。
    /// Verify `TagWidth::mask` truncates a tag value to the width.
    ///
    /// - 目标 / Goal：u16 值域只保留低 16 位。
    ///   / Only the low 16 bits survive for u16.
    /// - 手段 / Method：对 `0x1234_5678` 分别做两种掩码。
    ///   / Apply both masks to `0x1234_5678`.
    /// - 判定 / Criteria：结果分别为 `0x5678` 与 `0x1234_5678`。
    ///   / The results are `0x5678` and `0x1234_5678`.
    #[test]
    fn tag_width_mask_truncates_() {
        let value = 0x1234_5678u32;
        assert_eq!(value & TagWidth::U16.mask(), 0x5678u32);
        assert_eq!(value & TagWidth::U32.mask(), value);
    }

    /// 验证 `DecodeAction::elem_kind` 的容器动作映射。
    /// Verify the container-action mapping of `DecodeAction::elem_kind`.
    ///
    /// - 目标 / Goal：`NeedStructBegin` / `NeedSeqBegin` / `NeedMapBegin` /
    ///   `NeedEnumHead` 分别映射为 `ElemKind::Struct` / `Seq` / `Map` / `Enum`，
    ///   且 `Struct` 保留 `key_width`；非容器开始动作返回 `None`。
    ///   / `NeedStructBegin` / `NeedSeqBegin` / `NeedMapBegin` /
    ///   `NeedEnumHead` map to `ElemKind::Struct` / `Seq` / `Map` / `Enum`
    ///   (keeping `key_width` for `Struct`); non-container actions return `None`.
    /// - 手段 / Method：对四个容器动作与 `NeedValue` / `NeedVariantTag` /
    ///   `NeedFieldOrEnd` / `NeedEnumEnd` / `Done` / `SkipValue` 调用 `elem_kind()`。
    ///   / Call `elem_kind()` on the four container actions and on `NeedValue` /
    ///   `NeedVariantTag` / `NeedFieldOrEnd` / `NeedEnumEnd` / `Done` /
    ///   `SkipValue`.
    /// - 判定 / Criteria：容器动作返回对应的 `Some(ElemKind)`，其余返回 `None`。
    ///   / Container actions return the matching `Some(ElemKind)`; the rest
    ///   return `None`.
    #[test]
    fn decode_action_elem_kind_maps_container_actions_() {
        assert_eq!(
            DecodeAction::NeedStructBegin {
                key_width: TagWidth::U16,
            }
            .elem_kind(),
            Some(ElemKind::Struct {
                key_width: TagWidth::U16,
            })
        );
        assert_eq!(
            DecodeAction::NeedStructBegin {
                key_width: TagWidth::U32,
            }
            .elem_kind(),
            Some(ElemKind::Struct {
                key_width: TagWidth::U32,
            })
        );
        assert_eq!(DecodeAction::NeedSeqBegin.elem_kind(), Some(ElemKind::Seq));
        assert_eq!(DecodeAction::NeedMapBegin.elem_kind(), Some(ElemKind::Map));
        assert_eq!(DecodeAction::NeedEnumHead.elem_kind(), Some(ElemKind::Enum));

        let non_container = [
            DecodeAction::NeedValue {
                kind: TokenKind::U8,
            },
            DecodeAction::NeedValueOneOf {
                kinds: TokenKindMask::U16.union(TokenKindMask::STRING),
            },
            DecodeAction::NeedVariantTag {
                tag_width: TagWidth::U16,
            },
            DecodeAction::NeedFieldOrEnd,
            DecodeAction::NeedEnumEnd,
            DecodeAction::Done,
            DecodeAction::SkipValue,
        ];
        for action in non_container {
            assert_eq!(action.elem_kind(), None, "{action:?} 不应是容器开始动作");
        }
    }

    /// 验证 `DecodeAction::or_null` 的容器动作映射与其余动作原样返回。
    /// Verify the container mapping of `DecodeAction::or_null` and that other
    /// actions pass through unchanged.
    ///
    /// - 目标 / Goal：`NeedStructBegin` / `NeedSeqBegin` / `NeedMapBegin` /
    ///   `NeedEnumHead` 分别映射为对应的 `OrNull` 析取动作（`Struct` 保留
    ///   `key_width`）；其余动作原样返回，不改变既有语义。
    ///   / The four container actions map to their `OrNull` variants (keeping
    ///   `key_width` for `Struct`); all other actions pass through unchanged.
    /// - 手段 / Method：对四种容器动作与 `NeedEnumEnd` / `NeedValue` /
    ///   `NeedVariantTag` / `NeedFieldOrEnd` / `Done` 调用 `or_null()`。
    ///   / Call `or_null()` on the four container actions plus `NeedEnumEnd` /
    ///   `NeedValue` / `NeedVariantTag` / `NeedFieldOrEnd` / `Done`.
    /// - 判定 / Criteria：容器动作等于对应 `...OrNull` 变体；其余动作等于自身。
    ///   / Container actions equal their `...OrNull` variants; the rest equal
    ///   themselves.
    #[test]
    fn decode_action_or_null_preserves_container_actions_() {
        assert_eq!(
            DecodeAction::NeedStructBegin {
                key_width: TagWidth::U16,
            }
            .or_null(),
            DecodeAction::NeedStructBeginOrNull {
                key_width: TagWidth::U16,
            }
        );
        assert_eq!(
            DecodeAction::NeedStructBegin {
                key_width: TagWidth::U32,
            }
            .or_null(),
            DecodeAction::NeedStructBeginOrNull {
                key_width: TagWidth::U32,
            }
        );
        assert_eq!(
            DecodeAction::NeedSeqBegin.or_null(),
            DecodeAction::NeedSeqBeginOrNull
        );
        assert_eq!(
            DecodeAction::NeedMapBegin.or_null(),
            DecodeAction::NeedMapBeginOrNull
        );
        assert_eq!(
            DecodeAction::NeedEnumHead.or_null(),
            DecodeAction::NeedEnumHeadOrNull
        );

        let unchanged = [
            DecodeAction::NeedEnumEnd,
            DecodeAction::NeedEnumHeadOrNull,
            DecodeAction::NeedValue {
                kind: TokenKind::Bool,
            },
            DecodeAction::NeedValueOneOf {
                kinds: TokenKindMask::U16.union(TokenKindMask::STRING),
            },
            DecodeAction::NeedVariantTag {
                tag_width: TagWidth::U32,
            },
            DecodeAction::NeedFieldOrEnd,
            DecodeAction::Done,
            DecodeAction::SkipValue,
        ];
        for action in unchanged {
            assert_eq!(action.or_null(), action, "{action:?} 应原样返回");
        }
    }

    /// 验证新增 union 级原语可公开构造、比较与复制。
    /// Verify the new union-level primitives are publicly constructible,
    /// comparable and `Copy`.
    ///
    /// - 目标 / Goal：`EnumWrap` 三个形状、enum 级事件/动作/ack 暴露在
    ///   `abs_denco::message` 中，且 derive 生成物需要的字段（`wrap` /
    ///   `has_payload`）可读。
    ///   / The three `EnumWrap` shapes and the enum-level event/action/ack
    ///   variants are public in `abs_denco::message`, and the fields the derive
    ///   output needs (`wrap` / `has_payload`) are readable.
    /// - 手段 / Method：构造全部 enum 级原语并做相等断言/字段读取。
    ///   / Construct every enum-level primitive and assert equality/read fields.
    /// - 判定 / Criteria：构造的值与自身相等，字段值符合构造参数。
    ///   / Each constructed value equals itself and its fields match the
    ///   constructor arguments.
    #[test]
    fn enum_primitives_are_public_and_copy_() {
        let wraps = [EnumWrap::Array2, EnumWrap::Map1, EnumWrap::Bare];
        for wrap in wraps {
            let event = TokenEvent::EnumBegin { wrap };
            let copied = event;
            assert_eq!(copied, TokenEvent::EnumBegin { wrap });
        }
        let copied = TokenEvent::EnumEnd;
        assert_eq!(copied, TokenEvent::EnumEnd);

        let head = EncodeAction::WriteEnumHead { has_payload: true };
        let EncodeAction::WriteEnumHead { has_payload } = head else {
            unreachable!("构造的动作就是 WriteEnumHead");
        };
        assert!(has_payload);
        let unit_head = EncodeAction::WriteEnumHead { has_payload: false };
        let EncodeAction::WriteEnumHead { has_payload } = unit_head else {
            unreachable!("构造的动作就是 WriteEnumHead");
        };
        assert!(!has_payload);
        let end = EncodeAction::WriteEnumEnd;
        assert_eq!(end, EncodeAction::WriteEnumEnd);

        let head_ack = EncodeAck::EnumHead;
        assert_eq!(head_ack, EncodeAck::EnumHead);
        let end_ack = EncodeAck::EnumEnd;
        assert_eq!(end_ack, EncodeAck::EnumEnd);

        let value = EncodeAction::WriteValue {
            kind: TokenKind::Unit,
            value: EncodeValue::Null,
        };
        let value_copy = value.clone();
        assert_eq!(value_copy, value);
    }

    /// 验证 `TokenKindMask` 的 17 个具名常量与 bit 布局。
    /// Verify the 17 named constants and bit layout of `TokenKindMask`.
    ///
    /// - 目标 / Goal：17 个 kind 各占一个唯一 bit（0..=16），`ALL` 恰好是它们的
    ///   并集，bit 17..=31 保留为 0。
    ///   / Each of the 17 kinds owns a unique bit (0..=16), `ALL` is exactly their
    ///   union, and bits 17..=31 are reserved as zero.
    /// - 手段 / Method：列出 (常量, 期望 bit) 表，检查原值、互不等、并集等于
    ///   `ALL`、`ALL` 的高位为 0。
    ///   / List a (constant, expected bit) table, check raw values, pairwise
    ///   distinctness, union equality with `ALL`, and that `ALL` has no high bits.
    /// - 判定 / Criteria：每项原值等于 `1 << bit`，`ALL` 的原始值等于
    ///   `0x1_ffff`，且 17 个常量的并集与之逐位相等。
    ///   / Each raw value equals `1 << bit`, `ALL`'s raw value is `0x1_ffff`,
    ///   and the 17-constant union is bit-for-bit equal.
    #[test]
    fn token_kind_mask_bits_() {
        let table = [
            (TokenKind::U8, TokenKindMask::U8, 0u32),
            (TokenKind::U16, TokenKindMask::U16, 1u32),
            (TokenKind::U32, TokenKindMask::U32, 2u32),
            (TokenKind::U64, TokenKindMask::U64, 3u32),
            (TokenKind::U128, TokenKindMask::U128, 4u32),
            (TokenKind::I8, TokenKindMask::I8, 5u32),
            (TokenKind::I16, TokenKindMask::I16, 6u32),
            (TokenKind::I32, TokenKindMask::I32, 7u32),
            (TokenKind::I64, TokenKindMask::I64, 8u32),
            (TokenKind::I128, TokenKindMask::I128, 9u32),
            (TokenKind::F32, TokenKindMask::F32, 10u32),
            (TokenKind::F64, TokenKindMask::F64, 11u32),
            (TokenKind::Bool, TokenKindMask::BOOL, 12u32),
            (TokenKind::Char, TokenKindMask::CHAR, 13u32),
            (TokenKind::Unit, TokenKindMask::UNIT, 14u32),
            (TokenKind::String, TokenKindMask::STRING, 15u32),
            (TokenKind::Bytes, TokenKindMask::BYTES, 16u32),
        ];
        let mut seen = 0u32;
        let mut union = TokenKindMask(0u32);
        for (kind, mask, bit) in table {
            assert_eq!(mask, TokenKindMask(1u32 << bit), "{kind:?} 的 bit 不符");
            union = union.union(mask);
            assert_eq!(seen & mask.0, 0u32, "{kind:?} 的 bit 与其他 kind 重复");
            seen |= mask.0;
        }
        assert_eq!(union, TokenKindMask::ALL);
        assert_eq!(TokenKindMask::ALL, TokenKindMask(0x0001_ffffu32));
        assert_eq!(TokenKindMask::ALL.0 >> 17u32, 0u32, "bit 17..=31 必须保留");
    }

    /// 验证 `from_kind` 对全部 17 个变体都是穷尽且一致的。
    /// Verify `from_kind` is exhaustive and consistent for all 17 variants.
    ///
    /// - 目标 / Goal：`TokenKindMask::from_kind(kind)` 等于该 kind 的具名常量，
    ///   且结果恰好是单 bit。
    ///   / `TokenKindMask::from_kind(kind)` equals the named constant and yields
    ///   exactly one bit.
    /// - 手段 / Method：遍历 17 个 kind，比较 `from_kind` 与具名常量，并检查
    ///   `0 < raw < ALL` 且 raw 是 2 的幂。
    ///   / Iterate all 17 kinds, compare `from_kind` with the named constant and
    ///   check that raw is a power of two with `0 < raw < ALL`.
    /// - 判定 / Criteria：全部相等，raw 的 popcount 为 1。
    ///   / All comparisons hold and every raw value has a popcount of one.
    #[test]
    fn token_kind_mask_from_kind_is_exhaustive_() {
        let kinds = [
            (TokenKind::U8, TokenKindMask::U8),
            (TokenKind::U16, TokenKindMask::U16),
            (TokenKind::U32, TokenKindMask::U32),
            (TokenKind::U64, TokenKindMask::U64),
            (TokenKind::U128, TokenKindMask::U128),
            (TokenKind::I8, TokenKindMask::I8),
            (TokenKind::I16, TokenKindMask::I16),
            (TokenKind::I32, TokenKindMask::I32),
            (TokenKind::I64, TokenKindMask::I64),
            (TokenKind::I128, TokenKindMask::I128),
            (TokenKind::F32, TokenKindMask::F32),
            (TokenKind::F64, TokenKindMask::F64),
            (TokenKind::Bool, TokenKindMask::BOOL),
            (TokenKind::Char, TokenKindMask::CHAR),
            (TokenKind::Unit, TokenKindMask::UNIT),
            (TokenKind::String, TokenKindMask::STRING),
            (TokenKind::Bytes, TokenKindMask::BYTES),
        ];
        for (kind, mask) in kinds {
            let single = TokenKindMask::from_kind(kind);
            assert_eq!(single, mask, "{kind:?} 的映射不符");
            assert_eq!(single.0.count_ones(), 1u32, "{kind:?} 必须恰好占 1 bit");
        }
    }

    /// 验证 `contains` 与 `union` 的集合语义。
    /// Verify the set semantics of `contains` and `union`.
    ///
    /// - 目标 / Goal：`union` 是并集、`contains` 按 bit 判断；`ALL` 含全部 kind，
    ///   保持私有字段的同时可以逐项查询。
    ///   / `union` is the set union and `contains` is per-bit; `ALL` contains
    ///   every kind while the field stays private.
    /// - 手段 / Method：构造 `U16 | STRING`，检查成员与非成员；再与自身 union、
    ///   与 `ALL` union，并遍历 17 个 kind 检查 `ALL` 的包含关系。
    ///   / Build `U16 | STRING`, check members/non-members, union with itself and
    ///   with `ALL`, then iterate all 17 kinds against `ALL`.
    /// - 判定 / Criteria：并集结果符合集合语义，`ALL` 对所有 kind 返回 `true`。
    ///   / Union results follow set semantics and `ALL` returns `true` for every
    ///   kind.
    #[test]
    fn token_kind_mask_contains_and_union_() {
        let kinds = TokenKindMask::U16.union(TokenKindMask::STRING);
        assert!(kinds.contains(TokenKind::U16));
        assert!(kinds.contains(TokenKind::String));
        assert!(!kinds.contains(TokenKind::U32));
        assert!(!kinds.contains(TokenKind::Char));
        assert_eq!(kinds.union(kinds), kinds);
        assert_eq!(kinds.union(TokenKindMask::ALL), TokenKindMask::ALL);

        let all = [
            TokenKind::U8,
            TokenKind::U16,
            TokenKind::U32,
            TokenKind::U64,
            TokenKind::U128,
            TokenKind::I8,
            TokenKind::I16,
            TokenKind::I32,
            TokenKind::I64,
            TokenKind::I128,
            TokenKind::F32,
            TokenKind::F64,
            TokenKind::Bool,
            TokenKind::Char,
            TokenKind::Unit,
            TokenKind::String,
            TokenKind::Bytes,
        ];
        for kind in all {
            assert!(TokenKindMask::ALL.contains(kind), "ALL 应包含 {kind:?}");
        }
    }
}
