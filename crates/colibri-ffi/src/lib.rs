//! C FFI for Colibri: describing C types, calling C functions through libffi and loading shared
//! libraries. This crate knows nothing about Colibri values or the checker; the runtime
//! converts between them and the [`CType`]/[`Val`] pair here (ARCHITECTURE "C FFI as built").
//!
//! Structs are passed by value in both directions: their field types, offsets, size and
//! alignment come from the caller (the checker computes them once, for the platform's C ABI),
//! and [`Function::new`] checks them against the layout libffi computes for itself, so a
//! disagreement is an error at load time and never a corrupted call.

mod library;

use std::ffi::{CStr, CString, c_void};
use std::rc::Rc;

use libffi::middle::{Arg, Cif, CodePtr, Ret, Type, ffi_abi_FFI_DEFAULT_ABI};

pub use library::{Libraries, Library};

/// A type that may cross the C boundary.
#[derive(Clone, Debug, PartialEq)]
pub enum CType {
    Void,
    Bool,
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    F32,
    F64,
    /// `void *`: an address.
    Ptr,
    /// `const char *`: a NUL-terminated string. Passed as a temporary copy; a returned one is
    /// copied out.
    CStr,
    /// A struct by value.
    Struct(Rc<CStruct>),
}

/// A C struct: field types with the offsets, size and alignment of the platform ABI.
#[derive(Clone, Debug, PartialEq)]
pub struct CStruct {
    pub name: String,
    pub fields: Vec<CType>,
    pub offsets: Vec<usize>,
    pub size: usize,
    pub align: usize,
}

impl CType {
    pub fn size(&self) -> usize {
        match self {
            CType::Void => 0,
            CType::Bool | CType::I8 | CType::U8 => 1,
            CType::I16 | CType::U16 => 2,
            CType::I32 | CType::U32 | CType::F32 => 4,
            CType::I64 | CType::U64 | CType::F64 => 8,
            CType::Ptr | CType::CStr => std::mem::size_of::<usize>(),
            CType::Struct(s) => s.size,
        }
    }

    pub fn align(&self) -> usize {
        match self {
            CType::Void => 1,
            CType::Bool => std::mem::align_of::<bool>(),
            CType::I8 => std::mem::align_of::<i8>(),
            CType::U8 => std::mem::align_of::<u8>(),
            CType::I16 => std::mem::align_of::<i16>(),
            CType::U16 => std::mem::align_of::<u16>(),
            CType::I32 => std::mem::align_of::<i32>(),
            CType::U32 => std::mem::align_of::<u32>(),
            CType::I64 => std::mem::align_of::<i64>(),
            CType::U64 => std::mem::align_of::<u64>(),
            CType::F32 => std::mem::align_of::<f32>(),
            CType::F64 => std::mem::align_of::<f64>(),
            CType::Ptr | CType::CStr => std::mem::align_of::<*const ()>(),
            CType::Struct(s) => s.align,
        }
    }

    fn is_int(&self) -> bool {
        matches!(
            self,
            CType::I8
                | CType::I16
                | CType::I32
                | CType::I64
                | CType::U8
                | CType::U16
                | CType::U32
                | CType::U64
        )
    }

    fn ffi(&self) -> Result<Type, String> {
        Ok(match self {
            CType::Void => Type::void(),
            CType::Bool | CType::U8 => Type::u8(),
            CType::I8 => Type::i8(),
            CType::I16 => Type::i16(),
            CType::U16 => Type::u16(),
            CType::I32 => Type::i32(),
            CType::U32 => Type::u32(),
            CType::I64 => Type::i64(),
            CType::U64 => Type::u64(),
            CType::F32 => Type::f32(),
            CType::F64 => Type::f64(),
            CType::Ptr | CType::CStr => Type::pointer(),
            CType::Struct(s) => {
                if s.fields.is_empty() || s.size == 0 {
                    return Err(format!(
                        "the struct `{}` has no fields, so it cannot be passed by value",
                        s.name
                    ));
                }
                if s.fields.contains(&CType::Void) {
                    return Err(format!(
                        "the struct `{}` has a `void` field, which cannot be passed by value",
                        s.name
                    ));
                }
                if s.fields.contains(&CType::CStr) {
                    return Err(format!(
                        "the struct `{}` has a `cstr` field; a C string inside a struct would outlive the copy made for the call, so declare the field as `ptr[u8]`",
                        s.name
                    ));
                }
                let fields = s
                    .fields
                    .iter()
                    .map(CType::ffi)
                    .collect::<Result<Vec<_>, _>>()?;
                let mut t = Type::structure(fields);
                let offsets = t
                    .struct_offsets(ffi_abi_FFI_DEFAULT_ABI)
                    .map_err(|e| format!("libffi cannot lay out `{}`: {e:?}", s.name))?;
                // SAFETY: `struct_offsets` filled in the size and alignment of this type.
                let (size, align) = unsafe {
                    let raw = &*t.as_raw_ptr();
                    (raw.size, usize::from(raw.alignment))
                };
                if offsets != s.offsets || size != s.size || align != s.align {
                    return Err(format!(
                        "the layout of `{}` computed by Colibri (size {}, align {}, offsets {:?}) differs from the platform's (size {size}, align {align}, offsets {offsets:?})",
                        s.name, s.size, s.align, s.offsets
                    ));
                }
                t
            }
        })
    }
}

/// A value on its way into or out of C.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Void,
    Bool(bool),
    /// Any integer type except `u64`.
    Int(i64),
    UInt(u64),
    F32(f32),
    F64(f64),
    /// An address (`ptr[T]`).
    Ptr(usize),
    /// A C string: `None` is NULL.
    Str(Option<String>),
    /// A struct by value: one value per field.
    Struct(Vec<Val>),
}

#[repr(align(16))]
#[derive(Clone, Copy)]
struct Align16(#[allow(dead_code)] [u8; 16]);

/// Zeroed, 16-byte aligned storage: every C type is at most that aligned here.
struct Buf {
    words: Vec<Align16>,
    len: usize,
}

impl Buf {
    fn new(len: usize) -> Buf {
        Buf {
            words: vec![Align16([0; 16]); len.div_ceil(16).max(1)],
            len,
        }
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `words` owns at least `len` bytes.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.len) }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `bytes`, and `&mut self` is unique.
        unsafe { std::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast::<u8>(), self.len) }
    }
}

fn put(out: &mut [u8], bytes: &[u8]) {
    out[..bytes.len()].copy_from_slice(bytes);
}

fn mismatch(ty: &CType, v: &Val) -> String {
    format!("internal error: the value {v:?} does not fit the C type {ty:?}")
}

fn as_i64(v: &Val) -> Option<i64> {
    match v {
        Val::Int(i) => Some(*i),
        Val::UInt(u) => Some(*u as i64),
        _ => None,
    }
}

/// Writes `v` as a `ty` into `out` (which is `ty.size()` bytes). A string's copy is kept alive
/// in `keep` until the call returns.
fn encode(ty: &CType, v: &Val, out: &mut [u8], keep: &mut Vec<CString>) -> Result<(), String> {
    match (ty, v) {
        (CType::Void, Val::Void) => {}
        (CType::Bool, Val::Bool(b)) => out[0] = u8::from(*b),
        (CType::F32, Val::F32(f)) => put(out, &f.to_ne_bytes()),
        (CType::F64, Val::F64(f)) => put(out, &f.to_ne_bytes()),
        (CType::Ptr, Val::Ptr(p)) => put(out, &p.to_ne_bytes()),
        (CType::CStr, Val::Str(None)) => put(out, &0usize.to_ne_bytes()),
        (CType::CStr, Val::Str(Some(s))) => {
            let c = CString::new(s.as_str()).map_err(|_| {
                "a string with a NUL character cannot be passed as a `cstr`".to_string()
            })?;
            put(out, &(c.as_ptr() as usize).to_ne_bytes());
            keep.push(c);
        }
        (t, v) if t.is_int() => {
            let Some(i) = as_i64(v) else {
                return Err(mismatch(ty, v));
            };
            match t {
                CType::I8 | CType::U8 => put(out, &(i as u8).to_ne_bytes()),
                CType::I16 | CType::U16 => put(out, &(i as u16).to_ne_bytes()),
                CType::I32 | CType::U32 => put(out, &(i as u32).to_ne_bytes()),
                _ => put(out, &(i as u64).to_ne_bytes()),
            }
        }
        (CType::Struct(s), Val::Struct(vals)) if vals.len() == s.fields.len() => {
            for ((fty, off), fv) in s.fields.iter().zip(&s.offsets).zip(vals) {
                encode(fty, fv, &mut out[*off..*off + fty.size()], keep)?;
            }
        }
        _ => return Err(mismatch(ty, v)),
    }
    Ok(())
}

/// Reads a `ty` from `bytes`, which holds it in memory layout (a struct field, or a value
/// read through a pointer). Strings are copied out.
fn decode(ty: &CType, bytes: &[u8]) -> Result<Val, String> {
    Ok(match ty {
        CType::Void => Val::Void,
        CType::Bool => Val::Bool(bytes[0] != 0),
        CType::I8 => Val::Int(i64::from(i8::from_ne_bytes([bytes[0]]))),
        CType::U8 => Val::Int(i64::from(bytes[0])),
        CType::I16 => Val::Int(i64::from(i16::from_ne_bytes(
            bytes[..2].try_into().unwrap(),
        ))),
        CType::U16 => Val::Int(i64::from(u16::from_ne_bytes(
            bytes[..2].try_into().unwrap(),
        ))),
        CType::I32 => Val::Int(i64::from(i32::from_ne_bytes(
            bytes[..4].try_into().unwrap(),
        ))),
        CType::U32 => Val::Int(i64::from(u32::from_ne_bytes(
            bytes[..4].try_into().unwrap(),
        ))),
        CType::I64 => Val::Int(i64::from_ne_bytes(bytes[..8].try_into().unwrap())),
        CType::U64 => Val::UInt(u64::from_ne_bytes(bytes[..8].try_into().unwrap())),
        CType::F32 => Val::F32(f32::from_ne_bytes(bytes[..4].try_into().unwrap())),
        CType::F64 => Val::F64(f64::from_ne_bytes(bytes[..8].try_into().unwrap())),
        CType::Ptr => Val::Ptr(usize::from_ne_bytes(
            bytes[..size_of::<usize>()].try_into().unwrap(),
        )),
        CType::CStr => {
            let addr = usize::from_ne_bytes(bytes[..size_of::<usize>()].try_into().unwrap());
            if addr == 0 {
                Val::Str(None)
            } else {
                // SAFETY: the declaration promised a NUL-terminated string. A wrong promise
                // is the declaration's fault, as with any C binding.
                let c = unsafe { CStr::from_ptr(addr as *const std::ffi::c_char) };
                match c.to_str() {
                    Ok(s) => Val::Str(Some(s.to_string())),
                    Err(_) => return Err("the C string is not valid UTF-8".to_string()),
                }
            }
        }
        CType::Struct(s) => {
            let mut vals = Vec::with_capacity(s.fields.len());
            for (fty, off) in s.fields.iter().zip(&s.offsets) {
                vals.push(decode(fty, &bytes[*off..*off + fty.size()])?);
            }
            Val::Struct(vals)
        }
    })
}

/// The result of a call: libffi widens small integers to `ffi_arg` / `ffi_sarg`.
fn decode_return(ty: &CType, buf: &Buf) -> Result<Val, String> {
    use libffi::raw::{ffi_arg, ffi_sarg};

    let bytes = buf.bytes();
    let arg_size = size_of::<ffi_arg>();
    Ok(match ty {
        CType::Bool => {
            let w = ffi_arg::from_ne_bytes(bytes[..arg_size].try_into().unwrap());
            Val::Bool((w as u8) != 0)
        }
        CType::I8 => {
            let w = ffi_sarg::from_ne_bytes(bytes[..arg_size].try_into().unwrap());
            Val::Int(i64::from(w as i8))
        }
        CType::U8 => {
            let w = ffi_arg::from_ne_bytes(bytes[..arg_size].try_into().unwrap());
            Val::Int(i64::from(w as u8))
        }
        CType::I16 => {
            let w = ffi_sarg::from_ne_bytes(bytes[..arg_size].try_into().unwrap());
            Val::Int(i64::from(w as i16))
        }
        CType::U16 => {
            let w = ffi_arg::from_ne_bytes(bytes[..arg_size].try_into().unwrap());
            Val::Int(i64::from(w as u16))
        }
        CType::I32 => {
            let w = ffi_sarg::from_ne_bytes(bytes[..arg_size].try_into().unwrap());
            Val::Int(i64::from(w as i32))
        }
        CType::U32 => {
            let w = ffi_arg::from_ne_bytes(bytes[..arg_size].try_into().unwrap());
            Val::Int(i64::from(w as u32))
        }
        other => decode(other, bytes)?,
    })
}

/// A resolved C function with its call interface prepared.
pub struct Function {
    name: String,
    address: *const c_void,
    cif: Cif,
    params: Vec<CType>,
    ret: CType,
    // Keeps the library mapped for as long as `address` may be called.
    _library: Rc<Library>,
}

impl Function {
    /// Looks `symbol` up in `library` and prepares calls with this signature.
    pub fn new(
        library: &Rc<Library>,
        symbol: &str,
        params: Vec<CType>,
        ret: CType,
    ) -> Result<Function, String> {
        if params.contains(&CType::Void) {
            return Err(format!("`{symbol}` cannot have a `void` parameter"));
        }
        let address = library.symbol(symbol)?;
        let args = params
            .iter()
            .map(CType::ffi)
            .collect::<Result<Vec<_>, _>>()?;
        let cif = Cif::try_new(args, ret.ffi()?)
            .map_err(|e| format!("cannot prepare a call of `{symbol}`: {e:?}"))?;
        Ok(Function {
            name: symbol.to_string(),
            address,
            cif,
            params,
            ret,
            _library: Rc::clone(library),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Calls the function. Strings in `args` are copied into temporary C strings for the
    /// duration of the call.
    ///
    /// # Safety
    /// The signature this `Function` was made with must be the real one of the C function: the
    /// number and types of its parameters and its return type. Nothing can check that, and a
    /// wrong declaration is a call through a mismatched type, which is undefined behaviour.
    /// Pointer arguments (`Val::Ptr`) must be valid for whatever the function does with them,
    /// and the function itself must be safe to call with these arguments (it may run any
    /// native code).
    pub unsafe fn call(&self, args: &[Val]) -> Result<Val, String> {
        if args.len() != self.params.len() {
            return Err(format!(
                "internal error: `{}` takes {} arguments, got {}",
                self.name,
                self.params.len(),
                args.len()
            ));
        }
        let mut keep: Vec<CString> = Vec::new();
        let mut bufs: Vec<Buf> = Vec::with_capacity(args.len());
        for (ty, v) in self.params.iter().zip(args) {
            let mut buf = Buf::new(ty.size());
            encode(ty, v, buf.bytes_mut(), &mut keep)?;
            bufs.push(buf);
        }
        let ffi_args: Vec<Arg> = bufs.iter_mut().map(|b| Arg::new(&*b.words)).collect();
        // Room for a machine word at least, and for a whole struct.
        let mut out = Buf::new(self.ret.size().max(16) + 16);
        // SAFETY: the cif was built from `params` and `ret`, the argument buffers hold values
        // of exactly those types, and the result buffer is large enough for the return type.
        // That the declared signature is the function's real one is the declaration's promise.
        unsafe {
            if self.ret == CType::Void {
                self.cif
                    .call_return_into(CodePtr(self.address.cast_mut()), &ffi_args, Ret::void());
            } else {
                let ret = Ret::new(&mut *out.words);
                self.cif
                    .call_return_into(CodePtr(self.address.cast_mut()), &ffi_args, ret);
            }
        }
        // A returned string may point into an argument's temporary copy (a function that
        // hands its argument back), so it is copied out before the copies are freed.
        let result = decode_return(&self.ret, &out);
        drop(ffi_args);
        drop(keep);
        result
    }
}

fn validate_layout(ty: &CType) -> Result<(), String> {
    if let CType::Struct(s) = ty {
        if s.offsets.len() != s.fields.len() {
            return Err(format!(
                "invalid layout for struct `{}`: {} fields but {} offsets",
                s.name,
                s.fields.len(),
                s.offsets.len()
            ));
        }
        for (fty, &off) in s.fields.iter().zip(&s.offsets) {
            let end = off.checked_add(fty.size()).ok_or_else(|| {
                format!(
                    "invalid layout for struct `{}`: field offset {off} + size {} overflows",
                    s.name,
                    fty.size()
                )
            })?;
            if end > s.size {
                return Err(format!(
                    "invalid layout for struct `{}`: field at {off}..{end} exceeds struct size {}",
                    s.name, s.size
                ));
            }
            validate_layout(fty)?;
        }
    }
    Ok(())
}

/// Reads a value of type `ty` from memory.
///
/// # Safety
/// `addr` must point to `ty.size()` readable bytes, of which the bytes of every field must be
/// initialised (the padding between the fields of a struct need not be), and nothing may write
/// them during the call.
pub unsafe fn read_memory(ty: &CType, addr: usize) -> Result<Val, String> {
    if addr == 0 {
        return Err("cannot read through a null pointer".to_string());
    }
    validate_layout(ty)?;
    let size = ty.size();
    if size == 0 {
        return decode(ty, &[]);
    }
    // A copy, made field by field: C need not have initialised the padding of a struct, so the
    // memory at `addr` is not a `&[u8]` (whose bytes must all be initialised), and the padding is
    // never read. The copy's padding is zeroes.
    let mut small = [0u8; 64];
    let mut big = Vec::new();
    let out = if size <= small.len() {
        &mut small[..size]
    } else {
        big.resize(size, 0u8);
        &mut big[..]
    };
    // SAFETY: `addr` is non-null and the caller promises `size` readable bytes whose fields are
    // initialised; `validate_layout` put every field inside them; `out` is `size` bytes of ours.
    unsafe { copy_fields(ty, addr as *const u8, out) };
    decode(ty, out)
}

/// Copies the bytes of each field of `ty` (a scalar is one field) from `src` to the same place in
/// `out`, which is `ty.size()` bytes long; the padding of a struct is not read.
///
/// # Safety
/// `src` must be valid for reads of `ty.size()` bytes, the bytes of every field must be
/// initialised, and `ty` must have passed `validate_layout`.
unsafe fn copy_fields(ty: &CType, src: *const u8, out: &mut [u8]) {
    if let CType::Struct(s) = ty {
        for (fty, &off) in s.fields.iter().zip(&s.offsets) {
            // SAFETY: `validate_layout` put the field at `off..off + size` inside the struct, so
            // `src + off` is inside the bytes the caller promised, and so is the field's size
            // after it; `out` has the same layout (a field outside it would panic here).
            unsafe { copy_fields(fty, src.add(off), &mut out[off..off + fty.size()]) };
        }
        return;
    }
    let n = ty.size();
    let out = &mut out[..n];
    // SAFETY: `src` is readable for `n` initialised bytes (the caller), and `out` is `n` bytes of
    // a buffer of ours, so the two do not overlap.
    unsafe { std::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), n) };
}

/// Writes a value of type `ty` to memory. A `cstr` value cannot be stored: it would point at a
/// temporary copy.
///
/// # Safety
/// `addr` must point to `ty.size()` writable bytes.
pub unsafe fn write_memory(ty: &CType, v: &Val, addr: usize) -> Result<(), String> {
    if addr == 0 {
        return Err("cannot write through a null pointer".to_string());
    }
    validate_layout(ty)?;
    if contains_cstr(ty) {
        return Err("a `cstr` cannot be written through a pointer".to_string());
    }
    let size = ty.size();
    let mut keep = Vec::new();
    if size == 0 {
        return encode(ty, v, &mut [], &mut keep);
    }
    // `encode` writes bytes with `copy_from_slice`, so the buffer needs no alignment, and a value
    // up to the size of a few scalars is encoded on the stack: a `ptr.write` of a number
    // allocates nothing.
    let mut small = [0u8; 64];
    let mut big;
    let bytes: &mut [u8] = if size <= small.len() {
        &mut small[..size]
    } else {
        big = Buf::new(size);
        big.bytes_mut()
    };
    encode(ty, v, bytes, &mut keep)?;
    // SAFETY: `addr` is non-null and the caller promises `size` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, size);
    }
    Ok(())
}

fn contains_cstr(ty: &CType) -> bool {
    match ty {
        CType::CStr => true,
        CType::Struct(s) => s.fields.iter().any(contains_cstr),
        _ => false,
    }
}

/// Reads the NUL-terminated string at `addr`.
///
/// # Safety
/// `addr` must point to a NUL-terminated string.
pub unsafe fn read_cstring(addr: usize) -> Result<String, String> {
    if addr == 0 {
        return Err("cannot read through a null pointer".to_string());
    }
    // SAFETY: `addr` is non-null and the caller promises a terminated string.
    let c = unsafe { CStr::from_ptr(addr as *const std::ffi::c_char) };
    c.to_str()
        .map(str::to_string)
        .map_err(|_| "the C string is not valid UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_struct() -> CType {
        CType::Struct(Rc::new(CStruct {
            name: "Empty".to_string(),
            fields: vec![],
            offsets: vec![],
            size: 0,
            align: 1,
        }))
    }

    #[test]
    fn null_pointer_rejected_by_memory_helpers() {
        // SAFETY: every call is refused for its null address, before any read or write.
        unsafe {
            assert!(
                read_memory(&CType::I32, 0)
                    .unwrap_err()
                    .contains("null pointer")
            );
            assert!(
                read_memory(&CType::Void, 0)
                    .unwrap_err()
                    .contains("null pointer")
            );
            assert!(
                read_memory(&empty_struct(), 0)
                    .unwrap_err()
                    .contains("null pointer")
            );
            assert!(
                write_memory(&CType::I32, &Val::Int(1), 0)
                    .unwrap_err()
                    .contains("null pointer")
            );
            assert!(
                write_memory(&CType::Void, &Val::Void, 0)
                    .unwrap_err()
                    .contains("null pointer")
            );
            assert!(
                write_memory(&empty_struct(), &Val::Struct(vec![]), 0)
                    .unwrap_err()
                    .contains("null pointer")
            );
            assert!(read_cstring(0).unwrap_err().contains("null pointer"));
        }
    }

    #[test]
    fn zero_size_memory_read_and_write_do_not_dereference() {
        let non_null = 1usize;
        // SAFETY: a zero-size type is never dereferenced, so the made-up non-null address is not used.
        unsafe {
            assert_eq!(read_memory(&CType::Void, non_null), Ok(Val::Void));
            assert_eq!(
                read_memory(&empty_struct(), non_null),
                Ok(Val::Struct(vec![]))
            );
            assert_eq!(write_memory(&CType::Void, &Val::Void, non_null), Ok(()));
            assert_eq!(
                write_memory(&empty_struct(), &Val::Struct(vec![]), non_null),
                Ok(())
            );
        }
    }

    #[test]
    fn invalid_cstruct_layouts_are_rejected_in_memory_helpers() {
        let mut buf = [0u8; 16];
        let addr = buf.as_mut_ptr() as usize;

        let mismatched_len = CType::Struct(Rc::new(CStruct {
            name: "Mismatch".to_string(),
            fields: vec![CType::I32, CType::I32],
            offsets: vec![0],
            size: 8,
            align: 4,
        }));
        // SAFETY: `addr` is 16 live, writable bytes; every layout here is refused by `validate_layout`
        // before the address is used.
        unsafe {
            assert!(read_memory(&mismatched_len, addr).is_err());
            assert!(
                write_memory(
                    &mismatched_len,
                    &Val::Struct(vec![Val::Int(1), Val::Int(2)]),
                    addr,
                )
                .is_err()
            );
        }

        let out_of_bounds = CType::Struct(Rc::new(CStruct {
            name: "OutOfBounds".to_string(),
            fields: vec![CType::I32],
            offsets: vec![2],
            size: 4,
            align: 4,
        }));
        // SAFETY: as above: refused by `validate_layout` before the address is used.
        unsafe {
            assert!(read_memory(&out_of_bounds, addr).is_err());
            assert!(write_memory(&out_of_bounds, &Val::Struct(vec![Val::Int(1)]), addr).is_err());
        }

        let overflow = CType::Struct(Rc::new(CStruct {
            name: "Overflow".to_string(),
            fields: vec![CType::I32],
            offsets: vec![usize::MAX],
            size: 8,
            align: 4,
        }));
        // SAFETY: as above.
        unsafe {
            assert!(read_memory(&overflow, addr).is_err());
            assert!(write_memory(&overflow, &Val::Struct(vec![Val::Int(1)]), addr).is_err());
        }

        let nested_bad = CType::Struct(Rc::new(CStruct {
            name: "Outer".to_string(),
            fields: vec![out_of_bounds],
            offsets: vec![0],
            size: 4,
            align: 4,
        }));
        // SAFETY: as above, for a nested struct whose inner layout is the bad one.
        unsafe {
            assert!(read_memory(&nested_bad, addr).is_err());
            assert!(
                write_memory(
                    &nested_bad,
                    &Val::Struct(vec![Val::Struct(vec![Val::Int(1)])]),
                    addr,
                )
                .is_err()
            );
        }
    }

    /// A struct of `n` `i64` fields.
    fn wide(n: usize) -> CType {
        CType::Struct(Rc::new(CStruct {
            name: "Wide".to_string(),
            fields: vec![CType::I64; n],
            offsets: (0..n).map(|i| 8 * i).collect(),
            size: 8 * n,
            align: 8,
        }))
    }

    #[test]
    fn a_write_of_any_size_writes_the_whole_value_and_zeroes_the_padding() {
        // Up to 64 bytes are encoded in a stack buffer, more in a heap one: 8, 64 and 80 bytes.
        for n in [1, 8, 10] {
            let mut dst = vec![u64::MAX; n];
            let addr = dst.as_mut_ptr() as usize;
            let value = Val::Struct((0..n).map(|i| Val::Int(3 * i as i64 + 1)).collect());
            // SAFETY: `dst` owns `8 * n` bytes, 8-aligned, the size and alignment of `wide(n)`.
            unsafe {
                write_memory(&wide(n), &value, addr).unwrap();
                assert_eq!(read_memory(&wide(n), addr), Ok(value));
            }
            let want: Vec<u64> = (0..n).map(|i| 3 * i as u64 + 1).collect();
            assert_eq!(dst, want, "{n} fields");
        }
        // `{ i8, i64 }`: bytes 1 to 7 are padding, and a write leaves zeroes there, never what
        // was in the destination or in an uninitialised buffer.
        let padded = CType::Struct(Rc::new(CStruct {
            name: "Padded".to_string(),
            fields: vec![CType::I8, CType::I64],
            offsets: vec![0, 8],
            size: 16,
            align: 8,
        }));
        let mut dst = [u64::MAX; 2];
        let addr = dst.as_mut_ptr() as usize;
        // SAFETY: `dst` owns 16 bytes, 8-aligned, the size and alignment of `Padded`.
        unsafe {
            write_memory(&padded, &Val::Struct(vec![Val::Int(-1), Val::Int(7)]), addr).unwrap();
        }
        assert_eq!(dst[0], u64::from_ne_bytes([0xFF, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(dst[1], 7);
    }

    #[test]
    fn void_parameter_is_rejected_in_function_new() {
        let mut libs = Libraries::new();
        // SAFETY: the process handle runs no initialiser (`Library::this`); nothing is loaded.
        let process = unsafe { libs.get(None) }.expect("process handle");
        let err = Function::new(&process, "strlen", vec![CType::Void], CType::Void)
            .err()
            .unwrap();
        assert!(err.contains("void"), "{err}");
    }

    #[test]
    fn align_uses_platform_alignment_and_buf_is_16_byte_aligned() {
        assert_eq!(CType::Void.align(), 1);
        assert_eq!(CType::Bool.align(), std::mem::align_of::<bool>());
        assert_eq!(CType::I8.align(), std::mem::align_of::<i8>());
        assert_eq!(CType::U8.align(), std::mem::align_of::<u8>());
        assert_eq!(CType::I16.align(), std::mem::align_of::<i16>());
        assert_eq!(CType::U16.align(), std::mem::align_of::<u16>());
        assert_eq!(CType::I32.align(), std::mem::align_of::<i32>());
        assert_eq!(CType::U32.align(), std::mem::align_of::<u32>());
        assert_eq!(CType::I64.align(), std::mem::align_of::<i64>());
        assert_eq!(CType::U64.align(), std::mem::align_of::<u64>());
        assert_eq!(CType::F32.align(), std::mem::align_of::<f32>());
        assert_eq!(CType::F64.align(), std::mem::align_of::<f64>());
        assert_eq!(CType::Ptr.align(), std::mem::align_of::<*const ()>());
        assert_eq!(CType::CStr.align(), std::mem::align_of::<*const ()>());

        let buf = Buf::new(1);
        assert_eq!(buf.bytes().as_ptr() as usize % 16, 0);
        assert!(std::mem::align_of::<Align16>() >= 16);
    }

    /// C need not initialise the padding of a struct: `read_memory` reads the fields and never
    /// the padding (it made a `&[u8]` of the whole struct, which says every byte is initialised:
    /// Miri with `-Zmiri-recursive-validation` reports that). A struct above the small buffer of
    /// the copy, and one inside another, are read the same way.
    #[test]
    fn read_memory_reads_the_fields_and_not_the_uninitialised_padding() {
        fn st(name: &str, fields: Vec<CType>, offsets: Vec<usize>, size: usize) -> CType {
            CType::Struct(Rc::new(CStruct {
                name: name.to_string(),
                fields,
                offsets,
                size,
                align: 8,
            }))
        }
        // `{ u8 a; /* 3 */ i32 b; }` inside `{ Inner i; /* 0 */ i64 c; }`, and
        // `{ u8 a; /* 63 */ i64 d; }`, which is above the 64 bytes of the small copy.
        let inner = st("Inner", vec![CType::U8, CType::I32], vec![0, 4], 8);
        let outer = st("Outer", vec![inner, CType::I64], vec![0, 8], 16);
        let wide = st("Wide", vec![CType::U8, CType::I64], vec![0, 64], 72);
        for (ty, fields) in [
            (&outer, &[(0usize, 1usize), (4, 4), (8, 8)][..]),
            (&wide, &[(0, 1), (64, 8)][..]),
        ] {
            let mut mem = std::mem::MaybeUninit::<[u64; 9]>::uninit();
            let base = mem.as_mut_ptr().cast::<u8>();
            for &(off, len) in fields {
                for i in 0..len {
                    // SAFETY: inside the 72 bytes of `mem`; only the field bytes are written.
                    unsafe { base.add(off + i).write(7) };
                }
            }
            // SAFETY: `mem` holds `ty.size()` (at most 72) bytes, the fields' bytes written.
            let got = unsafe { read_memory(ty, base as usize) };
            let want = if ty == &outer {
                Val::Struct(vec![
                    Val::Struct(vec![Val::Int(7), Val::Int(0x0707_0707)]),
                    Val::Int(0x0707_0707_0707_0707),
                ])
            } else {
                Val::Struct(vec![Val::Int(7), Val::Int(0x0707_0707_0707_0707)])
            };
            assert_eq!(got, Ok(want));
        }
    }

    #[test]
    fn decode_return_handles_widened_ffi_args_and_64bit_ints() {
        use libffi::raw::{ffi_arg, ffi_sarg};

        let arg_size = size_of::<ffi_arg>();
        let mut buf = Buf::new(16);

        buf.bytes_mut()[..arg_size].copy_from_slice(&(-5 as ffi_sarg).to_ne_bytes());
        assert_eq!(decode_return(&CType::I8, &buf), Ok(Val::Int(-5)));
        assert_eq!(decode_return(&CType::I16, &buf), Ok(Val::Int(-5)));
        assert_eq!(decode_return(&CType::I32, &buf), Ok(Val::Int(-5)));

        buf.bytes_mut()[..arg_size].copy_from_slice(&(0x1234_5678u32 as ffi_arg).to_ne_bytes());
        assert_eq!(decode_return(&CType::U8, &buf), Ok(Val::Int(0x78)));
        assert_eq!(decode_return(&CType::U16, &buf), Ok(Val::Int(0x5678)));
        assert_eq!(decode_return(&CType::U32, &buf), Ok(Val::Int(0x1234_5678)));
        assert_eq!(decode_return(&CType::Bool, &buf), Ok(Val::Bool(true)));

        buf.bytes_mut()[..arg_size].copy_from_slice(&(0 as ffi_arg).to_ne_bytes());
        assert_eq!(decode_return(&CType::Bool, &buf), Ok(Val::Bool(false)));

        buf.bytes_mut()[..8].copy_from_slice(&(-123_456_789_012i64).to_ne_bytes());
        assert_eq!(
            decode_return(&CType::I64, &buf),
            Ok(Val::Int(-123_456_789_012))
        );
        buf.bytes_mut()[..8].copy_from_slice(&u64::MAX.to_ne_bytes());
        assert_eq!(decode_return(&CType::U64, &buf), Ok(Val::UInt(u64::MAX)));
    }
}
