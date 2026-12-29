use denco_macro::{Decode, Encode};

#[derive(Decode, Encode)]
struct Wrapper<B> {
    data: Option<B>,
}

fn main() {}
