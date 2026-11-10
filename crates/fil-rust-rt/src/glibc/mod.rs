//! The glibc flavor's libc, as natives over the host libc and Rust's std.
//!
//! A compiled library imports libc functions and variables as `pizlonated_`
//! getters from `libc.so.6666` and its siblings. `fil-rust-sys` builds
//! stand-ins under those sonames with a slot for every export, and the slots
//! that have a native here get it. The rest fail by name: a function when it's
//! called, a variable when its getter runs.

use std::ffi::c_int;

use crate::abi::*;
use crate::object;
use crate::thread;

mod callbacks;
mod ctype;
mod dir;
mod env;
mod error;
mod formatting;
mod getopt;
mod iconv;
mod intl;
mod locale;
mod misc;
pub(crate) mod math;
mod messages;
mod netdb;
mod obstack;
mod patterns;
pub(crate) mod pthread;
mod records;
pub(crate) mod scanf;
mod stdio;
mod stdlib;
mod signal;
mod spawn;
mod string;
mod terminal;
mod time;
mod unistd;
mod users;
mod varargs;
pub(crate) mod wide;

/// What the libc keeps per thread. It lives in the thread's `ThreadExtra`,
/// which the collector marks, never in a `thread_local!`: registering a
/// thread-local's destructor takes the loader lock, which a constructor may
/// hold while it waits for a collection.
pub struct ThreadState {
    /// The thread's `errno`, made the first time it's needed. It never moves:
    /// `__errno_location` is `const`, so compiled code may keep its address.
    errno: Option<std::ptr::NonNull<Object>>,
    /// What `dlerror` returns next, or null.
    dlerror: Ptr,
    /// Where `strtok` carries on from, or null.
    pub(crate) strtok: Ptr,
    /// The values of `pthread_key_t`s, with the key's generation when set.
    pub(crate) keys: Vec<(u64, Ptr)>,
    /// What `uselocale` set, or null for the global locale.
    pub(crate) locale: Ptr,
    /// The thread's `h_errno`, made the first time it's needed.
    pub(crate) h_errno: Option<std::ptr::NonNull<Object>>,
}

impl Default for ThreadState {
    fn default() -> Self {
        ThreadState { errno: None, dlerror: Ptr::NULL, strtok: Ptr::NULL, keys: Vec::new(), locale: Ptr::NULL, h_errno: None }
    }
}

impl ThreadState {
    /// Calls `visit` on every object here.
    pub fn for_each_object(&self, mut visit: impl FnMut(*mut Object)) {
        for object in [self.errno, self.h_errno].into_iter().flatten() {
            visit(object.as_ptr());
        }
        visit(self.dlerror.object());
        visit(self.strtok.object());
        visit(self.locale.object());
        for &(_, value) in &self.keys {
            visit(value.object());
        }
    }
}

unsafe fn errno_object(me: *mut Thread) -> *mut Object {
    if let Some(errno) = unsafe { thread::extra(me) }.libc.errno {
        return errno.as_ptr();
    }
    let object = unsafe { object::allocate(me, size_of::<c_int>(), 0) };
    unsafe { thread::extra(me) }.libc.errno = std::ptr::NonNull::new(object);
    object
}

/// This thread's `errno`.
pub(crate) unsafe fn errno_location(me: *mut Thread) -> *mut c_int {
    unsafe { Ptr::for_object(errno_object(me)).ptr.cast() }
}

/// Sets this thread's `errno`.
pub unsafe fn set_errno(me: *mut Thread, value: c_int) {
    unsafe { Ptr::for_object(errno_object(me)).ptr.cast::<c_int>().write(value) };
}

/// Hands `dlerror` its next message.
pub unsafe fn set_dlerror(me: *mut Thread, message: &[u8]) {
    let copy = unsafe { crate::object::c_string(me, message) };
    unsafe { thread::extra(me) }.libc.dlerror = copy;
}

/// A read-only copy of `bytes` and a terminator that lives for good, the same
/// one for the same bytes: for strings a libc hands out from static storage,
/// like `strerror`'s and time zone names.
pub(crate) unsafe fn interned(me: *mut Thread, bytes: &[u8]) -> Ptr {
    type Strings = Option<std::collections::HashMap<Vec<u8>, (usize, usize)>>;
    static STRINGS: std::sync::Mutex<Strings> = std::sync::Mutex::new(None);
    let found = |strings: &mut Strings| {
        strings.get_or_insert_with(Default::default).get(bytes).map(|&(ptr, lower)| Ptr { ptr: ptr as *mut u8, lower: lower as *mut u8 })
    };
    if let Some(ptr) = found(&mut *unsafe { thread::lock_entered(me, &STRINGS) }) {
        return ptr;
    }
    let copy = unsafe {
        let object = object::allocate(me, bytes.len() + 1, 0);
        crate::globals::keep(object);
        let copy = Ptr::for_object(object);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), copy.ptr, bytes.len());
        object::make_readonly(object);
        copy
    };
    let mut strings = unsafe { thread::lock_entered(me, &STRINGS) };
    if let Some(ptr) = found(&mut strings) {
        return ptr;
    }
    strings.as_mut().unwrap().insert(bytes.to_vec(), (copy.ptr as usize, copy.lower as usize));
    copy
}

/// The storage behind a libc variable or static buffer, `size` zeroed bytes
/// made the first time and kept for good.
pub(crate) unsafe fn static_storage(me: *mut Thread, cell: &'static std::sync::Mutex<Option<(usize, usize)>>, size: usize) -> Ptr {
    let mut made = unsafe { thread::lock_entered(me, cell) };
    let (ptr, lower) = *made.get_or_insert_with(|| unsafe {
        let object = object::allocate(me, size, 0);
        crate::globals::keep(object);
        let ptr = Ptr::for_object(object);
        (ptr.ptr as usize, ptr.lower as usize)
    });
    Ptr { ptr: ptr as *mut u8, lower: lower as *mut u8 }
}

/// Calls `visit` on every object the libc's global state holds.
pub fn for_each_root(mut visit: impl FnMut(*mut Object)) {
    env::for_each_root(&mut visit);
    callbacks::for_each_root(&mut visit);
    stdio::for_each_root(&mut visit);
    dir::for_each_root(&mut visit);
    pthread::for_each_root(&mut visit);
    patterns::for_each_root(&mut visit);
    iconv::for_each_root(&mut visit);
    spawn::for_each_root(&mut visit);
}

/// A thread Fil-C created is about to finish, its start function having
/// returned.
pub(crate) unsafe fn thread_ending(me: *mut Thread) {
    unsafe { pthread::run_key_destructors(me) };
}

/// Flushes what the process buffers for Fil-C code, before it exits.
pub(crate) unsafe fn flush_all(me: *mut Thread) {
    unsafe { stdio::flush_all(me) };
}

/// Stub slots for every native here, keyed by symbol.
pub fn table() -> Vec<(&'static str, *const ())> {
    let mut table = errno::table();
    table.extend(errno::aliases());
    table.extend(string::table());
    table.extend(string::aliases());
    table.extend(ctype::table());
    table.extend(ctype::aliases());
    table.extend(stdlib::table());
    table.extend(stdlib::aliases());
    table.extend(unistd::aliases());
    table.extend(env::table());
    table.extend(env::aliases());
    table.extend(error::table());
    table.extend(time::table());
    table.extend(time::aliases());
    table.extend(signal::table());
    table.extend(signal::aliases());
    table.extend(callbacks::table());
    table.extend(stdio::table());
    table.extend(stdio::aliases());
    table.extend(dir::table());
    table.extend(dir::aliases());
    table.extend(pthread::table());
    table.extend(pthread::aliases());
    table.extend(locale::table());
    table.extend(locale::aliases());
    table.extend(math::table());
    table.extend(wide::table());
    table.extend(wide::aliases());
    table.extend(scanf::table());
    table.extend(scanf::aliases());
    table.extend(users::table());
    table.extend(users::aliases());
    table.extend(netdb::table());
    table.extend(netdb::aliases());
    table.extend(getopt::table());
    table.extend(getopt::aliases());
    table.extend(intl::table());
    table.extend(intl::aliases());
    table.extend(terminal::table());
    table.extend(terminal::aliases());
    table.extend(patterns::table());
    table.extend(iconv::table());
    table.extend(spawn::table());
    table.extend(spawn::aliases());
    table.extend(misc::table());
    table.extend(misc::aliases());
    table.extend(messages::table());
    table.extend(messages::aliases());
    table.extend(obstack::table());
    table.extend(obstack::aliases());
    let by_name: std::collections::HashMap<&str, *const ()> = table.iter().copied().collect();
    for &(alias, target) in FORWARDS {
        let getter = by_name.get(target).unwrap_or_else(|| panic!("{alias} forwards to {target}, which isn't here"));
        table.push((alias, *getter));
    }
    table
}

macro_rules! forwards {
    ($($alias:literal => $target:literal),* $(,)?) => {
        &[$((concat!("pizlonated_", $alias), concat!("pizlonated_", $target))),*]
    };
}

/// Functions that are others with arguments added at the end, which they
/// ignore: `_FORTIFY_SOURCE`'s checks of a buffer's size as the compiler
/// knew it, which the access checks make moot, and the like.
const FORWARDS: &[(&str, &str)] = forwards! {
    "__read_chk" => "read",
    "__pread_chk" => "pread",
    "__pread64_chk" => "pread64",
    "__readlink_chk" => "readlink",
    "__readlinkat_chk" => "readlinkat",
    "__getcwd_chk" => "getcwd",
    "__gethostname_chk" => "gethostname",
    "__getdomainname_chk" => "getdomainname",
    "__getgroups_chk" => "getgroups",
    "__realpath_chk" => "realpath",
    "__inet_ntop_chk" => "inet_ntop",
    "__inet_pton_chk" => "inet_pton",
    "__poll_chk" => "poll",
    "__ppoll_chk" => "ppoll",
    "__ttyname_r_chk" => "ttyname_r",
    "__getlogin_r_chk" => "getlogin_r",
    "__confstr_chk" => "confstr",
    // Only made when there's no mode to pass.
    "__open_2" => "open",
    "__open64_2" => "open64",
    "__openat_2" => "openat",
    "__openat64_2" => "openat64",
    // `wchar_t` is UTF-32.
    "mbrtoc32" => "mbrtowc",
    "c32rtomb" => "wcrtomb",
    "glob64" => "glob",
    "globfree64" => "globfree",
};

mod errno {
    use super::*;

crate::natives::natives! {
    fn __errno_location(thread: *mut Thread) -> Ptr {
        Ptr::for_object(unsafe { errno_object(thread) })
    }

    fn dlerror(thread: *mut Thread) -> Ptr {
        std::mem::replace(&mut unsafe { thread::extra(thread) }.libc.dlerror, Ptr::NULL)
    }
}

    /// `errno` the variable, which is the thread's.
    unsafe extern "C" fn variable(me: *mut Thread, _: *const Origin) -> Ptr {
        Ptr::for_object(unsafe { errno_object(me) })
    }

    pub fn aliases() -> Vec<(&'static str, *const ())> {
        vec![("pizlonated_errno", variable as *const ())]
    }
}
