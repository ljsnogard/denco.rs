use core::marker::PhantomData;

use denco_derive::Decode;

#[derive(Decode)]
struct Bad {
    id: u64,
    #[denco(default)]
    _marker: PhantomData<u8>,
}

fn main() {}
