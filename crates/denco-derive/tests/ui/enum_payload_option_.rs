use denco_derive::{Decode, Encode};

#[derive(Encode, Decode)]
enum Payload {
    Value(Option<u64>),
}

fn main() {}
