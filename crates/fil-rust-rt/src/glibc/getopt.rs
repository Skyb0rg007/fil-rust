//! `getopt`, `getopt_long` and `getopt_long_only`, ported from glibc's
//! `posix/getopt.c`, so options are parsed and `argv` permuted exactly as
//! there. They work on the program's own `argv`: `optarg` and the scan
//! position point into its strings, and permuting moves its pointers.
//!
//! `optind`, `opterr`, `optopt` and `optarg` are variables the program reads
//! and writes; the scan position lives in a kept object, so the collector
//! sees what it points at.

use std::ffi::c_int;
use std::io::Write;
use std::sync::Mutex;

use crate::abi::*;
use crate::natives::natives;
use crate::object::{self, Access};
use crate::view::Bytes;
use crate::{ptrs, view};

type Cell = Mutex<Option<(usize, usize)>>;

static OPTIND: Cell = Mutex::new(None);
static OPTERR: Cell = Mutex::new(None);
static OPTOPT: Cell = Mutex::new(None);
static OPTARG: Cell = Mutex::new(None);
static NEXTCHAR: Cell = Mutex::new(None);

/// A variable's storage, made with `initial` the first time.
unsafe fn variable(me: *mut Thread, cell: &'static Cell, initial: c_int) -> Ptr {
    let made = cell.lock().unwrap_or_else(|e| e.into_inner()).is_some();
    let storage = unsafe { super::static_storage(me, cell, WORD_SIZE) };
    if !made {
        view::write(storage, &initial.to_le_bytes());
    }
    storage
}

fn read_int(storage: Ptr) -> c_int {
    let bytes = Bytes::exactly(storage, 4, Access::Read);
    c_int::from_le_bytes(std::array::from_fn(|index| bytes.get(index)))
}

fn write_int(storage: Ptr, value: c_int) {
    view::write(storage, &value.to_le_bytes());
}

unsafe extern "C" fn optind_storage(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { variable(me, &OPTIND, 1) }
}

unsafe extern "C" fn opterr_storage(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { variable(me, &OPTERR, 1) }
}

unsafe extern "C" fn optopt_storage(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { variable(me, &OPTOPT, b'?' as c_int) }
}

unsafe extern "C" fn optarg_storage(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { variable(me, &OPTARG, 0) }
}

#[derive(Clone, Copy, PartialEq)]
enum Ordering {
    RequireOrder,
    Permute,
    ReturnInOrder,
}

/// glibc's `_getopt_data`, but for `optind` and friends, which are the
/// program's variables, and `nextchar`, which is in a kept object.
struct Data {
    initialized: bool,
    /// What `optopt` is set to after each call, as glibc copies its own.
    optopt: c_int,
    first_nonopt: c_int,
    last_nonopt: c_int,
    ordering: Ordering,
}

static DATA: Mutex<Data> = Mutex::new(Data { initialized: false, optopt: 0, first_nonopt: 0, last_nonopt: 0, ordering: Ordering::Permute });

/// `struct option`: name, `has_arg`, flag, val; 32 bytes.
struct LongOption {
    name: Vec<u8>,
    has_arg: c_int,
    flag: Ptr,
    val: c_int,
}

unsafe fn long_options(options: Ptr) -> Vec<LongOption> {
    let mut found = Vec::new();
    if options.ptr.is_null() {
        return found;
    }
    let mut at = options;
    loop {
        object::check_access(at, 32, Access::Read);
        let name = unsafe { ptrs::load(at) };
        if name.ptr.is_null() {
            break;
        }
        let ints = Bytes::exactly(at, 32, Access::Read);
        let int = |offset: usize| c_int::from_le_bytes(std::array::from_fn(|index| ints.get(offset + index)));
        found.push(LongOption { name: view::c_string(name), has_arg: int(8), flag: unsafe { ptrs::load(at.with_ptr(at.ptr.add(16))) }, val: int(24) });
        at = at.with_ptr(unsafe { at.ptr.add(32) });
    }
    found
}

/// One call's view of the state: the program's variables, `argv`, and the
/// scan position.
struct Scan<'a> {
    me: *mut Thread,
    data: &'a mut Data,
    argc: c_int,
    argv: Ptr,
    optind: Ptr,
    optarg: Ptr,
    nextchar: Ptr,
    print_errors: bool,
}

impl Scan<'_> {
    fn element_slot(&self, index: c_int) -> Ptr {
        let offset = (index as usize).checked_mul(WORD_SIZE).unwrap();
        self.argv.with_ptr(self.argv.ptr.wrapping_add(offset))
    }

    fn element(&self, index: c_int) -> Ptr {
        unsafe { ptrs::load(self.element_slot(index)) }
    }

    fn element_bytes(&self, index: c_int) -> Vec<u8> {
        view::c_string(self.element(index))
    }

    fn optind(&self) -> c_int {
        read_int(self.optind)
    }

    fn set_optind(&self, value: c_int) {
        write_int(self.optind, value);
    }

    fn set_optopt(&mut self, value: c_int) {
        self.data.optopt = value;
    }

    fn set_optarg(&self, value: Ptr) {
        unsafe { ptrs::store(self.me, self.optarg, value) };
    }

    fn nextchar(&self) -> Ptr {
        unsafe { ptrs::load(self.nextchar) }
    }

    fn set_nextchar(&self, value: Ptr) {
        unsafe { ptrs::store(self.me, self.nextchar, value) };
    }

    /// The bytes at `nextchar`, up to the terminator.
    fn nextchar_bytes(&self) -> Vec<u8> {
        let at = self.nextchar();
        if at.ptr.is_null() { Vec::new() } else { view::c_string(at) }
    }

    fn advance(&self, at: Ptr, count: usize) -> Ptr {
        at.with_ptr(at.ptr.wrapping_add(count))
    }

    fn program(&self) -> String {
        String::from_utf8_lossy(&self.element_bytes(0)).into_owned()
    }

    fn complain(&self, message: String) {
        if self.print_errors {
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().write_all(message.as_bytes());
        }
    }

    fn nonoption(&self, index: c_int) -> bool {
        let element = self.element_bytes(index);
        element.first() != Some(&b'-') || element.len() == 1
    }

    fn exchange(&mut self) {
        let mut bottom = self.data.first_nonopt;
        let middle = self.data.last_nonopt;
        let mut top = self.optind();
        let swap = |a: c_int, b: c_int| {
            let (x, y) = (self.element(a), self.element(b));
            unsafe {
                ptrs::store(self.me, self.element_slot(a), y);
                ptrs::store(self.me, self.element_slot(b), x);
            }
        };
        let middle_fixed = middle;
        while top > middle_fixed && middle_fixed > bottom {
            if top - middle_fixed > middle_fixed - bottom {
                let length = middle_fixed - bottom;
                for index in 0..length {
                    swap(bottom + index, top - (middle_fixed - bottom) + index);
                }
                top -= length;
            } else {
                let length = top - middle_fixed;
                for index in 0..length {
                    swap(bottom + index, middle_fixed + index);
                }
                bottom += length;
            }
        }
        self.data.first_nonopt += self.optind() - self.data.last_nonopt;
        self.data.last_nonopt = self.optind();
    }

    fn process_long_option(&mut self, optstring: &[u8], options: &[LongOption], longind: Ptr, long_only: bool, prefix: &str) -> c_int {
        let current = self.nextchar_bytes();
        let name_end = current.iter().position(|&byte| byte == b'=').unwrap_or(current.len());
        let name = &current[..name_end];
        let mut found = options.iter().position(|option| option.name == name);
        if found.is_none() {
            let mut first: Option<usize> = None;
            let mut ambiguous: Vec<usize> = Vec::new();
            for (index, option) in options.iter().enumerate() {
                if !option.name.starts_with(name) {
                    continue;
                }
                match first {
                    None => first = Some(index),
                    Some(chosen) => {
                        let other = &options[chosen];
                        if long_only || other.has_arg != option.has_arg || other.flag != option.flag || other.val != option.val {
                            if ambiguous.is_empty() {
                                ambiguous.push(chosen);
                            }
                            ambiguous.push(index);
                        }
                    }
                }
            }
            if !ambiguous.is_empty() {
                let mut message = format!("{}: option '{prefix}{}' is ambiguous; possibilities:", self.program(), String::from_utf8_lossy(&current));
                for index in ambiguous {
                    message.push_str(&format!(" '{prefix}{}'", String::from_utf8_lossy(&options[index].name)));
                }
                message.push('\n');
                self.complain(message);
                let at = self.nextchar();
                self.set_nextchar(self.advance(at, current.len()));
                self.set_optind(self.optind() + 1);
                self.set_optopt(0);
                return b'?' as c_int;
            }
            found = first;
        }
        let Some(index) = found else {
            let element = self.element_bytes(self.optind());
            if !long_only || element.get(1) == Some(&b'-') || current.first().is_none_or(|first| !optstring.contains(first)) {
                self.complain(format!("{}: unrecognized option '{prefix}{}'\n", self.program(), String::from_utf8_lossy(&current)));
                self.set_nextchar(Ptr::NULL);
                self.set_optind(self.optind() + 1);
                self.set_optopt(0);
                return b'?' as c_int;
            }
            return -1;
        };
        let option = &options[index];
        let value_at = self.advance(self.nextchar(), name_end + 1);
        self.set_optind(self.optind() + 1);
        self.set_nextchar(Ptr::NULL);
        if name_end < current.len() {
            if option.has_arg != 0 {
                self.set_optarg(value_at);
            } else {
                self.complain(format!("{}: option '{prefix}{}' doesn't allow an argument\n", self.program(), String::from_utf8_lossy(&option.name)));
                self.set_optopt(option.val);
                return b'?' as c_int;
            }
        } else if option.has_arg == 1 {
            if self.optind() < self.argc {
                let index = self.optind();
                self.set_optarg(self.element(index));
                self.set_optind(index + 1);
            } else {
                self.complain(format!("{}: option '{prefix}{}' requires an argument\n", self.program(), String::from_utf8_lossy(&option.name)));
                self.set_optopt(option.val);
                return if optstring.first() == Some(&b':') { b':' } else { b'?' } as c_int;
            }
        }
        if !longind.ptr.is_null() {
            write_int(longind, index as c_int);
        }
        if !option.flag.ptr.is_null() {
            object::check_access(option.flag, 4, Access::Write);
            write_int(option.flag, option.val);
            return 0;
        }
        option.val
    }

    fn initialize<'o>(&mut self, optstring: &'o [u8], posixly_correct: bool) -> &'o [u8] {
        if self.optind() == 0 {
            self.set_optind(1);
        }
        self.data.first_nonopt = self.optind();
        self.data.last_nonopt = self.optind();
        self.set_nextchar(Ptr::NULL);
        let mut optstring = optstring;
        match optstring.first() {
            Some(b'-') => {
                self.data.ordering = Ordering::ReturnInOrder;
                optstring = &optstring[1..];
            }
            Some(b'+') => {
                self.data.ordering = Ordering::RequireOrder;
                optstring = &optstring[1..];
            }
            _ if posixly_correct || std::env::var_os("POSIXLY_CORRECT").is_some() => self.data.ordering = Ordering::RequireOrder,
            _ => self.data.ordering = Ordering::Permute,
        }
        self.data.initialized = true;
        optstring
    }

    fn run(&mut self, optstring: &[u8], options: Option<&[LongOption]>, longind: Ptr, long_only: bool, posixly_correct: bool) -> c_int {
        if self.argc < 1 {
            return -1;
        }
        self.set_optarg(Ptr::NULL);
        let optstring = if self.optind() == 0 || !self.data.initialized {
            self.initialize(optstring, posixly_correct)
        } else if matches!(optstring.first(), Some(b'-' | b'+')) {
            &optstring[1..]
        } else {
            optstring
        };
        if optstring.first() == Some(&b':') {
            self.print_errors = false;
        }
        if self.nextchar_bytes().is_empty() {
            if self.data.last_nonopt > self.optind() {
                self.data.last_nonopt = self.optind();
            }
            if self.data.first_nonopt > self.optind() {
                self.data.first_nonopt = self.optind();
            }
            if self.data.ordering == Ordering::Permute {
                if self.data.first_nonopt != self.data.last_nonopt && self.data.last_nonopt != self.optind() {
                    self.exchange();
                } else if self.data.last_nonopt != self.optind() {
                    self.data.first_nonopt = self.optind();
                }
                while self.optind() < self.argc && self.nonoption(self.optind()) {
                    self.set_optind(self.optind() + 1);
                }
                self.data.last_nonopt = self.optind();
            }
            if self.optind() != self.argc && self.element_bytes(self.optind()) == b"--" {
                self.set_optind(self.optind() + 1);
                if self.data.first_nonopt != self.data.last_nonopt && self.data.last_nonopt != self.optind() {
                    self.exchange();
                } else if self.data.first_nonopt == self.data.last_nonopt {
                    self.data.first_nonopt = self.optind();
                }
                self.data.last_nonopt = self.argc;
                self.set_optind(self.argc);
            }
            if self.optind() == self.argc {
                if self.data.first_nonopt != self.data.last_nonopt {
                    self.set_optind(self.data.first_nonopt);
                }
                return -1;
            }
            if self.nonoption(self.optind()) {
                if self.data.ordering == Ordering::RequireOrder {
                    return -1;
                }
                let index = self.optind();
                self.set_optarg(self.element(index));
                self.set_optind(index + 1);
                return 1;
            }
            let element = self.element_bytes(self.optind());
            let element_ptr = self.element(self.optind());
            if let Some(options) = options {
                if element.get(1) == Some(&b'-') {
                    self.set_nextchar(self.advance(element_ptr, 2));
                    return self.process_long_option(optstring, options, longind, long_only, "--");
                }
                if long_only && (element.len() > 2 || !optstring.contains(&element[1])) {
                    self.set_nextchar(self.advance(element_ptr, 1));
                    let code = self.process_long_option(optstring, options, longind, long_only, "-");
                    if code != -1 {
                        return code;
                    }
                }
            }
            self.set_nextchar(self.advance(element_ptr, 1));
        }
        let at = self.nextchar();
        let rest = self.nextchar_bytes();
        let c = rest[0];
        self.set_nextchar(self.advance(at, 1));
        let after = &rest[1..];
        if after.is_empty() {
            self.set_optind(self.optind() + 1);
        }
        let spec = optstring.iter().position(|&byte| byte == c).filter(|_| c != b':' && c != b';');
        let Some(spec) = spec else {
            self.complain(format!("{}: invalid option -- '{}'\n", self.program(), c as char));
            self.set_optopt(c as c_int);
            return b'?' as c_int;
        };
        let takes = optstring.get(spec + 1) == Some(&b':');
        let optional = takes && optstring.get(spec + 2) == Some(&b':');
        if c == b'W' && optstring.get(spec + 1) == Some(&b';') && let Some(options) = options {
            let value = if !after.is_empty() {
                self.nextchar()
            } else if self.optind() == self.argc {
                self.complain(format!("{}: option requires an argument -- '{}'\n", self.program(), c as char));
                self.set_optopt(c as c_int);
                return if optstring.first() == Some(&b':') { b':' } else { b'?' } as c_int;
            } else {
                self.element(self.optind())
            };
            self.set_nextchar(value);
            self.set_optarg(Ptr::NULL);
            return self.process_long_option(optstring, options, longind, false, "-W ");
        }
        if takes {
            if optional {
                if !after.is_empty() {
                    self.set_optarg(self.nextchar());
                    self.set_optind(self.optind() + 1);
                } else {
                    self.set_optarg(Ptr::NULL);
                }
                self.set_nextchar(Ptr::NULL);
            } else {
                let mut result = c as c_int;
                if !after.is_empty() {
                    self.set_optarg(self.nextchar());
                    self.set_optind(self.optind() + 1);
                } else if self.optind() == self.argc {
                    self.complain(format!("{}: option requires an argument -- '{}'\n", self.program(), c as char));
                    self.set_optopt(c as c_int);
                    result = if optstring.first() == Some(&b':') { b':' } else { b'?' } as c_int;
                } else {
                    let index = self.optind();
                    self.set_optarg(self.element(index));
                    self.set_optind(index + 1);
                }
                self.set_nextchar(Ptr::NULL);
                return result;
            }
        }
        c as c_int
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn getopt_internal(me: *mut Thread, argc: c_int, argv: Ptr, optstring: Ptr, options: Option<Ptr>, longind: Ptr, long_only: bool, posixly_correct: bool) -> c_int {
    let optstring = view::c_string(optstring);
    let options = options.map(|options| unsafe { long_options(options) });
    if argc > 0 {
        object::check_access(argv, crate::sys::array_size(WORD_SIZE, argc as usize), Access::Write);
    }
    let (optind, opterr, optopt, optarg, nextchar) = unsafe {
        (variable(me, &OPTIND, 1), variable(me, &OPTERR, 1), variable(me, &OPTOPT, b'?' as c_int), variable(me, &OPTARG, 0), variable(me, &NEXTCHAR, 0))
    };
    // Not held across anything that can collect: the scan only loads,
    // stores and copies.
    let mut data = DATA.lock().unwrap_or_else(|e| e.into_inner());
    let mut scan = Scan { me, data: &mut data, argc, argv, optind, optarg, nextchar, print_errors: read_int(opterr) != 0 };
    let result = scan.run(&optstring, options.as_deref(), longind, long_only, posixly_correct);
    write_int(optopt, data.optopt);
    result
}

natives! {
    fn getopt(thread: *mut Thread, argc: c_int, argv: Ptr, optstring: Ptr) -> c_int {
        unsafe { getopt_internal(thread, argc, argv, optstring, None, Ptr::NULL, false, false) }
    }

    fn __posix_getopt(thread: *mut Thread, argc: c_int, argv: Ptr, optstring: Ptr) -> c_int {
        unsafe { getopt_internal(thread, argc, argv, optstring, None, Ptr::NULL, false, true) }
    }

    fn getopt_long(thread: *mut Thread, argc: c_int, argv: Ptr, optstring: Ptr, options: Ptr, longind: Ptr) -> c_int {
        unsafe { getopt_internal(thread, argc, argv, optstring, Some(options), longind, false, false) }
    }

    fn getopt_long_only(thread: *mut Thread, argc: c_int, argv: Ptr, optstring: Ptr, options: Ptr, longind: Ptr) -> c_int {
        unsafe { getopt_internal(thread, argc, argv, optstring, Some(options), longind, true, false) }
    }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![
        ("pizlonated_optind", optind_storage as *const ()),
        ("pizlonated_opterr", opterr_storage as *const ()),
        ("pizlonated_optopt", optopt_storage as *const ()),
        ("pizlonated_optarg", optarg_storage as *const ()),
    ]
}
