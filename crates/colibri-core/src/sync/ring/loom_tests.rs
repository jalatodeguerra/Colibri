//! Model checks of the `Ring` protocol under `loom` (`RUSTFLAGS="--cfg loom" cargo test -p
//! colibri-core --lib sync::ring::loom_tests`): every interleaving and every permitted
//! reordering of the atomics of `push_raw` and `pop_raw`, with the slot words as `loom` cells
//! that report an access which races with another one.

use loom::sync::Arc;
use loom::thread;

use super::*;

fn ring(cap: usize, fields: &[u32]) -> std::sync::Arc<RingBuf> {
    RingBuf::new(cap, RingShape::class(fields).unwrap()).unwrap()
}

/// A producer pushes `n` two-word elements through a ring of capacity 2 while the consumer pops
/// them: in order, whole (both words from one push), none lost or repeated, whatever the
/// interleaving. A pop that read a slot before its publication, or a push that overwrote a
/// slot before the pop released it, is a race on the slot cell, which loom reports.
#[test]
fn spsc_in_order_and_whole() {
    loom::model(|| {
        let r = Arc::new(ring(2, &[KIND_INT, KIND_INT]));
        let p = {
            let r = Arc::clone(&r);
            thread::spawn(move || {
                for i in 1..=3u64 {
                    // SAFETY: this thread is the only producer.
                    while !unsafe { r.push_raw(&[i, i * 10]) } {
                        thread::yield_now();
                    }
                }
            })
        };
        let mut out = [0u64; 2];
        let mut next = 1u64;
        while next <= 3 {
            // SAFETY: this thread is the only consumer.
            if unsafe { r.pop_raw(&mut out) } {
                assert_eq!(out, [next, next * 10]);
                next += 1;
            } else {
                thread::yield_now();
            }
        }
        p.join().unwrap();
    });
}

/// A full ring refuses and loses nothing; an empty one refuses and invents nothing: the
/// producer tries once more than there is room for, the consumer tries on an empty ring first.
#[test]
fn full_and_empty_are_exact() {
    loom::model(|| {
        let r = Arc::new(ring(1, &[KIND_INT]));
        let p = {
            let r = Arc::clone(&r);
            thread::spawn(move || {
                // SAFETY: the only producer.
                let first = unsafe { r.push_raw(&[7]) };
                assert!(first, "an empty ring of one has room");
                // SAFETY: the only producer.
                unsafe { r.push_raw(&[8]) }
            })
        };
        let mut out = [0u64; 1];
        let mut got = Vec::new();
        for _ in 0..3 {
            // SAFETY: the only consumer.
            if unsafe { r.pop_raw(&mut out) } {
                got.push(out[0]);
            }
            thread::yield_now();
        }
        let second_accepted = p.join().unwrap();
        // Drain what is left after both sides are done.
        // SAFETY: the producer has been joined: this thread is the only user now.
        while unsafe { r.pop_raw(&mut out) } {
            got.push(out[0]);
        }
        let want: &[u64] = if second_accepted { &[7, 8] } else { &[7] };
        assert_eq!(got, want);
    });
}

/// The checked API: two threads that both push are never both inside `push_raw`: one of them
/// gets `Busy`, and what is queued is each accepted element exactly once.
#[test]
fn two_producers_are_refused_not_raced() {
    loom::model(|| {
        let r = Arc::new(ring(4, &[KIND_INT]));
        let a = {
            let r = Arc::clone(&r);
            thread::spawn(move || r.try_push(&[1]).is_ok())
        };
        let b = {
            let r = Arc::clone(&r);
            thread::spawn(move || r.try_push(&[2]).is_ok())
        };
        let (ok_a, ok_b) = (a.join().unwrap(), b.join().unwrap());
        let mut out = [0u64; 1];
        let mut n = 0;
        while r.try_pop(&mut out).unwrap() {
            n += 1;
        }
        assert_eq!(n, usize::from(ok_a) + usize::from(ok_b));
    });
}
