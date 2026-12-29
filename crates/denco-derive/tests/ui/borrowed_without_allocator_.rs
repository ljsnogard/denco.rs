use denco_derive::Decode;

#[derive(Decode)]
struct Borrowed<'a> {
    text: &'a str,
}

fn main() {}
