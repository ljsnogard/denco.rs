//! `#[denco(untagged)]` 只接受 unit / 单个叶子 payload。

use denco_derive::Decode;

#[derive(Decode)]
#[denco(untagged)]
enum Bad {
    A(Vec<u16>),
    B(u64),
}

fn main() {}
