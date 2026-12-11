use std::cell::Cell;
use std::rc::Rc;

use colibri_check::hir::{Block, Body};
use colibri_check::types::Ty;
use colibri_syntax::{FileId, Span};

use super::{Chunk, Op};

fn test_chunk(ops: Vec<Op>) -> Chunk {
    let span = Span::new(FileId(0), 0, 0);
    let body = Rc::new(Body {
        name: "test".to_string(),
        span,
        param_count: 0,
        locals: Vec::new(),
        block: Block {
            locals: Vec::new(),
            stmts: Vec::new(),
            tail: None,
            ty: Ty::Unit,
            span,
        },
        ret: Ty::Unit,
        mutates_self: false,
        captures: Vec::new(),
    });
    let n = ops.len();
    Chunk {
        fn_id: None,
        body,
        code: ops.into_iter().map(Cell::new).collect(),
        spans: vec![span; n].into_boxed_slice(),
        consts: Box::new([]),
        sites: Box::new([]),
        unwind: Box::new([]),
        defers: Box::new([]),
        nregs: 2,
        nparams: 0,
        hidden: false,
        debug: None,
        leaf: None,
        verified_len: 0,
        #[cfg(native_tier)]
        native: Box::default(),
    }
}

#[test]
fn verify_registers_rejects_div_and_rem_by_zero_or_minus_one() {
    for bad in [
        Op::DivIK { d: 0, a: 1, i: 0 },
        Op::DivIK { d: 0, a: 1, i: -1 },
        Op::RemIK { d: 0, a: 1, i: 0 },
        Op::RemIK { d: 0, a: 1, i: -1 },
    ] {
        let chunk = test_chunk(vec![bad, Op::ReturnUnit]);
        assert!(
            chunk.verify_registers().is_err(),
            "{bad:?} should fail verification"
        );
    }
    for good in [
        Op::DivIK { d: 0, a: 1, i: 2 },
        Op::DivIK { d: 0, a: 1, i: -2 },
        Op::RemIK { d: 0, a: 1, i: 3 },
        Op::RemIK { d: 0, a: 1, i: -3 },
    ] {
        let chunk = test_chunk(vec![good, Op::ReturnUnit]);
        assert!(
            chunk.verify_registers().is_ok(),
            "{good:?} should pass verification"
        );
    }
}

/// The dispatch loop reads the iterator's register of `ForIterNext` unchecked (to see whether it
/// holds a channel's iterator), so the verifier must bound it. It did not: the arm and the table
/// of `Op::unchecked_regs_end` had drifted apart, which the debug check in `exec` found.
#[test]
fn verify_registers_bounds_the_iterator_register_of_for_iter_next() {
    let outside = test_chunk(vec![Op::ForIterNext { d: 0, a: 2 }, Op::ReturnUnit]);
    assert!(outside.verify_registers().is_err(), "r2 of 2 registers");
    let inside = test_chunk(vec![Op::ForIterNext { d: 0, a: 1 }, Op::ReturnUnit]);
    assert!(inside.verify_registers().is_ok());
}
