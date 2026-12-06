use denco_macro::Decode;

#[derive(Decode)]
enum Payload<'a> {
    Items(Vec<&'a str>),
}

fn main() {}
