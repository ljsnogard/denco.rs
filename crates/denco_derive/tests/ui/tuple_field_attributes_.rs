//! tuple struct 字段按位置编码为序列，不支持 rename / alias / tag / default。
//! Tuple struct fields are positional, so rename / alias / tag / default are rejected.

use denco_derive::Decode;

#[derive(Decode)]
struct Renamed(#[denco(rename = "x")] u32);

#[derive(Decode)]
struct Aliased(#[denco(alias = "x")] u32);

#[derive(Decode)]
struct Tagged(#[denco(tag = 7)] u32);

#[derive(Decode)]
struct Defaulted(#[denco(default)] u32);

fn main() {}
