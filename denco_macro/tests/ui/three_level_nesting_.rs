use denco_macro::{Decode, Encode};

#[derive(Encode, Decode)]
struct Nested {
    values: Vec<Vec<Vec<u64>>>,
}

fn main() {}
