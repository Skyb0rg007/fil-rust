//! `<obstack.h>`'s functions, after glibc's `obstack.c`. Most of the
//! interface is macros the program compiled, working on the `struct obstack`
//! itself; these are what they call when a chunk fills up, and for freeing.
//! Chunks come from the program's own functions, as glibc's do, so every
//! pointer here is one the program handed over, with its capability.

use std::ffi::{c_int, c_long};
use std::sync::Mutex;

use crate::abi::*;
use crate::memops;
use crate::natives::{Rest, Thrown, natives};
use crate::object::Access;
use crate::ptrs;
use crate::view::{self, Bytes};

use super::callbacks::{call_back, exit_process};
use super::formatting::format;
use super::varargs::Arguments;

const CHUNK_SIZE: usize = 0;
const CHUNK: usize = 8;
const OBJECT_BASE: usize = 16;
const NEXT_FREE: usize = 24;
const CHUNK_LIMIT: usize = 32;
const ALIGNMENT_MASK: usize = 48;
const CHUNKFUN: usize = 56;
const FREEFUN: usize = 64;
const EXTRA_ARG: usize = 72;
const FLAGS: usize = 80;
const SIZE: usize = 88;

const USE_EXTRA_ARG: u32 = 1;
const MAYBE_EMPTY_OBJECT: u32 = 2;
const ALLOC_FAILED: u32 = 4;

/// `struct _obstack_chunk`: `limit`, `prev`, then the contents.
const LIMIT: usize = 0;
const PREV: usize = 8;
const CONTENTS: usize = 16;

/// What `union fooround` makes them, with its `long double`.
const DEFAULT_ALIGNMENT: usize = 16;
const DEFAULT_ROUNDING: usize = 16;

fn at(ptr: Ptr, offset: usize) -> Ptr {
    ptr.with_ptr(ptr.ptr.wrapping_add(offset))
}

fn load(ptr: Ptr, offset: usize) -> Ptr {
    unsafe { ptrs::load(at(ptr, offset)) }
}

fn store(me: *mut Thread, ptr: Ptr, offset: usize, value: Ptr) {
    unsafe { ptrs::store(me, at(ptr, offset), value) }
}

fn read<const N: usize>(ptr: Ptr, offset: usize) -> [u8; N] {
    let bytes = Bytes::exactly(at(ptr, offset), N, Access::Read);
    std::array::from_fn(|index| bytes.get(index))
}

fn flags(h: Ptr) -> u32 {
    u32::from_le_bytes(read(h, FLAGS))
}

fn set_flags(h: Ptr, flags: u32) {
    view::write(at(h, FLAGS), &flags.to_le_bytes());
}

fn alignment_mask(h: Ptr) -> usize {
    c_int::from_le_bytes(read(h, ALIGNMENT_MASK)) as usize
}

/// `__PTR_ALIGN`: `p` moved up to the next multiple of `mask + 1`.
fn align(p: Ptr, mask: usize) -> Ptr {
    p.with_ptr((((p.ptr as usize).wrapping_add(mask)) & !mask) as *mut u8)
}

fn int(value: usize) -> Ptr {
    Ptr { ptr: value as *mut u8, lower: std::ptr::null_mut() }
}

type Cell = Mutex<Option<(usize, usize)>>;

static FAILED_HANDLER: Cell = Mutex::new(None);
static EXIT_FAILURE: Cell = Mutex::new(None);

/// A variable's storage, holding `initial` from the start.
unsafe fn variable(me: *mut Thread, cell: &'static Cell, initial: impl FnOnce(Ptr)) -> Ptr {
    let mut made = unsafe { crate::thread::lock_entered(me, cell) };
    let (ptr, lower) = *made.get_or_insert_with(|| unsafe {
        let object = crate::object::allocate(me, WORD_SIZE, 0);
        crate::globals::keep(object);
        let storage = Ptr::for_object(object);
        initial(storage);
        (storage.ptr as usize, storage.lower as usize)
    });
    Ptr { ptr: ptr as *mut u8, lower: lower as *mut u8 }
}

unsafe fn failed_handler(me: *mut Thread) -> Ptr {
    unsafe { variable(me, &FAILED_HANDLER, |storage| ptrs::store(me, storage, handler::function(me))) }
}

unsafe fn exit_failure(me: *mut Thread) -> Ptr {
    unsafe { variable(me, &EXIT_FAILURE, |storage| view::write(storage, &1i32.to_le_bytes())) }
}

/// A chunk of `size` bytes from the obstack's function, or the program's
/// handler for running out, which isn't to return.
unsafe fn new_chunk(me: *mut Thread, h: Ptr, size: usize) -> Option<Ptr> {
    let function = load(h, CHUNKFUN);
    let chunk = if flags(h) & USE_EXTRA_ARG != 0 {
        unsafe { call_back(me, function, &[load(h, EXTRA_ARG), int(size)]) }?
    } else {
        unsafe { call_back(me, function, &[int(size)]) }?
    };
    if !chunk.ptr.is_null() {
        return Some(chunk);
    }
    unsafe { call_back(me, ptrs::load(failed_handler(me)), &[]) }?;
    crate::failure::safety_panic(format_args!("obstack_alloc_failed_handler returned."));
}

unsafe fn free_chunk(me: *mut Thread, h: Ptr, chunk: Ptr) -> Option<()> {
    let function = load(h, FREEFUN);
    if flags(h) & USE_EXTRA_ARG != 0 {
        unsafe { call_back(me, function, &[load(h, EXTRA_ARG), chunk]) }?;
    } else {
        unsafe { call_back(me, function, &[chunk]) }?;
    }
    Some(())
}

#[allow(clippy::too_many_arguments)]
unsafe fn begin(me: *mut Thread, h: Ptr, size: c_int, alignment: c_int, chunkfun: Ptr, freefun: Ptr, extra: Option<Ptr>) -> Thrown<c_int> {
    crate::object::check_access(h, SIZE, Access::Write);
    let alignment = if alignment == 0 { DEFAULT_ALIGNMENT } else { alignment as usize };
    let size = if size == 0 {
        let extra = ((12 + DEFAULT_ROUNDING - 1) & !(DEFAULT_ROUNDING - 1)) + 4 + DEFAULT_ROUNDING - 1;
        4096 - (extra & !(DEFAULT_ROUNDING - 1))
    } else {
        size as usize
    };
    store(me, h, CHUNKFUN, chunkfun);
    store(me, h, FREEFUN, freefun);
    view::write(at(h, CHUNK_SIZE), &(size as c_long).to_le_bytes());
    view::write(at(h, ALIGNMENT_MASK), &((alignment - 1) as c_int).to_le_bytes());
    match extra {
        Some(extra) => {
            store(me, h, EXTRA_ARG, extra);
            set_flags(h, flags(h) | USE_EXTRA_ARG);
        }
        None => set_flags(h, flags(h) & !USE_EXTRA_ARG),
    }
    let Some(chunk) = (unsafe { new_chunk(me, h, size) }) else { return Thrown::Exception };
    store(me, h, CHUNK, chunk);
    let base = align(at(chunk, CONTENTS), alignment - 1);
    store(me, h, NEXT_FREE, base);
    store(me, h, OBJECT_BASE, base);
    let limit = at(chunk, size);
    store(me, h, CHUNK_LIMIT, limit);
    store(me, chunk, LIMIT, limit);
    store(me, chunk, PREV, Ptr::NULL);
    set_flags(h, flags(h) & !(MAYBE_EMPTY_OBJECT | ALLOC_FAILED));
    Thrown::Value(1)
}

/// Moves the object being built to a new chunk with room for `length` more
/// bytes, freeing the old chunk if the object was all there was in it.
unsafe fn grow_chunk(me: *mut Thread, h: Ptr, length: usize) -> Option<()> {
    let old = load(h, CHUNK);
    let base = load(h, OBJECT_BASE);
    let size = (load(h, NEXT_FREE).ptr as usize).wrapping_sub(base.ptr as usize);
    let mask = alignment_mask(h);
    let chunk_size = c_long::from_le_bytes(read(h, CHUNK_SIZE)) as usize;
    let new_size = (size + length + (size >> 3) + mask + 100).max(chunk_size);
    let chunk = unsafe { new_chunk(me, h, new_size) }?;
    store(me, h, CHUNK, chunk);
    store(me, chunk, PREV, old);
    let limit = at(chunk, new_size);
    store(me, chunk, LIMIT, limit);
    store(me, h, CHUNK_LIMIT, limit);
    let new_base = align(at(chunk, CONTENTS), mask);
    unsafe { memops::move_memory(me, new_base, base, size) };
    if flags(h) & MAYBE_EMPTY_OBJECT == 0 && base.ptr == align(at(old, CONTENTS), mask).ptr {
        store(me, chunk, PREV, load(old, PREV));
        unsafe { free_chunk(me, h, old) }?;
    }
    store(me, h, OBJECT_BASE, new_base);
    store(me, h, NEXT_FREE, at(new_base, size));
    set_flags(h, flags(h) & !MAYBE_EMPTY_OBJECT);
    Some(())
}

/// Whether `object` is in `chunk`, going by address.
fn holds(chunk: Ptr, object: Ptr) -> bool {
    (chunk.ptr as usize) < object.ptr as usize && object.ptr as usize <= load(chunk, LIMIT).ptr as usize
}

/// Appends `bytes` to the object being built, as `obstack_grow` does.
unsafe fn grow(me: *mut Thread, h: Ptr, bytes: &[u8]) -> Option<()> {
    let free = load(h, NEXT_FREE).ptr as usize;
    if free.wrapping_add(bytes.len()) > load(h, CHUNK_LIMIT).ptr as usize {
        unsafe { grow_chunk(me, h, bytes.len()) }?;
    }
    let free = load(h, NEXT_FREE);
    view::write(free, bytes);
    store(me, h, NEXT_FREE, at(free, bytes.len()));
    Some(())
}

unsafe fn print(me: *mut Thread, h: Ptr, format_string: Ptr, arguments: Arguments) -> Thrown<c_int> {
    let text = unsafe { format(me, format_string, arguments) };
    match unsafe { grow(me, h, &text) } {
        Some(()) => Thrown::Value(text.len() as c_int),
        None => Thrown::Exception,
    }
}

#[allow(dead_code)]
mod handler {
    use super::*;

    // `obstack_alloc_failed_handler`'s value until the program sets another.
    natives! {
        fn print_and_abort(thread: *mut Thread) -> () {
            unsafe {
                crate::glibc::stdio::report(thread, b"memory exhausted\n".to_vec());
                let status = c_int::from_le_bytes(read(exit_failure(thread), 0));
                exit_process(thread, status)
            }
        }
    }

    pub(super) unsafe fn function(me: *mut Thread) -> Ptr {
        unsafe { print_and_abort::getter(me, std::ptr::null()) }
    }
}

natives! {
    fn _obstack_begin(thread: *mut Thread, h: Ptr, size: c_int, alignment: c_int, chunkfun: Ptr, freefun: Ptr) -> Thrown<c_int> {
        unsafe { begin(thread, h, size, alignment, chunkfun, freefun, None) }
    }

    fn _obstack_begin_1(thread: *mut Thread, h: Ptr, size: c_int, alignment: c_int, chunkfun: Ptr, freefun: Ptr, extra: Ptr) -> Thrown<c_int> {
        unsafe { begin(thread, h, size, alignment, chunkfun, freefun, Some(extra)) }
    }

    fn _obstack_newchunk(thread: *mut Thread, h: Ptr, length: c_int) -> Thrown<()> {
        match unsafe { grow_chunk(thread, h, length as usize) } {
            Some(()) => Thrown::Value(()),
            None => Thrown::Exception,
        }
    }

    // Frees everything allocated after `object`, which becomes where the
    // next object starts; a null `object` frees everything.
    fn obstack_free(thread: *mut Thread, h: Ptr, object: Ptr) -> Thrown<()> {
        let mut chunk = load(h, CHUNK);
        while !chunk.ptr.is_null() && !holds(chunk, object) {
            let previous = load(chunk, PREV);
            if unsafe { free_chunk(thread, h, chunk) }.is_none() {
                return Thrown::Exception;
            }
            chunk = previous;
            set_flags(h, flags(h) | MAYBE_EMPTY_OBJECT);
        }
        if !chunk.ptr.is_null() {
            store(thread, h, OBJECT_BASE, object);
            store(thread, h, NEXT_FREE, object);
            store(thread, h, CHUNK_LIMIT, load(chunk, LIMIT));
            store(thread, h, CHUNK, chunk);
        } else if !object.ptr.is_null() {
            crate::failure::safety_panic(format_args!("obstack_free of an object not in the obstack (ptr = {:p}).", object.ptr));
        }
        Thrown::Value(())
    }

    fn _obstack_allocated_p(thread: *mut Thread, h: Ptr, object: Ptr) -> c_int {
        let mut chunk = load(h, CHUNK);
        while !chunk.ptr.is_null() && !holds(chunk, object) {
            chunk = load(chunk, PREV);
        }
        !chunk.ptr.is_null() as c_int
    }

    fn _obstack_memory_used(thread: *mut Thread, h: Ptr) -> c_int {
        let mut total = 0usize;
        let mut chunk = load(h, CHUNK);
        while !chunk.ptr.is_null() {
            total += (load(chunk, LIMIT).ptr as usize).wrapping_sub(chunk.ptr as usize);
            chunk = load(chunk, PREV);
        }
        total as c_int
    }

    fn obstack_printf(thread: *mut Thread, h: Ptr, format_string: Ptr, rest: Rest) -> Thrown<c_int> {
        unsafe { print(thread, h, format_string, Arguments::Call(rest)) }
    }

    fn obstack_vprintf(thread: *mut Thread, h: Ptr, format_string: Ptr, list: Ptr) -> Thrown<c_int> {
        unsafe { print(thread, h, format_string, Arguments::List(list)) }
    }

    fn __obstack_printf_chk(thread: *mut Thread, h: Ptr, flag: c_int, format_string: Ptr, rest: Rest) -> Thrown<c_int> {
        unsafe { print(thread, h, format_string, Arguments::Call(rest)) }
    }

    fn __obstack_vprintf_chk(thread: *mut Thread, h: Ptr, flag: c_int, format_string: Ptr, list: Ptr) -> Thrown<c_int> {
        unsafe { print(thread, h, format_string, Arguments::List(list)) }
    }
}

unsafe extern "C" fn failed_handler_storage(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { failed_handler(me) }
}

unsafe extern "C" fn exit_failure_storage(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { exit_failure(me) }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![
        ("pizlonated__obstack_free", obstack_free::getter as *const ()),
        ("pizlonated_obstack_alloc_failed_handler", failed_handler_storage as *const ()),
        ("pizlonated_obstack_exit_failure", exit_failure_storage as *const ()),
    ]
}
