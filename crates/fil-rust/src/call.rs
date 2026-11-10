//! Calling Fil-C functions, and the calling-convention marshalling shared
//! with callbacks.
//!
//! Fil-C's generic calling convention passes arguments (and return values) in
//! 8-byte slots of a per-thread buffer, with a parallel buffer holding the
//! capability of each pointer slot. The callee checks every slot it reads, so
//! a mismatched signature can only produce a Fil-C panic, never corruption.
//!
//! Arguments are laid out by the LLVM IR types that clang lowers C types to,
//! each at an offset aligned to at least 8; aggregates are copied in as they
//! sit in memory. The lowering is per architecture (Fil-C's clang keeps
//! pointers as pointers in both):
//!
//! * x86-64 (SysV): an aggregate of at most 16 bytes travels as one slot per
//!   eightbyte; larger ones are copied into the buffer inline (`byval`).
//! * aarch64 (AAPCS64): a homogeneous floating-point aggregate (up to four
//!   `float`s or `double`s) travels as its floats; any other aggregate of at
//!   most 16 bytes takes exactly two slots; larger ones are passed as a
//!   pointer to a copy.
//!
//! On both, larger aggregates are returned through a hidden first argument
//! (`sret`).

use fil_rust_rt::shim as rt;
use std::marker::PhantomData;

use fil_rust_sys::RawPtr;

use crate::ptr::{FilPtr, Opaque};
use crate::types::{FilType, Leaf, LeafKind, Place, RawWord, Word, raw_add};
use crate::{Error, Fil, Result, error};

/// How a type travels through the calling convention.
#[derive(Clone, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum Class {
    /// `void`.
    Void,
    /// One slot per eightbyte.
    Words(Vec<LeafKind>),
    /// By reference (`byval` argument / `sret` return).
    Memory,
}

#[doc(hidden)]
pub fn classify<T: FilType + ?Sized>() -> Result<Class> {
    if T::SIZE == 0 {
        return Ok(Class::Void);
    }
    let mut leaves: Vec<Leaf> = Vec::new();
    T::leaves(&mut leaves, 0);
    if leaves.iter().any(|l| l.size > 8 || l.size == 0) {
        return Err(Error::UnsupportedAbi("scalars wider than 8 bytes".into()));
    }
    #[cfg(target_arch = "x86_64")]
    {
        // Packed (misaligned) members force memory class.
        if T::SIZE > 16 || leaves.iter().any(|l| l.offset % l.size != 0) {
            return Ok(Class::Memory);
        }
        Ok(Class::Words(eightbyte_kinds(&leaves, T::SIZE)))
    }
    #[cfg(target_arch = "aarch64")]
    {
        if !T::AGGREGATE || is_hfa(&leaves, T::SIZE) {
            return Ok(Class::Words(eightbyte_kinds(&leaves, T::SIZE)));
        }
        if T::SIZE > 16 {
            return Ok(Class::Memory);
        }
        Ok(Class::Words(eightbyte_kinds(&leaves, 16)))
    }
}

/// A homogeneous floating-point aggregate: one to four floats of the same
/// size, back to back.
#[cfg(target_arch = "aarch64")]
fn is_hfa(leaves: &[Leaf], size: usize) -> bool {
    let Some(first) = leaves.first() else { return false };
    (1..=4).contains(&leaves.len())
        && leaves.iter().enumerate().all(|(i, l)| l.kind == LeafKind::Float && l.size == first.size && l.offset == i * first.size)
        && leaves.len() * first.size == size
}

/// The kind of each eightbyte of the first `size` bytes: a pointer if a
/// pointer occupies it, else a float if it holds only floats, else an
/// integer.
fn eightbyte_kinds(leaves: &[Leaf], size: usize) -> Vec<LeafKind> {
    (0..size.div_ceil(8))
        .map(|w| {
            let in_word: Vec<&Leaf> = leaves.iter().filter(|l| l.offset / 8 == w).collect();
            if in_word.iter().any(|l| l.kind == LeafKind::Ptr) {
                LeafKind::Ptr
            } else if !in_word.is_empty() && in_word.iter().all(|l| l.kind == LeafKind::Float) {
                LeafKind::Float
            } else {
                LeafKind::Int
            }
        })
        .collect()
}

/// How an argument of type `T` starting at slot `at` occupies the argument
/// buffer: `pad` unused slots, then one slot per kind.
///
/// On x86-64, memory-class arguments (C's `byval`) are copied into the
/// buffer inline, aligned to their alignment (at least 8). On aarch64 they
/// are a pointer to a copy.
fn arg_layout<T: FilType + ?Sized>(class: &Class, at: usize) -> (usize, Vec<LeafKind>) {
    match class {
        Class::Void => (0, Vec::new()),
        Class::Words(kinds) => (0, kinds.clone()),
        Class::Memory if cfg!(target_arch = "aarch64") => (0, vec![LeafKind::Ptr]),
        Class::Memory => {
            let align = T::ALIGN.max(8);
            let offset = at * 8;
            let pad = (offset.div_ceil(align) * align - offset) / 8;
            let mut leaves = Vec::new();
            T::leaves(&mut leaves, 0);
            (pad, eightbyte_kinds(&leaves, T::SIZE))
        }
    }
}

fn round8(n: usize) -> usize {
    n.div_ceil(8) * 8
}

/// Encodes an argument (or a register-class return value) as
/// calling-convention words appended to `out`.
fn encode_value<'f, T: FilType + ?Sized>(
    fil: &Fil<'f>,
    value: &T::Value<'f>,
    out: &mut Vec<RawWord>,
) -> Result<()> {
    if let Some(word) = T::to_word(value) {
        out.push(word.raw());
        return Ok(());
    }
    let class = classify::<T>()?;
    if class == Class::Void {
        return Err(Error::UnsupportedAbi("void can't be passed as an argument".into()));
    }
    if cfg!(target_arch = "aarch64") && class == Class::Memory {
        // Passed as a pointer to a copy the callee may modify.
        let copy = fil.alloc_raw(T::SIZE, T::ALIGN.max(16))?;
        T::write(fil, Place::new(copy), value)?;
        out.push(RawWord::Ptr(copy));
        return Ok(());
    }
    let (pad, kinds) = arg_layout::<T>(&class, out.len());
    out.extend(std::iter::repeat_n(RawWord::Bits(0), pad));
    let tmp = fil.alloc_raw(round8(T::SIZE).max(kinds.len() * 8), T::ALIGN.max(16))?;
    T::write(fil, Place::new(tmp), value)?;
    for (i, kind) in kinds.iter().enumerate() {
        let at = raw_add(tmp, i * 8);
        out.push(match kind {
            LeafKind::Ptr => RawWord::Ptr(fil.load_ptr_raw(at)?),
            _ => {
                let mut buf = [0u8; 8];
                fil.copy_out_raw(at, &mut buf)?;
                RawWord::Bits(u64::from_ne_bytes(buf))
            }
        });
    }
    Ok(())
}

/// Decodes the argument of type `T` starting at `words[*at]`, advancing `at`.
fn decode_arg<'f, T: FilType + ?Sized>(
    fil: &Fil<'f>,
    class: &Class,
    words: &[RawWord],
    at: &mut usize,
) -> Result<T::Value<'f>> {
    let (pad, kinds) = arg_layout::<T>(class, *at);
    let start = *at + pad;
    *at = start + kinds.len();
    let taken = &words[start..*at];
    if cfg!(target_arch = "aarch64") && *class == Class::Memory {
        return match taken {
            [RawWord::Ptr(copy)] => T::read(fil, Place::new(*copy)),
            _ => Err(Error::NullCapability),
        };
    }
    if let [word] = taken
        && let Some(value) = T::from_word(fil, Word::from_raw(*word))
    {
        return Ok(value);
    }
    from_words::<T>(fil, &kinds, taken)
}

/// Decodes a register-class return value.
fn decode_value<'f, T: FilType + ?Sized>(
    fil: &Fil<'f>,
    class: &Class,
    words: &[RawWord],
) -> Result<T::Value<'f>> {
    match class {
        Class::Void => T::read(fil, Place::new(RawPtr::NULL)),
        Class::Words(kinds) => {
            if let [word] = words
                && let Some(value) = T::from_word(fil, Word::from_raw(*word))
            {
                return Ok(value);
            }
            from_words::<T>(fil, kinds, words)
        }
        Class::Memory => unreachable!("memory-class values are returned through sret"),
    }
}

fn from_words<'f, T: FilType + ?Sized>(
    fil: &Fil<'f>,
    kinds: &[LeafKind],
    words: &[RawWord],
) -> Result<T::Value<'f>> {
    let tmp = fil.alloc_raw(round8(T::SIZE).max(kinds.len() * 8), T::ALIGN.max(16))?;
    for (i, (kind, word)) in kinds.iter().zip(words).enumerate() {
        let at = raw_add(tmp, i * 8);
        match (kind, word) {
            (LeafKind::Ptr, RawWord::Ptr(p)) => fil.store_ptr_raw(at, *p)?,
            (_, RawWord::Bits(bits)) => fil.copy_in_raw(at, &bits.to_ne_bytes())?,
            (_, RawWord::Ptr(p)) => fil.copy_in_raw(at, &(p.ptr as u64).to_ne_bytes())?,
        }
    }
    T::read(fil, Place::new(tmp))
}

/// Writes `words` into the cc buffers and calls `function`. Returns the size
/// of the return values.
fn invoke(fil: &Fil<'_>, function: RawPtr, words: &[RawWord]) -> Result<usize> {
    let size = words.len() * 8;
    unsafe { rt::fr_cc_begin(fil.thread, size) };
    for (i, word) in words.iter().enumerate() {
        let status = match *word {
            RawWord::Bits(bits) => unsafe { rt::fr_cc_set_word(fil.thread, size, i * 8, bits) },
            RawWord::Ptr(p) => unsafe { rt::fr_cc_set_ptr(fil.thread, size, i * 8, p) },
        };
        error::check(status)?;
    }
    let mut return_size = 0usize;
    error::check(unsafe { rt::fr_call(fil.thread, function, size, &mut return_size) })?;
    Ok(return_size)
}

/// Copies `kinds.len()` words out of the cc buffer of `size` bytes.
fn read_words(fil: &Fil<'_>, size: usize, kinds: &[Option<LeafKind>]) -> Result<Vec<RawWord>> {
    kinds
        .iter()
        .enumerate()
        .map(|(i, kind)| {
            if *kind == Some(LeafKind::Ptr) {
                let mut p = RawPtr::NULL;
                error::check(unsafe { rt::fr_cc_get_ptr(fil.thread, size, i * 8, &mut p) })?;
                Ok(RawWord::Ptr(p))
            } else {
                let mut bits = 0u64;
                error::check(unsafe { rt::fr_cc_get_word(fil.thread, size, i * 8, &mut bits) })?;
                Ok(RawWord::Bits(bits))
            }
        })
        .collect()
}

fn word_kinds(class: &Class) -> Vec<Option<LeafKind>> {
    match class {
        Class::Void => Vec::new(),
        Class::Words(kinds) => kinds.iter().copied().map(Some).collect(),
        Class::Memory => Vec::new(),
    }
}

fn decode_return<'f, R: FilType>(
    fil: &Fil<'f>,
    class: &Class,
    return_size: usize,
    sret: Option<RawPtr>,
) -> Result<R::Value<'f>> {
    match class {
        Class::Void => R::read(fil, Place::new(RawPtr::NULL)),
        Class::Memory => R::read(fil, Place::new(sret.expect("sret allocated for memory-class returns"))),
        Class::Words(kinds) => {
            let needed = kinds.len() * 8;
            if return_size < needed {
                return Err(Error::ReturnTooSmall { expected: needed, actual: return_size });
            }
            let words = read_words(fil, return_size, &word_kinds(class))?;
            decode_value::<R>(fil, class, &words)
        }
    }
}

/// A C function signature, written as a Rust `fn` pointer type over
/// [`FilType`] markers: `fn(i32, Ptr<c_char>) -> usize`.
///
/// Implemented for `fn` types of up to 12 arguments.
pub trait FilSig: 'static {
    /// The argument values, as a tuple.
    type Args<'f>;
    /// The return value.
    type Ret<'f>;

    #[doc(hidden)]
    fn call_raw<'f>(fil: &Fil<'f>, function: Place<'f>, args: Self::Args<'f>) -> Result<Self::Ret<'f>>;

    #[doc(hidden)]
    fn callback_args<'f>(fil: &Fil<'f>, argument_size: usize) -> (Self::Args<'f>, Option<Place<'f>>);

    #[doc(hidden)]
    fn callback_return<'f>(fil: &Fil<'f>, value: &Self::Ret<'f>, sret: Option<Place<'f>>) -> Result<usize>;
}

macro_rules! impl_sig {
    ($($a:ident),*) => {
        impl<R: FilType + 'static, $($a: FilType + 'static),*> FilSig for fn($($a),*) -> R {
            type Args<'f> = ($($a::Value<'f>,)*);
            type Ret<'f> = R::Value<'f>;

            #[allow(non_snake_case, unused_mut)]
            fn call_raw<'f>(fil: &Fil<'f>, function: Place<'f>, args: Self::Args<'f>) -> Result<R::Value<'f>> {
                let ret_class = classify::<R>()?;
                let mut words = Vec::new();
                let sret = if ret_class == Class::Memory {
                    let p = fil.alloc_raw(R::SIZE, R::ALIGN.max(16))?;
                    words.push(RawWord::Ptr(p));
                    Some(p)
                } else {
                    None
                };
                let ($($a,)*) = args;
                $(encode_value::<$a>(fil, &$a, &mut words)?;)*
                let return_size = invoke(fil, function.raw(), &words)?;
                decode_return::<R>(fil, &ret_class, return_size, sret)
            }

            #[allow(non_snake_case, unused_mut, unused_variables)]
            fn callback_args<'f>(fil: &Fil<'f>, argument_size: usize) -> (Self::Args<'f>, Option<Place<'f>>) {
                let fail = |msg: String| -> ! { crate::callback::fail(&msg) };
                let ret_class = classify::<R>().unwrap_or_else(|e| fail(e.to_string()));
                $(let $a = classify::<$a>().unwrap_or_else(|e| fail(e.to_string()));)*
                let mut kinds: Vec<Option<LeafKind>> = Vec::new();
                if ret_class == Class::Memory {
                    kinds.push(Some(LeafKind::Ptr));
                }
                $(
                    let (pad, arg_kinds) = arg_layout::<$a>(&$a, kinds.len());
                    kinds.extend(std::iter::repeat_n(None, pad));
                    kinds.extend(arg_kinds.into_iter().map(Some));
                )*
                let needed = kinds.len() * 8;
                if argument_size < needed {
                    unsafe { rt::fr_args_check_failure(argument_size, needed) };
                    unreachable!("fr_args_check_failure does not return");
                }
                // Copy every slot out before decoding: decoding may allocate,
                // and anything that reaches a safepoint can reuse the buffer.
                let words = read_words(fil, argument_size, &kinds).unwrap_or_else(|e| fail(e.to_string()));
                let mut at = usize::from(ret_class == Class::Memory);
                let sret = if ret_class == Class::Memory {
                    match words[0] {
                        RawWord::Ptr(p) => Some(Place::new(p)),
                        _ => fail("missing sret pointer".into()),
                    }
                } else {
                    None
                };
                $(let $a = decode_arg::<$a>(fil, &$a, &words, &mut at)
                    .unwrap_or_else(|e| fail(format!("decoding a callback argument: {e}")));)*
                (($($a,)*), sret)
            }

            fn callback_return<'f>(fil: &Fil<'f>, value: &R::Value<'f>, sret: Option<Place<'f>>) -> Result<usize> {
                let ret_class = classify::<R>()?;
                let mut words = Vec::new();
                match ret_class {
                    Class::Void => words.push(RawWord::Bits(0)),
                    Class::Memory => {
                        R::write(fil, sret.ok_or(Error::NullCapability)?, value)?;
                        words.push(RawWord::Bits(0));
                    }
                    Class::Words(_) => encode_value::<R>(fil, value, &mut words)?,
                }
                let size = words.len() * 8;
                unsafe { rt::fr_cc_begin(fil.thread, size) };
                for (i, word) in words.iter().enumerate() {
                    let status = match *word {
                        RawWord::Bits(bits) => unsafe { rt::fr_cc_set_word(fil.thread, size, i * 8, bits) },
                        RawWord::Ptr(p) => unsafe { rt::fr_cc_set_ptr(fil.thread, size, i * 8, p) },
                    };
                    error::check(status)?;
                }
                Ok(size)
            }
        }
    };
}

/// A `fn` type inside a signature or struct is a C function pointer; its
/// values are [`FilFn`]s.
macro_rules! impl_fn_ptr_type {
    ($($a:ident),*) => {
        impl<R: FilType + 'static, $($a: FilType + 'static),*> FilType for fn($($a),*) -> R {
            type Value<'f> = FilFn<'f, Self>;
            const SIZE: usize = 8;
            const ALIGN: usize = 8;

            fn read<'f>(fil: &Fil<'f>, at: Place<'f>) -> Result<FilFn<'f, Self>> {
                <FilFn<'static, Self> as FilType>::read(fil, at)
            }

            fn write<'f>(fil: &Fil<'f>, at: Place<'f>, value: &FilFn<'f, Self>) -> Result<()> {
                <FilFn<'static, Self> as FilType>::write(fil, at, value)
            }

            fn leaves(out: &mut Vec<Leaf>, offset: usize) {
                out.push(Leaf { offset, size: 8, kind: LeafKind::Ptr });
            }

            fn to_word<'f>(value: &Self::Value<'f>) -> Option<Word<'f>> {
                Some(Word::from_raw(RawWord::Ptr(value.raw)))
            }

            fn from_word<'f>(fil: &Fil<'f>, word: Word<'f>) -> Option<FilFn<'f, Self>> {
                <FilFn<'static, Self> as FilType>::from_word(fil, word)
            }
        }
    };
}

macro_rules! impl_sig_and_fn_ptr {
    ($($a:ident),*) => {
        impl_sig!($($a),*);
        impl_fn_ptr_type!($($a),*);
    };
}

impl_sig_and_fn_ptr!();
impl_sig_and_fn_ptr!(A1);
impl_sig_and_fn_ptr!(A1, A2);
impl_sig_and_fn_ptr!(A1, A2, A3);
impl_sig_and_fn_ptr!(A1, A2, A3, A4);
impl_sig_and_fn_ptr!(A1, A2, A3, A4, A5);
impl_sig_and_fn_ptr!(A1, A2, A3, A4, A5, A6);
impl_sig_and_fn_ptr!(A1, A2, A3, A4, A5, A6, A7);
impl_sig_and_fn_ptr!(A1, A2, A3, A4, A5, A6, A7, A8);
impl_sig_and_fn_ptr!(A1, A2, A3, A4, A5, A6, A7, A8, A9);
impl_sig_and_fn_ptr!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10);
impl_sig_and_fn_ptr!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11);
impl_sig_and_fn_ptr!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12);

/// A Fil-C function pointer with signature `Sig`, valid within scope `'f`.
pub struct FilFn<'f, Sig> {
    raw: RawPtr,
    _marker: FnMarker<'f, Sig>,
}

/// Scope `'f`, covariant in `Sig`, `!Send`/`!Sync` (like `FilPtr`).
type FnMarker<'f, Sig> = PhantomData<(&'f (), fn() -> Sig, *const ())>;

impl<Sig> Clone for FilFn<'_, Sig> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Sig> Copy for FilFn<'_, Sig> {}

impl<Sig> std::fmt::Debug for FilFn<'_, Sig> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FilFn({:p})", self.raw.ptr)
    }
}

impl<'f, Sig: FilSig> FilFn<'f, Sig> {
    /// Checks that `ptr` is a callable Fil-C function.
    pub fn from_ptr(ptr: FilPtr<'f, Opaque>) -> Result<Self> {
        error::check(unsafe { rt::fr_check_function(ptr.raw()) })?;
        Ok(FilFn { raw: ptr.raw(), _marker: PhantomData })
    }

    /// A null function pointer, for optional callbacks in C structs and
    /// arguments. Calling it is an error.
    pub fn null() -> Self {
        FilFn::from_raw_unchecked(FilPtr::<Opaque>::null().raw())
    }

    /// Whether this is a null function pointer.
    pub fn is_null(self) -> bool {
        self.as_ptr().is_null()
    }

    pub(crate) fn from_raw_unchecked(raw: RawPtr) -> Self {
        FilFn { raw, _marker: PhantomData }
    }

    /// Calls the function.
    pub fn call(self, fil: &Fil<'f>, args: Sig::Args<'f>) -> Result<Sig::Ret<'f>> {
        Sig::call_raw(fil, Place::new(self.raw), args)
    }

    /// The function pointer as a plain pointer.
    pub fn as_ptr(self) -> FilPtr<'f, Opaque> {
        FilPtr::from_raw(self.raw)
    }

    /// Reinterprets the signature (like a C function-pointer cast; a wrong
    /// signature yields a Fil-C panic or garbage values, never corruption).
    pub fn cast<Sig2: FilSig>(self) -> FilFn<'f, Sig2> {
        FilFn::from_raw_unchecked(self.raw)
    }

    /// Starts an untyped call, for variadic functions.
    pub fn dyn_call<'a>(self, fil: &'a Fil<'f>) -> DynCall<'a, 'f> {
        DynCall::new(fil, self.raw)
    }
}

impl<'x, Sig: FilSig> FilType for FilFn<'x, Sig> {
    type Value<'f> = FilFn<'f, Sig>;
    const SIZE: usize = 8;
    const ALIGN: usize = 8;

    fn read<'f>(fil: &Fil<'f>, at: Place<'f>) -> Result<FilFn<'f, Sig>> {
        // Not validated here: calling checks it's a function.
        Ok(FilFn::from_raw_unchecked(fil.load_ptr_raw(at.raw())?))
    }

    fn write<'f>(fil: &Fil<'f>, at: Place<'f>, value: &FilFn<'f, Sig>) -> Result<()> {
        fil.store_ptr_raw(at.raw(), value.raw)
    }

    fn leaves(out: &mut Vec<Leaf>, offset: usize) {
        out.push(Leaf { offset, size: 8, kind: LeafKind::Ptr });
    }

    fn to_word<'f>(value: &Self::Value<'f>) -> Option<Word<'f>> {
        Some(Word::from_raw(RawWord::Ptr(value.raw)))
    }

    fn from_word<'f>(_fil: &Fil<'f>, word: Word<'f>) -> Option<FilFn<'f, Sig>> {
        Some(match word.raw() {
            RawWord::Ptr(raw) => FilFn::from_raw_unchecked(raw),
            RawWord::Bits(bits) => FilFn::from_raw_unchecked(RawPtr::from_addr(bits as usize)),
        })
    }
}

/// A function exported by a Fil-C library. Unlike [`FilFn`], it isn't tied
/// to a scope: library functions are global objects that live as long as the
/// process. It is `Send` and `Sync`, so it can be looked up once and shared.
pub struct Function<Sig> {
    raw: RawPtr,
    _marker: PhantomData<fn() -> Sig>,
}

// SAFETY: the pointer refers to a global (never freed, never moved) function
// object of a library that is never unloaded; using it still requires a `Fil`.
unsafe impl<Sig> Send for Function<Sig> {}
unsafe impl<Sig> Sync for Function<Sig> {}

impl<Sig> Clone for Function<Sig> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Sig> Copy for Function<Sig> {}

impl<Sig> std::fmt::Debug for Function<Sig> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Function({:p})", self.raw.ptr)
    }
}

impl<Sig: FilSig> Function<Sig> {
    /// Wraps a function pointer if it is a global (library) function.
    pub fn from_global(f: FilFn<'_, Sig>) -> Result<Self> {
        let cap = f.as_ptr().capability().ok_or(Error::NullCapability)?;
        if !cap.function {
            return Err(Error::NotAFunction);
        }
        if cap.global {
            Ok(Function { raw: f.raw, _marker: PhantomData })
        } else {
            Err(Error::Unsupported("only global functions can outlive their scope".into()))
        }
    }

    /// Calls the function.
    pub fn call<'f>(&self, fil: &Fil<'f>, args: Sig::Args<'f>) -> Result<Sig::Ret<'f>> {
        Sig::call_raw(fil, Place::new(self.raw), args)
    }

    /// The function as a scoped function pointer (to pass it to Fil-C).
    pub fn bind<'f>(&self, _fil: &Fil<'f>) -> FilFn<'f, Sig> {
        FilFn::from_raw_unchecked(self.raw)
    }

    /// Reinterprets the signature.
    pub fn cast<Sig2: FilSig>(self) -> Function<Sig2> {
        Function { raw: self.raw, _marker: PhantomData }
    }

    /// Starts an untyped call, for variadic functions.
    pub fn dyn_call<'a, 'f>(&self, fil: &'a Fil<'f>) -> DynCall<'a, 'f> {
        DynCall::new(fil, self.raw)
    }
}

/// The arguments of a [`DynCall`] so far. Only the crate's own [`FilArg`]
/// implementations can add to it (others delegate to them), so no argument
/// can carry a forged capability.
pub struct DynArgs<'f> {
    words: Vec<RawWord>,
    _scope: crate::types::Scope<'f>,
}

/// A value that can be passed to [`DynCall::arg`].
pub trait FilArg<'f> {
    #[doc(hidden)]
    fn push(&self, fil: &Fil<'f>, out: &mut DynArgs<'f>) -> Result<()>;
}

macro_rules! scalar_arg {
    ($($t:ty),*) => {$(
        impl<'f> FilArg<'f> for $t {
            fn push(&self, fil: &Fil<'f>, out: &mut DynArgs<'f>) -> Result<()> {
                encode_value::<$t>(fil, self, &mut out.words)
            }
        }
    )*};
}

scalar_arg!(i8, u8, i16, u16, i32, u32, i64, u64, isize, usize, f32, f64, bool);

impl<'f, T: ?Sized> FilArg<'f> for FilPtr<'f, T> {
    fn push(&self, _fil: &Fil<'f>, out: &mut DynArgs<'f>) -> Result<()> {
        out.words.push(RawWord::Ptr(self.raw()));
        Ok(())
    }
}

impl<'f, S> FilArg<'f> for FilFn<'f, S> {
    fn push(&self, _fil: &Fil<'f>, out: &mut DynArgs<'f>) -> Result<()> {
        out.words.push(RawWord::Ptr(self.raw));
        Ok(())
    }
}

/// An untyped call, built one argument at a time. This is how to call
/// variadic functions: pass arguments after C's default promotions (`f64`
/// for floats, at least `i32` for integers).
pub struct DynCall<'a, 'f> {
    fil: &'a Fil<'f>,
    function: RawPtr,
    words: DynArgs<'f>,
    error: Option<Error>,
}

impl<'a, 'f> DynCall<'a, 'f> {
    fn new(fil: &'a Fil<'f>, function: RawPtr) -> Self {
        DynCall { fil, function, words: DynArgs { words: Vec::new(), _scope: PhantomData }, error: None }
    }

    /// Adds an argument.
    pub fn arg(mut self, value: impl FilArg<'f>) -> Self {
        if self.error.is_none()
            && let Err(e) = value.push(self.fil, &mut self.words)
        {
            self.error = Some(e);
        }
        self
    }

    /// Adds an argument of a [`FilType`] (for example a struct by value).
    pub fn arg_value<T: FilType>(mut self, value: &T::Value<'f>) -> Self {
        if self.error.is_none()
            && let Err(e) = encode_value::<T>(self.fil, value, &mut self.words.words)
        {
            self.error = Some(e);
        }
        self
    }

    /// Performs the call, decoding the return value as `R`.
    pub fn call<R: FilType>(mut self) -> Result<R::Value<'f>> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let class = classify::<R>()?;
        let sret = if class == Class::Memory {
            let p = self.fil.alloc_raw(R::SIZE, R::ALIGN.max(16))?;
            self.words.words.insert(0, RawWord::Ptr(p));
            Some(p)
        } else {
            None
        };
        let return_size = invoke(self.fil, self.function, &self.words.words)?;
        decode_return::<R>(self.fil, &class, return_size, sret)
    }
}


/// A value a variadic function can take, passed as C passes it after the
/// default argument promotions: integers narrower than `int` as `int`, and
/// `float` as `double`. (A variadic callee reads an unpromoted `float` as some
/// other `double`.)
pub trait VarArg<'f> {
    #[doc(hidden)]
    fn promoted<'a>(self, call: DynCall<'a, 'f>) -> DynCall<'a, 'f>;
}

macro_rules! var_arg {
    ($as:ty: $($t:ty),*) => {$(
        impl<'f> VarArg<'f> for $t {
            fn promoted<'a>(self, call: DynCall<'a, 'f>) -> DynCall<'a, 'f> {
                call.arg(self as $as)
            }
        }
    )*};
}

var_arg!(i32: i8, i16, u8, u16, i32);
var_arg!(u32: u32);
var_arg!(i64: i64);
var_arg!(u64: u64);
var_arg!(isize: isize);
var_arg!(usize: usize);
var_arg!(f64: f32, f64);

impl<'f> VarArg<'f> for bool {
    fn promoted<'a>(self, call: DynCall<'a, 'f>) -> DynCall<'a, 'f> {
        call.arg(self as i32)
    }
}

impl<'f, T: ?Sized> VarArg<'f> for FilPtr<'f, T> {
    fn promoted<'a>(self, call: DynCall<'a, 'f>) -> DynCall<'a, 'f> {
        call.arg(self)
    }
}

impl<'f, S> VarArg<'f> for FilFn<'f, S> {
    fn promoted<'a>(self, call: DynCall<'a, 'f>) -> DynCall<'a, 'f> {
        call.arg(self)
    }
}

/// A call to a variadic function whose fixed arguments are in, returning an
/// `R`: what [`foreign!`](crate::foreign) makes for a `fn f(a: A, ...) -> R`
/// declaration. Each [`arg`](Self::arg) is promoted as C would promote it.
pub struct VarCall<'a, 'f, R> {
    call: DynCall<'a, 'f>,
    _ret: PhantomData<fn() -> R>,
}

impl<'a, 'f, R: FilType> VarCall<'a, 'f, R> {
    /// Continues `call`, which has the fixed arguments, as a call returning
    /// an `R`.
    pub fn new(call: DynCall<'a, 'f>) -> Self {
        VarCall { call, _ret: PhantomData }
    }

    /// Adds a variable argument, after the default promotions.
    pub fn arg(self, value: impl VarArg<'f>) -> Self {
        VarCall { call: value.promoted(self.call), _ret: PhantomData }
    }

    /// Adds a variable argument of a [`FilType`] as it is (for example a
    /// struct by value).
    pub fn arg_value<T: FilType>(self, value: &T::Value<'f>) -> Self {
        VarCall { call: self.call.arg_value::<T>(value), _ret: PhantomData }
    }

    /// Performs the call.
    pub fn call(self) -> Result<R::Value<'f>> {
        self.call.call::<R>()
    }
}
