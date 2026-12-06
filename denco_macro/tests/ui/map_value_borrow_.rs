use core::{alloc::Allocator, marker::PhantomData};

use std::collections::BTreeMap;

use denco_macro::Decode;

#[derive(Decode)]
struct BorrowedMap<'a, A: Allocator> {
    by_name: BTreeMap<String, &'a str>,
    #[denco(skip)]
    _alloc: PhantomData<A>,
}

fn main() {}
