//! `#[denco(untagged)]` 要求每个 variant 映射到不同的 `TokenKind`。

use denco_derive::Decode;

#[derive(Decode)]
#[denco(untagged)]
enum Bad {
    A(u16),
    B(u16),
}

fn main() {}
