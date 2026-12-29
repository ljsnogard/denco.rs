use denco_macro::Decode;

#[derive(Decode)]
struct Nested {
    rows: Box<Vec<u64>>,
}

fn main() {}
