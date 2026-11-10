//! `<fnmatch.h>`, `<glob.h>` and `<regex.h>` over the host's, on copies.
//!
//! A compiled `regex_t` is the host's, kept here; the program's `regex_t`
//! holds an object standing for it in its first word, and `re_nsub` where the
//! headers put it. `regexec` finds the host's by that object's identity, so a
//! `regex_t` that was never compiled, or was freed, traps.

use std::ffi::{CStr, c_char, c_int};

use crate::abi::*;
use crate::natives::{Thrown, natives};
use crate::object::{self, Access};
use crate::sys::{plain, text};
use crate::view::{self, Bytes};
use crate::ptrs;

use super::records::{Handles, Record};

/// A host `regex_t`, freed with the last reference.
struct Regex {
    host: Box<libc::regex_t>,
    nosub: bool,
}

unsafe impl Send for Regex {}
unsafe impl Sync for Regex {}

impl Drop for Regex {
    fn drop(&mut self) {
        unsafe { libc::regfree(&mut *self.host) };
    }
}

static REGEXES: Handles<Regex> = Handles::new("a regex_t");

const REGEX_SIZE: usize = 64;
const RE_NSUB: usize = 48;

pub fn for_each_root(visit: &mut impl FnMut(*mut Object)) {
    REGEXES.for_each_root(visit);
}

/// The host's regex for a program's `regex_t`.
fn regex(preg: Ptr) -> std::sync::Arc<Regex> {
    object::check_access(preg, REGEX_SIZE, Access::Read);
    REGEXES.get(unsafe { ptrs::load(preg) })
}

/// `glob_t`: `gl_pathc`, `gl_pathv`, `gl_offs`, `gl_flags`, then five
/// functions for `GLOB_ALTDIRFUNC`; 72 bytes.
const GLOB_SIZE: usize = 72;

fn read_word(at: Ptr, offset: usize) -> u64 {
    let bytes = Bytes::exactly(at.with_ptr(at.ptr.wrapping_add(offset)), 8, Access::Read);
    u64::from_le_bytes(std::array::from_fn(|index| bytes.get(index)))
}

/// What a host `glob` found.
struct Globbed {
    status: c_int,
    paths: Vec<Vec<u8>>,
    flags: c_int,
}

thread_local! {
    // Only set while this thread is inside a host `glob`, which calls back
    // on the same thread. Holds no destructor, so taking it can't touch the
    // loader lock.
    static GLOB_ERRORS: std::cell::Cell<*mut Vec<(Vec<u8>, c_int)>> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

extern "C" fn record_glob_error(path: *const c_char, error: c_int) -> c_int {
    let errors = GLOB_ERRORS.get();
    if !errors.is_null() {
        unsafe { (*errors).push((CStr::from_ptr(path).to_bytes().to_vec(), error)) };
    }
    // Keep going: the program's function decides, afterwards.
    0
}

natives! {
    fn fnmatch(thread: *mut Thread, pattern: Ptr, string: Ptr, flags: c_int) -> c_int {
        let (pattern, string) = unsafe { (text(pattern), text(string)) };
        unsafe { libc::fnmatch(pattern.as_ptr(), string.as_ptr(), flags) }
    }

    // The host's `glob` runs to the end, noting the directories it couldn't
    // read; then the program's error function hears of each, in order. If
    // one asks to stop, or `GLOB_ERR` says to, `glob` reports
    // `GLOB_ABORTED` and leaves `pglob` as it was.
    fn glob(thread: *mut Thread, pattern: Ptr, flags: c_int, errfunc: Ptr, pglob: Ptr) -> Thrown<c_int> {
        if flags & libc::GLOB_ALTDIRFUNC != 0 {
            crate::failure::missing("glob with GLOB_ALTDIRFUNC");
        }
        let pattern = unsafe { text(pattern) };
        object::check_access(pglob, GLOB_SIZE, Access::Write);
        let host_flags = flags & !(libc::GLOB_APPEND | libc::GLOB_DOOFFS | libc::GLOB_ERR);
        let mut errors: Vec<(Vec<u8>, c_int)> = Vec::new();
        let globbed = unsafe {
            plain(thread, || {
                let mut found: libc::glob_t = std::mem::zeroed();
                GLOB_ERRORS.set(&mut errors);
                let status = libc::glob(pattern.as_ptr(), host_flags, Some(record_glob_error), &mut found);
                GLOB_ERRORS.set(std::ptr::null_mut());
                let paths = if found.gl_pathv.is_null() {
                    Vec::new()
                } else {
                    (0..found.gl_pathc).map(|index| CStr::from_ptr(*found.gl_pathv.add(index)).to_bytes().to_vec()).collect()
                };
                let flags = found.gl_flags;
                libc::globfree(&mut found);
                Globbed { status, paths, flags }
            })
        };
        for (path, error) in errors {
            let stop = !errfunc.ptr.is_null() && {
                let path = unsafe { view::new_c_string(thread, &path) };
                let error = Ptr { ptr: error as usize as *mut u8, lower: std::ptr::null_mut() };
                match unsafe { crate::glibc::callbacks::call_back(thread, errfunc, &[path, error]) } {
                    Some(result) => result.ptr as usize as c_int != 0,
                    None => return Thrown::Exception,
                }
            };
            if stop || flags & libc::GLOB_ERR != 0 {
                return Thrown::Value(libc::GLOB_ABORTED);
            }
        }
        if globbed.status != 0 {
            return Thrown::Value(globbed.status);
        }
        // What's already there, for GLOB_APPEND, after the leading nulls
        // GLOB_DOOFFS asks for.
        let offsets = if flags & libc::GLOB_DOOFFS != 0 { read_word(pglob, 16) as usize } else { 0 };
        let old = unsafe { ptrs::load(pglob.with_ptr(pglob.ptr.add(8))) };
        let mut kept = Vec::new();
        if flags & libc::GLOB_APPEND != 0 && !old.ptr.is_null() {
            for index in 0..offsets + read_word(pglob, 0) as usize {
                kept.push(unsafe { ptrs::load(old.with_ptr(old.ptr.wrapping_add(index * WORD_SIZE))) });
            }
        } else {
            kept.resize(offsets, Ptr::NULL);
        }
        let count = kept.len() - offsets + globbed.paths.len();
        let mut vector = Record::new((kept.len() + globbed.paths.len() + 1) * WORD_SIZE);
        for (index, &path) in kept.iter().enumerate() {
            vector.ptr(index * WORD_SIZE, path);
        }
        for (index, path) in globbed.paths.iter().enumerate() {
            vector.ptr((kept.len() + index) * WORD_SIZE, unsafe { view::new_c_string(thread, path) });
        }
        let vector = unsafe { vector.allocate(thread) };
        if flags & libc::GLOB_APPEND != 0 && !old.ptr.is_null() {
            unsafe { object::free(old) };
        }
        // `gl_pathc`, `gl_pathv`, `gl_offs`, `gl_flags`; the functions after
        // them are the program's.
        let mut record = Record::new(32);
        record.i64(0, count as i64).ptr(8, vector).i64(16, offsets as i64);
        record.i32(24, globbed.flags | (flags & (libc::GLOB_APPEND | libc::GLOB_DOOFFS | libc::GLOB_ERR)));
        unsafe { record.write(thread, pglob) };
        Thrown::Value(0)
    }

    fn globfree(thread: *mut Thread, pglob: Ptr) -> () {
        object::check_access(pglob, GLOB_SIZE, Access::Write);
        let count = read_word(pglob, 0) as usize;
        let offsets = read_word(pglob, 16) as usize;
        let vector = unsafe { ptrs::load(pglob.with_ptr(pglob.ptr.add(8))) };
        if vector.ptr.is_null() {
            return;
        }
        for index in 0..count {
            let path = unsafe { ptrs::load(vector.with_ptr(vector.ptr.wrapping_add((offsets + index) * WORD_SIZE))) };
            if !path.ptr.is_null() {
                unsafe { object::free(path) };
            }
        }
        unsafe {
            object::free(vector);
            ptrs::store(thread, pglob.with_ptr(pglob.ptr.add(8)), Ptr::NULL);
        }
    }

    fn regcomp(thread: *mut Thread, preg: Ptr, pattern: Ptr, flags: c_int) -> c_int {
        object::check_access(preg, REGEX_SIZE, Access::Write);
        let pattern = unsafe { text(pattern) };
        let compiled = unsafe {
            plain(thread, || {
                let mut regex: Box<libc::regex_t> = Box::new(std::mem::zeroed());
                match libc::regcomp(&mut *regex, pattern.as_ptr(), flags) {
                    0 => Ok(Regex { host: regex, nosub: flags & libc::REG_NOSUB != 0 }),
                    error => Err(error),
                }
            })
        };
        let regex = match compiled {
            Ok(regex) => regex,
            Err(error) => return error,
        };
        let groups = unsafe { (&*regex.host as *const libc::regex_t).cast::<u8>().add(RE_NSUB).cast::<u64>().read_unaligned() };
        let handle = unsafe { REGEXES.insert(thread, regex) };
        view::write(preg, &[0; REGEX_SIZE]);
        view::write(preg.with_ptr(unsafe { preg.ptr.add(RE_NSUB) }), &groups.to_le_bytes());
        unsafe { ptrs::store(thread, preg, handle) };
        0
    }

    fn regexec(thread: *mut Thread, preg: Ptr, string: Ptr, count: usize, matches: Ptr, flags: c_int) -> c_int {
        let regex = regex(preg);
        let count = if regex.nosub { 0 } else { count };
        // REG_STARTEND takes the bounds from the first match, and the string
        // needn't be terminated there.
        let (string, start) = if flags & libc::REG_STARTEND != 0 {
            let bounds = Bytes::exactly(matches, 8, Access::Read);
            let int = |offset: usize| c_int::from_le_bytes(std::array::from_fn(|index| bounds.get(offset + index)));
            let (start, end) = (int(0), int(4));
            if start < 0 || end < start {
                return libc::REG_NOMATCH;
            }
            (Bytes::exactly(string, end as usize, Access::Read).to_vec(end as usize), start)
        } else {
            (view::c_string(string), 0)
        };
        let mut found = vec![libc::regmatch_t { rm_so: start, rm_eo: string.len() as c_int }; count.max(1)];
        let terminated: Vec<u8> = string.iter().copied().chain([0]).collect();
        let status = unsafe {
            plain(thread, || libc::regexec(&*regex.host, terminated.as_ptr().cast(), count, found.as_mut_ptr(), flags))
        };
        if status == 0 && count > 0 {
            let bytes: Vec<u8> = found[..count].iter().flat_map(|found| found.rm_so.to_le_bytes().into_iter().chain(found.rm_eo.to_le_bytes())).collect();
            object::check_access(matches, bytes.len(), Access::Write);
            view::write(matches, &bytes);
        }
        status
    }

    fn regerror(thread: *mut Thread, code: c_int, preg: Ptr, buffer: Ptr, size: usize) -> usize {
        let mut message = [0 as c_char; 256];
        let needed = unsafe { libc::regerror(code, std::ptr::null(), message.as_mut_ptr(), message.len()) };
        if size > 0 {
            let mut text = unsafe { CStr::from_ptr(message.as_ptr()) }.to_bytes().to_vec();
            text.truncate(size - 1);
            text.push(0);
            object::check_access(buffer, text.len(), Access::Write);
            view::write(buffer, &text);
        }
        needed
    }

    fn regfree(thread: *mut Thread, preg: Ptr) -> () {
        object::check_access(preg, REGEX_SIZE, Access::Write);
        let handle = unsafe { ptrs::load(preg) };
        drop(unsafe { REGEXES.remove(handle) });
        unsafe { ptrs::store(thread, preg, Ptr::NULL) };
    }
}

