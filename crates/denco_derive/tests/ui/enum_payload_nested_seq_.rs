use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)]
enum Payload {
    Nested(Vec<Vec<u64>>),
}

fn main() {}
