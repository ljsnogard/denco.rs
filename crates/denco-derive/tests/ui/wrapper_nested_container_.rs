use denco_derive::Decode;

#[derive(Decode)]
struct Nested {
    rows: Box<Vec<u64>>,
}

fn main() {}
