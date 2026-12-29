//! `#[denco(as = ...)]` 不能与 `#[denco(encode_as = ...)]` /
//! `#[denco(decode_as = ...)]` 同时使用。

use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)]
struct BadField {
    #[denco(as = _, encode_as = _)]
    value_: u16,
}

#[derive(Encode, Decode)]
#[denco(as = _, decode_as = _)]
struct BadType {
    value_: u16,
}

fn main() {}
