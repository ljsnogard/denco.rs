//! 复合层原语：跨格式共享的语义 token、动作与借用引用类型。
//!
//! 本文件只定义与 wire 格式无关的公共类型。`ValueRef` / `TokenEvent` 借用
//! token 层在本次调用内解析出的临时值，生命周期契约见各类型文档；消息层必须
//! 在 `on_event` 内把需要保留的值拷贝到自己的槽里。

/// tag / key 的固定宽度。
///
/// 宽度是类型 schema 的属性（`TrMessageDecoder::TAG_WIDTH` /
/// `TrMessageEncoder::TAG_WIDTH`），随动作与容器帧流动；token 层只据此读写固定
/// 宽度 uint，不参与「哪个名字对应哪个 tag」的判断。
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

/// 字节层 → 复合层：一个语义 token。
///
/// # 生命周期契约
///
/// `'k` 的借用（`VariantName` / `FieldKey::Name` / `ValueRef`）只在本次
/// `on_event` 调用内有效；parser 生成物不得把它们存进状态。
///
/// `StructBegin` / `SeqBegin` 的 `count` 表达格式是否提供长度头：JSON 为
/// `None`，MP 为 `Some(len)`。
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
    NeedVariantTag {
        /// variant tag 的固定宽度。
        tag_width: TagWidth,
    },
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
    /// - `ElemKind::Struct` / `ElemKind::Seq` / `ElemKind::Map`：发
    ///   [`TokenEvent::Null`]（与字段位置容器型 Option 一致，无 kind）。
    NeedElemOrEnd {
        /// 元素形态。
        elem: ElemKind,
        /// 元素位置是否接受显式 null。
        allow_null: bool,
    },
    /// 读一个已知种类的叶子值。
    NeedValue {
        /// 叶子值的语义种类。
        kind: TokenKind,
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
    /// key 是一个 leaf 值，kind 由 schema 的 `K` 类型决定；parser 收到 key 的
    /// [`TokenEvent::Value`]（`kind == key`）后返回该 entry **value** 的动作
    /// （[`DecodeAction::NeedValue`] / [`DecodeAction::NeedSeqBegin`] /
    /// [`DecodeAction::NeedStructBegin`] / [`DecodeAction::NeedMapBegin`] ...）。
    /// value 完成后 parser 再次返回本动作；token 层据此推进 entry 计数，
    /// 计数用尽（MP）或 peek `}`（JSON）时发 [`TokenEvent::MapEnd`]。
    ///
    /// `key` 只支持 [`TokenKind::String`] 与整数 kind（`U8`..`U128`、
    /// `I8`..`I128`）；bool / char / float / unit / `Bytes` 作为 map key 由
    /// token 层报格式错误（JSON 与 MP 一致），derive 侧应拒绝这些 `K` 类型。
    NeedEntryOrEnd {
        /// key 的叶子语义种类。
        key: TokenKind,
    },
    /// 解码完成。
    Done,
    /// 跳过当前位置的值。
    ///
    /// v1 未实现（未知字段策略只支持 `Error`）；保留该动作给 `UnknownPolicy::Skip`
    /// 扩展，需要 token 层具备通用跳过能力后再启用。
    SkipValue,
}

/// 复合层 → 字节层：下一步写什么。
///
/// `count` 用 `usize`：写出方永远知道实际数量；解码事件才用
/// `Option<usize>`（格式可能没有长度头）。
#[derive(Clone, Copy, Debug, PartialEq)]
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
        value: ValueRef<'v>,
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
        key: ValueRef<'v>,
        /// leaf value 的语义种类。
        value_kind: TokenKind,
        /// 借出的 leaf value。
        value: ValueRef<'v>,
    },
    /// 写 union 的 variant 标识。
    ///
    /// `tag` / `width` 供 MP token 层写固定宽度 uint，`name` 供 JSON token 层写
    /// 字符串；两侧都忽略对方需要的字段。
    WriteVariantTag {
        /// variant tag。
        tag: u32,
        /// tag 的固定宽度。
        width: TagWidth,
        /// variant 名（Rust 标识符）。
        name: &'static str,
    },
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
        value: ValueRef<'v>,
    },
    /// 写一个叶子值（容器元素 / union payload）。
    WriteValue {
        /// 叶子值的语义种类。
        kind: TokenKind,
        /// 借出的叶子值。
        value: ValueRef<'v>,
    },
    /// 编码完成。
    Done,
}

/// 字节层 → 复合层：上一个写动作已经完成。
///
/// generator 据此推进 cursor；每个 `EncodeAction` 对应一个 ack。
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
    /// `WriteEntryBegin` 完成（key 已写出）。
    EntryBegin,
    /// `WriteEntryEnd` 完成。
    EntryEnd,
    /// `WriteEntry` 完成（key 与 leaf value 都已写出）。
    Entry,
    /// `WriteVariantTag` 完成。
    VariantTag,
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
    use super::TagWidth;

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
}
