//! `<termios.h>` and terminal names. A `struct termios` is plain data in the
//! same layout as the host's, so it crosses as a copy. Speeds are baud rates,
//! as they are from glibc 2.42, made the `B` constants the host's functions
//! took before; the older versions of the speed functions take those.

use std::ffi::{CStr, c_char, c_int};

use crate::abi::*;
use crate::natives::natives;
use crate::object::{self, Access};
use crate::sys::{one_in, one_out, plain, sys};
use crate::view;

use super::set_errno;

fn read(termios: Ptr) -> libc::termios {
    unsafe { one_in::<libc::termios>(termios).read_unaligned() }
}

fn write(termios: Ptr, value: &libc::termios) {
    let bytes = unsafe { std::slice::from_raw_parts((value as *const libc::termios).cast::<u8>(), size_of::<libc::termios>()) };
    object::check_access(termios, bytes.len(), Access::Write);
    view::write(termios, bytes);
}

/// Edits a copy of `termios` with the host's `edit`, and writes it back if
/// that succeeded.
fn edit(termios: Ptr, edit: impl FnOnce(&mut libc::termios) -> c_int) -> c_int {
    let mut value = read(termios);
    let result = edit(&mut value);
    if result == 0 {
        write(termios, &value);
    }
    result
}

/// A name the host wrote into `buffer`, copied into the caller's, which has
/// `size` bytes.
fn give_name(found: &[c_char], buffer: Ptr, size: usize) -> c_int {
    let name = unsafe { CStr::from_ptr(found.as_ptr()) }.to_bytes_with_nul();
    if name.len() > size {
        return libc::ERANGE;
    }
    object::check_access(buffer, name.len(), Access::Write);
    view::write(buffer, name);
    0
}

static CTERMID: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);

/// Baud rates and the `B` constants that stood for them before glibc 2.42.
const SPEEDS: &[(u32, libc::speed_t)] = &[
    (0, libc::B0), (50, libc::B50), (75, libc::B75), (110, libc::B110), (134, libc::B134), (150, libc::B150),
    (200, libc::B200), (300, libc::B300), (600, libc::B600), (1200, libc::B1200), (1800, libc::B1800),
    (2400, libc::B2400), (4800, libc::B4800), (9600, libc::B9600), (19200, libc::B19200), (38400, libc::B38400),
    (57600, libc::B57600), (115200, libc::B115200), (230400, libc::B230400), (460800, libc::B460800),
    (500000, libc::B500000), (576000, libc::B576000), (921600, libc::B921600), (1000000, libc::B1000000),
    (1152000, libc::B1152000), (1500000, libc::B1500000), (2000000, libc::B2000000), (2500000, libc::B2500000),
    (3000000, libc::B3000000), (3500000, libc::B3500000), (4000000, libc::B4000000),
];

fn constant(baud: u32) -> Option<libc::speed_t> {
    SPEEDS.iter().find(|&&(rate, _)| rate == baud).map(|&(_, constant)| constant)
}

fn baud(constant: libc::speed_t) -> u32 {
    SPEEDS.iter().find(|&&(_, known)| known == constant).map_or(constant, |&(rate, _)| rate)
}

type GetSpeed = unsafe extern "C" fn(*const libc::termios) -> libc::speed_t;
type SetSpeed = unsafe extern "C" fn(*mut libc::termios, libc::speed_t) -> c_int;

/// The host's functions that take the `B` constants, whichever glibc it is.
struct Legacy {
    getispeed: GetSpeed,
    getospeed: GetSpeed,
    setispeed: SetSpeed,
    setospeed: SetSpeed,
    setspeed: SetSpeed,
}

fn legacy() -> &'static Legacy {
    static LEGACY: std::sync::OnceLock<Legacy> = std::sync::OnceLock::new();
    LEGACY.get_or_init(|| {
        let find = |name: &std::ffi::CStr| {
            let found = unsafe { libc::dlvsym(libc::RTLD_DEFAULT, name.as_ptr(), c"GLIBC_2.2.5".as_ptr()) };
            assert!(!found.is_null(), "the host has no {name:?} at GLIBC_2.2.5");
            found
        };
        unsafe {
            Legacy {
                getispeed: std::mem::transmute::<*mut libc::c_void, GetSpeed>(find(c"cfgetispeed")),
                getospeed: std::mem::transmute::<*mut libc::c_void, GetSpeed>(find(c"cfgetospeed")),
                setispeed: std::mem::transmute::<*mut libc::c_void, SetSpeed>(find(c"cfsetispeed")),
                setospeed: std::mem::transmute::<*mut libc::c_void, SetSpeed>(find(c"cfsetospeed")),
                setspeed: std::mem::transmute::<*mut libc::c_void, SetSpeed>(find(c"cfsetspeed")),
            }
        }
    })
}

/// Sets a speed given as a baud rate, which only those with a `B` constant
/// can be.
unsafe fn set_speed(thread: *mut Thread, termios: Ptr, speed: u32, set: SetSpeed) -> c_int {
    let Some(constant) = constant(speed) else {
        unsafe { set_errno(thread, libc::EINVAL) };
        return -1;
    };
    unsafe { crate::sys::sys_result(thread, edit(termios, |value| set(value, constant))) }
}

/// The versions before glibc 2.42, which take and give the `B` constants.
#[allow(dead_code)]
mod constants {
    use super::*;

    natives! {
        fn cfgetispeed(thread: *mut Thread, termios: Ptr) -> u32 {
            unsafe { (legacy().getispeed)(&read(termios)) }
        }

        fn cfgetospeed(thread: *mut Thread, termios: Ptr) -> u32 {
            unsafe { (legacy().getospeed)(&read(termios)) }
        }

        fn cfsetispeed(thread: *mut Thread, termios: Ptr, speed: u32) -> c_int {
            unsafe { crate::sys::sys_result(thread, edit(termios, |value| (legacy().setispeed)(value, speed))) }
        }

        fn cfsetospeed(thread: *mut Thread, termios: Ptr, speed: u32) -> c_int {
            unsafe { crate::sys::sys_result(thread, edit(termios, |value| (legacy().setospeed)(value, speed))) }
        }

        fn cfsetspeed(thread: *mut Thread, termios: Ptr, speed: u32) -> c_int {
            unsafe { crate::sys::sys_result(thread, edit(termios, |value| (legacy().setspeed)(value, speed))) }
        }
    }

    pub fn aliases() -> Vec<(&'static str, *const ())> {
        vec![
            ("pizlonated_cfgetispeed@GLIBC_2.2.5", cfgetispeed::getter as *const ()),
            ("pizlonated_cfgetospeed@GLIBC_2.2.5", cfgetospeed::getter as *const ()),
            ("pizlonated_cfsetispeed@GLIBC_2.2.5", cfsetispeed::getter as *const ()),
            ("pizlonated_cfsetospeed@GLIBC_2.2.5", cfsetospeed::getter as *const ()),
            ("pizlonated_cfsetspeed@GLIBC_2.2.5", cfsetspeed::getter as *const ()),
        ]
    }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    constants::aliases()
}

natives! {
    fn tcgetattr(thread: *mut Thread, fd: c_int, termios: Ptr) -> c_int {
        let termios = one_out::<libc::termios>(termios);
        unsafe { sys(thread, || libc::tcgetattr(fd, termios)) }
    }

    fn tcsetattr(thread: *mut Thread, fd: c_int, action: c_int, termios: Ptr) -> c_int {
        let value = read(termios);
        unsafe { sys(thread, || libc::tcsetattr(fd, action, &value)) }
    }

    // glibc 2.42's: speeds are baud rates.
    fn cfgetispeed(thread: *mut Thread, termios: Ptr) -> u32 {
        baud(unsafe { (legacy().getispeed)(&read(termios)) })
    }

    fn cfgetospeed(thread: *mut Thread, termios: Ptr) -> u32 {
        baud(unsafe { (legacy().getospeed)(&read(termios)) })
    }

    fn cfsetispeed(thread: *mut Thread, termios: Ptr, speed: u32) -> c_int {
        unsafe { set_speed(thread, termios, speed, legacy().setispeed) }
    }

    fn cfsetospeed(thread: *mut Thread, termios: Ptr, speed: u32) -> c_int {
        unsafe { set_speed(thread, termios, speed, legacy().setospeed) }
    }

    fn cfsetspeed(thread: *mut Thread, termios: Ptr, speed: u32) -> c_int {
        unsafe { set_speed(thread, termios, speed, legacy().setspeed) }
    }

    fn cfmakeraw(thread: *mut Thread, termios: Ptr) -> () {
        edit(termios, |value| {
            unsafe { libc::cfmakeraw(value) };
            0
        });
    }

    fn tcdrain(thread: *mut Thread, fd: c_int) -> c_int {
        unsafe { sys(thread, || libc::tcdrain(fd)) }
    }

    fn tcflush(thread: *mut Thread, fd: c_int, queue: c_int) -> c_int {
        unsafe { sys(thread, || libc::tcflush(fd, queue)) }
    }

    fn tcflow(thread: *mut Thread, fd: c_int, action: c_int) -> c_int {
        unsafe { sys(thread, || libc::tcflow(fd, action)) }
    }

    fn tcsendbreak(thread: *mut Thread, fd: c_int, duration: c_int) -> c_int {
        unsafe { sys(thread, || libc::tcsendbreak(fd, duration)) }
    }

    fn tcgetpgrp(thread: *mut Thread, fd: c_int) -> c_int {
        unsafe { sys(thread, || libc::tcgetpgrp(fd)) }
    }

    fn tcsetpgrp(thread: *mut Thread, fd: c_int, group: c_int) -> c_int {
        unsafe { sys(thread, || libc::tcsetpgrp(fd, group)) }
    }

    fn tcgetsid(thread: *mut Thread, fd: c_int) -> c_int {
        unsafe { sys(thread, || libc::tcgetsid(fd)) }
    }

    fn ttyname(thread: *mut Thread, fd: c_int) -> Ptr {
        let mut found = [0 as c_char; 4096];
        match unsafe { plain(thread, || libc::ttyname_r(fd, found.as_mut_ptr(), found.len())) } {
            0 => unsafe { view::new_c_string(thread, CStr::from_ptr(found.as_ptr()).to_bytes()) },
            error => {
                unsafe { set_errno(thread, error) };
                Ptr::NULL
            }
        }
    }

    fn ttyname_r(thread: *mut Thread, fd: c_int, buffer: Ptr, size: usize) -> c_int {
        let mut found = [0 as c_char; 4096];
        match unsafe { plain(thread, || libc::ttyname_r(fd, found.as_mut_ptr(), found.len())) } {
            0 => give_name(&found, buffer, size),
            error => error,
        }
    }

    fn ctermid(thread: *mut Thread, buffer: Ptr) -> Ptr {
        let buffer = if buffer.ptr.is_null() { unsafe { crate::glibc::static_storage(thread, &CTERMID, 9) } } else { buffer };
        view::write(buffer, b"/dev/tty\0");
        buffer
    }

    fn posix_openpt(thread: *mut Thread, flags: c_int) -> c_int {
        unsafe { sys(thread, || libc::posix_openpt(flags)) }
    }

    fn getpt(thread: *mut Thread) -> c_int {
        unsafe { sys(thread, || libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY)) }
    }

    fn grantpt(thread: *mut Thread, fd: c_int) -> c_int {
        unsafe { sys(thread, || libc::grantpt(fd)) }
    }

    fn unlockpt(thread: *mut Thread, fd: c_int) -> c_int {
        unsafe { sys(thread, || libc::unlockpt(fd)) }
    }

    fn ptsname(thread: *mut Thread, fd: c_int) -> Ptr {
        let mut found = [0 as c_char; 128];
        match unsafe { plain(thread, || libc::ptsname_r(fd, found.as_mut_ptr(), found.len())) } {
            0 => unsafe { view::new_c_string(thread, CStr::from_ptr(found.as_ptr()).to_bytes()) },
            error => {
                unsafe { set_errno(thread, error) };
                Ptr::NULL
            }
        }
    }

    fn ptsname_r(thread: *mut Thread, fd: c_int, buffer: Ptr, size: usize) -> c_int {
        let mut found = [0 as c_char; 128];
        let status = match unsafe { plain(thread, || libc::ptsname_r(fd, found.as_mut_ptr(), found.len())) } {
            0 => give_name(&found, buffer, size),
            error => error,
        };
        if status != 0 {
            unsafe { set_errno(thread, status) };
        }
        status
    }
}
