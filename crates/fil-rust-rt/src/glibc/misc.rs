//! Smaller pieces of glibc: path names, temporary files, random numbers,
//! process odds and ends, and the variables that go with them. Most are the
//! host's, on copies.

use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong};

use crate::abi::*;
use crate::memops;
use crate::natives::{Rest, natives};
use crate::object::{self, Access};
use crate::sys::{maybe_in, one_out, plain, sys, text};
use crate::view::{self, Bytes};

use super::{interned, set_errno};

/// `path` with a terminator written at `at`, which is inside it.
fn cut(path: Ptr, at: usize) {
    view::write(path.with_ptr(path.ptr.wrapping_add(at)), &[0]);
}

/// Edits a copy of the template at `template` with the host's `make`, which
/// replaces its `X`s, and writes the result back if `make` worked.
unsafe fn from_template<R>(thread: *mut Thread, template: Ptr, make: impl FnOnce(*mut c_char) -> R, worked: impl FnOnce(&R) -> bool) -> R {
    let mut copy = view::c_string(template);
    copy.push(0);
    object::check_access(template, copy.len(), Access::Write);
    let result = unsafe { sys(thread, || make(copy.as_mut_ptr().cast())) };
    if worked(&result) {
        view::write(template, &copy);
    }
    result
}

/// Fills `buffer` from the kernel's random source.
fn random_bytes(buffer: &mut [u8]) {
    let mut filled = 0;
    while filled < buffer.len() {
        let result = unsafe { libc::getrandom(buffer[filled..].as_mut_ptr().cast(), buffer.len() - filled, 0) };
        if result < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            crate::failure::internal_panic(format_args!("getrandom failed: {}", std::io::Error::last_os_error()));
        }
        filled += result as usize;
    }
}

fn random_u32() -> u32 {
    let mut bytes = [0; 4];
    random_bytes(&mut bytes);
    u32::from_ne_bytes(bytes)
}

/// The three 16-bit words the `*rand48` functions keep their state in.
fn read_words(at: Ptr, count: usize) -> Vec<u16> {
    let bytes = Bytes::exactly(at, count * 2, Access::Read);
    (0..count).map(|index| u16::from_le_bytes([bytes.get(index * 2), bytes.get(index * 2 + 1)])).collect()
}

fn write_words(at: Ptr, words: &[u16]) {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    view::write(at, &bytes);
}

/// A host `*rand48` call on a copy of the state at `state`.
fn with_state<R>(state: Ptr, call: impl FnOnce(*mut libc::c_ushort) -> R) -> R {
    let mut words = read_words(state, 3);
    object::check_access(state, 6, Access::Write);
    let result = call(words.as_mut_ptr());
    write_words(state, &words);
    result
}

static SEED48: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);

unsafe extern "C" {
    fn strverscmp(a: *const c_char, b: *const c_char) -> c_int;
    fn rpmatch(response: *const c_char) -> c_int;
    fn gnu_get_libc_version() -> *const c_char;
    fn gnu_get_libc_release() -> *const c_char;
    fn euidaccess(path: *const c_char, mode: c_int) -> c_int;
    fn getdtablesize() -> c_int;
    fn mktemp(template: *mut c_char) -> *mut c_char;
    fn timespec_get(time: *mut libc::timespec, base: c_int) -> c_int;
    fn timespec_getres(time: *mut libc::timespec, base: c_int) -> c_int;
    fn rand_r(seed: *mut c_uint) -> c_int;
    fn random() -> c_long;
    fn srandom(seed: c_uint);
}

natives! {
    // POSIX's, which may write a terminator into `path`.
    fn dirname(thread: *mut Thread, path: Ptr) -> Ptr {
        if path.ptr.is_null() {
            return unsafe { interned(thread, b".") };
        }
        let bytes = view::c_string(path);
        let Some(mut slash) = bytes.iter().rposition(|&byte| byte == b'/') else {
            return unsafe { interned(thread, b".") };
        };
        // Trailing slashes don't count.
        if slash != 0 && slash + 1 == bytes.len() {
            let mut end = slash;
            while end != 0 && bytes[end - 1] == b'/' {
                end -= 1;
            }
            if end != 0 {
                match bytes[..end].iter().rposition(|&byte| byte == b'/') {
                    Some(found) => slash = found,
                    None => return unsafe { interned(thread, b".") },
                }
            }
        }
        let mut end = slash;
        while end != 0 && bytes[end - 1] == b'/' {
            end -= 1;
        }
        // Slashes only at the start: two stay, as POSIX lets them mean
        // something; otherwise one.
        let at = if end == 0 { if slash == 1 { 2 } else { 1 } } else { end };
        cut(path, at);
        path
    }

    // POSIX's, which may write over a trailing slash in `path`.
    fn __xpg_basename(thread: *mut Thread, path: Ptr) -> Ptr {
        if path.ptr.is_null() {
            return unsafe { interned(thread, b".") };
        }
        let bytes = view::c_string(path);
        if bytes.is_empty() {
            return unsafe { interned(thread, b".") };
        }
        let Some(slash) = bytes.iter().rposition(|&byte| byte == b'/') else { return path };
        let at = |index: usize| path.with_ptr(path.ptr.wrapping_add(index));
        if slash + 1 < bytes.len() {
            return at(slash + 1);
        }
        let mut end = slash;
        while end > 0 && bytes[end - 1] == b'/' {
            end -= 1;
        }
        if end == 0 {
            // Only slashes: the last of them.
            return at(bytes.len() - 1);
        }
        cut(path, end);
        let start = bytes[..end].iter().rposition(|&byte| byte == b'/').map_or(0, |found| found + 1);
        at(start)
    }

    // GNU's, which only looks.
    fn basename(thread: *mut Thread, path: Ptr) -> Ptr {
        let bytes = view::c_string(path);
        match bytes.iter().rposition(|&byte| byte == b'/') {
            Some(slash) => path.with_ptr(path.ptr.wrapping_add(slash + 1)),
            None => path,
        }
    }

    fn mkstemp(thread: *mut Thread, template: Ptr) -> c_int {
        unsafe { from_template(thread, template, |copy| libc::mkstemp(copy), |&fd| fd >= 0) }
    }

    fn mkostemp(thread: *mut Thread, template: Ptr, flags: c_int) -> c_int {
        unsafe { from_template(thread, template, |copy| libc::mkostemp(copy, flags), |&fd| fd >= 0) }
    }

    fn mkstemps(thread: *mut Thread, template: Ptr, suffix: c_int) -> c_int {
        unsafe { from_template(thread, template, |copy| libc::mkstemps(copy, suffix), |&fd| fd >= 0) }
    }

    fn mkostemps(thread: *mut Thread, template: Ptr, suffix: c_int, flags: c_int) -> c_int {
        unsafe { from_template(thread, template, |copy| libc::mkostemps(copy, suffix, flags), |&fd| fd >= 0) }
    }

    fn mkdtemp(thread: *mut Thread, template: Ptr) -> Ptr {
        let made = unsafe { from_template(thread, template, |copy| !libc::mkdtemp(copy).is_null(), |&made| made) };
        if made { template } else { Ptr::NULL }
    }

    // Only a name: on failure, the template becomes empty.
    fn mktemp(thread: *mut Thread, template: Ptr) -> Ptr {
        unsafe { from_template(thread, template, |copy| mktemp(copy), |_| true) };
        template
    }

    fn rand(thread: *mut Thread) -> c_int {
        unsafe { libc::rand() }
    }

    fn srand(thread: *mut Thread, seed: c_uint) -> () {
        unsafe { libc::srand(seed) }
    }

    fn rand_r(thread: *mut Thread, seed: Ptr) -> c_int {
        let place = one_out::<c_uint>(seed);
        let mut value = unsafe { place.read_unaligned() };
        let result = unsafe { rand_r(&mut value) };
        unsafe { place.write_unaligned(value) };
        result
    }

    fn random(thread: *mut Thread) -> c_long {
        unsafe { random() }
    }

    fn srandom(thread: *mut Thread, seed: c_uint) -> () {
        unsafe { srandom(seed) }
    }

    fn drand48(thread: *mut Thread) -> f64 {
        unsafe { libc::drand48() }
    }

    fn erand48(thread: *mut Thread, state: Ptr) -> f64 {
        with_state(state, |words| unsafe { libc::erand48(words) })
    }

    fn lrand48(thread: *mut Thread) -> c_long {
        unsafe { libc::lrand48() }
    }

    fn nrand48(thread: *mut Thread, state: Ptr) -> c_long {
        with_state(state, |words| unsafe { libc::nrand48(words) })
    }

    fn mrand48(thread: *mut Thread) -> c_long {
        unsafe { libc::mrand48() }
    }

    fn jrand48(thread: *mut Thread, state: Ptr) -> c_long {
        with_state(state, |words| unsafe { libc::jrand48(words) })
    }

    fn srand48(thread: *mut Thread, seed: c_long) -> () {
        unsafe { libc::srand48(seed) }
    }

    // The previous state, in storage of the libc's own.
    fn seed48(thread: *mut Thread, seed: Ptr) -> Ptr {
        let mut words = read_words(seed, 3);
        let old = unsafe { libc::seed48(words.as_mut_ptr()) };
        let old = unsafe { std::slice::from_raw_parts(old, 3) }.to_vec();
        let storage = unsafe { crate::glibc::static_storage(thread, &SEED48, 6) };
        write_words(storage, &old);
        storage
    }

    fn lcong48(thread: *mut Thread, parameters: Ptr) -> () {
        let mut words = read_words(parameters, 7);
        unsafe { libc::lcong48(words.as_mut_ptr()) }
    }

    fn arc4random(thread: *mut Thread) -> u32 {
        random_u32()
    }

    fn arc4random_buf(thread: *mut Thread, buffer: Ptr, size: usize) -> () {
        object::check_access(buffer, size, Access::Write);
        let mut bytes = vec![0; size];
        random_bytes(&mut bytes);
        view::write(buffer, &bytes);
    }

    // Without bias: values from the uneven last stretch are drawn again.
    fn arc4random_uniform(thread: *mut Thread, bound: u32) -> u32 {
        if bound < 2 {
            return 0;
        }
        let least = bound.wrapping_neg() % bound;
        loop {
            let value = random_u32();
            if value >= least {
                return value % bound;
            }
        }
    }

    fn getentropy(thread: *mut Thread, buffer: Ptr, size: usize) -> c_int {
        if size > 256 {
            unsafe { set_errno(thread, libc::EIO) };
            return -1;
        }
        object::check_access(buffer, size, Access::Write);
        let mut bytes = vec![0; size];
        random_bytes(&mut bytes);
        view::write(buffer, &bytes);
        0
    }

    fn memset_explicit(thread: *mut Thread, dst: Ptr, value: c_int, count: usize) -> Ptr {
        unsafe { memops::set_memory(dst, value as u32, count) };
        dst
    }

    fn strverscmp(thread: *mut Thread, a: Ptr, b: Ptr) -> c_int {
        let (a, b) = unsafe { (text(a), text(b)) };
        unsafe { strverscmp(a.as_ptr(), b.as_ptr()) }
    }

    fn rpmatch(thread: *mut Thread, response: Ptr) -> c_int {
        let response = unsafe { text(response) };
        unsafe { rpmatch(response.as_ptr()) }
    }

    fn gnu_get_libc_version(thread: *mut Thread) -> Ptr {
        unsafe { interned(thread, CStr::from_ptr(gnu_get_libc_version()).to_bytes()) }
    }

    fn gnu_get_libc_release(thread: *mut Thread) -> Ptr {
        unsafe { interned(thread, CStr::from_ptr(gnu_get_libc_release()).to_bytes()) }
    }

    fn killpg(thread: *mut Thread, group: c_int, signal: c_int) -> c_int {
        unsafe { sys(thread, || libc::killpg(group, signal)) }
    }

    fn utime(thread: *mut Thread, path: Ptr, times: Ptr) -> c_int {
        let path = unsafe { text(path) };
        let times = maybe_in::<libc::utimbuf>(times);
        unsafe { sys(thread, || libc::utime(path.as_ptr(), times)) }
    }

    fn sync_file_range(thread: *mut Thread, fd: c_int, offset: i64, size: i64, flags: c_uint) -> c_int {
        unsafe { sys(thread, || libc::sync_file_range(fd, offset, size, flags)) }
    }

    // A number, never a pointer: an entry that points somewhere comes back
    // without the capability to look there.
    fn getauxval(thread: *mut Thread, kind: c_ulong) -> c_ulong {
        unsafe { sys(thread, || libc::getauxval(kind)) }
    }

    fn getdtablesize(thread: *mut Thread) -> c_int {
        unsafe { getdtablesize() }
    }

    fn nice(thread: *mut Thread, increment: c_int) -> c_int {
        unsafe { sys(thread, || libc::nice(increment)) }
    }

    fn euidaccess(thread: *mut Thread, path: Ptr, mode: c_int) -> c_int {
        let path = unsafe { text(path) };
        unsafe { sys(thread, || euidaccess(path.as_ptr(), mode)) }
    }

    fn canonicalize_file_name(thread: *mut Thread, path: Ptr) -> Ptr {
        let path = unsafe { text(path) };
        let resolved = unsafe {
            sys(thread, || {
                let found = libc::realpath(path.as_ptr(), std::ptr::null_mut());
                if found.is_null() {
                    return None;
                }
                let copy = CStr::from_ptr(found).to_bytes().to_vec();
                libc::free(found.cast());
                Some(copy)
            })
        };
        match resolved {
            Some(resolved) => unsafe { view::new_c_string(thread, &resolved) },
            None => Ptr::NULL,
        }
    }

    fn confstr(thread: *mut Thread, name: c_int, buffer: Ptr, size: usize) -> usize {
        let mut found = vec![0u8; 4096];
        let needed = unsafe { sys(thread, || libc::confstr(name, found.as_mut_ptr().cast(), found.len())) };
        if needed > found.len() {
            found.resize(needed, 0);
            unsafe { plain(thread, || libc::confstr(name, found.as_mut_ptr().cast(), found.len())) };
        }
        if needed > 0 && size > 0 && !buffer.ptr.is_null() {
            let mut text = found[..needed - 1].to_vec();
            text.truncate(size - 1);
            text.push(0);
            object::check_access(buffer, text.len(), Access::Write);
            view::write(buffer, &text);
        }
        needed
    }

    fn timespec_get(thread: *mut Thread, time: Ptr, base: c_int) -> c_int {
        let time = one_out::<libc::timespec>(time);
        unsafe { timespec_get(time, base) }
    }

    fn timespec_getres(thread: *mut Thread, time: Ptr, base: c_int) -> c_int {
        let time = if time.ptr.is_null() { std::ptr::null_mut() } else { one_out::<libc::timespec>(time) };
        unsafe { timespec_getres(time, base) }
    }

    fn lockf(thread: *mut Thread, fd: c_int, command: c_int, size: i64) -> c_int {
        unsafe { sys(thread, || libc::lockf(fd, command, size)) }
    }

    fn wait3(thread: *mut Thread, status: Ptr, options: c_int, usage: Ptr) -> c_int {
        let status = if status.ptr.is_null() { std::ptr::null_mut() } else { one_out::<c_int>(status) };
        let usage = if usage.ptr.is_null() { std::ptr::null_mut() } else { one_out::<libc::rusage>(usage) };
        unsafe { sys(thread, || libc::wait4(-1, status, options, usage)) }
    }

    fn mkfifoat(thread: *mut Thread, fd: c_int, path: Ptr, mode: c_uint) -> c_int {
        let path = unsafe { text(path) };
        unsafe { sys(thread, || libc::mkfifoat(fd, path.as_ptr(), mode)) }
    }

    // The calls whose arguments are only numbers, and a few whose pointers
    // can be checked here. Any other fails by name.
    fn syscall(thread: *mut Thread, number: c_long, rest: Rest) -> c_long {
        let mut rest = rest;
        let mut word = || if rest.has_next() { unsafe { rest.next::<u64>(thread) } } else { 0 };
        match number {
            libc::SYS_gettid | libc::SYS_getpid | libc::SYS_getppid | libc::SYS_getuid | libc::SYS_geteuid
            | libc::SYS_getgid | libc::SYS_getegid | libc::SYS_sched_yield => unsafe { sys(thread, || libc::syscall(number)) },
            libc::SYS_tgkill => {
                let (group, task, signal) = (word(), word(), word());
                unsafe { sys(thread, || libc::syscall(number, group, task, signal)) }
            }
            libc::SYS_pidfd_send_signal => {
                let (fd, signal, info, flags) = (word(), word(), word(), word());
                if info != 0 {
                    crate::failure::missing("syscall(SYS_pidfd_send_signal) with a siginfo");
                }
                unsafe { sys(thread, || libc::syscall(number, fd, signal, 0, flags)) }
            }
            // Not `close` and its kin: descriptors go through the support
            // library, which keeps track of what each is.
            libc::SYS_pidfd_open | libc::SYS_membarrier | libc::SYS_ioprio_get | libc::SYS_ioprio_set => {
                let (a, b, c) = (word(), word(), word());
                unsafe { sys(thread, || libc::syscall(number, a, b, c)) }
            }
            _ => crate::failure::missing(&format!("syscall({number})")),
        }
    }
}

/// `__libc_single_threaded`: never, as far as Fil-C code is to know, since
/// Rust may have started threads it can't see.
unsafe extern "C" fn single_threaded(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { interned(me, &[]) }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![
        ("pizlonated_mkstemp64", mkstemp::getter as *const ()),
        ("pizlonated_mkostemp64", mkostemp::getter as *const ()),
        ("pizlonated_mkstemps64", mkstemps::getter as *const ()),
        ("pizlonated_mkostemps64", mkostemps::getter as *const ()),
        ("pizlonated_eaccess", euidaccess::getter as *const ()),
        ("pizlonated___libc_single_threaded", single_threaded as *const ()),
    ]
}
