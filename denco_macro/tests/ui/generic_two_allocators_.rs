use core::{alloc::Allocator, marker::PhantomData};

use denco_macro::Decode;

#[derive(Decode)]
struct TwoAlloc<A, B, C>
where
    A: Allocator,
    B: abs_denco::message::TrDecode,
    C: Allocator,
{
    nums: Vec<u64, A>,
    data: B,
    #[denco(skip)]
    _second: PhantomData<C>,
}

fn main() {}
