use core::marker::PhantomData;

use denco_macro::{Decode, Encode};

struct Inner<B> {
    value: u64,
    _marker: PhantomData<B>,
}

#[derive(Decode, Encode)]
struct Wrapper<B>
where
    B: Clone,
{
    inner: Inner<B>,
}

fn main() {}
