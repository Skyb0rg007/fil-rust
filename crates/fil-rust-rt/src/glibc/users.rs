//! `<pwd.h>`, `<grp.h>`, `<shadow.h>` and `<utmpx.h>` over the host's, so
//! lookups go through the process's NSS configuration. Entries are looked up
//! with the host's `_r` functions into private buffers and copied out: into
//! new objects for the functions that return static storage, into the
//! caller's buffer for the `_r` ones.

use std::ffi::{CString, c_char, c_int};

use crate::abi::*;
use crate::natives::natives;
use crate::object::{self, Access};
use crate::sys::{plain, sys, text};
use crate::{ptrs, view};

use super::records::{Arena, OutOfRoom, Place, Record, growing, host_string, host_strings};
use super::set_errno;

type Text = Option<Vec<u8>>;

fn owned(text: *const c_char) -> Text {
    unsafe { host_string(text) }.map(<[u8]>::to_vec)
}

/// `struct passwd`, 48 bytes.
struct Passwd {
    name: Text,
    password: Text,
    uid: u32,
    gid: u32,
    gecos: Text,
    dir: Text,
    shell: Text,
}

impl Passwd {
    fn of(entry: &libc::passwd) -> Passwd {
        Passwd {
            name: owned(entry.pw_name),
            password: owned(entry.pw_passwd),
            uid: entry.pw_uid,
            gid: entry.pw_gid,
            gecos: owned(entry.pw_gecos),
            dir: owned(entry.pw_dir),
            shell: owned(entry.pw_shell),
        }
    }

    fn record(&self, place: &mut Place) -> Result<Record, OutOfRoom> {
        let mut record = Record::new(48);
        record.ptr(0, place.string(self.name.as_deref())?).ptr(8, place.string(self.password.as_deref())?);
        record.u32(16, self.uid).u32(20, self.gid);
        record.ptr(24, place.string(self.gecos.as_deref())?).ptr(32, place.string(self.dir.as_deref())?);
        record.ptr(40, place.string(self.shell.as_deref())?);
        Ok(record)
    }
}

/// `struct group`, 32 bytes.
struct Group {
    name: Text,
    password: Text,
    gid: u32,
    members: Vec<Vec<u8>>,
}

impl Group {
    fn of(entry: &libc::group) -> Group {
        Group { name: owned(entry.gr_name), password: owned(entry.gr_passwd), gid: entry.gr_gid, members: unsafe { host_strings(entry.gr_mem.cast_const().cast()) } }
    }
}

/// `struct spwd`, 72 bytes.
struct Shadow {
    name: Text,
    password: Text,
    numbers: [i64; 6],
    flag: u64,
}

impl Shadow {
    fn of(entry: &libc::spwd) -> Shadow {
        Shadow {
            name: owned(entry.sp_namp),
            password: owned(entry.sp_pwdp),
            numbers: [entry.sp_lstchg, entry.sp_min, entry.sp_max, entry.sp_warn, entry.sp_inact, entry.sp_expire],
            flag: entry.sp_flag,
        }
    }

    fn record(&self, place: &mut Place) -> Result<Record, OutOfRoom> {
        let mut record = Record::new(72);
        record.ptr(0, place.string(self.name.as_deref())?).ptr(8, place.string(self.password.as_deref())?);
        for (index, &number) in self.numbers.iter().enumerate() {
            record.i64(16 + index * 8, number);
        }
        record.bytes(64, &self.flag.to_le_bytes());
        Ok(record)
    }
}

/// A host `_r` lookup: `Ok(None)` when there's no such entry, `Err` with the
/// error number otherwise.
type Lookup<T> = Result<Option<T>, c_int>;

macro_rules! host_lookup {
    ($entry:ty, $convert:path, |$e:ident, $buffer:ident, $size:ident, $result:ident| $call:expr) => {
        growing(|buffer| {
            let mut $e: $entry = unsafe { std::mem::zeroed() };
            let mut $result: *mut $entry = std::ptr::null_mut();
            let ($buffer, $size) = (buffer.as_mut_ptr().cast::<c_char>(), buffer.len());
            #[allow(unused_unsafe)]
            let status = unsafe { $call };
            match status {
                0 if $result.is_null() => Ok(None),
                0 => Ok(Some($convert(&$e))),
                error => Err(error),
            }
        })
    };
}

/// Runs `lookup` exited, as NSS may block, setting `errno` from it.
unsafe fn exited<T>(me: *mut Thread, lookup: impl FnOnce() -> Lookup<T>) -> Lookup<T> {
    unsafe { plain(me, lookup) }
}

/// The entry in new objects, for the functions that return static storage.
unsafe fn new_entry<T>(me: *mut Thread, found: Lookup<T>, build: impl FnOnce(&T, &mut Place) -> Result<Record, OutOfRoom>) -> Ptr {
    match found {
        Ok(Some(entry)) => {
            let Ok(record) = build(&entry, &mut Place::New(me)) else { unreachable!("new objects always have room") };
            unsafe { record.allocate(me) }
        }
        Ok(None) => Ptr::NULL,
        Err(error) => {
            unsafe { set_errno(me, error) };
            Ptr::NULL
        }
    }
}

/// Writes an entry into the caller's struct and buffer for an `_r` function,
/// and `*result`.
unsafe fn give(me: *mut Thread, found: Lookup<Record>, entry: Ptr, result: Ptr) -> c_int {
    object::check_word_access(result, Access::Write);
    let (value, status) = match found {
        Ok(Some(record)) => {
            unsafe { record.write(me, entry) };
            (entry, 0)
        }
        Ok(None) => (Ptr::NULL, 0),
        Err(error) => (Ptr::NULL, error),
    };
    unsafe { ptrs::store(me, result, value) };
    status
}

/// The entry in the caller's buffer, for the `_r` functions.
unsafe fn buffer_entry<T>(me: *mut Thread, found: Lookup<T>, buffer: Ptr, size: usize, build: impl FnOnce(&T, &mut Place) -> Result<Record, OutOfRoom>) -> Lookup<Record> {
    match found {
        Ok(Some(entry)) => {
            let mut arena = Arena::new(buffer, size);
            build(&entry, &mut Place::Buffer(me, &mut arena)).map(Some).map_err(|OutOfRoom| libc::ERANGE)
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    }
}

impl Group {
    fn record(&self, place: &mut Place) -> Result<Record, OutOfRoom> {
        let mut record = Record::new(32);
        record.ptr(0, place.string(self.name.as_deref())?).ptr(8, place.string(self.password.as_deref())?);
        record.u32(16, self.gid).ptr(24, place.strings(&self.members)?);
        Ok(record)
    }
}


fn passwd_by_name(name: &CString) -> Lookup<Passwd> {
    host_lookup!(libc::passwd, Passwd::of, |e, b, n, r| libc::getpwnam_r(name.as_ptr(), &mut e, b, n, &mut r))
}

fn passwd_by_uid(uid: u32) -> Lookup<Passwd> {
    host_lookup!(libc::passwd, Passwd::of, |e, b, n, r| libc::getpwuid_r(uid, &mut e, b, n, &mut r))
}

fn next_passwd() -> Lookup<Passwd> {
    match host_lookup!(libc::passwd, Passwd::of, |e, b, n, r| libc::getpwent_r(&mut e, b, n, &mut r)) {
        Err(libc::ENOENT) => Ok(None),
        other => other,
    }
}

fn group_by_name(name: &CString) -> Lookup<Group> {
    host_lookup!(libc::group, Group::of, |e, b, n, r| libc::getgrnam_r(name.as_ptr(), &mut e, b, n, &mut r))
}

fn group_by_gid(gid: u32) -> Lookup<Group> {
    host_lookup!(libc::group, Group::of, |e, b, n, r| libc::getgrgid_r(gid, &mut e, b, n, &mut r))
}

fn next_group() -> Lookup<Group> {
    match host_lookup!(libc::group, Group::of, |e, b, n, r| libc::getgrent_r(&mut e, b, n, &mut r)) {
        Err(libc::ENOENT) => Ok(None),
        other => other,
    }
}

fn shadow_by_name(name: &CString) -> Lookup<Shadow> {
    host_lookup!(libc::spwd, Shadow::of, |e, b, n, r| libc::getspnam_r(name.as_ptr(), &mut e, b, n, &mut r))
}


unsafe extern "C" {
    fn getlogin_r(buffer: *mut c_char, size: usize) -> c_int;
}

/// `struct utmpx`: 384 bytes of plain data.
const UTMPX_SIZE: usize = 384;
const _: () = assert!(size_of::<libc::utmpx>() == UTMPX_SIZE);

static STATIC_UTMPX: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);

/// A host entry copied into the static entry, which a later call overwrites,
/// as glibc's does.
unsafe fn static_utmpx(me: *mut Thread, entry: *const libc::utmpx) -> Ptr {
    if entry.is_null() {
        return Ptr::NULL;
    }
    let storage = unsafe { crate::glibc::static_storage(me, &STATIC_UTMPX, UTMPX_SIZE) };
    let bytes = unsafe { std::slice::from_raw_parts(entry.cast::<u8>(), UTMPX_SIZE) };
    view::write(storage, bytes);
    storage
}

fn read_utmpx(entry: Ptr) -> libc::utmpx {
    unsafe { crate::sys::one_in::<libc::utmpx>(entry).read_unaligned() }
}

natives! {
    fn getpwnam(thread: *mut Thread, name: Ptr) -> Ptr {
        let name = unsafe { text(name) };
        unsafe { new_entry(thread, exited(thread, || passwd_by_name(&name)), Passwd::record) }
    }

    fn getpwuid(thread: *mut Thread, uid: u32) -> Ptr {
        unsafe { new_entry(thread, exited(thread, || passwd_by_uid(uid)), Passwd::record) }
    }

    fn getpwent(thread: *mut Thread) -> Ptr {
        unsafe { new_entry(thread, exited(thread, next_passwd), Passwd::record) }
    }

    fn getpwnam_r(thread: *mut Thread, name: Ptr, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let name = unsafe { text(name) };
        let found = unsafe { exited(thread, || passwd_by_name(&name)) };
        unsafe { give(thread, buffer_entry(thread, found, buffer, size, Passwd::record), entry, result) }
    }

    fn getpwuid_r(thread: *mut Thread, uid: u32, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let found = unsafe { exited(thread, || passwd_by_uid(uid)) };
        unsafe { give(thread, buffer_entry(thread, found, buffer, size, Passwd::record), entry, result) }
    }

    fn getpwent_r(thread: *mut Thread, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let found = unsafe { exited(thread, next_passwd) };
        match unsafe { give(thread, buffer_entry(thread, found, buffer, size, Passwd::record), entry, result) } {
            0 if unsafe { ptrs::load(result) }.ptr.is_null() => libc::ENOENT,
            status => status,
        }
    }

    fn setpwent(thread: *mut Thread) -> () {
        unsafe { plain(thread, || libc::setpwent()) }
    }

    fn endpwent(thread: *mut Thread) -> () {
        unsafe { plain(thread, || libc::endpwent()) }
    }

    fn getgrnam(thread: *mut Thread, name: Ptr) -> Ptr {
        let name = unsafe { text(name) };
        unsafe { new_entry(thread, exited(thread, || group_by_name(&name)), Group::record) }
    }

    fn getgrgid(thread: *mut Thread, gid: u32) -> Ptr {
        unsafe { new_entry(thread, exited(thread, || group_by_gid(gid)), Group::record) }
    }

    fn getgrent(thread: *mut Thread) -> Ptr {
        unsafe { new_entry(thread, exited(thread, next_group), Group::record) }
    }

    fn getgrnam_r(thread: *mut Thread, name: Ptr, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let name = unsafe { text(name) };
        let found = unsafe { exited(thread, || group_by_name(&name)) };
        unsafe { give(thread, buffer_entry(thread, found, buffer, size, Group::record), entry, result) }
    }

    fn getgrgid_r(thread: *mut Thread, gid: u32, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let found = unsafe { exited(thread, || group_by_gid(gid)) };
        unsafe { give(thread, buffer_entry(thread, found, buffer, size, Group::record), entry, result) }
    }

    fn getgrent_r(thread: *mut Thread, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let found = unsafe { exited(thread, next_group) };
        match unsafe { give(thread, buffer_entry(thread, found, buffer, size, Group::record), entry, result) } {
            0 if unsafe { ptrs::load(result) }.ptr.is_null() => libc::ENOENT,
            status => status,
        }
    }

    fn setgrent(thread: *mut Thread) -> () {
        unsafe { plain(thread, || libc::setgrent()) }
    }

    fn endgrent(thread: *mut Thread) -> () {
        unsafe { plain(thread, || libc::endgrent()) }
    }

    fn getspnam(thread: *mut Thread, name: Ptr) -> Ptr {
        let name = unsafe { text(name) };
        unsafe { new_entry(thread, exited(thread, || shadow_by_name(&name)), Shadow::record) }
    }

    fn getspnam_r(thread: *mut Thread, name: Ptr, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let name = unsafe { text(name) };
        let found = unsafe { exited(thread, || shadow_by_name(&name)) };
        unsafe { give(thread, buffer_entry(thread, found, buffer, size, Shadow::record), entry, result) }
    }

    fn getgrouplist(thread: *mut Thread, user: Ptr, group: u32, groups: Ptr, count: Ptr) -> c_int {
        let user = unsafe { text(user) };
        let room = unsafe { crate::sys::one_in::<c_int>(count).read() }.max(0);
        let mut found = vec![0u32; room as usize];
        let mut total = room;
        let result = unsafe { plain(thread, || libc::getgrouplist(user.as_ptr(), group, found.as_mut_ptr(), &mut total)) };
        let written = (total.min(room).max(0)) as usize;
        let bytes: Vec<u8> = found[..written].iter().flat_map(|gid| gid.to_le_bytes()).collect();
        if written > 0 {
            object::check_access(groups, crate::sys::array_size(4, room as usize), Access::Write);
            view::write(groups, &bytes);
        }
        unsafe { crate::sys::one_out::<c_int>(count).write(total) };
        result
    }

    fn initgroups(thread: *mut Thread, user: Ptr, group: u32) -> c_int {
        let user = unsafe { text(user) };
        unsafe { sys(thread, || libc::initgroups(user.as_ptr(), group)) }
    }

    fn innetgr(thread: *mut Thread, netgroup: Ptr, host: Ptr, user: Ptr, domain: Ptr) -> c_int {
        let texts = [netgroup, host, user, domain].map(|text| (!text.ptr.is_null()).then(|| unsafe { crate::sys::text(text) }));
        let raw = texts.each_ref().map(|text| text.as_ref().map_or(std::ptr::null(), |text| text.as_ptr()));
        unsafe extern "C" {
            fn innetgr(netgroup: *const c_char, host: *const c_char, user: *const c_char, domain: *const c_char) -> c_int;
        }
        unsafe { plain(thread, || innetgr(raw[0], raw[1], raw[2], raw[3])) }
    }

    fn getlogin(thread: *mut Thread) -> Ptr {
        let mut buffer = [0 as c_char; 256];
        match unsafe { plain(thread, || getlogin_r(buffer.as_mut_ptr(), buffer.len())) } {
            0 => unsafe { view::new_c_string(thread, std::ffi::CStr::from_ptr(buffer.as_ptr()).to_bytes()) },
            error => {
                unsafe { set_errno(thread, error) };
                Ptr::NULL
            }
        }
    }

    fn getlogin_r(thread: *mut Thread, buffer: Ptr, size: usize) -> c_int {
        let mut name = vec![0 as c_char; size.min(4096)];
        let status = unsafe { plain(thread, || getlogin_r(name.as_mut_ptr(), name.len())) };
        if status == 0 {
            let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_bytes_with_nul();
            object::check_access(buffer, name.len(), Access::Write);
            view::write(buffer, name);
        }
        status
    }

    fn setutxent(thread: *mut Thread) -> () {
        unsafe { plain(thread, || libc::setutxent()) }
    }

    fn endutxent(thread: *mut Thread) -> () {
        unsafe { plain(thread, || libc::endutxent()) }
    }

    fn getutxent(thread: *mut Thread) -> Ptr {
        let entry = unsafe { sys(thread, || libc::getutxent()) };
        unsafe { static_utmpx(thread, entry) }
    }

    fn getutxid(thread: *mut Thread, wanted: Ptr) -> Ptr {
        let wanted = read_utmpx(wanted);
        let entry = unsafe { sys(thread, || libc::getutxid(&wanted)) };
        unsafe { static_utmpx(thread, entry) }
    }

    fn getutxline(thread: *mut Thread, wanted: Ptr) -> Ptr {
        let wanted = read_utmpx(wanted);
        let entry = unsafe { sys(thread, || libc::getutxline(&wanted)) };
        unsafe { static_utmpx(thread, entry) }
    }

    fn pututxline(thread: *mut Thread, entry: Ptr) -> Ptr {
        let given = read_utmpx(entry);
        let written = unsafe { sys(thread, || libc::pututxline(&given)) };
        unsafe { static_utmpx(thread, written) }
    }

    fn utmpxname(thread: *mut Thread, file: Ptr) -> c_int {
        let file = unsafe { text(file) };
        unsafe extern "C" {
            fn utmpxname(file: *const c_char) -> c_int;
        }
        unsafe { sys(thread, || utmpxname(file.as_ptr())) }
    }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![
        ("pizlonated_setutent", setutxent::getter as *const ()),
        ("pizlonated_endutent", endutxent::getter as *const ()),
        ("pizlonated_getutent", getutxent::getter as *const ()),
        ("pizlonated_getutid", getutxid::getter as *const ()),
        ("pizlonated_getutline", getutxline::getter as *const ()),
        ("pizlonated_pututline", pututxline::getter as *const ()),
        ("pizlonated_utmpname", utmpxname::getter as *const ()),
        ("pizlonated___utmpname", utmpxname::getter as *const ()),
    ]
}
