use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::thread;

use super::*;
use crate::buf::{BufError, BufObj};
use crate::sync::{SyncError, SyncHandle};
use crate::value::Value;

/// A bound on the waits of the two-thread tests, as for the ring's: a slot that loses a buffer or
/// never hands one over fails the test instead of spinning for ever.
struct Deadline(std::time::Instant);

impl Deadline {
    fn new() -> Deadline {
        Deadline(std::time::Instant::now() + std::time::Duration::from_secs(120))
    }
    fn check(&self, what: &str) {
        assert!(
            std::time::Instant::now() < self.0,
            "{what}: no progress for two minutes (a buffer lost, or never handed over)"
        );
    }
}

/// A buffer of `n` `int` elements that all hold `v`, and a weak pointer that says whether it has
/// been freed.
fn ints(n: usize, v: i64) -> (Arc<Published>, Weak<Published>) {
    let bytes: Vec<u8> = (0..n).flat_map(|_| v.to_le_bytes()).collect();
    let p = Published::from_bytes(ElemKind::I64, &bytes).unwrap();
    let w = Arc::downgrade(&p);
    (p, w)
}

fn slot() -> Arc<SlotBuf> {
    SlotBuf::new(ElemKind::I64)
}

/// The elements of the current buffer, read like compiled code reads them.
fn current(s: &SlotBuf) -> Vec<i64> {
    // SAFETY: the test is the only audio side, and no latch runs meanwhile.
    let (p, n) = unsafe { s.current_raw() };
    (0..n as usize)
        // SAFETY: `p` names `n` elements of the current buffer, which nothing writes.
        .map(|i| unsafe { (p as *const i64).add(i).read() })
        .collect()
}

#[test]
fn nothing_published_is_an_empty_current_and_no_swap() {
    let s = slot();
    assert_eq!(current(&s), Vec::<i64>::new());
    assert_eq!(s.latch(), Ok(false));
    assert_eq!(s.swapped(), Ok(false));
    assert_eq!(s.collect(), Ok(0));
}

#[test]
fn a_published_buffer_is_current_after_a_latch_and_stays_until_the_next_one() {
    let s = slot();
    let (a, _) = ints(3, 7);
    assert_eq!(s.publish(a), Ok(false));
    // Published but not latched: the audio side still sees nothing.
    assert!(s.has_pending());
    assert_eq!(current(&s), Vec::<i64>::new());
    assert_eq!(s.latch(), Ok(true));
    assert_eq!(s.swapped(), Ok(true));
    assert_eq!(current(&s), vec![7, 7, 7]);
    assert!(!s.has_pending());
    // Nothing new: the same buffer, and `swapped` says no.
    assert_eq!(s.latch(), Ok(false));
    assert_eq!(s.swapped(), Ok(false));
    assert_eq!(current(&s), vec![7, 7, 7]);
}

#[test]
fn the_latch_gives_the_old_buffer_back_and_collect_frees_it() {
    let s = slot();
    let (a, wa) = ints(2, 1);
    let (b, wb) = ints(2, 2);
    s.publish(a).unwrap();
    assert_eq!(s.latch(), Ok(true));
    // The first buffer is current: not returned, not freed.
    assert_eq!(s.returned(), 0);
    s.publish(b).unwrap();
    assert_eq!(s.latch(), Ok(true));
    assert_eq!(current(&s), vec![2, 2]);
    // The first was given back, and is alive until the main side collects it.
    assert_eq!(s.returned(), 1);
    assert!(wa.upgrade().is_some(), "the audio side freed a buffer");
    assert_eq!(s.collect(), Ok(1));
    assert!(wa.upgrade().is_none(), "collect did not free the buffer");
    assert!(wb.upgrade().is_some(), "the current buffer was freed");
    assert_eq!(s.collect(), Ok(0));
}

#[test]
fn publishing_twice_before_a_latch_frees_the_first_on_the_spot() {
    let s = slot();
    let (a, wa) = ints(1, 1);
    let (b, wb) = ints(1, 2);
    assert_eq!(s.publish(a), Ok(false));
    assert_eq!(s.publish(b), Ok(true), "the untaken buffer is replaced");
    assert!(wa.upgrade().is_none(), "the replaced buffer was leaked");
    assert_eq!(s.latch(), Ok(true));
    assert_eq!(current(&s), vec![2]);
    assert!(wb.upgrade().is_some());
    // Nothing was given back: the first never reached the audio side.
    assert_eq!(s.returned(), 0);
}

/// Fills the return queue: 1 + RETURN_CAP buffers go through the audio side, RETURN_CAP are given
/// back and none is collected. The weak handles of all of them, in order.
fn fill_the_return_queue(s: &SlotBuf) -> Vec<Weak<Published>> {
    let mut weaks = Vec::new();
    for v in 0..=RETURN_CAP as i64 {
        let (p, w) = ints(1, v);
        weaks.push(w);
        assert_eq!(s.publish(p), Ok(false));
        assert_eq!(s.latch(), Ok(true));
    }
    assert_eq!(s.returned(), RETURN_CAP);
    weaks
}

#[test]
fn a_publish_with_a_full_return_queue_collects_it_first() {
    let s = slot();
    let weaks = fill_the_return_queue(&s);
    let (p, w) = ints(1, 99);
    assert_eq!(s.publish(p), Ok(false), "the publish goes through");
    assert_eq!(s.returned(), 0, "the given-back buffers were collected");
    for w in &weaks[..RETURN_CAP] {
        assert!(w.upgrade().is_none(), "a collected buffer is freed");
    }
    assert!(
        weaks[RETURN_CAP].upgrade().is_some(),
        "the current buffer stays"
    );
    assert!(w.upgrade().is_some(), "the new buffer is pending");
    assert_eq!(s.latch(), Ok(true));
    assert_eq!(current(&s), vec![99]);
    assert_eq!(s.collect(), Ok(1));
    assert!(weaks[RETURN_CAP].upgrade().is_none());
}

#[test]
fn a_latch_with_no_room_leaves_the_pending_buffer_and_loses_nothing() {
    let s = slot();
    let weaks = fill_the_return_queue(&s);
    // Force a pending buffer past the room check, as a publish that raced a latch could have.
    let (q, wq) = ints(1, 50);
    assert_eq!(s.publish_past_the_room_check(q), Ok(false));
    assert_eq!(
        s.latch(),
        Ok(false),
        "a latch with no room must not take the buffer"
    );
    assert!(s.has_pending());
    assert!(wq.upgrade().is_some());
    assert_eq!(current(&s), vec![RETURN_CAP as i64]);
    // After a collect there is room: the pending buffer is installed.
    assert_eq!(s.collect(), Ok(RETURN_CAP));
    assert_eq!(s.latch(), Ok(true));
    assert_eq!(current(&s), vec![50]);
    // Everything but the current buffer is free.
    for w in &weaks {
        assert!(w.upgrade().is_none() || Weak::ptr_eq(w, &weaks[RETURN_CAP]));
    }
    assert_eq!(s.collect(), Ok(1));
    for w in &weaks {
        assert!(w.upgrade().is_none());
    }
}

#[test]
fn a_buffer_of_another_element_type_is_refused_and_nothing_changes() {
    let s = slot();
    let wrong = Published::from_bytes(ElemKind::F32, &[0u8; 8]).unwrap();
    assert_eq!(s.publish(wrong), Err(SlotError::Elem));
    assert!(!s.has_pending());
}

#[test]
fn from_bytes_wants_whole_elements() {
    assert!(Published::from_bytes(ElemKind::I64, &[0u8; 7]).is_none());
    let e = Published::from_bytes(ElemKind::I64, &[]).unwrap();
    assert!(e.is_empty());
    assert_eq!(e.to_bytes(), Vec::<u8>::new());
    let p = Published::from_bytes(ElemKind::F32, &1.5f32.to_le_bytes()).unwrap();
    assert_eq!((p.len(), p.elem()), (1, ElemKind::F32));
    assert_eq!(p.to_bytes(), 1.5f32.to_le_bytes());
}

#[test]
fn an_empty_buffer_can_be_published_and_latched() {
    let s = slot();
    let (a, _) = ints(2, 5);
    s.publish(a).unwrap();
    s.latch().unwrap();
    s.publish(Published::from_bytes(ElemKind::I64, &[]).unwrap())
        .unwrap();
    assert_eq!(s.latch(), Ok(true));
    assert_eq!(current(&s), Vec::<i64>::new());
}

#[test]
fn a_second_caller_of_one_side_at_once_is_refused_not_raced() {
    let s = slot();
    let turn = s.begin_publish().unwrap();
    assert!(matches!(
        s.begin_publish(),
        Err(SlotError::Busy(SlotBusy { main: true }))
    ));
    assert_eq!(s.collect(), Err(SlotBusy { main: true }));
    drop(turn);
    assert_eq!(s.collect(), Ok(0));
    // The audio side: a held flag refuses a latch and a read.
    s.audio.store(true, Ordering::SeqCst);
    assert_eq!(s.latch(), Err(SlotBusy { main: false }));
    assert_eq!(s.swapped(), Err(SlotBusy { main: false }));
    assert!(s.current_shared().is_err());
}

#[test]
fn dropping_a_slot_frees_the_pending_the_current_and_the_returned_buffers() {
    let s = slot();
    let (a, wa) = ints(1, 1);
    let (b, wb) = ints(1, 2);
    let (c, wc) = ints(1, 3);
    let (d, wd) = ints(1, 4);
    s.publish(a).unwrap();
    s.latch().unwrap();
    s.publish(b).unwrap();
    s.latch().unwrap();
    s.publish(c).unwrap();
    s.latch().unwrap();
    s.publish(d).unwrap();
    // a, b were given back, c is current, d is pending.
    assert_eq!(s.returned(), 2);
    for w in [&wa, &wb, &wc, &wd] {
        assert!(w.upgrade().is_some());
    }
    drop(s);
    for (name, w) in [("a", &wa), ("b", &wb), ("c", &wc), ("d", &wd)] {
        assert!(w.upgrade().is_none(), "{name} was leaked by the drop");
    }
}

#[test]
fn a_shared_current_outlives_the_give_back_and_the_collect() {
    let s = slot();
    let (a, wa) = ints(2, 9);
    let (b, _) = ints(2, 8);
    s.publish(a).unwrap();
    s.latch().unwrap();
    let kept = s.current_shared().unwrap().expect("a current buffer");
    s.publish(b).unwrap();
    s.latch().unwrap();
    assert_eq!(s.collect(), Ok(1));
    // The main side freed its share, the kept one holds the buffer.
    assert!(wa.upgrade().is_some());
    assert_eq!(
        kept.to_bytes(),
        [9i64.to_le_bytes(), 9i64.to_le_bytes()].concat()
    );
    drop(kept);
    assert!(wa.upgrade().is_none());
    // Before the first latch there is nothing to share.
    assert!(slot().current_shared().unwrap().is_none());
}

#[test]
fn the_words_compiled_code_reads_are_aligned_and_in_the_payload() {
    for off in [SlotBuf::CUR_PTR, SlotBuf::CUR_LEN, SlotBuf::SWAPPED] {
        assert_eq!(off % 8, 0);
        assert!(off + 8 <= SlotBuf::SIZE);
    }
    const { assert!(RETURN_CAP.is_power_of_two()) };
}

/// The main side publishes buffers whose elements all hold one number while the audio side
/// latches and reads them: every buffer read is whole (all its elements are one number), the
/// numbers only grow, and at the end nothing is leaked (every buffer is freed once the slot and
/// the collected ones are gone). Miri runs it with fewer rounds.
#[test]
fn two_threads_hand_buffers_over_whole_and_leak_none() {
    let rounds: i64 = if cfg!(miri) { 12 } else { 20_000 };
    let s = slot();
    let weaks = std::sync::Mutex::new(Vec::new());
    thread::scope(|scope| {
        let audio = scope.spawn(|| {
            let deadline = Deadline::new();
            let mut last = 0i64;
            let mut swaps = 0u64;
            while last < rounds {
                deadline.check("the audio side");
                if s.latch().unwrap() {
                    swaps += 1;
                    let now = current(&s);
                    assert_eq!(now.len(), 8, "a half-published buffer");
                    assert!(now.iter().all(|v| *v == now[0]), "torn buffer {now:?}");
                    assert!(now[0] > last, "went back from {last} to {}", now[0]);
                    last = now[0];
                } else {
                    // Without a swap the buffer is the same one.
                    if last > 0 {
                        let now = current(&s);
                        assert_eq!(now[0], last);
                    }
                    thread::yield_now();
                }
            }
            swaps
        });
        let deadline = Deadline::new();
        let mut v = 1;
        while v <= rounds {
            deadline.check("the main side");
            let (p, w) = ints(8, v);
            // No `collect()` here: a publish that finds the return queue full collects it,
            // which this test runs against a latching audio side.
            match s.begin_publish() {
                Ok(turn) => {
                    turn.send(p);
                    weaks.lock().unwrap().push(w);
                    v += 1;
                }
                Err(e) => panic!("{e}"),
            }
        }
        // A latch that raced the last publish may have filled the queue, and a latch with no
        // room leaves the last buffer pending: collect (as a plug-in's timer does) until the
        // audio side has seen it.
        while !audio.is_finished() {
            deadline.check("the main side, collecting at the end");
            s.collect().unwrap();
            thread::yield_now();
        }
        let swaps = audio.join().unwrap();
        assert!(swaps >= 1);
    });
    s.collect().unwrap();
    drop(s);
    let weaks = weaks.into_inner().unwrap();
    assert!(
        weaks.iter().all(|w| w.upgrade().is_none()),
        "a buffer was leaked"
    );
}

/// The interpreter's side of the same: a script buffer is published (it is empty afterwards and
/// says so), its elements are what `current()` reads once latched, and a refused publish leaves
/// the buffer as it was.
#[test]
fn a_script_buffer_moves_into_the_slot_and_comes_out_as_a_view() {
    let h = SyncHandle::slot(SlotBuf::new(ElemKind::I64));
    let b = BufObj::zeroed(ElemKind::I64, 3).unwrap();
    for i in 0..3 {
        b.set(i, &Value::Int(10 + i)).unwrap();
    }
    // Before the first latch: an empty slice.
    assert_eq!(h.slot_current().unwrap().len(), 0);
    assert_eq!(h.slot_swapped(), Ok(false));
    h.slot_publish(&b).unwrap();
    // The buffer is empty and its memory has gone to the slot.
    assert_eq!(b.len(), 0);
    assert!(matches!(b.get(0), Err(BufError::Published)));
    assert!(matches!(b.set(0, &Value::Int(1)), Err(BufError::Published)));
    assert_eq!(
        h.slot_publish(&b),
        Err(SyncError::Buffer(BufError::Published)),
        "a published buffer cannot be published again"
    );
    // Not latched yet: still empty to the audio side.
    assert_eq!(h.slot_current().unwrap().len(), 0);
    assert_eq!(h.slot_latch(), Ok(true));
    let view = h.slot_current().unwrap();
    assert_eq!(view.len(), 3);
    assert_eq!(view.get(2).unwrap(), Value::Int(12));
    assert!(
        view.is_frozen(),
        "a slot's buffer is read-only to the audio side"
    );
    // The view is this handle's one object: no allocation per call.
    assert!(Rc::ptr_eq(&view, &h.slot_current().unwrap()));
    // The handle's latch moves the view on to the new buffer (a slice kept across it shows the
    // new one), and the old buffer is the return queue's alone: the main side's `collect` is
    // what frees it, not the audio side's next `current()`.
    let old = Arc::downgrade(&h.slot_arc().unwrap().current_shared().unwrap().unwrap());
    let c = BufObj::zeroed(ElemKind::I64, 2).unwrap();
    c.fill(&Value::Int(5)).unwrap();
    h.slot_publish(&c).unwrap();
    assert_eq!(h.slot_latch(), Ok(true));
    assert_eq!((view.len(), view.get(1).unwrap()), (2, Value::Int(5)));
    assert!(old.upgrade().is_some(), "given back, not collected yet");
    assert_eq!(h.slot_collect(), Ok(1));
    assert!(
        old.upgrade().is_none(),
        "the collect freed the old buffer (the view let go of it at the latch)"
    );
    let now = h.slot_current().unwrap();
    assert!(Rc::ptr_eq(&now, &view));
    assert_eq!((now.len(), now.get(0).unwrap()), (2, Value::Int(5)));
}

/// A slice from `current()` may outlive its handle (a script keeps it in a local and reassigns
/// the slot's variable): the handle's going empties the view before it lets go of the buffer,
/// so the slice reads nothing that was freed.
#[test]
fn a_view_that_outlives_its_handle_is_empty() {
    let h = SyncHandle::slot(SlotBuf::new(ElemKind::I64));
    let b = BufObj::zeroed(ElemKind::I64, 3).unwrap();
    b.fill(&Value::Int(7)).unwrap();
    h.slot_publish(&b).unwrap();
    assert_eq!(h.slot_latch(), Ok(true));
    let view = h.slot_current().unwrap();
    let buffer = Arc::downgrade(&h.slot_arc().unwrap().current_shared().unwrap().unwrap());
    assert_eq!(view.get(2).unwrap(), Value::Int(7));
    drop(h);
    assert!(
        buffer.upgrade().is_none(),
        "the slot and its buffer are gone"
    );
    assert_eq!(view.len(), 0, "the view still names the freed buffer");
    assert!(view.get(0).is_err());
}

/// A latch made elsewhere (by the host, or through another handle) leaves this handle's view on
/// the buffer it held, which stays alive until the view moves on at its next `current()`.
#[test]
fn a_view_holds_its_buffer_while_another_latch_and_the_collect_go_by() {
    let s = SlotBuf::new(ElemKind::I64);
    let h = SyncHandle::slot(Arc::clone(&s));
    let (a, wa) = ints(2, 3);
    s.publish(a).unwrap();
    assert_eq!(s.latch(), Ok(true));
    let view = h.slot_current().unwrap();
    let (b, _) = ints(1, 4);
    s.publish(b).unwrap();
    assert_eq!(s.latch(), Ok(true), "the host's latch");
    assert_eq!(s.collect(), Ok(1));
    assert!(
        wa.upgrade().is_some(),
        "the view still holds the first buffer"
    );
    assert_eq!((view.len(), view.get(1).unwrap()), (2, Value::Int(3)));
    let now = h.slot_current().unwrap();
    assert_eq!((now.len(), now.get(0).unwrap()), (1, Value::Int(4)));
    assert!(wa.upgrade().is_none(), "freed when the view moved on");
}

#[test]
fn a_frozen_buffer_a_view_and_a_wrong_element_are_refused_and_stay_as_they_were() {
    let h = SyncHandle::slot(SlotBuf::new(ElemKind::F64));
    let frozen = BufObj::zeroed(ElemKind::F64, 2).unwrap();
    frozen.freeze();
    assert_eq!(
        h.slot_publish(&frozen),
        Err(SyncError::Buffer(BufError::Frozen))
    );
    assert_eq!(frozen.len(), 2);
    let other = BufObj::zeroed(ElemKind::I64, 2).unwrap();
    assert_eq!(
        h.slot_publish(&other),
        Err(SyncError::Slot(SlotError::Elem))
    );
    assert_eq!(other.len(), 2);
    // The view of another slot owns no memory: it cannot be handed over.
    let g = SyncHandle::slot(SlotBuf::new(ElemKind::F64));
    g.slot_publish(&BufObj::zeroed(ElemKind::F64, 1).unwrap())
        .unwrap();
    g.slot_latch().unwrap();
    let view = g.slot_current().unwrap();
    view.freeze();
    assert!(h.slot_publish(&view).is_err());
    assert_eq!(view.len(), 1);
    // A full queue is collected by the publish, which then takes the buffer.
    for _ in 0..=RETURN_CAP {
        h.slot_publish(&BufObj::zeroed(ElemKind::F64, 1).unwrap())
            .unwrap();
        h.slot_latch().unwrap();
    }
    let keep = BufObj::zeroed(ElemKind::F64, 4).unwrap();
    assert_eq!(h.slot_publish(&keep), Ok(()));
    assert_eq!(keep.len(), 0, "a publish takes the buffer");
    assert_eq!(h.slot_collect(), Ok(0), "the publish collected the queue");
}

#[test]
fn a_handle_describes_itself_and_two_handles_on_one_slot_are_one() {
    let s = SlotBuf::new(ElemKind::F32);
    let a = SyncHandle::slot(Arc::clone(&s));
    let b = SyncHandle::slot(Arc::clone(&s));
    assert!(a.same_payload(&b));
    assert_eq!(a.describe(), "BufferSlot[f32](pending false, returned 0)");
    assert_eq!(a.kind(), crate::sync::KIND_BUFFER_SLOT);
    // Another handle's latch is seen through the shared payload, each with its own view.
    a.slot_publish(&BufObj::zeroed(ElemKind::F32, 4).unwrap())
        .unwrap();
    assert_eq!(b.slot_latch(), Ok(true));
    assert_eq!(a.slot_current().unwrap().len(), 4);
    assert!(!Rc::ptr_eq(
        &a.slot_current().unwrap(),
        &b.slot_current().unwrap()
    ));
    // An `Atomic` has none of it.
    let cell = SyncHandle::atomic_with(crate::sync::KIND_INT, &Value::Int(1)).unwrap();
    assert_eq!(cell.slot_latch(), Err(SyncError::IllTyped));
}

#[test]
fn a_held_audio_side_refuses_every_checked_audio_call_and_not_the_main_side() {
    let s = SlotBuf::new(ElemKind::I64);
    let (p, _) = ints(2, 1);
    s.publish(p).unwrap();
    let hold = s.hold_audio().expect("free");
    let busy = SlotBusy { main: false };
    assert_eq!(s.latch(), Err(busy));
    assert_eq!(s.swapped(), Err(busy));
    assert_eq!(s.current_shared().map(|_| ()), Err(busy));
    assert_eq!(
        s.hold_audio().map(|_| ()),
        Err(busy),
        "a second hold is refused"
    );
    // The main side is the host's and stays open; the hold's own latch works.
    assert_eq!(s.collect(), Ok(0));
    // SAFETY: no compiled code in this test.
    assert_eq!(unsafe { hold.latch() }, Ok(true));
    let (p, _) = ints(3, 2);
    s.publish(p).unwrap();
    // SAFETY: no compiled code in this test.
    assert_eq!(unsafe { hold.latch() }, Ok(true));
    assert_eq!(s.collect(), Ok(1));
    // SAFETY: as above.
    unsafe {
        assert_eq!(hold.swapped(), Ok(true));
        assert!(hold.current_shared().unwrap().is_some());
    }
    drop(hold);
    assert_eq!(s.swapped(), Ok(true));
    assert!(s.current_shared().unwrap().is_some());
    assert!(s.hold_audio().is_ok(), "released when the hold drops");
}

#[test]
fn a_hold_is_refused_while_a_checked_call_is_inside_the_side() {
    let s = SlotBuf::new(ElemKind::I64);
    // A checked call that is in the side at this moment: stand in for it with the flag itself.
    s.audio.store(true, Ordering::SeqCst);
    assert_eq!(s.hold_audio().map(|_| ()), Err(SlotBusy { main: false }));
    assert!(
        s.audio.load(Ordering::SeqCst),
        "a refusal does not release it"
    );
}
