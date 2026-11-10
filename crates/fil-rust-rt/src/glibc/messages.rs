//! Messages to standard error and the system log: BSD's `err` and `warn`,
//! glibc's `error`, and `syslog`. Each formats its message here; standard
//! error is the libc's stream, so what's written stays in order with
//! `fprintf(stderr, ...)`.

use std::ffi::{CString, c_int, c_uint};
use std::sync::Mutex;

use crate::abi::*;
use crate::globals;
use crate::natives::{Rest, Thrown, natives};
use crate::object::Access;
use crate::view::{self, Bytes};
use crate::{ptrs, thread};

use super::callbacks::{call_back, exit_process};
use super::error::error_text;
use super::formatting::format;
use super::stdio::report;
use super::varargs::Arguments;

fn short_name() -> Vec<u8> {
    let name = globals::program_name();
    name.rsplit(|&byte| byte == b'/').next().unwrap_or(&[]).to_vec()
}

unsafe fn errno(me: *mut Thread) -> c_int {
    unsafe { *crate::glibc::errno_location(me) }
}

/// `err` and `warn`'s line: the program's short name, the message if there
/// is one, and what `errno` meant if `number` is set.
unsafe fn warning(me: *mut Thread, number: Option<c_int>, message: Ptr, arguments: Arguments) {
    let mut line = short_name();
    line.extend_from_slice(b": ");
    if !message.ptr.is_null() {
        line.extend(unsafe { format(me, message, arguments) });
        if number.is_some() {
            line.extend_from_slice(b": ");
        }
    }
    if let Some(number) = number {
        line.extend(error_text(number));
    }
    line.push(b'\n');
    unsafe { report(me, line) };
}

type Cell = Mutex<Option<(usize, usize)>>;

static MESSAGE_COUNT: Cell = Mutex::new(None);
static ONE_PER_LINE: Cell = Mutex::new(None);
static PRINT_PROGNAME: Cell = Mutex::new(None);
static LAST_LINE: Mutex<Option<(Vec<u8>, c_uint)>> = Mutex::new(None);

unsafe fn variable(me: *mut Thread, cell: &'static Cell) -> Ptr {
    unsafe { crate::glibc::static_storage(me, cell, WORD_SIZE) }
}

fn read_int(storage: Ptr) -> c_int {
    let bytes = Bytes::exactly(storage, 4, Access::Read);
    c_int::from_le_bytes(std::array::from_fn(|index| bytes.get(index)))
}

/// `error` and `error_at_line`: the program's name, or what the program's
/// `error_print_progname` prints instead, then the place if there is one,
/// the message, and what `number` means if it's set; then `exit` if
/// `status` is set.
unsafe fn report_error(me: *mut Thread, status: c_int, number: c_int, place: Option<(Vec<u8>, c_uint)>, message: Ptr, arguments: Arguments) -> Thrown<()> {
    let printer = unsafe { ptrs::load(variable(me, &PRINT_PROGNAME)) };
    let mut line = Vec::new();
    if printer.ptr.is_null() {
        line.extend(globals::program_name());
        line.push(b':');
        if place.is_none() {
            line.push(b' ');
        }
    } else {
        unsafe { report(me, Vec::new()) };
        if unsafe { call_back(me, printer, &[]) }.is_none() {
            return Thrown::Exception;
        }
    }
    if let Some((file, number)) = &place {
        line.extend_from_slice(file);
        line.extend_from_slice(format!(":{number}: ").as_bytes());
    }
    line.extend(unsafe { format(me, message, arguments) });
    if number != 0 {
        line.extend_from_slice(b": ");
        line.extend(error_text(number));
    }
    line.push(b'\n');
    unsafe { report(me, line) };
    let count = variable_count(me);
    view::write(count, &(read_int(count) as c_uint).wrapping_add(1).to_le_bytes());
    if status != 0 {
        unsafe { exit_process(me, status) };
    }
    Thrown::Value(())
}

fn variable_count(me: *mut Thread) -> Ptr {
    unsafe { variable(me, &MESSAGE_COUNT) }
}

/// Whether `error_at_line` should say anything about `file` and `line`,
/// which it doesn't twice in a row if `error_one_per_line` is set.
unsafe fn first_at(me: *mut Thread, file: &[u8], line: c_uint) -> bool {
    if read_int(unsafe { variable(me, &ONE_PER_LINE) }) == 0 {
        return true;
    }
    let mut last = unsafe { thread::lock_entered(me, &LAST_LINE) };
    if last.as_ref().is_some_and(|(last_file, last_line)| *last_file == file && *last_line == line) {
        return false;
    }
    *last = Some((file.to_vec(), line));
    true
}

unsafe fn error_at(me: *mut Thread, status: c_int, number: c_int, file: Ptr, line: c_uint, message: Ptr, arguments: Arguments) -> Thrown<()> {
    let file = if file.ptr.is_null() { Vec::new() } else { view::c_string(file) };
    if !unsafe { first_at(me, &file, line) } {
        return Thrown::Value(());
    }
    unsafe { report_error(me, status, number, Some((file, line)), message, arguments) }
}

/// The identity the host's `openlog` was given, which it keeps a pointer to.
static IDENT: Mutex<Option<CString>> = Mutex::new(None);

unsafe fn log(me: *mut Thread, priority: c_int, message: Ptr, arguments: Arguments) {
    let mut text = unsafe { format(me, message, arguments) };
    text.retain(|&byte| byte != 0);
    let text = CString::new(text).unwrap();
    unsafe { crate::sys::plain(me, || libc::syslog(priority, c"%s".as_ptr(), text.as_ptr())) };
}

natives! {
    fn err(thread: *mut Thread, status: c_int, message: Ptr, rest: Rest) -> () {
        let number = unsafe { errno(thread) };
        unsafe {
            warning(thread, Some(number), message, Arguments::Call(rest));
            exit_process(thread, status)
        }
    }

    fn verr(thread: *mut Thread, status: c_int, message: Ptr, list: Ptr) -> () {
        let number = unsafe { errno(thread) };
        unsafe {
            warning(thread, Some(number), message, Arguments::List(list));
            exit_process(thread, status)
        }
    }

    fn errx(thread: *mut Thread, status: c_int, message: Ptr, rest: Rest) -> () {
        unsafe {
            warning(thread, None, message, Arguments::Call(rest));
            exit_process(thread, status)
        }
    }

    fn verrx(thread: *mut Thread, status: c_int, message: Ptr, list: Ptr) -> () {
        unsafe {
            warning(thread, None, message, Arguments::List(list));
            exit_process(thread, status)
        }
    }

    fn warn(thread: *mut Thread, message: Ptr, rest: Rest) -> () {
        let number = unsafe { errno(thread) };
        unsafe { warning(thread, Some(number), message, Arguments::Call(rest)) }
    }

    fn vwarn(thread: *mut Thread, message: Ptr, list: Ptr) -> () {
        let number = unsafe { errno(thread) };
        unsafe { warning(thread, Some(number), message, Arguments::List(list)) }
    }

    fn warnx(thread: *mut Thread, message: Ptr, rest: Rest) -> () {
        unsafe { warning(thread, None, message, Arguments::Call(rest)) }
    }

    fn vwarnx(thread: *mut Thread, message: Ptr, list: Ptr) -> () {
        unsafe { warning(thread, None, message, Arguments::List(list)) }
    }

    fn error(thread: *mut Thread, status: c_int, number: c_int, message: Ptr, rest: Rest) -> Thrown<()> {
        unsafe { report_error(thread, status, number, None, message, Arguments::Call(rest)) }
    }

    fn error_at_line(thread: *mut Thread, status: c_int, number: c_int, file: Ptr, line: c_uint, message: Ptr, rest: Rest) -> Thrown<()> {
        unsafe { error_at(thread, status, number, file, line, message, Arguments::Call(rest)) }
    }

    fn openlog(thread: *mut Thread, ident: Ptr, option: c_int, facility: c_int) -> () {
        let ident = if ident.ptr.is_null() { None } else { Some(unsafe { crate::sys::text(ident) }) };
        let mut kept = IDENT.lock().unwrap_or_else(|e| e.into_inner());
        // The host may still be using the old one until it has the new.
        let old = std::mem::replace(&mut *kept, ident);
        let pointer = kept.as_ref().map_or(std::ptr::null(), |ident| ident.as_ptr());
        unsafe { crate::sys::plain(thread, || libc::openlog(pointer, option, facility)) };
        drop(old);
    }

    fn closelog(thread: *mut Thread) -> () {
        unsafe { crate::sys::plain(thread, || libc::closelog()) };
    }

    fn setlogmask(thread: *mut Thread, mask: c_int) -> c_int {
        unsafe { libc::setlogmask(mask) }
    }

    fn syslog(thread: *mut Thread, priority: c_int, message: Ptr, rest: Rest) -> () {
        unsafe { log(thread, priority, message, Arguments::Call(rest)) }
    }

    fn vsyslog(thread: *mut Thread, priority: c_int, message: Ptr, list: Ptr) -> () {
        unsafe { log(thread, priority, message, Arguments::List(list)) }
    }

    fn __syslog_chk(thread: *mut Thread, priority: c_int, flag: c_int, message: Ptr, rest: Rest) -> () {
        unsafe { log(thread, priority, message, Arguments::Call(rest)) }
    }

    fn __vsyslog_chk(thread: *mut Thread, priority: c_int, flag: c_int, message: Ptr, list: Ptr) -> () {
        unsafe { log(thread, priority, message, Arguments::List(list)) }
    }
}

unsafe extern "C" fn message_count(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { variable(me, &MESSAGE_COUNT) }
}

unsafe extern "C" fn one_per_line(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { variable(me, &ONE_PER_LINE) }
}

unsafe extern "C" fn print_progname(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { variable(me, &PRINT_PROGNAME) }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![
        ("pizlonated_error_message_count", message_count as *const ()),
        ("pizlonated_error_one_per_line", one_per_line as *const ()),
        ("pizlonated_error_print_progname", print_progname as *const ()),
    ]
}
