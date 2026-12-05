use core::alloc::Allocator;

use denco_macro::Decode;

#[derive(Decode)]
struct Borrowed<'a, A: Allocator, B: Allocator> {
    text: &'a str,
    #[denco(skip)]
    _alloc: core::marker::PhantomData<(A, B)>,
}

fn main() {}
