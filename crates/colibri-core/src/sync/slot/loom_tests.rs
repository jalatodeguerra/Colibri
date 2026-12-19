//! Model checks of the `BufferSlot` protocol under `loom` (`RUSTFLAGS="--cfg loom" cargo test -p
//! colibri-core --lib sync::slot::loom_tests`): every interleaving and every permitted reordering
//! of the atomics of `publish`, `latch_raw` and `collect`. A published buffer has one loom cell
//! (`Published::witness`) that stands for its elements: the main side writes it before it
//! publishes, the audio side reads it after it latched, and the drop writes it, so a latch that
//! reads a buffer its publisher has not released, and a free that is not ordered after the last
//! read, are races that loom reports. After every model nothing is leaked (every buffer is dead).

use std::sync::{Arc, Weak};

use loom::thread;

use super::*;

/// A buffer whose witness says `tag` (the main side's writes of its elements).
fn buffer(tag: u64) -> (Arc<Published>, Weak<Published>) {
    let p = Published::from_bytes(ElemKind::I64, &[0u8; 8]).unwrap();
    p.write_witness(tag);
    let w = Arc::downgrade(&p);
    (p, w)
}

/// What the audio side reads from the current buffer: its tag, or 0 before the first latch.
fn seen(s: &SlotBuf) -> u64 {
    let tag = s.current_witness().unwrap_or(0);
    assert_ne!(tag, u64::MAX, "the audio side read a buffer that was freed");
    tag
}

/// `publish` twice races the audio side's latches: the audio side sees 0, then 1 or 2, never a
/// buffer that is gone, never going back; the buffer that was replaced before any latch took it
/// is freed by `publish` (not by the audio side), and in the end the last published buffer is
/// the current one and every buffer is freed exactly once when the slot is dropped.
#[test]
fn publish_twice_races_the_latch() {
    loom::model(|| {
        let s = SlotBuf::new(ElemKind::I64);
        let (a, wa) = buffer(0);
        let (b, wb) = buffer(0);
        let main = {
            let s = Arc::clone(&s);
            thread::spawn(move || {
                // The main side writes the elements of each buffer here, on its own thread and
                // after the spawn: only the release of the publishing swap orders them before the
                // audio side's reads.
                a.write_witness(1);
                s.publish(a).unwrap();
                b.write_witness(2);
                s.publish(b).unwrap();
            })
        };
        // This thread is the audio side.
        let mut last = 0;
        for _ in 0..2 {
            // SAFETY: the only audio thread.
            if unsafe { s.latch_raw() } {
                let now = seen(&s);
                assert!(now > last, "went back from {last} to {now}");
                last = now;
            }
        }
        main.join().unwrap();
        // SAFETY: the only audio thread; the main thread has finished.
        unsafe { s.latch_raw() };
        assert_eq!(seen(&s), 2, "the newest buffer is current at the end");
        // Whatever was given back is collected, and then nothing but the current buffer lives.
        s.collect().unwrap();
        assert!(wa.upgrade().is_none(), "buffer 1 leaked");
        assert!(wb.upgrade().is_some());
        drop(s);
        assert!(wb.upgrade().is_none(), "buffer 2 leaked");
    });
}

/// The audio side gives a buffer back while the main side collects: the buffer is freed once,
/// after the audio side's last read of it, and the one that stays current is untouched.
#[test]
fn the_give_back_races_the_collect() {
    loom::model(|| {
        let s = SlotBuf::new(ElemKind::I64);
        let (a, wa) = buffer(1);
        let (b, wb) = buffer(2);
        s.publish(a).unwrap();
        // SAFETY: the only audio thread (the main side has not started the race yet).
        assert!(unsafe { s.latch_raw() });
        s.publish(b).unwrap();
        let main = {
            let s = Arc::clone(&s);
            thread::spawn(move || {
                // Collects the give-back if the latch got that far.
                s.collect().unwrap();
            })
        };
        // The audio side reads buffer 1 (the current one), then latches buffer 2 in.
        assert_eq!(seen(&s), 1);
        // SAFETY: the only audio thread.
        assert!(unsafe { s.latch_raw() });
        assert_eq!(seen(&s), 2);
        main.join().unwrap();
        s.collect().unwrap();
        assert!(wa.upgrade().is_none(), "buffer 1 leaked");
        assert!(wb.upgrade().is_some(), "the current buffer was freed");
        drop(s);
        assert!(wb.upgrade().is_none());
    });
}

/// A latch that finds the return queue full leaves the pending buffer alone, and a publish that
/// races it replaces that buffer or not, but a buffer is never lost or freed twice.
#[test]
fn a_latch_without_room_and_a_racing_publish_lose_nothing() {
    loom::model(|| {
        let s = SlotBuf::new(ElemKind::I64);
        let mut weaks = Vec::new();
        // Fill the queue: the current buffer plus RETURN_CAP given back, none collected.
        for tag in 1..=(RETURN_CAP as u64 + 1) {
            let (p, w) = buffer(tag);
            weaks.push(w);
            s.publish(p).unwrap();
            // SAFETY: the only thread at this point.
            assert!(unsafe { s.latch_raw() });
        }
        assert_eq!(s.returned(), RETURN_CAP);
        let (n, wn) = buffer(100);
        let main = {
            let s = Arc::clone(&s);
            thread::spawn(move || {
                // The queue is full: push the buffer past the room check (a publish would collect
                // first) as a publish that raced the latch's fill-up could have, then collect.
                let raw = Arc::into_raw(n).cast_mut();
                let old = s.pending.swap(raw, Ordering::AcqRel);
                assert!(old.is_null());
                s.collect().unwrap();
            })
        };
        // SAFETY: the only audio thread.
        let took = unsafe { s.latch_raw() };
        main.join().unwrap();
        // SAFETY: the only audio thread.
        let took2 = unsafe { s.latch_raw() };
        assert!(took || took2, "the buffer was lost between the two latches");
        assert_eq!(seen(&s), 100);
        s.collect().unwrap();
        assert!(wn.upgrade().is_some());
        drop(s);
        assert!(wn.upgrade().is_none());
        assert!(
            weaks.iter().all(|w| w.upgrade().is_none()),
            "a buffer leaked"
        );
    });
}

/// The hold's audio-side calls on two threads race a publish and a collect: a call that finds
/// another inside the hold gets `SlotBusy` (never a race on the current buffer or the queue),
/// a latch that wins takes the buffer, and in the end nothing is leaked.
#[test]
fn the_calls_of_a_hold_race_each_other_and_the_main_side() {
    loom::model(|| {
        let s = SlotBuf::new(ElemKind::I64);
        let hold = Arc::new(s.hold_audio().unwrap());
        let (a, wa) = buffer(0);
        let main = {
            let s = Arc::clone(&s);
            thread::spawn(move || {
                a.write_witness(1);
                s.publish(a).unwrap();
                s.collect().unwrap();
            })
        };
        let other = {
            let hold = Arc::clone(&hold);
            thread::spawn(move || {
                // SAFETY: no compiled code in this model; the flag of the hold orders the calls.
                if let Ok(Some(p)) = unsafe { hold.current_shared() } {
                    assert_eq!(p.read_witness(), 1);
                }
            })
        };
        // SAFETY: as above.
        let _ = unsafe { hold.latch() };
        other.join().unwrap();
        main.join().unwrap();
        // SAFETY: as above; every other thread has finished.
        // Every call through the hold has ended, so its flag is free again. The flags are taken
        // with a compare-exchange: a swap is just as correct in C11 (a losing swap writes right
        // after the winner's take, before its release), but loom 0.7 does not order a
        // read-modify-write against later stores and reports the flag still taken.
        assert!(
            unsafe { hold.latch() }.is_ok(),
            "the hold's flag stayed taken"
        );
        s.collect().unwrap();
        drop(hold);
        drop(s);
        assert!(wa.upgrade().is_none(), "the buffer leaked");
    });
}
