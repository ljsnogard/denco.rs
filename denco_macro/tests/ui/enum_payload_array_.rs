use denco_macro::Encode;

#[derive(Encode)]
enum Payload {
    Fixed([u64; 3]),
}

fn main() {}
