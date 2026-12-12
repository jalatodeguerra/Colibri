//! `prime_table_seed` draws the seed of the table hash before the first table does. This file has
//! one test and so a process of its own: nothing here has made a `Map` before it runs.

use colibri_core::ordered::{prime_table_seed, set_table_seed, table_seed_is_set};

#[test]
fn priming_sets_the_seed_once_and_keeps_it() {
    assert!(!table_seed_is_set(), "a fresh process has no seed yet");
    prime_table_seed();
    assert!(table_seed_is_set());
    // Whatever was drawn stays: asking again, or offering another seed, changes nothing.
    prime_table_seed();
    assert!(!set_table_seed(1), "the seed is fixed once drawn");
    assert!(table_seed_is_set());
    // A thread that comes later finds it set.
    std::thread::spawn(|| assert!(table_seed_is_set()))
        .join()
        .unwrap();
}
