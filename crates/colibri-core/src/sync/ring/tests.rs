use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use super::*;
use crate::heap::ClassObj;
use crate::sync::{KIND_PARAMS, SyncError, SyncHandle};
use crate::value::Value;
use colibri_check::types::TypeId;

fn scalar(kind: u32, cap: usize) -> Arc<RingBuf> {
    RingBuf::new(cap, RingShape::scalar(kind).unwrap()).unwrap()
}

/// A bound on the waits of the two-thread tests: far beyond what a run takes, so that a ring
/// that lost an element or stopped publishing fails the test instead of spinning for ever.
struct Deadline(std::time::Instant);

impl Deadline {
    fn new() -> Deadline {
        Deadline(std::time::Instant::now() + std::time::Duration::from_secs(120))
    }
    fn check(&self, what: &str) {
        assert!(
            std::time::Instant::now() < self.0,
            "{what}: no progress for two minutes (an element lost, or never published)"
        );
    }
}

#[test]
fn a_ring_is_first_in_first_out_and_full_and_empty_are_told_apart() {
    let r = scalar(KIND_INT, 4);
    let mut out = [0u64; 1];
    assert_eq!(r.try_pop(&mut out), Ok(false));
    for i in 0..4u64 {
        assert_eq!(r.try_push(&[i + 10]), Ok(true));
    }
    assert_eq!(r.len(), 4);
    // Full: the fifth is refused and nothing is lost.
    assert_eq!(r.try_push(&[99]), Ok(false));
    for i in 0..4u64 {
        assert_eq!(r.try_pop(&mut out), Ok(true));
        assert_eq!(out[0], i + 10);
    }
    assert_eq!(r.try_pop(&mut out), Ok(false));
    assert!(r.is_empty());
}

#[test]
fn the_indices_wrap_around_the_slots_many_times() {
    let r = scalar(KIND_INT, 2);
    let mut out = [0u64; 1];
    // One in, one out, 1000 times: the slot index wraps 500 times and the order never breaks.
    for i in 0..1000u64 {
        assert_eq!(r.try_push(&[i]), Ok(true));
        assert_eq!(r.try_pop(&mut out), Ok(true));
        assert_eq!(out[0], i);
    }
    // Two in, then two out, with the producer one ahead.
    assert_eq!(r.try_push(&[1]), Ok(true));
    assert_eq!(r.try_push(&[2]), Ok(true));
    assert_eq!(r.try_push(&[3]), Ok(false));
    assert_eq!(r.try_pop(&mut out), Ok(true));
    assert_eq!(r.try_push(&[3]), Ok(true));
    assert_eq!(r.try_pop(&mut out), Ok(true));
    assert_eq!(out[0], 2);
    assert_eq!(r.try_pop(&mut out), Ok(true));
    assert_eq!(out[0], 3);
}

#[test]
fn a_capacity_of_one_works() {
    let r = scalar(KIND_INT, 1);
    let mut out = [0u64; 1];
    assert_eq!(r.try_push(&[5]), Ok(true));
    assert_eq!(r.try_push(&[6]), Ok(false));
    assert_eq!(r.try_pop(&mut out), Ok(true));
    assert_eq!(out[0], 5);
    assert_eq!(r.try_pop(&mut out), Ok(false));
}

#[test]
fn a_slot_of_several_words_is_copied_whole() {
    let shape = RingShape::class(&[KIND_INT, KIND_FLOAT, KIND_BOOL]).unwrap();
    let r = RingBuf::new(4, shape).unwrap();
    let mut out = [0u64; 3];
    for i in 0..10u64 {
        assert_eq!(r.try_push(&[i, i * 2, i * 3]), Ok(true));
        assert_eq!(r.try_pop(&mut out), Ok(true));
        assert_eq!(out, [i, i * 2, i * 3]);
    }
}

#[test]
fn capacity_and_shape_are_validated() {
    let shape = || RingShape::scalar(KIND_INT).unwrap();
    for bad in [0usize, 3, 6, 100] {
        assert_eq!(
            RingBuf::new(bad, shape()).err(),
            Some(RingError::NotPowerOfTwo(bad))
        );
    }
    assert_eq!(
        RingBuf::new(MAX_RING_CAPACITY * 2, shape()).err(),
        Some(RingError::TooBig)
    );
    // Slots over the word limit: 2^24 slots of 30 words.
    let wide = RingShape::class(&[KIND_INT; MAX_RING_FIELDS]).unwrap();
    assert_eq!(
        RingBuf::new(MAX_RING_CAPACITY, wide).err(),
        Some(RingError::TooBig)
    );
    assert!(RingShape::class(&[]).is_none());
    assert!(RingShape::class(&[KIND_INT; MAX_RING_FIELDS + 1]).is_none());
    assert!(RingShape::scalar(KIND_PARAMS).is_none());
    assert!(RingShape::class(&[KIND_INT, 9]).is_none());
}

#[test]
fn the_shape_word_of_the_checker_decodes() {
    // One `float`, then a class of (`int`, `bool`, `float`).
    assert_eq!(RingShape::decode(1, 3), RingShape::scalar(KIND_FLOAT));
    let codes = 2 | (1 << 2) | (3 << 4);
    assert_eq!(
        RingShape::decode(3 | 256, codes),
        RingShape::class(&[KIND_INT, KIND_BOOL, KIND_FLOAT])
    );
    // A class of one field is not a scalar.
    assert_eq!(RingShape::decode(1 | 256, 2), RingShape::class(&[KIND_INT]));
    assert!(RingShape::decode(1 | 256, 2).unwrap().is_class());
    assert!(!RingShape::decode(1, 2).unwrap().is_class());
    // Garbage is refused: a scalar of two words, a field code of 0, a count past the limit.
    assert!(RingShape::decode(2, 0b1010).is_none());
    assert!(RingShape::decode(2 | 256, 0b10).is_none());
    assert!(RingShape::decode(31 | 256, 0x02aa_aaaa_aaaa_aaaa).is_none());
    // A count that a damaged plan can say (up to 255) is refused before its codes are read: the
    // code of a 33rd field would be a shift past the 64 bits.
    for n in [33, 200, 255] {
        assert!(RingShape::decode(n | 256, -1).is_none(), "{n}");
    }
    assert!(RingShape::decode(-1, 0).is_none());
}

#[test]
fn a_second_caller_of_one_end_at_once_is_refused_not_raced() {
    let r = scalar(KIND_INT, 4);
    // Hold the producer end the way a call in progress does.
    assert!(!r.producing.swap(true, Ordering::Acquire));
    assert_eq!(r.try_push(&[1]), Err(RingBusy { producer: true }));
    // The consumer end is a different flag.
    let mut out = [0u64; 1];
    assert_eq!(r.try_pop(&mut out), Ok(false));
    r.producing.store(false, Ordering::Release);
    assert_eq!(r.try_push(&[1]), Ok(true));
    assert!(!r.consuming.swap(true, Ordering::Acquire));
    assert_eq!(r.try_pop(&mut out), Err(RingBusy { producer: false }));
    r.consuming.store(false, Ordering::Release);
    assert_eq!(r.try_pop(&mut out), Ok(true));
}

#[test]
fn two_threads_move_a_million_elements_in_order() {
    let n: u64 = if cfg!(miri) { 300 } else { 1_000_000 };
    let r = scalar(KIND_INT, 64);
    let producer = {
        let r = Arc::clone(&r);
        thread::spawn(move || {
            let deadline = Deadline::new();
            for i in 0..n {
                while r.try_push(&[i]) != Ok(true) {
                    deadline.check("the producer");
                    thread::yield_now();
                }
            }
        })
    };
    let deadline = Deadline::new();
    let mut out = [0u64; 1];
    let mut expect = 0;
    while expect < n {
        if r.try_pop(&mut out).unwrap() {
            assert_eq!(out[0], expect, "an element arrived out of order");
            expect += 1;
        } else {
            deadline.check("the consumer");
            thread::yield_now();
        }
    }
    producer.join().unwrap();
    assert!(r.is_empty());
}

#[test]
fn a_wide_slot_is_never_seen_half_written() {
    // Each element is (i, i, i, i): a pop that raced the write of its slot would see a mix.
    let n: u64 = if cfg!(miri) { 200 } else { 200_000 };
    let r = RingBuf::new(8, RingShape::class(&[KIND_INT; 4]).unwrap()).unwrap();
    let producer = {
        let r = Arc::clone(&r);
        thread::spawn(move || {
            let deadline = Deadline::new();
            for i in 0..n {
                while r.try_push(&[i; 4]) != Ok(true) {
                    deadline.check("the producer");
                    thread::yield_now();
                }
            }
        })
    };
    let deadline = Deadline::new();
    let mut out = [0u64; 4];
    let mut seen = 0;
    while seen < n {
        if r.try_pop(&mut out).unwrap() {
            assert!(out.iter().all(|w| *w == seen), "{out:?} at {seen}");
            seen += 1;
        } else {
            deadline.check("the consumer");
            thread::yield_now();
        }
    }
    producer.join().unwrap();
}

/// A class object that is released when the test is done with it (a plain drop is a bug the
/// debug build reports).
struct Obj(Rc<ClassObj>);

impl std::ops::Deref for Obj {
    type Target = ClassObj;
    fn deref(&self) -> &ClassObj {
        &self.0
    }
}

impl Drop for Obj {
    fn drop(&mut self) {
        drop(self.0.take_fields());
    }
}

impl Obj {
    fn value(&self) -> Value {
        Value::Obj(Rc::clone(&self.0))
    }
}

fn obj(fields: Vec<Value>) -> Obj {
    Obj(ClassObj::new(TypeId(50), fields))
}

fn msg(a: i64, b: f64, c: bool) -> Obj {
    obj(vec![Value::Int(a), Value::Float(b), Value::Bool(c)])
}

fn class_ring(cap: usize) -> Rc<SyncHandle> {
    let shape = RingShape::class(&[KIND_INT, KIND_FLOAT, KIND_BOOL]).unwrap();
    SyncHandle::ring(RingBuf::new(cap, shape).unwrap())
}

#[test]
fn a_class_goes_in_by_its_fields_and_comes_out_in_place() {
    let h = class_ring(4);
    let out = msg(0, 0.0, false);
    assert_eq!(h.ring_pop_into(&out), Ok(false));
    assert!(h.ring_push(&msg(7, -0.0, true).value()).unwrap());
    assert!(h.ring_push(&msg(8, f64::NAN, false).value()).unwrap());
    assert!(h.ring_pop_into(&out).unwrap());
    assert!(matches!(out.field(0), Some(Value::Int(7))));
    assert!(matches!(out.field(1), Some(Value::Float(x)) if x.to_bits() == (-0.0f64).to_bits()));
    assert!(matches!(out.field(2), Some(Value::Bool(true))));
    // The same object is reused: the second pop writes over it.
    assert!(h.ring_pop_into(&out).unwrap());
    assert!(matches!(out.field(0), Some(Value::Int(8))));
    assert!(matches!(out.field(1), Some(Value::Float(x)) if x.is_nan()));
    assert!(matches!(out.field(2), Some(Value::Bool(false))));
    assert!(!h.ring_pop_into(&out).unwrap());
}

#[test]
fn a_scalar_ring_pops_a_value_or_nothing() {
    for (kind, v) in [
        (KIND_INT, Value::Int(-5)),
        (KIND_FLOAT, Value::Float(2.5)),
        (KIND_BOOL, Value::Bool(true)),
    ] {
        let h = SyncHandle::ring(scalar(kind, 2));
        assert!(h.ring_pop().unwrap().is_none());
        assert!(h.ring_push(&v).unwrap());
        assert_eq!(
            format!("{:?}", h.ring_pop().unwrap()),
            format!("{:?}", Some(v))
        );
    }
}

#[test]
fn ill_typed_calls_are_refused_before_anything_changes() {
    let ints = SyncHandle::ring(scalar(KIND_INT, 2));
    assert_eq!(ints.ring_push(&Value::Float(1.0)), Err(SyncError::IllTyped));
    assert_eq!(
        ints.ring_pop_into(&msg(0, 0.0, false)),
        Err(SyncError::IllTyped)
    );
    let h = class_ring(2);
    assert_eq!(h.ring_push(&Value::Int(1)), Err(SyncError::IllTyped));
    assert_eq!(h.ring_pop(), Err(SyncError::IllTyped));
    // An object with the wrong fields is refused, and nothing was queued.
    let wrong = obj(vec![Value::Int(1), Value::Int(2), Value::Bool(true)]);
    assert_eq!(h.ring_push(&wrong.value()), Err(SyncError::IllTyped));
    assert!(!h.ring_pop_into(&msg(0, 0.0, false)).unwrap());
    // A handle of another kind has no ring operations.
    let cell = SyncHandle::atomic_with(KIND_INT, &Value::Int(0)).unwrap();
    assert_eq!(cell.ring_push(&Value::Int(1)), Err(SyncError::IllTyped));
}

#[test]
fn a_frozen_target_is_refused_and_the_element_stays_queued() {
    let h = class_ring(2);
    assert!(h.ring_push(&msg(1, 1.0, true).value()).unwrap());
    let frozen = msg(0, 0.0, false);
    crate::heap::freeze_deep(&frozen.value());
    assert_eq!(h.ring_pop_into(&frozen), Err(SyncError::Frozen));
    let out = msg(0, 0.0, false);
    assert!(h.ring_pop_into(&out).unwrap());
    assert!(matches!(out.field(0), Some(Value::Int(1))));
}

#[test]
fn a_handle_describes_itself_and_two_handles_on_one_ring_are_one() {
    let r = scalar(KIND_INT, 8);
    let a = SyncHandle::ring(Arc::clone(&r));
    let b = SyncHandle::ring(Arc::clone(&r));
    assert!(a.same_payload(&b));
    assert!(a.ring_push(&Value::Int(1)).unwrap());
    // What one handle pushed the other pops: one queue.
    assert!(matches!(b.ring_pop(), Ok(Some(Value::Int(1)))));
    assert!(a.ring_push(&Value::Int(2)).unwrap());
    assert_eq!(a.describe(), "Ring(len 1 of 8)");
    assert_eq!(a.kind(), crate::sync::KIND_RING);
    assert!(a.ring_arc().is_some());
    assert!(SyncHandle::new(KIND_INT, crate::sync::SyncOwner::Ring(r)).is_none());
}

/// The payload offsets are what the layout contract says, and the indices are on lines of their
/// own.
#[test]
fn the_payload_offsets_are_aligned_and_the_indices_do_not_share_a_line() {
    for off in [
        RingBuf::CAP,
        RingBuf::MASK,
        RingBuf::NFIELDS,
        RingBuf::SLOTS,
        RingBuf::TAIL,
        RingBuf::HEAD,
    ] {
        assert_eq!(off % 8, 0);
    }
    assert!(RingBuf::HEAD.abs_diff(RingBuf::TAIL) >= 64);
    const { assert!(RingBuf::SIZE >= RingBuf::HEAD + 8) };
}

#[test]
fn slots_hold_what_compiled_code_would_read() {
    // Compiled code reads `slots + 8 * (i & mask) * nfields`: the words of the push, in order.
    let r = RingBuf::new(4, RingShape::class(&[KIND_INT, KIND_INT]).unwrap()).unwrap();
    for i in 0..6u64 {
        assert_eq!(r.try_push(&[i, i + 100]), Ok(true));
        let mut out = [0u64; 2];
        if i >= 3 {
            assert_eq!(r.try_pop(&mut out), Ok(true));
        }
        let slot = (i & r.mask) as usize * 2;
        // SAFETY: `slots` is the start of the block of `cap * nfields` words, `slot + 1` is in
        // range, and nothing else touches the ring.
        let (a, b) = unsafe { (*r.slots.add(slot), *r.slots.add(slot + 1)) };
        assert_eq!((a, b), (i, i + 100));
    }
}

#[test]
fn a_snapshot_shows_the_indices_and_the_queued_words_and_takes_nothing() {
    let r = RingBuf::new(4, RingShape::class(&[KIND_INT, KIND_FLOAT]).unwrap()).unwrap();
    assert_eq!(r.snapshot(), Ok((0, 0, vec![])));
    // Wrap the indices: 3 in, 2 out, 3 in (slots 3, 0 and 1 of the second round).
    for i in 0..3u64 {
        assert_eq!(r.try_push(&[i, 10 + i]), Ok(true));
    }
    let mut out = [0u64; 2];
    for _ in 0..2 {
        assert_eq!(r.try_pop(&mut out), Ok(true));
    }
    for i in 3..6u64 {
        assert_eq!(r.try_push(&[i, 10 + i]), Ok(true));
    }
    let want = vec![2, 12, 3, 13, 4, 14, 5, 15];
    assert_eq!(r.snapshot(), Ok((6, 2, want.clone())));
    // Nothing was taken, and the consumer end is free again.
    assert_eq!(r.snapshot(), Ok((6, 2, want)));
    assert_eq!(r.len(), 4);
    assert_eq!(r.try_pop(&mut out), Ok(true));
    assert_eq!(out, [2, 12]);
    // A pop in progress makes it busy, like a second pop.
    assert!(!r.consuming.swap(true, Ordering::Acquire));
    assert_eq!(r.snapshot(), Err(RingBusy { producer: false }));
    r.consuming.store(false, Ordering::Release);
}

#[test]
fn the_words_of_a_ring_are_known_before_it_is_made() {
    let s = RingShape::class(&[KIND_INT; 3]).unwrap();
    assert_eq!(RingBuf::words_for(8, &s), Ok(24));
    assert_eq!(RingBuf::words_for(6, &s), Err(RingError::NotPowerOfTwo(6)));
    let wide = RingShape::class(&[KIND_INT; MAX_RING_FIELDS]).unwrap();
    assert_eq!(
        RingBuf::words_for(MAX_RING_CAPACITY, &wide),
        Err(RingError::TooBig)
    );
}

#[test]
fn a_held_end_refuses_its_checked_calls_only() {
    let q = scalar(KIND_INT, 4);
    let hold = q.hold_end(RingEnd::Consumer).expect("free");
    assert_eq!(hold.end(), RingEnd::Consumer);
    assert_eq!(q.try_pop(&mut [0]), Err(RingBusy { producer: false }));
    assert_eq!(
        q.hold_end(RingEnd::Consumer).map(|_| ()),
        Err(RingBusy { producer: false })
    );
    // The producer end is free, and the held end's raw protocol (compiled code's) works.
    assert_eq!(q.try_push(&[9]), Ok(true));
    let mut w = [0];
    // SAFETY: this test is the only user of the consumer end (it holds it).
    assert!(unsafe { q.pop_raw(&mut w) });
    assert_eq!(w, [9]);
    // The producer end can be held too, independently.
    let prod = q.hold_end(RingEnd::Producer).expect("free");
    assert_eq!(q.try_push(&[1]), Err(RingBusy { producer: true }));
    drop(prod);
    assert_eq!(q.try_push(&[1]), Ok(true));
    drop(hold);
    assert_eq!(q.try_pop(&mut w), Ok(true));
    assert_eq!(w, [1]);
}
