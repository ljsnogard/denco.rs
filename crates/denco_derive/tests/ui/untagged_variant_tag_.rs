//! `#[denco(untagged)]` 与 variant 的显式 tag / rename / alias 冲突。

use denco_derive::Decode;

#[derive(Decode)]
#[denco(untagged)]
enum Bad {
    #[denco(tag = 1)]
    A(u16),
    B(u64),
}

fn main() {}
