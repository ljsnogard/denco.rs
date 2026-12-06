use denco_macro::Decode;

#[derive(Decode)]
struct Inner {
    id: u64,
}

#[derive(Decode)]
struct Nested {
    rows: Vec<Vec<Vec<Inner>>>,
}

fn main() {}
