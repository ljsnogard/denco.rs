//! 内置叶子类型的 [`TrMapKey`] 实现。
//!
//! 自由 map 的 key 在 wire 上只占一个叶子 token；v0.2 的 derive 按 schema 直接
//! 处理内置 key（`String` 与整数族），但适配器（如 `adapters::BTreeMap<Same, V>`）
//! 需要通过 [`TrMapKey`] 获得 key 的候选 kind 集合与编码投影。本模块为内置
//! key 类型补齐这些实现：
//!
//! - 整数族：`u8`..=`u128`、`i8`..=`i128`（single kind）；
//! - 字符串：`alloc::string::String` 与 `str_alloc` 下的 `abs_str::String<A>`。
//!
//! 与协议一致：bool / char / float / unit / `Bytes` 不作为 map key，故不实现。

use alloc::string::String as AllocString;

use super::{EncodeValue, TokenKind, TokenKindMask, TrMapKey};

macro_rules! impl_int_map_key_ {
    ($(($ty:ty, $kind:ident, $mask:ident)),* $(,)?) => {
        $(
            impl TrMapKey for $ty {
                const KINDS: TokenKindMask = TokenKindMask::$mask;

                fn key_ref(&self) -> (TokenKind, EncodeValue<'_>) {
                    (TokenKind::$kind, EncodeValue::$kind(*self))
                }
            }
        )*
    };
}

impl_int_map_key_!(
    (u8, U8, U8),
    (u16, U16, U16),
    (u32, U32, U32),
    (u64, U64, U64),
    (u128, U128, U128),
    (i8, I8, I8),
    (i16, I16, I16),
    (i32, I32, I32),
    (i64, I64, I64),
    (i128, I128, I128),
);

impl TrMapKey for AllocString {
    const KINDS: TokenKindMask = TokenKindMask::STRING;

    fn key_ref(&self) -> (TokenKind, EncodeValue<'_>) {
        (TokenKind::String, EncodeValue::String(self.as_str()))
    }
}

#[cfg(feature = "str_alloc")]
impl<A> TrMapKey for abs_str::String<A>
where
    A: core::alloc::Allocator,
{
    const KINDS: TokenKindMask = TokenKindMask::STRING;

    fn key_ref(&self) -> (TokenKind, EncodeValue<'_>) {
        (TokenKind::String, EncodeValue::String(self.as_str()))
    }
}

#[cfg(test)]
mod tests_ {
    use alloc::{alloc::Global, string::String as AllocString};

    use crate::message::{EncodeValue, TokenKind, TokenKindMask, TrMapKey};

    /// 验证整数族内置 key 的 `KINDS` 与 `key_ref` 投影。
    /// Verify the `KINDS` and `key_ref` projection of built-in integer keys.
    ///
    /// - 目标 / Goal：每个整数类型声明对应单 kind，`key_ref` 返回同 kind 的
    ///   `EncodeValue` 与自身值。
    ///   / Each integer type declares its single kind and `key_ref` returns a matching
    ///   `EncodeValue` carrying the value.
    /// - 手段 / Method：逐个类型调用 `KINDS.contains` 与 `key_ref()` 并断言。
    ///   / Call `KINDS.contains` and `key_ref()` on each type and assert.
    /// - 判定 / Criteria：kind 与 mask 一致，值为原值。
    ///   / The kind matches the mask and the value equals the original.
    #[test]
    fn integer_map_keys_() {
        assert!(u8::KINDS.contains(TokenKind::U8));
        assert_eq!((7u8).key_ref(), (TokenKind::U8, EncodeValue::U8(7)));
        assert_eq!((300u16).key_ref(), (TokenKind::U16, EncodeValue::U16(300)));
        assert_eq!(
            (70_000u32).key_ref(),
            (TokenKind::U32, EncodeValue::U32(70_000))
        );
        assert_eq!((123u64).key_ref(), (TokenKind::U64, EncodeValue::U64(123)));
        assert_eq!(
            (u128::MAX).key_ref(),
            (TokenKind::U128, EncodeValue::U128(u128::MAX))
        );
        assert_eq!((-7i8).key_ref(), (TokenKind::I8, EncodeValue::I8(-7)));
        assert_eq!(
            (-300i16).key_ref(),
            (TokenKind::I16, EncodeValue::I16(-300))
        );
        assert_eq!(
            (-70_000i32).key_ref(),
            (TokenKind::I32, EncodeValue::I32(-70_000))
        );
        assert_eq!(
            (-123i64).key_ref(),
            (TokenKind::I64, EncodeValue::I64(-123))
        );
        assert_eq!(
            (i128::MIN).key_ref(),
            (TokenKind::I128, EncodeValue::I128(i128::MIN))
        );
        assert_eq!(i32::KINDS, TokenKindMask::I32);
    }

    /// 验证字符串内置 key 与 `abs_str::String<A>` key 的投影。
    /// Verify built-in string keys (`String` and `abs_str::String<A>`).
    ///
    /// - 目标 / Goal：字符串 key 声明 `STRING` kind，借用自身文本作为 `EncodeValue`。
    ///   / String keys declare the `STRING` kind and borrow their text.
    /// - 手段 / Method：分别对 `alloc::string::String` 与 `abs_str::String<Global>`
    ///   调用 `KINDS` 与 `key_ref()`。
    ///   / Call `KINDS` and `key_ref()` on `String` and `abs_str::String<Global>`.
    /// - 判定 / Criteria：`KINDS == STRING`，`key_ref()` 返回 `String` kind 与相同文本。
    ///   / `KINDS == STRING` and `key_ref()` yields the `String` kind with equal text.
    #[test]
    fn string_map_keys_() {
        let text = AllocString::from("alpha");
        assert_eq!(AllocString::KINDS, TokenKindMask::STRING);
        assert_eq!(
            text.key_ref(),
            (TokenKind::String, EncodeValue::String("alpha"))
        );

        #[cfg(feature = "str_alloc")]
        {
            let abs_text = abs_str::String::from_str_in("beta", Global);
            assert_eq!(abs_str::String::<Global>::KINDS, TokenKindMask::STRING);
            assert_eq!(
                abs_text.key_ref(),
                (TokenKind::String, EncodeValue::String("beta"))
            );
        }
    }
}
