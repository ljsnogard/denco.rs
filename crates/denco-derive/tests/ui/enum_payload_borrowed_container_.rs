use denco_derive::Decode;

#[derive(Decode)]
enum Payload<'a> {
    Items(Vec<&'a str>),
}

fn main() {}
