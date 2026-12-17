//! scratch
use super::tests::Harness;
use super::tests_bench::CALLS_SRC;

#[test]
fn scratch_stats() {
    let names = ["reload", "bq_locals", "bq_fields", "bq_tick", "bq_chain", "bq_helper"];
    let h = Harness::new(CALLS_SRC, &names);
    eprintln!("{:?}", h.compiled.promoted);
}
