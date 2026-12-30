//! `#[denco(untagged)]` / `#[denco(tagged)]` 只适用于 enum，不能标在 tuple struct 上。
//! `#[denco(untagged)]` / `#[denco(tagged)]` apply to enums only, not tuple structs.

use denco_derive::Decode;

#[derive(Decode)]
#[denco(untagged)]
struct Bad(u32);

fn main() {}
