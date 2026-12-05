use denco_macro::Encode;

#[derive(Encode)]
struct Inner {
    id: u64,
}

#[derive(Encode)]
enum Payload {
    Fixed([Inner; 2]),
}

fn main() {}
