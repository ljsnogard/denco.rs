use core::alloc::Allocator;

use denco_derive::Decode;

#[derive(Decode)]
struct Borrowed<'a, A: Allocator, B: Allocator> {
    text: &'a str,
    _alloc: core::marker::PhantomData<(A, B)>,
}

fn main() {}
