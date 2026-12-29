//! `#[denco(as = ...)]` 的适配器缺少 `TrEncode` / `TrDecode` / `AdapterDecode`
//! impl 时必须在编译期报错（字段级）。

use denco_derive::{Decode, Encode};

struct NotAnAdapter;

#[derive(Encode, Decode)]
struct BadField {
    #[denco(as = NotAnAdapter)]
    value_: u16,
}

fn main() {}
