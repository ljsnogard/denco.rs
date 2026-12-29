//! `#[denco(as = ...)]` 的适配器缺少 `TrEncode` / `TrDecode` impl 时必须在
//! 编译期报错（类型级）。

use denco_derive::{Decode, Encode};

struct NotAnAdapter;

#[derive(Encode, Decode)]
#[denco(as = NotAnAdapter)]
struct BadType {
    value_: u16,
}

fn main() {}
