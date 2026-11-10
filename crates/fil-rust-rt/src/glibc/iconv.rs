//! `<iconv.h>` over the host's. An `iconv_t` is an object standing for the
//! host's descriptor, found by identity; conversions run on copies of the
//! program's buffers, bounded by the lengths it gives.

use std::ffi::{c_char, c_int};
use std::sync::Mutex;

use crate::abi::*;
use crate::natives::natives;
use crate::object::Access;
use crate::ptrs;
use crate::sys::{sys, text};
use crate::view::{self, Bytes};

use super::records::Handles;

/// A host descriptor. It keeps shift state, so one conversion runs at a time.
struct Descriptor(Mutex<libc::iconv_t>);

unsafe impl Send for Descriptor {}
unsafe impl Sync for Descriptor {}

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { libc::iconv_close(*self.0.get_mut().unwrap_or_else(|e| e.into_inner())) };
    }
}

static DESCRIPTORS: Handles<Descriptor> = Handles::new("an iconv_t");

pub fn for_each_root(visit: &mut impl FnMut(*mut Object)) {
    DESCRIPTORS.for_each_root(visit);
}

const FAILED: Ptr = Ptr { ptr: usize::MAX as *mut u8, lower: std::ptr::null_mut() };

fn read_size(at: Ptr) -> usize {
    let bytes = Bytes::exactly(at, WORD_SIZE, Access::Read);
    usize::from_le_bytes(std::array::from_fn(|index| bytes.get(index)))
}

fn write_size(at: Ptr, value: usize) {
    view::write(at, &value.to_le_bytes());
}

natives! {
    fn iconv_open(thread: *mut Thread, to: Ptr, from: Ptr) -> Ptr {
        let (to, from) = unsafe { (text(to), text(from)) };
        let host = unsafe { sys(thread, || libc::iconv_open(to.as_ptr(), from.as_ptr())) };
        if host as usize == usize::MAX {
            return FAILED;
        }
        unsafe { DESCRIPTORS.insert(thread, Descriptor(Mutex::new(host))) }
    }

    fn iconv_close(thread: *mut Thread, handle: Ptr) -> c_int {
        drop(unsafe { DESCRIPTORS.remove(handle) });
        0
    }

    // With no input, resets the shift state, writing what that takes if
    // there's somewhere to.
    fn iconv(thread: *mut Thread, handle: Ptr, inbuf: Ptr, inleft: Ptr, outbuf: Ptr, outleft: Ptr) -> usize {
        let descriptor = DESCRIPTORS.get(handle);
        let start = if inbuf.ptr.is_null() { Ptr::NULL } else { unsafe { ptrs::load(inbuf) } };
        let (input, input_size) = if start.ptr.is_null() {
            (None, 0)
        } else {
            let size = read_size(inleft);
            (Some(Bytes::exactly(start, size, Access::Read).to_vec(size)), size)
        };
        let output = if outbuf.ptr.is_null() { Ptr::NULL } else { unsafe { ptrs::load(outbuf) } };
        let output_size = if output.ptr.is_null() { 0 } else { read_size(outleft) };
        if !output.ptr.is_null() {
            crate::object::check_access(output, output_size, Access::Write);
        }
        let mut converted = vec![0u8; output_size];
        let (result, input_rest, output_rest) = unsafe {
            sys(thread, || {
                let host = descriptor.0.lock().unwrap_or_else(|e| e.into_inner());
                let mut input_at = input.as_ref().map_or(std::ptr::null_mut(), |input| input.as_ptr() as *mut c_char);
                let mut input_rest = input_size;
                let mut output_at = converted.as_mut_ptr().cast::<c_char>();
                let mut output_rest = output_size;
                let result = libc::iconv(
                    *host,
                    if input.is_some() { &mut input_at } else { std::ptr::null_mut() },
                    &mut input_rest,
                    if output.ptr.is_null() { std::ptr::null_mut() } else { &mut output_at },
                    &mut output_rest,
                );
                (result, input_rest, output_rest)
            })
        };
        let written = output_size - output_rest;
        if written > 0 {
            view::write(output, &converted[..written]);
            unsafe { ptrs::store(thread, outbuf, output.with_ptr(output.ptr.wrapping_add(written))) };
            write_size(outleft, output_rest);
        }
        if input.is_some() {
            let consumed = input_size - input_rest;
            unsafe { ptrs::store(thread, inbuf, start.with_ptr(start.ptr.wrapping_add(consumed))) };
            write_size(inleft, input_rest);
        }
        result
    }
}
