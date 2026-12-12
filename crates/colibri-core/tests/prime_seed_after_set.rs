//! A seed the host set (the web build does) is not replaced by priming. One test, one process.

use colibri_core::ordered::{prime_table_seed, set_table_seed, table_seed_is_set};

#[test]
fn priming_leaves_a_seed_the_host_set() {
    assert!(!table_seed_is_set());
    assert!(
        set_table_seed(0x1234_5678_9abc_def0),
        "the first seed takes"
    );
    prime_table_seed();
    assert!(table_seed_is_set());
    assert!(
        !set_table_seed(1),
        "the seed is still the one the host set, and cannot be set again"
    );
}
