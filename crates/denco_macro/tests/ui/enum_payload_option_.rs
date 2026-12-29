use denco_macro::{Decode, Encode};

#[derive(Encode, Decode)]
enum Payload {
    Value(Option<u64>),
}

fn main() {}
