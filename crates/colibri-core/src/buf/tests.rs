use super::*;

fn make(elem: ElemKind, len: usize) -> Rc<BufObj> {
    BufObj::zeroed(elem, len).unwrap()
}

fn ints(b: &BufObj) -> Vec<i64> {
    (0..b.len() as i64)
        .map(|i| match b.get(i).unwrap() {
            Value::Int(n) => n,
            other => panic!("not an int: {other:?}"),
        })
        .collect()
}

fn floats(b: &BufObj) -> Vec<f64> {
    (0..b.len() as i64)
        .map(|i| match b.get(i).unwrap() {
            Value::Float(x) => x,
            Value::F32(x) => f64::from(x),
            other => panic!("not a float: {other:?}"),
        })
        .collect()
}

#[test]
fn the_published_offsets_are_where_the_object_has_its_fields() {
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(
            (PTR, LEN, ELEM, FROZEN, STORAGE, SIZE),
            (0, 8, 16, 17, 24, 32)
        );
        let b = make(ElemKind::I32, 5);
        let at = |off: usize| std::ptr::from_ref(&*b).cast::<u8>().wrapping_add(off);
        // SAFETY: the offsets are inside the object, and every byte of it that is read here is
        // initialised (the fields are written by `alloc`; `elem` is a `u8` enum, `frozen` a
        // `bool`).
        unsafe {
            assert_eq!(at(PTR).cast::<*mut u8>().read(), b.ptr.get());
            assert_eq!(at(LEN).cast::<usize>().read(), 5);
            assert_eq!(at(ELEM).read(), ElemKind::I32 as u8);
            assert_eq!(at(FROZEN).read(), 0);
            // An owned buffer's view is its own block.
            assert_eq!(at(STORAGE).cast::<*mut u8>().read(), b.ptr.get());
            b.freeze();
            assert_eq!(at(FROZEN).read(), 1);
        }
    }
}

#[test]
fn the_element_numbers_are_the_ones_the_checker_hands_out() {
    use colibri_check::types::{IntTy, Ty, buffer_elem_code};
    let pairs = [
        (Ty::F32, ElemKind::F32),
        (Ty::Float, ElemKind::F64),
        (Ty::Int(IntTy::I32), ElemKind::I32),
        (Ty::INT, ElemKind::I64),
        (Ty::Int(IntTy::U8), ElemKind::U8),
    ];
    for (ty, kind) in pairs {
        assert_eq!(buffer_elem_code(&ty), Some(kind as u8), "{ty:?}");
        assert_eq!(ElemKind::from_u8(kind as u8), Some(kind));
    }
    for ty in [Ty::Bool, Ty::Str, Ty::Int(IntTy::U32), Ty::Int(IntTy::I16)] {
        assert_eq!(buffer_elem_code(&ty), None, "{ty:?}");
    }
    assert_eq!(ElemKind::from_u8(5), None);
    for (i, k) in ElemKind::ALL.iter().enumerate() {
        assert_eq!(*k as usize, i);
    }
}

#[test]
fn a_new_buffer_is_zero_and_its_block_is_8_aligned() {
    for kind in ElemKind::ALL {
        // Odd lengths, so that a `u8` block is not a multiple of 8 bytes.
        for len in [0usize, 1, 3, 7, 64] {
            let b = make(kind, len);
            assert_eq!(b.len(), len);
            assert_eq!(b.byte_len(), len * kind.size());
            assert_eq!(b.ptr.get() as usize % 8, 0, "{kind:?} {len}");
            for i in 0..len as i64 {
                match b.get(i).unwrap() {
                    Value::Int(n) => assert_eq!(n, 0),
                    Value::Float(x) => assert_eq!(x.to_bits(), 0),
                    Value::F32(x) => assert_eq!(x.to_bits(), 0),
                    other => panic!("{other:?}"),
                }
            }
        }
    }
}

#[test]
fn elements_read_back_as_the_value_of_their_type() {
    let f = make(ElemKind::F32, 2);
    f.set(1, &Value::F32(0.1)).unwrap();
    assert!(matches!(f.get(1), Ok(Value::F32(x)) if x == 0.1f32));
    let d = make(ElemKind::F64, 2);
    d.set(0, &Value::Float(-2.5)).unwrap();
    assert!(matches!(d.get(0), Ok(Value::Float(x)) if x == -2.5));
    let i = make(ElemKind::I32, 2);
    i.set(0, &Value::Int(-7)).unwrap();
    i.set(1, &Value::Int(i64::from(i32::MAX))).unwrap();
    assert_eq!(ints(&i), [-7, i64::from(i32::MAX)]);
    let l = make(ElemKind::I64, 2);
    l.set(1, &Value::Int(i64::MIN)).unwrap();
    assert_eq!(ints(&l), [0, i64::MIN]);
    let u = make(ElemKind::U8, 3);
    u.set(2, &Value::Int(255)).unwrap();
    u.set(0, &Value::Int(1)).unwrap();
    assert_eq!(ints(&u), [1, 0, 255]);
}

#[test]
fn neighbouring_elements_are_not_disturbed_by_a_write() {
    for kind in ElemKind::ALL {
        let b = make(kind, 5);
        let v = match kind {
            ElemKind::F32 => Value::F32(-1.0),
            ElemKind::F64 => Value::Float(-1.0),
            _ => Value::Int(-1),
        };
        b.set(2, &v).unwrap();
        let bytes = b.to_bytes();
        let size = kind.size();
        for (i, chunk) in bytes.chunks(size).enumerate() {
            let zero = chunk.iter().all(|&x| x == 0);
            assert_eq!(zero, i != 2, "{kind:?} element {i}");
        }
    }
}

#[test]
fn an_index_outside_the_buffer_is_refused_with_the_index_and_the_length() {
    let b = make(ElemKind::F64, 3);
    for i in [3, 4, -1, i64::MIN, i64::MAX] {
        let want = Err(BufError::Bounds(OutOfBounds { index: i, len: 3 }));
        assert_eq!(b.get(i).map(|_| ()), want, "get {i}");
        assert_eq!(b.set(i, &Value::Float(1.0)), want, "set {i}");
    }
    assert_eq!(floats(&b), [0.0; 3]);
    let empty = make(ElemKind::U8, 0);
    assert!(empty.get(0).is_err());
    assert!(empty.set(0, &Value::Int(1)).is_err());
}

#[test]
fn a_value_of_another_type_is_refused_and_changes_nothing() {
    let b = make(ElemKind::F32, 2);
    for v in [
        Value::Float(1.0),
        Value::Int(1),
        Value::Bool(true),
        Value::Unit,
    ] {
        assert_eq!(b.set(0, &v), Err(BufError::IllTyped), "{v:?}");
        assert_eq!(b.fill(&v), Err(BufError::IllTyped), "{v:?}");
    }
    assert_eq!(b.to_bytes(), [0; 8]);
    let u = make(ElemKind::U8, 2);
    assert_eq!(u.set(0, &Value::F32(1.0)), Err(BufError::IllTyped));
    assert_eq!(u.scale(2.0), Err(BufError::IllTyped));
}

#[test]
fn fill_sets_every_element_and_only_those() {
    for kind in ElemKind::ALL {
        let b = make(kind, 9);
        let v = match kind {
            ElemKind::F32 => Value::F32(1.5),
            ElemKind::F64 => Value::Float(1.5),
            _ => Value::Int(3),
        };
        b.fill(&v).unwrap();
        for i in 0..9 {
            assert!(
                crate::compare::values_equal(&b.get(i).unwrap(), &v).unwrap(),
                "{kind:?} {i}"
            );
        }
    }
    let u = make(ElemKind::U8, 4);
    u.fill(&Value::Int(0x1ff)).unwrap();
    assert_eq!(ints(&u), [0xff; 4]);
    make(ElemKind::I32, 0).fill(&Value::Int(1)).unwrap();
}

#[test]
fn copy_from_copies_every_element() {
    for kind in ElemKind::ALL {
        let src = make(kind, 6);
        let v = match kind {
            ElemKind::F32 => Value::F32(2.5),
            ElemKind::F64 => Value::Float(2.5),
            _ => Value::Int(9),
        };
        for i in [0, 3, 5] {
            src.set(i, &v).unwrap();
        }
        let dst = make(kind, 6);
        dst.copy_from(&src).unwrap();
        assert_eq!(dst.to_bytes(), src.to_bytes(), "{kind:?}");
    }
}

#[test]
fn copy_from_needs_one_length_and_one_element_type() {
    let a = make(ElemKind::F64, 3);
    a.fill(&Value::Float(1.0)).unwrap();
    let longer = make(ElemKind::F64, 4);
    assert_eq!(
        a.copy_from(&longer),
        Err(BufError::Length { dst: 3, src: 4 })
    );
    assert_eq!(
        longer.copy_from(&a),
        Err(BufError::Length { dst: 4, src: 3 })
    );
    let other = make(ElemKind::I64, 3);
    assert_eq!(a.copy_from(&other), Err(BufError::IllTyped));
    assert_eq!(floats(&a), [1.0; 3]);
    assert_eq!(ints(&other), [0; 3]);
}

#[test]
fn a_buffer_copied_onto_itself_is_unchanged() {
    let a = make(ElemKind::I32, 4);
    for i in 0..4 {
        a.set(i, &Value::Int(i * 10)).unwrap();
    }
    a.copy_from(&a).unwrap();
    assert_eq!(ints(&a), [0, 10, 20, 30]);
}

#[test]
fn scale_multiplies_in_float_and_rounds_back_for_f32() {
    let d = make(ElemKind::F64, 3);
    for (i, x) in [1.0, -2.0, 0.5].into_iter().enumerate() {
        d.set(i as i64, &Value::Float(x)).unwrap();
    }
    d.scale(1.5).unwrap();
    assert_eq!(floats(&d), [1.5, -3.0, 0.75]);
    let f = make(ElemKind::F32, 2);
    f.set(0, &Value::F32(0.1)).unwrap();
    f.set(1, &Value::F32(3.0)).unwrap();
    f.scale(0.1).unwrap();
    // 0.1f32 * 0.1 in double precision, rounded to single once.
    let want0 = (f64::from(0.1f32) * 0.1) as f32;
    assert!(matches!(f.get(0), Ok(Value::F32(x)) if x.to_bits() == want0.to_bits()));
    assert!(matches!(f.get(1), Ok(Value::F32(x)) if x == (3.0f64 * 0.1) as f32));
}

#[test]
fn add_from_adds_the_scaled_source() {
    let dst = make(ElemKind::F64, 3);
    let src = make(ElemKind::F64, 3);
    for i in 0..3 {
        dst.set(i, &Value::Float(i as f64)).unwrap();
        src.set(i, &Value::Float(10.0)).unwrap();
    }
    dst.add_from(&src, 0.25).unwrap();
    assert_eq!(floats(&dst), [2.5, 3.5, 4.5]);
    assert_eq!(floats(&src), [10.0; 3]);
    let f = make(ElemKind::F32, 2);
    let g = make(ElemKind::F32, 2);
    f.fill(&Value::F32(1.0)).unwrap();
    g.fill(&Value::F32(0.5)).unwrap();
    f.add_from(&g, 3.0).unwrap();
    assert_eq!(floats(&f), [2.5, 2.5]);
}

#[test]
fn add_from_the_buffer_itself_reads_each_element_before_writing_it() {
    let a = make(ElemKind::F64, 3);
    for (i, x) in [1.0, 2.0, 3.0].into_iter().enumerate() {
        a.set(i as i64, &Value::Float(x)).unwrap();
    }
    a.add_from(&a, 1.0).unwrap();
    assert_eq!(floats(&a), [2.0, 4.0, 6.0]);
    let f = make(ElemKind::F32, 2);
    f.fill(&Value::F32(1.5)).unwrap();
    f.add_from(&f, -1.0).unwrap();
    assert_eq!(floats(&f), [0.0, 0.0]);
}

#[test]
fn scale_from_writes_the_scaled_source_and_rounds_back_for_f32() {
    let dst = make(ElemKind::F64, 3);
    let src = make(ElemKind::F64, 3);
    dst.fill(&Value::Float(7.0)).unwrap();
    for (i, x) in [1.0, -2.0, 0.5].into_iter().enumerate() {
        src.set(i as i64, &Value::Float(x)).unwrap();
    }
    dst.scale_from(&src, 2.0).unwrap();
    assert_eq!(floats(&dst), [2.0, -4.0, 1.0]);
    assert_eq!(floats(&src), [1.0, -2.0, 0.5]);
    // From itself it is `scale`.
    src.scale_from(&src, 0.5).unwrap();
    assert_eq!(floats(&src), [0.5, -1.0, 0.25]);
    let f = make(ElemKind::F32, 1);
    let g = make(ElemKind::F32, 1);
    g.set(0, &Value::F32(0.1)).unwrap();
    f.scale_from(&g, 0.1).unwrap();
    let want = (f64::from(0.1f32) * 0.1) as f32;
    assert!(matches!(f.get(0), Ok(Value::F32(x)) if x.to_bits() == want.to_bits()));
    assert_eq!(
        f.scale_from(&make(ElemKind::F32, 2), 1.0),
        Err(BufError::Length { dst: 1, src: 2 })
    );
    assert_eq!(
        f.scale_from(&make(ElemKind::F64, 1), 1.0),
        Err(BufError::IllTyped)
    );
    f.freeze();
    assert_eq!(f.scale_from(&g, 1.0), Err(BufError::Frozen));
    assert!(matches!(f.get(0), Ok(Value::F32(x)) if x.to_bits() == want.to_bits()));
}

#[test]
fn add_from_and_scale_refuse_the_integer_kinds() {
    let a = make(ElemKind::I32, 2);
    let b = make(ElemKind::I32, 2);
    assert_eq!(a.add_from(&b, 1.0), Err(BufError::IllTyped));
    assert_eq!(a.scale(1.0), Err(BufError::IllTyped));
    assert_eq!(a.scale_from(&b, 1.0), Err(BufError::IllTyped));
    let f = make(ElemKind::F32, 2);
    let d = make(ElemKind::F64, 2);
    assert_eq!(f.add_from(&d, 1.0), Err(BufError::IllTyped));
    assert_eq!(
        f.add_from(&make(ElemKind::F32, 3), 1.0),
        Err(BufError::Length { dst: 2, src: 3 })
    );
}

#[test]
fn a_frozen_buffer_refuses_every_write_and_a_duplicate_is_not_frozen() {
    let a = make(ElemKind::F64, 2);
    let other = make(ElemKind::F64, 2);
    a.fill(&Value::Float(1.0)).unwrap();
    a.freeze();
    assert!(a.is_frozen());
    assert_eq!(a.set(0, &Value::Float(2.0)), Err(BufError::Frozen));
    assert_eq!(a.fill(&Value::Float(2.0)), Err(BufError::Frozen));
    assert_eq!(a.copy_from(&other), Err(BufError::Frozen));
    assert_eq!(a.scale(2.0), Err(BufError::Frozen));
    assert_eq!(a.add_from(&other, 1.0), Err(BufError::Frozen));
    assert_eq!(floats(&a), [1.0, 1.0]);
    // It still reads, and is a source.
    other.copy_from(&a).unwrap();
    assert_eq!(floats(&other), [1.0, 1.0]);
    let copy = a.duplicate();
    assert!(!copy.is_frozen());
    copy.set(0, &Value::Float(5.0)).unwrap();
    assert_eq!(floats(&a), [1.0, 1.0]);
}

#[test]
fn a_duplicate_is_a_separate_block_with_the_same_elements() {
    let a = make(ElemKind::U8, 5);
    for i in 0..5 {
        a.set(i, &Value::Int(i + 1)).unwrap();
    }
    let b = a.duplicate();
    assert_ne!(a.ptr.get(), b.ptr.get());
    assert_eq!(ints(&b), [1, 2, 3, 4, 5]);
    b.set(0, &Value::Int(99)).unwrap();
    assert_eq!(ints(&a), [1, 2, 3, 4, 5]);
    assert_eq!(make(ElemKind::F32, 0).duplicate().len(), 0);
}

#[test]
fn bytes_round_trip_and_a_ragged_tail_is_refused() {
    let a = make(ElemKind::I32, 3);
    for i in 0..3 {
        a.set(i, &Value::Int(i - 1)).unwrap();
    }
    let bytes = a.to_bytes();
    assert_eq!(bytes.len(), 12);
    let b = BufObj::from_bytes(ElemKind::I32, &bytes).unwrap();
    assert_eq!(ints(&b), [-1, 0, 1]);
    assert!(BufObj::from_bytes(ElemKind::I32, &bytes[..11]).is_none());
    assert!(BufObj::from_bytes(ElemKind::U8, &[]).is_some_and(|b| b.is_empty()));
}

#[test]
fn a_buffer_over_the_limit_is_an_error_not_an_allocation() {
    assert_eq!(
        BufObj::zeroed(ElemKind::U8, MAX_BYTES + 1).err(),
        Some(BufError::TooLarge(MAX_BYTES + 1))
    );
    let eights = MAX_BYTES / 8 + 1;
    assert_eq!(
        BufObj::zeroed(ElemKind::F64, eights).err(),
        Some(BufError::TooLarge(eights))
    );
    assert_eq!(
        BufObj::zeroed(ElemKind::F64, usize::MAX).err(),
        Some(BufError::TooLarge(usize::MAX))
    );
}

#[test]
fn describe_names_the_element_type_and_the_length() {
    assert_eq!(make(ElemKind::F32, 256).describe(), "Buffer[f32](len 256)");
    assert_eq!(make(ElemKind::F64, 0).describe(), "Buffer[float](len 0)");
    assert_eq!(make(ElemKind::I64, 2).describe(), "Buffer[int](len 2)");
    assert_eq!(format!("{:?}", make(ElemKind::U8, 1)), "Buffer[u8](len 1)");
}

/// A model of a buffer of `f64`s: the same operations on a `Vec`.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[test]
fn random_operations_agree_with_a_vec_model() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for round in 0..40 {
        let len = rng.below(12);
        let a = make(ElemKind::F64, len);
        let b = make(ElemKind::F64, len);
        let mut ma = vec![0.0f64; len];
        let mut mb = vec![0.0f64; len];
        for _ in 0..60 {
            let k = (rng.below(9) as f64 - 4.0) / 2.0;
            let x = (rng.below(2001) as f64 - 1000.0) / 8.0;
            match rng.below(7) {
                0 if len > 0 => {
                    let i = rng.below(len);
                    a.set(i as i64, &Value::Float(x)).unwrap();
                    ma[i] = x;
                }
                1 => {
                    a.fill(&Value::Float(x)).unwrap();
                    ma.fill(x);
                }
                2 => {
                    a.copy_from(&b).unwrap();
                    ma.clone_from(&mb);
                }
                3 => {
                    a.copy_from(&a).unwrap();
                }
                4 => {
                    a.scale(k).unwrap();
                    ma.iter_mut().for_each(|e| *e *= k);
                }
                5 => {
                    a.add_from(&b, k).unwrap();
                    for (e, o) in ma.iter_mut().zip(&mb) {
                        *e += o * k;
                    }
                }
                _ => {
                    a.add_from(&a, k).unwrap();
                    ma.iter_mut().for_each(|e| *e += *e * k);
                    // Keep the other buffer moving too.
                    b.fill(&Value::Float(x)).unwrap();
                    mb.fill(x);
                }
            }
            assert_eq!(floats(&a), ma, "round {round}");
            assert_eq!(floats(&b), mb, "round {round}");
        }
    }
}

// ---- the buffer as a value ----

fn buf_value(kind: ElemKind, len: usize) -> Value {
    Value::Buf(make(kind, len))
}

#[test]
fn a_buffer_shows_its_element_type_and_length_alone_and_inside_others() {
    let b = buf_value(ElemKind::F32, 256);
    assert_eq!(crate::show::show(&[], &b), "Buffer[f32](len 256)");
    let nested = Value::list(vec![
        buf_value(ElemKind::U8, 2),
        buf_value(ElemKind::I64, 0),
    ]);
    assert_eq!(
        crate::show::show(&[], &nested),
        "[Buffer[u8](len 2), Buffer[int](len 0)]"
    );
    let pair = Value::tuple(vec![buf_value(ElemKind::F64, 1), Value::Int(3)]);
    assert_eq!(crate::show::show(&[], &pair), "(Buffer[float](len 1), 3)");
}

#[test]
fn equality_is_identity_whatever_the_elements() {
    let a = buf_value(ElemKind::F64, 3);
    let same = a.clone();
    let other = buf_value(ElemKind::F64, 3);
    assert!(crate::compare::values_equal(&a, &same).unwrap());
    assert!(!crate::compare::values_equal(&a, &other).unwrap());
    assert!(a == same && a != other);
    assert!(crate::compare::values_identical(&a, &same));
    assert!(!crate::compare::values_identical(&a, &other));
    // Two empty buffers of one type are still two buffers.
    assert!(
        !crate::compare::values_equal(&buf_value(ElemKind::U8, 0), &buf_value(ElemKind::U8, 0))
            .unwrap()
    );
    // Another kind of value is never equal to a buffer.
    assert!(!crate::compare::values_equal(&a, &Value::Int(0)).unwrap());
}

#[test]
fn the_hash_is_the_identity_hash_so_a_buffer_is_found_as_a_map_key() {
    use crate::ordered::OrderedMap;
    let a = buf_value(ElemKind::I32, 2);
    let b = buf_value(ElemKind::I32, 2);
    assert_eq!(
        crate::ordered::hash_value(&a),
        crate::ordered::hash_value(&a.clone())
    );
    assert_ne!(
        crate::ordered::hash_value(&a),
        crate::ordered::hash_value(&b)
    );
    let mut map = OrderedMap::new();
    map.insert(a.clone(), Value::Int(1));
    map.insert(b.clone(), Value::Int(2));
    assert!(matches!(map.get(&a), Some(Value::Int(1))));
    assert!(matches!(map.get(&b), Some(Value::Int(2))));
    assert_eq!(map.len(), 2);
    assert!(map.get(&buf_value(ElemKind::I32, 2)).is_none());
}

#[test]
fn a_clone_copies_the_elements_and_keeps_the_sharing_of_the_graph() {
    use crate::clone::Cloner;
    use crate::hooks::Plain;
    let b = make(ElemKind::F64, 2);
    b.set(1, &Value::Float(4.5)).unwrap();
    b.freeze();
    let root = Value::tuple(vec![
        Value::Buf(Rc::clone(&b)),
        Value::list(vec![Value::Buf(Rc::clone(&b))]),
    ]);
    let mut cloner = Cloner::new(crate::stack_position(), 1 << 20);
    let copy = cloner.clone_value(&root, &mut Plain).unwrap();
    let Value::Tuple(t) = &copy else { panic!() };
    let (Value::Buf(x), Value::List(l)) = (&t[0], &t[1]) else {
        panic!()
    };
    let Some(Value::Buf(y)) = l.snapshot().into_iter().next() else {
        panic!()
    };
    assert!(!Rc::ptr_eq(x, &b));
    assert!(Rc::ptr_eq(x, &y));
    assert_eq!(floats(x), [0.0, 4.5]);
    // The copy of a frozen buffer is a plain one.
    assert!(!x.is_frozen());
    x.set(0, &Value::Float(1.0)).unwrap();
    assert_eq!(floats(&b), [0.0, 4.5]);
}

#[test]
fn freezing_a_value_freezes_the_buffers_in_it() {
    let b = make(ElemKind::U8, 4);
    let lone = make(ElemKind::U8, 1);
    let root = Value::list(vec![
        Value::tuple(vec![Value::Buf(Rc::clone(&b)), Value::Buf(Rc::clone(&b))]),
        Value::Buf(Rc::clone(&lone)),
    ]);
    let visited = crate::heap::freeze_deep(&root);
    assert!(b.is_frozen() && lone.is_frozen());
    // The list, the tuple, and each buffer once.
    assert!(visited >= 4, "{visited}");
    assert_eq!(b.set(0, &Value::Int(1)), Err(BufError::Frozen));
}

#[test]
fn a_buffer_is_not_a_container_and_dropping_it_frees_it_without_hooks() {
    assert!(!crate::release::is_container(&buf_value(ElemKind::F64, 8)));
    // The block goes with the last reference (a leak or a double free is for Miri to find).
    let b = make(ElemKind::F64, 1000);
    let v = Value::Buf(Rc::clone(&b));
    assert_eq!(Rc::strong_count(&b), 2);
    drop(v);
    assert_eq!(Rc::strong_count(&b), 1);
}

#[test]
fn the_interface_key_of_a_buffer_is_the_prelude_class() {
    assert_eq!(
        crate::dispatch::runtime_key(&buf_value(ElemKind::F32, 1)),
        Some(colibri_check::hir::TypeKey::Adt(
            colibri_check::types::BUFFER_TYPE
        ))
    );
}

/// The object the design's `BufferSlot` hands to the interpreter (§8.4): no storage of its own,
/// its view bound to memory another buffer owns, or emptied (`ptr` null, `len` 0) as a published
/// buffer is. The layout already holds it; these are the states the later code will create.
fn borrowing(elem: ElemKind, ptr: *mut u8, len: usize) -> BufObj {
    BufObj {
        ptr: Cell::new(ptr),
        len: Cell::new(len),
        elem,
        frozen: Cell::new(false),
        storage: Cell::new(ptr::null_mut()),
    }
}

#[test]
fn a_handle_without_storage_reads_and_writes_the_memory_it_names_and_frees_nothing() {
    let owner = make(ElemKind::F64, 4);
    let handle = borrowing(ElemKind::F64, owner.ptr.get(), owner.len());
    handle.set(2, &Value::Float(1.5)).unwrap();
    assert_eq!(floats(&owner), [0.0, 0.0, 1.5, 0.0]);
    owner.set(3, &Value::Float(-2.0)).unwrap();
    assert_eq!(floats(&handle), [0.0, 0.0, 1.5, -2.0]);
    handle.scale(2.0).unwrap();
    assert_eq!(floats(&owner), [0.0, 0.0, 3.0, -4.0]);
    // Its copy owns a block of its own.
    let copy = handle.duplicate();
    assert!(!copy.storage.get().is_null());
    assert!(!ptr::eq(copy.ptr.get(), owner.ptr.get()));
    // Dropping the handle leaves the owner's block alone (Miri would report a double free).
    drop(handle);
    assert_eq!(floats(&owner), [0.0, 0.0, 3.0, -4.0]);
}

#[test]
fn an_emptied_buffer_with_a_null_pointer_is_safe_to_use_and_to_drop() {
    for elem in ElemKind::ALL {
        let gone = borrowing(elem, ptr::null_mut(), 0);
        let one = make(elem, 0);
        // A null pointer with length 0 is the published state (design 8.4): it says so. An
        // empty buffer of a dangling pointer is only out of bounds.
        assert!(matches!(gone.get(0), Err(BufError::Published)));
        assert!(matches!(one.get(0), Err(BufError::Bounds(_))));
        let zero = match elem {
            ElemKind::F32 => Value::F32(0.0),
            ElemKind::F64 => Value::Float(0.0),
            _ => Value::Int(0),
        };
        assert!(matches!(gone.set(0, &zero), Err(BufError::Published)));
        assert!(matches!(one.set(0, &zero), Err(BufError::Bounds(_))));
        gone.fill(&zero).unwrap();
        gone.copy_from(&one).unwrap();
        one.copy_from(&gone).unwrap();
        if elem.is_float() {
            gone.scale(2.0).unwrap();
            gone.add_from(&one, 1.0).unwrap();
        }
        assert!(gone.to_bytes().is_empty());
        let copy = gone.duplicate();
        assert_eq!(copy.len(), 0);
        assert!(!copy.storage.get().is_null() && !copy.ptr.get().is_null());
    }
}

#[test]
fn take_block_empties_the_buffer_and_refuses_what_it_cannot_take() {
    for elem in ElemKind::ALL {
        let b = make(elem, 3);
        let at = b.ptr.get();
        let (block, len) = b.take_block().unwrap();
        assert_eq!((block, len), (at, 3));
        // Empty, with no memory and no storage: nothing is freed twice.
        assert_eq!(b.len(), 0);
        assert!(b.ptr.get().is_null() && b.storage.get().is_null());
        assert!(matches!(b.get(0), Err(BufError::Published)));
        assert!(matches!(b.take_block(), Err(BufError::Published)));
        // SAFETY: the block is the one `make` allocated, taken once.
        unsafe { free_block(block, 3 * elem.size()) };
        // A frozen buffer is refused and keeps its memory.
        let f = make(elem, 2);
        f.freeze();
        assert!(matches!(f.take_block(), Err(BufError::Frozen)));
        assert_eq!(f.len(), 2);
        // A view owns nothing to give.
        let owner = make(elem, 2);
        let view = borrowing(elem, owner.ptr.get(), 2);
        assert!(matches!(view.take_block(), Err(BufError::IllTyped)));
        assert_eq!(view.len(), 2);
        // An empty buffer gives its dangling block, which is not freed (zero bytes).
        let e = make(elem, 0);
        let (block, len) = e.take_block().unwrap();
        assert_eq!(len, 0);
        // SAFETY: a zero-byte block is never freed.
        unsafe { free_block(block, 0) };
    }
}

#[test]
fn a_view_is_frozen_empty_and_rebinds_only_without_storage() {
    let owner = make(ElemKind::I32, 3);
    let v = BufObj::view(ElemKind::I32);
    assert!(v.is_frozen() && v.is_empty() && v.storage.get().is_null());
    // SAFETY: the owner's block has 3 aligned elements and outlives the reads below.
    unsafe { v.rebind(owner.ptr.get(), 3) };
    assert_eq!(v.len(), 3);
    owner.set(1, &Value::Int(9)).unwrap();
    assert_eq!(v.get(1).unwrap(), Value::Int(9));
    assert!(matches!(v.set(1, &Value::Int(1)), Err(BufError::Frozen)));
    // A buffer that owns memory is never rebound.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: the call panics before it touches anything.
        unsafe { owner.rebind(owner.ptr.get(), 0) }
    }));
    assert!(r.is_err());
    assert_eq!(owner.len(), 3);
}
