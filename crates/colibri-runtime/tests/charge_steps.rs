//! `Ctx::charge_steps`: a host function that works through a large input charges its work to the
//! instruction budget and lets a cancel through, as a loop of the script does (a call costs one
//! step, however long it runs).

use std::time::{Duration, Instant};

use colibri_runtime as colibri;

/// Far longer than a cancelled run may take.
const PROMPT: Duration = Duration::from_secs(5);

const SOURCE: &str = r#"
fn work(blocks: int) -> int {
    return spin(blocks)
}

fn probe(blocks: int) -> int {
    let n = spin(blocks)
    return n * 0 + steps_so_far()
}

fn forever() -> int {
    return spin_until_stopped()
}
"#;

fn vm(budget: Option<u64>) -> colibri::Vm {
    let mut builder = colibri::Vm::builder().stdout(Box::new(std::io::sink()));
    if let Some(budget) = budget {
        builder = builder.instruction_budget(budget);
    }
    let mut vm = builder.build();
    // `blocks` blocks of 1,000 steps each.
    vm.register_fn("spin", |cx: &mut colibri::Ctx, blocks: i64| -> i64 {
        for _ in 0..blocks {
            cx.charge_steps(1_000);
        }
        blocks
    })
    .unwrap();
    vm.register_fn("steps_so_far", |cx: &mut colibri::Ctx| -> i64 {
        i64::try_from(cx.steps_used()).unwrap()
    })
    .unwrap();
    // Charges until the host stops the run (the flag says the loop has begun).
    vm.register_fn("spin_until_stopped", |cx: &mut colibri::Ctx| -> i64 {
        BEGUN.with(|b| b.store(true, std::sync::atomic::Ordering::SeqCst));
        // Far more than a prompt cancel lets it run.
        for _ in 0..LOOPS {
            ROUNDS.with(|r| r.set(r.get() + 1));
            cx.charge_steps(1_000);
        }
        -1
    })
    .unwrap();
    vm.load_source("charge.colibri", SOURCE).unwrap();
    vm
}

/// How many times the endless host function may go round.
const LOOPS: u64 = 300_000_000;

thread_local! {
    /// How many times it did.
    static ROUNDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static BEGUN: std::sync::Arc<std::sync::atomic::AtomicBool> =
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
}

fn call(vm: &mut colibri::Vm, name: &str, arg: i64) -> Result<i64, colibri::Error> {
    vm.get_fn::<(i64,), i64>(name).unwrap().call(vm, (arg,))
}

#[test]
fn charged_steps_use_up_the_budget() {
    let mut vm = vm(Some(10_000));
    let res = call(&mut vm, "work", 1_000);
    assert!(
        matches!(res, Err(colibri::Error::BudgetExhausted { .. })),
        "{res:?}"
    );
}

#[test]
fn steps_within_the_budget_are_counted_and_the_run_goes_on() {
    let mut vm = vm(Some(10_000_000));
    // A million steps were charged on top of the few the script took.
    let used = call(&mut vm, "probe", 1_000).unwrap();
    assert!(used >= 1_000_000, "{used}");
    // With no budget the same call is free of limits.
    let mut free = self::vm(None);
    assert_eq!(call(&mut free, "work", 1_000).unwrap(), 1_000);
}

#[test]
fn a_cancel_is_seen_by_the_charges_of_a_host_function() {
    let mut vm = vm(None);
    let begun = BEGUN.with(std::sync::Arc::clone);
    begun.store(false, std::sync::atomic::Ordering::SeqCst);
    let handle = vm.cancel_handle();
    let seen = std::sync::Arc::clone(&begun);
    let watchdog = std::thread::spawn(move || {
        let start = Instant::now();
        while !seen.load(std::sync::atomic::Ordering::SeqCst) && start.elapsed() < PROMPT {
            std::thread::sleep(Duration::from_millis(1));
        }
        while !handle.cancel() && start.elapsed() < 2 * PROMPT {
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let start = Instant::now();
    let res = call_forever(&mut vm);
    assert!(start.elapsed() < PROMPT, "the cancel was ignored: {res:?}");
    watchdog.join().unwrap();
    assert!(
        matches!(res, Err(colibri::Error::Cancelled { .. })),
        "{res:?}"
    );
    // The charges ended the function: it did not run to its end and have the cancel take
    // effect as it returned.
    let rounds = ROUNDS.with(std::cell::Cell::get);
    assert!(rounds < LOOPS, "the function ran to its end");
}

fn call_forever(vm: &mut colibri::Vm) -> Result<i64, colibri::Error> {
    vm.get_fn::<(), i64>("forever").unwrap().call(vm, ())
}
