//! unit struct 暂不支持；请使用具名字段 struct 或无字段 tuple struct。
//! Unit structs are unsupported; use named-field structs or empty tuple structs.

use denco_derive::Decode;

#[derive(Decode)]
struct Unit;

fn main() {}
