//! std-collections-test.elf — std-net follow-up coverage: HashMap,
//! create_dir_all, Arc, available_parallelism, yield_now. Exit 0 on pass.

#![no_std]
#![no_main]

use semos_std::{main, println};
use semos_std::collections::HashMap;
use semos_std::sync::Arc;
use semos_std::{fs, thread};

fn new_map() -> HashMap<&'static str, u32> {
    // foldhash's RandomState (hashbrown's DefaultHashBuilder) with an
    // explicit deterministic seed — no OS entropy needed.
    HashMap::with_hasher(semos_std::collections::DefaultHashBuilder::default())
}

main!(fn main() {
    // HashMap: insert/get/remove round-trip.
    let mut m = new_map();
    m.insert("lights", 1u32);
    m.insert("fans", 2u32);
    assert_eq!(m.get("lights"), Some(&1));
    assert_eq!(m.get("fans"), Some(&2));
    assert_eq!(m.get("nope"), None);
    m.remove("fans");
    assert_eq!(m.len(), 1);

    // Arc: shared ownership + clone.
    let a = Arc::new(5u32);
    let b = Arc::clone(&a);
    assert_eq!(*a + *b, 10);

    // Thread surface: honest single-core answer + a yield.
    assert_eq!(thread::available_parallelism().get(), 1);
    thread::yield_now();

    // create_dir_all: nested mkdir -p (idempotent on re-run).
    fs::create_dir_all("/tmp/std-collections/a/b").expect("mkdir -p");
    fs::create_dir_all("/tmp/std-collections/a/b").expect("mkdir -p again");

    println!("std-collections-test: PASS");
    semos_std::process::exit(0);
});
