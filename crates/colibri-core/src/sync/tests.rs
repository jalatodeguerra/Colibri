use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;

fn int(v: i64) -> Rc<SyncHandle> {
    SyncHandle::atomic_with(KIND_INT, &Value::Int(v)).unwrap()
}

fn float(v: f64) -> Rc<SyncHandle> {
    SyncHandle::atomic_with(KIND_FLOAT, &Value::Float(v)).unwrap()
}

fn boolean(v: bool) -> Rc<SyncHandle> {
    SyncHandle::atomic_with(KIND_BOOL, &Value::Bool(v)).unwrap()
}

fn as_float(v: Value) -> f64 {
    match v {
        Value::Float(x) => x,
        other => panic!("not a float: {other:?}"),
    }
}

fn as_int(v: Value) -> i64 {
    match v {
        Value::Int(x) => x,
        other => panic!("not an int: {other:?}"),
    }
}

#[test]
fn load_and_store_round_trip_every_kind() {
    let i = int(7);
    assert_eq!(as_int(i.load().unwrap()), 7);
    i.store(&Value::Int(i64::MIN)).unwrap();
    assert_eq!(as_int(i.load().unwrap()), i64::MIN);

    let b = boolean(false);
    assert!(matches!(b.load(), Ok(Value::Bool(false))));
    b.store(&Value::Bool(true)).unwrap();
    assert!(matches!(b.load(), Ok(Value::Bool(true))));

    let f = float(0.5);
    assert_eq!(as_float(f.load().unwrap()), 0.5);
    f.store(&Value::Float(-1.25)).unwrap();
    assert_eq!(as_float(f.load().unwrap()), -1.25);
}

/// A float goes in and out as its bits: the sign of zero, an infinity, a subnormal and the
/// payload of a NaN (a quiet one and a signalling one) are all kept.
#[test]
fn floats_keep_their_bit_patterns() {
    let f = float(0.0);
    for bits in [
        (-0.0f64).to_bits(),
        f64::INFINITY.to_bits(),
        f64::NEG_INFINITY.to_bits(),
        1u64,                  // the smallest subnormal
        0x7ff8_dead_beef_0001, // a quiet NaN with a payload
        0x7ff0_0000_0000_0001, // a signalling NaN
        0xfff8_0000_0000_1234, // a negative NaN with a payload
        f64::MAX.to_bits(),
    ] {
        f.store(&Value::Float(f64::from_bits(bits))).unwrap();
        assert_eq!(as_float(f.load().unwrap()).to_bits(), bits, "{bits:#x}");
        let old = as_float(f.swap(&Value::Float(f64::from_bits(bits ^ 1))).unwrap());
        assert_eq!(old.to_bits(), bits, "swap {bits:#x}");
    }
}

#[test]
fn swap_returns_what_was_there() {
    let i = int(1);
    assert_eq!(as_int(i.swap(&Value::Int(2)).unwrap()), 1);
    assert_eq!(as_int(i.load().unwrap()), 2);
    let b = boolean(true);
    assert!(matches!(b.swap(&Value::Bool(false)), Ok(Value::Bool(true))));
    assert!(matches!(b.load(), Ok(Value::Bool(false))));
}

#[test]
fn fetch_add_returns_the_old_value_and_wraps() {
    let i = int(10);
    assert_eq!(i.fetch_add(5).unwrap(), 10);
    assert_eq!(i.fetch_add(-20).unwrap(), 15);
    assert_eq!(as_int(i.load().unwrap()), -5);
    let top = int(i64::MAX);
    assert_eq!(top.fetch_add(1).unwrap(), i64::MAX);
    assert_eq!(as_int(top.load().unwrap()), i64::MIN);
    let bottom = int(i64::MIN);
    assert_eq!(bottom.fetch_add(-1).unwrap(), i64::MIN);
    assert_eq!(as_int(bottom.load().unwrap()), i64::MAX);
}

#[test]
fn compare_exchange_says_whether_it_swapped() {
    let i = int(3);
    assert_eq!(
        i.compare_exchange(&Value::Int(4), &Value::Int(9)),
        Ok(false)
    );
    assert_eq!(as_int(i.load().unwrap()), 3);
    assert_eq!(i.compare_exchange(&Value::Int(3), &Value::Int(9)), Ok(true));
    assert_eq!(as_int(i.load().unwrap()), 9);

    let b = boolean(false);
    assert_eq!(
        b.compare_exchange(&Value::Bool(true), &Value::Bool(false)),
        Ok(false)
    );
    assert_eq!(
        b.compare_exchange(&Value::Bool(false), &Value::Bool(true)),
        Ok(true)
    );
    assert!(matches!(b.load(), Ok(Value::Bool(true))));
}

/// What the checker rules out is an error here, not a wrong answer.
#[test]
fn operations_a_kind_does_not_have_are_ill_typed() {
    let f = float(1.0);
    assert_eq!(f.fetch_add(1), Err(SyncError::IllTyped));
    assert_eq!(
        f.compare_exchange(&Value::Float(1.0), &Value::Float(2.0)),
        Err(SyncError::IllTyped)
    );
    assert_eq!(f.store(&Value::Int(1)), Err(SyncError::IllTyped));
    assert_eq!(boolean(true).fetch_add(1), Err(SyncError::IllTyped));
    assert_eq!(int(1).store(&Value::Bool(true)), Err(SyncError::IllTyped));
    let p = SyncHandle::params(AtomicArray::new(2));
    assert_eq!(p.load().err(), Some(SyncError::IllTyped));
    assert_eq!(i64::from(int(1).param_len().is_err()), 1);
    assert!(SyncHandle::atomic_with(KIND_INT, &Value::Float(1.0)).is_none());
    assert!(SyncHandle::new(KIND_INT, SyncOwner::Array(AtomicArray::new(1))).is_none());
    assert!(SyncHandle::new(KIND_PARAMS, SyncOwner::Cell(AtomicCell::new(0))).is_none());
    assert!(SyncHandle::atomic(0, AtomicCell::new(0)).is_none());
}

#[test]
fn param_values_get_set_len() {
    let p = SyncHandle::params(AtomicArray::from_values(&[0.25, 0.5, 0.75]));
    assert_eq!(p.param_len(), Ok(3));
    assert_eq!(p.param_get(0), Ok(0.25));
    assert_eq!(p.param_get(2), Ok(0.75));
    p.param_set(1, -0.0).unwrap();
    assert_eq!(p.param_get(1).unwrap().to_bits(), (-0.0f64).to_bits());
    p.param_set(2, f64::from_bits(0x7ff8_0000_0000_00ff))
        .unwrap();
    assert_eq!(p.param_get(2).unwrap().to_bits(), 0x7ff8_0000_0000_00ff);
    // The others did not move.
    assert_eq!(p.param_get(0), Ok(0.25));
    let empty = SyncHandle::params(AtomicArray::new(0));
    assert_eq!(empty.param_len(), Ok(0));
}

/// Every id outside `0..len` is an error naming the id and the length: the same one for `get`
/// and `set`, for negative ids and for ids at and past the end.
#[test]
fn param_ids_are_bounds_checked() {
    let p = SyncHandle::params(AtomicArray::new(4));
    for id in [-1, 4, 5, i64::MAX, i64::MIN] {
        let bounds = SyncError::Bounds(OutOfBounds { index: id, len: 4 });
        assert_eq!(p.param_get(id), Err(bounds), "get {id}");
        assert_eq!(p.param_set(id, 1.0), Err(bounds), "set {id}");
    }
    // A write that failed wrote nothing.
    assert!((0..4).all(|i| p.param_get(i) == Ok(0.0)));
    let empty = SyncHandle::params(AtomicArray::new(0));
    assert!(matches!(empty.param_get(0), Err(SyncError::Bounds(_))));
}

#[test]
fn handles_on_one_arc_share_the_cell_and_compare_equal() {
    let cell = AtomicCell::new(0);
    let a = SyncHandle::atomic(KIND_INT, Arc::clone(&cell)).unwrap();
    let b = SyncHandle::atomic(KIND_INT, Arc::clone(&cell)).unwrap();
    let other = int(0);
    a.store(&Value::Int(41)).unwrap();
    assert_eq!(as_int(b.load().unwrap()), 41);
    assert_eq!(cell.bits.load(Ordering::Acquire), 41);
    assert!(Value::Sync(Rc::clone(&a)) == Value::Sync(Rc::clone(&b)));
    assert!(Value::Sync(a) != Value::Sync(other));
    // The same cell as another kind is the same cell (and so equal); it reads the bits its own way.
    let as_float = SyncHandle::atomic(KIND_FLOAT, Arc::clone(&cell)).unwrap();
    assert_eq!(self::as_float(as_float.load().unwrap()).to_bits(), 41);
    assert!(Value::Sync(b) == Value::Sync(as_float));
}

#[test]
fn the_handle_gives_the_arc_back() {
    let cell = AtomicCell::new(5);
    let h = SyncHandle::atomic(KIND_INT, Arc::clone(&cell)).unwrap();
    let back = h.cell_arc().unwrap();
    assert!(Arc::ptr_eq(&cell, &back));
    assert!(h.array_arc().is_none());
    let arr = AtomicArray::new(2);
    let p = SyncHandle::params(Arc::clone(&arr));
    assert!(Arc::ptr_eq(&arr, &p.array_arc().unwrap()));
    assert!(p.cell_arc().is_none());
    // The handle keeps the payload alive when the host lets go.
    drop(cell);
    drop(back);
    assert_eq!(as_int(h.load().unwrap()), 5);
}

#[test]
fn describe_shows_the_state() {
    assert_eq!(int(-3).describe(), "Atomic[int](-3)");
    assert_eq!(boolean(true).describe(), "Atomic[bool](true)");
    assert_eq!(float(0.5).describe(), "Atomic[float](0.5)");
    assert_eq!(
        SyncHandle::params(AtomicArray::new(6)).describe(),
        "ParamValues(len 6)"
    );
}

/// What compiled code does: a load of `payload` from the handle at `PAYLOAD`, then the word at
/// `BITS` (cell) or `LEN` and `CELLS` (array) of the payload, with the offsets of the contract.
#[test]
fn the_published_offsets_reach_the_state() {
    use std::mem::size_of;
    assert_eq!(SyncHandle::KIND, 0);
    assert_eq!(SyncHandle::PAYLOAD, 8);
    assert_eq!(AtomicCell::BITS, 0);
    assert_eq!(AtomicArray::LEN, 0);
    assert_eq!(AtomicArray::CELLS, 8);
    assert_eq!(AtomicCell::SIZE, size_of::<AtomicU64>());

    let h = int(0x1234_5678_9abc);
    // SAFETY: `h` is a live `SyncHandle` (repr(C)); `KIND` is a `u32` and `PAYLOAD` a pointer
    // at their offsets, both initialised; the cell it names is live, aligned, and its first
    // word (`BITS`) is an `AtomicU64`.
    unsafe {
        let base = Rc::as_ptr(&h).cast::<u8>();
        assert_eq!(base.add(SyncHandle::KIND).cast::<u32>().read(), KIND_INT);
        let payload = base.add(SyncHandle::PAYLOAD).cast::<*const u8>().read();
        assert_eq!(payload as usize, h.payload_addr());
        let bits = &*payload.add(AtomicCell::BITS).cast::<AtomicU64>();
        assert_eq!(bits.load(Ordering::Acquire), 0x1234_5678_9abc);
        bits.store(77, Ordering::Release);
    }
    assert_eq!(as_int(h.load().unwrap()), 77);

    let p = SyncHandle::params(AtomicArray::from_values(&[1.5, 2.5]));
    // SAFETY: as above, for an array: `LEN` is a `u64` and `CELLS` a pointer to `len` initialised
    // `AtomicU64` that the payload owns.
    unsafe {
        let base = Rc::as_ptr(&p).cast::<u8>();
        assert_eq!(base.add(SyncHandle::KIND).cast::<u32>().read(), KIND_PARAMS);
        let payload = base.add(SyncHandle::PAYLOAD).cast::<*const u8>().read();
        assert_eq!(payload.add(AtomicArray::LEN).cast::<u64>().read(), 2);
        let cells = payload
            .add(AtomicArray::CELLS)
            .cast::<*const AtomicU64>()
            .read();
        let second = &*cells.add(1);
        assert_eq!(f64::from_bits(second.load(Ordering::Acquire)), 2.5);
        second.store(9.0f64.to_bits(), Ordering::Release);
    }
    assert_eq!(p.param_get(1), Ok(9.0));
}

/// The host thread stores, the Vm side loads, through one `Arc` (the handle itself stays on its
/// own thread: it is an `Rc` object). The data is published by the flag with release and read
/// after an acquire load of it.
#[test]
fn a_host_thread_stores_and_the_vm_side_loads() {
    let flag = AtomicCell::new(0);
    let params = AtomicArray::new(2);
    let vm_flag = SyncHandle::atomic(KIND_INT, Arc::clone(&flag)).unwrap();
    let vm_params = SyncHandle::params(Arc::clone(&params));
    let host = std::thread::spawn({
        let (flag, params) = (Arc::clone(&flag), Arc::clone(&params));
        move || {
            assert!(params.set(0, 0.125));
            assert!(params.set(1, -7.5));
            flag.bits.store(1, Ordering::Release);
        }
    });
    while as_int(vm_flag.load().unwrap()) != 1 {
        std::thread::yield_now();
    }
    // The flag was an acquire load: the stores before the release are visible.
    assert_eq!(vm_params.param_get(0), Ok(0.125));
    assert_eq!(vm_params.param_get(1), Ok(-7.5));
    host.join().unwrap();
}

/// And the other way: the Vm side stores, the host thread loads.
#[test]
fn the_vm_side_stores_and_a_host_thread_loads() {
    let flag = AtomicCell::new(0);
    let params = AtomicArray::new(1);
    let vm_flag = SyncHandle::atomic(KIND_INT, Arc::clone(&flag)).unwrap();
    let vm_params = SyncHandle::params(Arc::clone(&params));
    let started = Arc::new(AtomicBool::new(false));
    let host = std::thread::spawn({
        let (flag, params, started) =
            (Arc::clone(&flag), Arc::clone(&params), Arc::clone(&started));
        move || {
            started.store(true, Ordering::Release);
            while flag.bits.load(Ordering::Acquire) != 1 {
                std::thread::yield_now();
            }
            params.get(0)
        }
    });
    while !started.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    vm_params.param_set(0, 3.5).unwrap();
    vm_flag.store(&Value::Int(1)).unwrap();
    assert_eq!(host.join().unwrap(), Some(3.5));
}

/// Two threads add to one counter: nothing is lost.
#[test]
fn concurrent_fetch_add_loses_nothing() {
    const EACH: i64 = if cfg!(miri) { 50 } else { 20_000 };
    let cell = AtomicCell::new(0);
    let vm = SyncHandle::atomic(KIND_INT, Arc::clone(&cell)).unwrap();
    let t = std::thread::spawn({
        let cell = Arc::clone(&cell);
        move || {
            for _ in 0..EACH {
                cell.bits.fetch_add(1, Ordering::AcqRel);
            }
        }
    });
    for _ in 0..EACH {
        vm.fetch_add(1).unwrap();
    }
    t.join().unwrap();
    assert_eq!(as_int(vm.load().unwrap()), 2 * EACH);
}

/// A freed payload is not touched: dropping every owner but the handle's, then the handle.
#[test]
fn the_payload_is_freed_with_the_last_owner() {
    let arr = AtomicArray::from_values(&[1.0; 8]);
    let weak = Arc::downgrade(&arr);
    let h = SyncHandle::params(arr);
    assert!(weak.upgrade().is_some());
    assert_eq!(h.param_get(7), Ok(1.0));
    drop(h);
    assert!(weak.upgrade().is_none());
}

/// A `bool` cell that a host filled with bits other than 0 and 1 loads as `true`, and
/// `compare_exchange` agrees with `load`: `compare_exchange(true, false)` swaps it (a retry loop
/// on such a cell would otherwise spin for ever), `compare_exchange(false, ..)` does not. An
/// `int` cell still compares bit for bit.
#[test]
fn compare_exchange_of_a_bool_agrees_with_load() {
    let cell = AtomicCell::new(2);
    let b = SyncHandle::atomic(KIND_BOOL, Arc::clone(&cell)).unwrap();
    assert!(matches!(b.load(), Ok(Value::Bool(true))));
    assert_eq!(
        b.compare_exchange(&Value::Bool(false), &Value::Bool(true)),
        Ok(false)
    );
    assert_eq!(cell.bits.load(Ordering::Acquire), 2);
    assert_eq!(
        b.compare_exchange(&Value::Bool(true), &Value::Bool(false)),
        Ok(true)
    );
    assert_eq!(cell.bits.load(Ordering::Acquire), 0);
    assert!(matches!(b.load(), Ok(Value::Bool(false))));

    let i = SyncHandle::atomic(KIND_INT, AtomicCell::new(2)).unwrap();
    assert_eq!(
        i.compare_exchange(&Value::Int(1), &Value::Int(0)),
        Ok(false)
    );
    assert!(matches!(i.load(), Ok(Value::Int(2))));
}

/// The checker writes the kind of an `Atomic[T](v)` as a number into the program; it is the
/// number of this module.
#[test]
fn the_checker_names_the_kinds_of_this_module() {
    use colibri_check::types::{IntTy, Ty, atomic_kind_code};
    assert_eq!(atomic_kind_code(&Ty::Bool).map(u32::from), Some(KIND_BOOL));
    assert_eq!(
        atomic_kind_code(&Ty::Int(IntTy::I64)).map(u32::from),
        Some(KIND_INT)
    );
    assert_eq!(
        atomic_kind_code(&Ty::Float).map(u32::from),
        Some(KIND_FLOAT)
    );
}
