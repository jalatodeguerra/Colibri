//! The owned numeric buffer `Buffer[T]` (real-time design §3): a fixed number of `f32`, `float`,
//! `i32`, `int` or `u8` elements in one block of memory.
//!
//! The object is a reference type like a list: copying the value shares it, `==` is identity and
//! `clone()` copies the elements. Its length is fixed when it is made, and the elements start at
//! zero. Colibri code reads and writes one element at a time ([`BufObj::get`], [`BufObj::set`]) or
//! a whole buffer ([`BufObj::fill`], [`BufObj::copy_from`], [`BufObj::scale`],
//! [`BufObj::add_from`], [`BufObj::scale_from`]).
//!
//! # Layout contract
//!
//! `repr(C)`, read by offset by code that is compiled ahead of time (`value::layout`, real-time
//! design §3.2 and §7.4.6): the pointer to the first element at [`PTR`], the length in elements
//! (a `usize`) at [`LEN`], the [`ElemKind`] (a `u8`) at [`ELEM`], the `frozen` flag (a `bool`
//! byte, 0 or 1) at [`FROZEN`], and the owned block at [`STORAGE`]. Compiled code reads `ptr`,
//! `len`, `elem` and `frozen`, never `storage`; code that writes elements must see `frozen` as 0.
//! A field added later goes after `storage`, so these offsets never move.
//!
//! Element `i` is at `ptr + i * elem.size()`, naturally aligned: the block is allocated with an
//! alignment of 8 (a `Box<[u8]>` would be 1-aligned, and would claim unique ownership of memory
//! that `ptr` also names), so any element type can be read through `ptr` with an ordinary load.
//! While `len` is 0 nothing is read or written through `ptr`, which may then be dangling (an
//! empty buffer) or null (the design's published buffer, §8.4).
//!
//! `ptr` and `len` are the view that every access goes through; `storage` is what the object
//! owns and frees. For a buffer made here they name the same block (`storage == ptr`, and the
//! block holds `len * elem.size()` bytes). `storage` is null only for an object that owns no
//! memory: the handle that a `BufferSlot` hands to the interpreter (design §8.4), which rebinds
//! `ptr` and `len` to memory owned elsewhere. Rebinding `ptr` or `len` is allowed only once
//! `storage` is null (the owned block having been freed or moved out first), so `Drop` can
//! always free `storage` with the size `len * elem.size()`. An empty owned buffer has a dangling
//! `storage` (8-aligned, non-null, never freed).
//!
//! # Aliasing
//!
//! Elements are only ever read and written through the raw pointer, one value or one operation at
//! a time: no reference to a part of the block is made, so the block may also be named by other
//! raw pointers (the planned lent views, and compiled code) without a `&mut` claiming it.
//! `copy_from` has the semantics of `memmove`.

use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::cell::Cell;
use std::mem::{offset_of, size_of};
use std::ptr::{self, NonNull};
use std::rc::Rc;

use crate::heap::OutOfBounds;
use crate::value::Value;

/// The most bytes of elements a buffer may hold (as for the result of `repeat`): a larger one is
/// a panic, not an allocation that fails.
pub const MAX_BYTES: usize = 1 << 30;

/// The alignment of the block, whatever the element type.
const ALIGN: usize = 8;

/// The type of the elements, fixed when the buffer is made. The numbers are part of the layout
/// contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ElemKind {
    /// `f32`, read as an `f32` value.
    F32 = 0,
    /// `float` (an `f64`).
    F64 = 1,
    /// `i32`, read as an `int`.
    I32 = 2,
    /// `int` (an `i64`).
    I64 = 3,
    /// `u8`, read as an `int`.
    U8 = 4,
}

impl ElemKind {
    /// Every kind, in the order of the numbers.
    pub const ALL: [ElemKind; 5] = [
        ElemKind::F32,
        ElemKind::F64,
        ElemKind::I32,
        ElemKind::I64,
        ElemKind::U8,
    ];

    /// The bytes of one element.
    #[inline]
    pub const fn size(self) -> usize {
        match self {
            ElemKind::F32 | ElemKind::I32 => 4,
            ElemKind::F64 | ElemKind::I64 => 8,
            ElemKind::U8 => 1,
        }
    }

    /// The name of the element type in a program (`float` for `F64`).
    pub const fn name(self) -> &'static str {
        match self {
            ElemKind::F32 => "f32",
            ElemKind::F64 => "float",
            ElemKind::I32 => "i32",
            ElemKind::I64 => "int",
            ElemKind::U8 => "u8",
        }
    }

    /// Whether the elements are floating point (the kinds `scale`, `add_from` and `scale_from`
    /// work on).
    #[inline]
    pub const fn is_float(self) -> bool {
        matches!(self, ElemKind::F32 | ElemKind::F64)
    }

    /// The kind with this number, if there is one.
    pub const fn from_u8(n: u8) -> Option<ElemKind> {
        match n {
            0 => Some(ElemKind::F32),
            1 => Some(ElemKind::F64),
            2 => Some(ElemKind::I32),
            3 => Some(ElemKind::I64),
            4 => Some(ElemKind::U8),
            _ => None,
        }
    }
}

/// Why an operation of a buffer did not happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufError {
    /// An element index outside the buffer.
    Bounds(OutOfBounds),
    /// A value that is not of the element type, or an operation the element type does not have
    /// (the checker rules both out, so this is an internal error).
    IllTyped,
    /// `copy_from`, `add_from` and `scale_from` need buffers of one length.
    Length { dst: usize, src: usize },
    /// A buffer of this many elements is over [`MAX_BYTES`] (or its length is negative).
    TooLarge(usize),
    /// The buffer is frozen (it is a `const`, or it came from a `Shared`).
    Frozen,
    /// The buffer was handed to a `BufferSlot` (`publish`): it is empty now and has no memory.
    Published,
}

/// A numeric buffer. See the module documentation for the layout contract.
#[repr(C)]
pub struct BufObj {
    /// The first element: `len` elements of `elem`, 8-aligned. For a buffer made here it is
    /// `storage`.
    ptr: Cell<*mut u8>,
    /// The number of elements. Never changes while `storage` is not null.
    len: Cell<usize>,
    elem: ElemKind,
    /// Set for a `const` and for the copy a `Shared` hands out: every write is refused.
    frozen: Cell<bool>,
    /// The block this object owns and frees in `Drop` (`len * elem.size()` bytes, 8-aligned;
    /// dangling when that is 0), or null when it owns none. Never read by compiled code.
    storage: Cell<*mut u8>,
}

/// Offset of the pointer to the first element.
pub const PTR: usize = offset_of!(BufObj, ptr);
/// Offset of the length, in elements (a `usize`).
pub const LEN: usize = offset_of!(BufObj, len);
/// Offset of the element kind (a `u8`: the number of [`ElemKind`]).
pub const ELEM: usize = offset_of!(BufObj, elem);
/// Offset of the frozen flag (a `bool`: one byte, 0 or 1).
pub const FROZEN: usize = offset_of!(BufObj, frozen);
/// Offset of the owned block (never read by compiled code).
pub const STORAGE: usize = offset_of!(BufObj, storage);
/// The size of the object.
pub const SIZE: usize = size_of::<BufObj>();

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(PTR == 0 && LEN == 8 && ELEM == 16 && FROZEN == 17 && STORAGE == 24);
    assert!(SIZE == 32);
    assert!(size_of::<ElemKind>() == 1);
};

/// A block of `bytes` zeroed bytes (8-aligned) for a buffer that a host builds without a
/// `BufObj` (`bytes` is within [`MAX_BYTES`] and not 0), to be freed with [`free_block`].
pub(crate) fn alloc_block(bytes: usize) -> *mut u8 {
    debug_assert!(bytes != 0 && bytes <= MAX_BYTES);
    let layout = block(bytes);
    // SAFETY: the layout has a non-zero size.
    let p = unsafe { alloc_zeroed(layout) };
    if p.is_null() {
        handle_alloc_error(layout);
    }
    p
}

/// Frees a block made by [`alloc_block`] or by a buffer (`bytes` is its size).
///
/// # Safety
/// `p` came from `alloc_block(bytes)` or from the storage of a buffer of `bytes` bytes, and is
/// freed once.
pub(crate) unsafe fn free_block(p: *mut u8, bytes: usize) {
    if bytes != 0 {
        // SAFETY: the caller's contract: the layout is the one it was allocated with.
        unsafe { dealloc(p, block(bytes)) };
    }
}

/// The layout of the block for `bytes` bytes. Only called for a non-zero size within the limit.
#[inline]
fn block(bytes: usize) -> Layout {
    match Layout::from_size_align(bytes, ALIGN) {
        Ok(layout) => layout,
        Err(_) => unreachable!("a size within MAX_BYTES has a layout"),
    }
}

impl BufObj {
    /// A buffer of `len` zeroed elements.
    pub fn zeroed(elem: ElemKind, len: usize) -> Result<Rc<BufObj>, BufError> {
        len.checked_mul(elem.size())
            .filter(|&b| b <= MAX_BYTES)
            .ok_or(BufError::TooLarge(len))?;
        Ok(BufObj::alloc(elem, len))
    }

    /// A buffer of `len` zeroed elements whose size is within [`MAX_BYTES`] already.
    fn alloc(elem: ElemKind, len: usize) -> Rc<BufObj> {
        let bytes = len * elem.size();
        debug_assert!(bytes <= MAX_BYTES);
        let ptr = if bytes == 0 {
            NonNull::<u64>::dangling().as_ptr().cast::<u8>()
        } else {
            let layout = block(bytes);
            // SAFETY: the layout has a non-zero size.
            let p = unsafe { alloc_zeroed(layout) };
            if p.is_null() {
                handle_alloc_error(layout);
            }
            p
        };
        Rc::new(BufObj {
            ptr: Cell::new(ptr),
            len: Cell::new(len),
            elem,
            frozen: Cell::new(false),
            storage: Cell::new(ptr),
        })
    }

    /// The error of an index outside the buffer: a buffer that was published (no memory, length
    /// 0) says so instead of "out of bounds".
    #[cold]
    fn out_of_bounds(&self, index: i64, len: usize) -> BufError {
        if len == 0 && self.ptr.get().is_null() {
            BufError::Published
        } else {
            BufError::Bounds(OutOfBounds { index, len })
        }
    }

    /// A buffer that owns no memory and names none yet: the handle that `BufferSlot.current()`
    /// gives the interpreter (module documentation). It is frozen (a slot's buffer is read-only
    /// to the audio side) and empty until [`BufObj::rebind`].
    pub fn view(elem: ElemKind) -> Rc<BufObj> {
        Rc::new(BufObj {
            ptr: Cell::new(NonNull::<u64>::dangling().as_ptr().cast::<u8>()),
            len: Cell::new(0),
            elem,
            frozen: Cell::new(true),
            storage: Cell::new(ptr::null_mut()),
        })
    }

    /// Points a view (a buffer with no `storage`) at `len` elements at `ptr`.
    ///
    /// # Safety
    /// `ptr` is 8-aligned and names `len` elements of this buffer's type that stay valid, and are
    /// not written, for as long as this object reads them: until the next `rebind` or its drop.
    /// (For `len` 0 `ptr` is not read.) Panics when the buffer owns memory.
    pub unsafe fn rebind(&self, ptr: *mut u8, len: usize) {
        assert!(
            self.storage.get().is_null(),
            "a buffer that owns memory is not rebound"
        );
        self.ptr.set(ptr);
        self.len.set(len);
    }

    /// Moves the memory out of the buffer for a `BufferSlot` (`publish`): the block and its
    /// length in elements. The buffer is empty afterwards (`ptr` null, `len` 0, no `storage`)
    /// and says "buffer was published" to any later access. A frozen buffer, a view and an
    /// already published one are refused, and nothing changes. The block (dangling when the
    /// length is 0) is for [`crate::sync::Published`] to free.
    pub fn take_block(&self) -> Result<(*mut u8, usize), BufError> {
        if self.frozen.get() {
            return Err(BufError::Frozen);
        }
        let block = self.storage.get();
        if block.is_null() {
            return Err(if self.ptr.get().is_null() {
                BufError::Published
            } else {
                BufError::IllTyped
            });
        }
        let len = self.len.get();
        self.storage.set(ptr::null_mut());
        self.ptr.set(ptr::null_mut());
        self.len.set(0);
        Ok((block, len))
    }

    /// The number of elements.
    #[inline]
    pub fn len(&self) -> usize {
        self.len.get()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len.get() == 0
    }

    /// The type of the elements.
    #[inline]
    pub fn elem(&self) -> ElemKind {
        self.elem
    }

    /// The bytes the elements take.
    #[inline]
    pub fn byte_len(&self) -> usize {
        self.len.get() * self.elem.size()
    }

    /// Element `i` as a value: `f32` as `F32`, `float` as `Float`, and the integer types as
    /// `Int`.
    #[inline]
    pub fn get(&self, i: i64) -> Result<Value, BufError> {
        let len = self.len.get();
        let Some(i) = usize::try_from(i).ok().filter(|&i| i < len) else {
            return Err(self.out_of_bounds(i, len));
        };
        let p = self.ptr.get();
        // SAFETY: `i < len`, so element `i` lies in the block, which holds `len` elements of
        // `elem` at an 8-aligned start, so the read is in bounds and aligned. Every bit pattern
        // is a value of these types, and the block was zeroed when it was made.
        Ok(unsafe {
            match self.elem {
                ElemKind::F32 => Value::F32(p.cast::<f32>().add(i).read()),
                ElemKind::F64 => Value::Float(p.cast::<f64>().add(i).read()),
                ElemKind::I32 => Value::Int(i64::from(p.cast::<i32>().add(i).read())),
                ElemKind::I64 => Value::Int(p.cast::<i64>().add(i).read()),
                ElemKind::U8 => Value::Int(i64::from(p.add(i).read())),
            }
        })
    }

    /// Stores `v` (a value of the element type) as element `i`. An integer is narrowed to the
    /// width of the element; the checker has already range-checked it by the type of the value.
    #[inline]
    pub fn set(&self, i: i64, v: &Value) -> Result<(), BufError> {
        let len = self.len.get();
        if self.frozen.get() {
            return Err(BufError::Frozen);
        }
        let Some(i) = usize::try_from(i).ok().filter(|&i| i < len) else {
            return Err(self.out_of_bounds(i, len));
        };
        let p = self.ptr.get();
        // SAFETY: `i < len`, as in `get`: the element is in the block and aligned, and a write of
        // a plain number into it is always valid.
        unsafe {
            match (self.elem, v) {
                (ElemKind::F32, Value::F32(x)) => p.cast::<f32>().add(i).write(*x),
                (ElemKind::F64, Value::Float(x)) => p.cast::<f64>().add(i).write(*x),
                (ElemKind::I32, Value::Int(x)) => p.cast::<i32>().add(i).write(*x as i32),
                (ElemKind::I64, Value::Int(x)) => p.cast::<i64>().add(i).write(*x),
                (ElemKind::U8, Value::Int(x)) => p.add(i).write(*x as u8),
                _ => return Err(BufError::IllTyped),
            }
        }
        Ok(())
    }

    /// Every element becomes `v`, a value of the element type.
    pub fn fill(&self, v: &Value) -> Result<(), BufError> {
        self.writable()?;
        let len = self.len.get();
        let p = self.ptr.get();
        // SAFETY: in every arm the loop visits the `len` elements of the block, each in bounds and
        // aligned as in `get`.
        unsafe {
            match (self.elem, v) {
                (ElemKind::F32, Value::F32(x)) => {
                    let q = p.cast::<f32>();
                    (0..len).for_each(|i| q.add(i).write(*x));
                }
                (ElemKind::F64, Value::Float(x)) => {
                    let q = p.cast::<f64>();
                    (0..len).for_each(|i| q.add(i).write(*x));
                }
                (ElemKind::I32, Value::Int(x)) => {
                    let q = p.cast::<i32>();
                    (0..len).for_each(|i| q.add(i).write(*x as i32));
                }
                (ElemKind::I64, Value::Int(x)) => {
                    let q = p.cast::<i64>();
                    (0..len).for_each(|i| q.add(i).write(*x));
                }
                (ElemKind::U8, Value::Int(x)) => {
                    if len != 0 {
                        ptr::write_bytes(p, *x as u8, len);
                    }
                }
                _ => return Err(BufError::IllTyped),
            }
        }
        Ok(())
    }

    /// `self[i] = src[i]` for every `i`; the buffers must have one length and one element type.
    /// The two may be the same buffer (then nothing changes), and the copy is a `memmove`.
    pub fn copy_from(&self, src: &BufObj) -> Result<(), BufError> {
        self.writable()?;
        self.same_shape(src)?;
        let bytes = self.byte_len();
        if bytes == 0 {
            // Nothing to copy, and `ptr` may be null (an emptied buffer): no pointer is used.
            return Ok(());
        }
        // SAFETY: both blocks hold `bytes` bytes (same length and kind) and their pointers are
        // not null (`len` is not 0), and `ptr::copy` allows the ranges to overlap.
        unsafe { ptr::copy(src.ptr.get(), self.ptr.get(), bytes) };
        Ok(())
    }

    /// `self[i] *= k` for every `i`, computed as a `float` and rounded back for an `f32` buffer.
    /// Only the floating-point kinds have it.
    pub fn scale(&self, k: f64) -> Result<(), BufError> {
        self.writable()?;
        let len = self.len.get();
        let p = self.ptr.get();
        // SAFETY: in both arms the block holds `len` elements, in bounds and aligned.
        unsafe {
            match self.elem {
                ElemKind::F32 => {
                    let q = p.cast::<f32>();
                    for i in 0..len {
                        let e = q.add(i);
                        e.write((f64::from(e.read()) * k) as f32);
                    }
                }
                ElemKind::F64 => {
                    let q = p.cast::<f64>();
                    for i in 0..len {
                        let e = q.add(i);
                        e.write(e.read() * k);
                    }
                }
                _ => return Err(BufError::IllTyped),
            }
        }
        Ok(())
    }

    /// `self[i] += src[i] * k` for every `i`, computed as a `float` and rounded back for an
    /// `f32` buffer; same length and kind, floating point only. `src` may be `self`.
    pub fn add_from(&self, src: &BufObj, k: f64) -> Result<(), BufError> {
        self.writable()?;
        self.same_shape(src)?;
        let len = self.len.get();
        let (d, s) = (self.ptr.get(), src.ptr.get());
        // SAFETY: in both arms both blocks hold `len` elements, each in bounds and aligned. The
        // source element is read before the destination one is written, one at a time, so a
        // `src` that is `self` (or overlaps it) is read the way the loop sees it.
        unsafe {
            match self.elem {
                ElemKind::F32 => {
                    let (d, s) = (d.cast::<f32>(), s.cast::<f32>());
                    for i in 0..len {
                        let add = f64::from(s.add(i).read()) * k;
                        let e = d.add(i);
                        e.write((f64::from(e.read()) + add) as f32);
                    }
                }
                ElemKind::F64 => {
                    let (d, s) = (d.cast::<f64>(), s.cast::<f64>());
                    for i in 0..len {
                        let add = s.add(i).read() * k;
                        let e = d.add(i);
                        e.write(e.read() + add);
                    }
                }
                _ => return Err(BufError::IllTyped),
            }
        }
        Ok(())
    }

    /// `self[i] = src[i] * k` for every `i`, computed as a `float` and rounded back for an `f32`
    /// buffer; same length and kind, floating point only. `src` may be `self` (that is `scale`).
    pub fn scale_from(&self, src: &BufObj, k: f64) -> Result<(), BufError> {
        self.writable()?;
        self.same_shape(src)?;
        let len = self.len.get();
        let (d, s) = (self.ptr.get(), src.ptr.get());
        // SAFETY: in both arms both blocks hold `len` elements, each in bounds and aligned. Each
        // source element is read before the destination element of the same index is written,
        // so a `src` that is `self` gives `scale`.
        unsafe {
            match self.elem {
                ElemKind::F32 => {
                    let (d, s) = (d.cast::<f32>(), s.cast::<f32>());
                    for i in 0..len {
                        d.add(i).write((f64::from(s.add(i).read()) * k) as f32);
                    }
                }
                ElemKind::F64 => {
                    let (d, s) = (d.cast::<f64>(), s.cast::<f64>());
                    for i in 0..len {
                        d.add(i).write(s.add(i).read() * k);
                    }
                }
                _ => return Err(BufError::IllTyped),
            }
        }
        Ok(())
    }

    /// Refuses every later write: the buffer is a `const`, or came from a `Shared`.
    pub fn freeze(&self) {
        self.frozen.set(true);
    }

    #[inline]
    pub fn is_frozen(&self) -> bool {
        self.frozen.get()
    }

    #[inline]
    fn writable(&self) -> Result<(), BufError> {
        if self.frozen.get() {
            Err(BufError::Frozen)
        } else {
            Ok(())
        }
    }

    /// A new buffer with the same elements (not frozen).
    pub fn duplicate(&self) -> Rc<BufObj> {
        let copy = BufObj::alloc(self.elem, self.len.get());
        let bytes = self.byte_len();
        if bytes != 0 {
            // SAFETY: both blocks hold `bytes` bytes, are not null (`len` is not 0) and are
            // different blocks.
            unsafe { ptr::copy_nonoverlapping(self.ptr.get(), copy.ptr.get(), bytes) };
        }
        copy
    }

    /// The elements as bytes in the machine's byte order, copied out (what a thread copy and the
    /// tests read).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.byte_len()];
        if !out.is_empty() {
            // SAFETY: the block holds `byte_len` bytes and is not null (`len` is not 0), and
            // `out` is a different block of as many.
            unsafe { ptr::copy_nonoverlapping(self.ptr.get(), out.as_mut_ptr(), out.len()) };
        }
        out
    }

    /// A buffer of `bytes.len() / elem.size()` elements read from `bytes` (the inverse of
    /// [`BufObj::to_bytes`]); `None` when the length is not a whole number of elements.
    pub fn from_bytes(elem: ElemKind, bytes: &[u8]) -> Option<Rc<BufObj>> {
        if !bytes.len().is_multiple_of(elem.size()) {
            return None;
        }
        let buf = BufObj::zeroed(elem, bytes.len() / elem.size()).ok()?;
        // SAFETY: the new block holds `bytes.len()` bytes, and `bytes` is a different block
        // (both pointers are non-null and aligned even when the count is 0: the new buffer's
        // is dangling, not null).
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), buf.ptr.get(), bytes.len()) };
        Some(buf)
    }

    /// The two buffers have one element type and one length.
    fn same_shape(&self, src: &BufObj) -> Result<(), BufError> {
        if self.elem != src.elem {
            return Err(BufError::IllTyped);
        }
        if self.len.get() != src.len.get() {
            return Err(BufError::Length {
                dst: self.len.get(),
                src: src.len.get(),
            });
        }
        Ok(())
    }

    /// `Buffer[f32](len 256)`, as `show` prints it.
    pub fn describe(&self) -> String {
        self.describe_as("Buffer")
    }

    /// The same under another name: a `Slice` and a `SliceMut` are this object, and the checker
    /// knows which one a value is used as.
    pub fn describe_as(&self, name: &str) -> String {
        format!("{name}[{}](len {})", self.elem.name(), self.len.get())
    }
}

impl Drop for BufObj {
    fn drop(&mut self) {
        let storage = self.storage.get();
        let bytes = self.byte_len();
        if !storage.is_null() && bytes != 0 {
            debug_assert!(ptr::eq(storage, self.ptr.get()));
            // SAFETY: a non-null `storage` of a non-empty buffer came from `alloc_zeroed` in
            // `alloc` with this layout: the size is `len * elem.size()` (`len` does not change
            // while `storage` is not null, module documentation) and the alignment 8. It is
            // freed only here.
            unsafe { dealloc(storage, block(bytes)) };
        }
    }
}

impl std::fmt::Debug for BufObj {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}

#[cfg(test)]
mod tests;
