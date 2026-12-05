use denco_macro::Decode;

#[derive(Decode)]
struct Borrowed<'a> {
    text: &'a str,
}

fn main() {}
