//! `<netdb.h>`, `<arpa/inet.h>`, `<net/if.h>` and `<ifaddrs.h>` over the
//! host's, so lookups use the process's resolver and NSS configuration.
//! Results are copied into objects in glibc's layouts: an `addrinfo` holds
//! its address in the same object, as glibc's does, and an `ifaddrs` node its
//! name and addresses, so freeing a node frees what it points to.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};

use crate::abi::*;
use crate::natives::natives;
use crate::object::{self, Access};
use crate::sys::{input, plain, sys, text};
use crate::{ptrs, view};

use super::records::{Arena, OutOfRoom, Place, Record, growing, host_string, host_strings};
use super::{interned, set_errno};

/// A string argument that may be null.
unsafe fn maybe_text(ptr: Ptr) -> Option<CString> {
    (!ptr.ptr.is_null()).then(|| unsafe { text(ptr) })
}

fn raw(text: &Option<CString>) -> *const c_char {
    text.as_ref().map_or(null(), |text| text.as_ptr())
}

fn owned(text: *const c_char) -> Option<Vec<u8>> {
    unsafe { host_string(text) }.map(<[u8]>::to_vec)
}

/// How many bytes of a socket address of `family` there are to copy.
fn address_size(family: c_int) -> usize {
    match family {
        libc::AF_INET => size_of::<libc::sockaddr_in>(),
        libc::AF_INET6 => size_of::<libc::sockaddr_in6>(),
        libc::AF_PACKET => size_of::<libc::sockaddr_ll>(),
        libc::AF_UNIX => size_of::<libc::sockaddr_un>(),
        _ => size_of::<libc::sockaddr>(),
    }
}

unsafe fn host_address(address: *const libc::sockaddr) -> Option<Vec<u8>> {
    if address.is_null() {
        return None;
    }
    let size = address_size(unsafe { (*address).sa_family } as c_int);
    Some(unsafe { std::slice::from_raw_parts(address.cast::<u8>(), size) }.to_vec())
}

/// This thread's `h_errno`.
unsafe fn h_errno_object(me: *mut Thread) -> *mut Object {
    let state = &mut unsafe { crate::thread::extra(me) }.libc;
    if let Some(object) = state.h_errno {
        return object.as_ptr();
    }
    let object = unsafe { object::allocate(me, size_of::<c_int>(), 0) };
    unsafe { crate::thread::extra(me) }.libc.h_errno = std::ptr::NonNull::new(object);
    object
}

unsafe fn set_h_errno(me: *mut Thread, value: c_int) {
    unsafe { Ptr::for_object(h_errno_object(me)).ptr.cast::<c_int>().write(value) };
}

/// `struct addrinfo`, 48 bytes, then the address.
const ADDRINFO_SIZE: usize = 48;

struct AddressInfo {
    numbers: [c_int; 4],
    address: Vec<u8>,
    canonical: Option<Vec<u8>>,
}

/// `struct hostent`, 32 bytes.
struct HostEntry {
    name: Option<Vec<u8>>,
    aliases: Vec<Vec<u8>>,
    kind: c_int,
    length: c_int,
    addresses: Vec<Vec<u8>>,
}

impl HostEntry {
    fn of(entry: &libc::hostent) -> HostEntry {
        let length = entry.h_length;
        let mut addresses = Vec::new();
        let mut at = entry.h_addr_list;
        unsafe {
            while !at.is_null() && !(*at).is_null() {
                addresses.push(std::slice::from_raw_parts((*at).cast::<u8>(), length.max(0) as usize).to_vec());
                at = at.add(1);
            }
        }
        HostEntry { name: owned(entry.h_name), aliases: unsafe { host_strings(entry.h_aliases.cast_const().cast()) }, kind: entry.h_addrtype, length, addresses }
    }

    fn record(&self, place: &mut Place) -> Result<Record, OutOfRoom> {
        let mut record = Record::new(32);
        record.ptr(0, place.string(self.name.as_deref())?).ptr(8, place.strings(&self.aliases)?);
        record.i32(16, self.kind).i32(20, self.length).ptr(24, place.blocks(&self.addresses)?);
        Ok(record)
    }
}

/// `struct servent`, 32 bytes.
struct Service {
    name: Option<Vec<u8>>,
    aliases: Vec<Vec<u8>>,
    port: c_int,
    protocol: Option<Vec<u8>>,
}

impl Service {
    fn of(entry: &libc::servent) -> Service {
        Service { name: owned(entry.s_name), aliases: unsafe { host_strings(entry.s_aliases.cast_const().cast()) }, port: entry.s_port, protocol: owned(entry.s_proto) }
    }

    fn record(&self, place: &mut Place) -> Result<Record, OutOfRoom> {
        let mut record = Record::new(32);
        record.ptr(0, place.string(self.name.as_deref())?).ptr(8, place.strings(&self.aliases)?);
        record.i32(16, self.port).ptr(24, place.string(self.protocol.as_deref())?);
        Ok(record)
    }
}

/// `struct protoent`, 24 bytes.
struct Protocol {
    name: Option<Vec<u8>>,
    aliases: Vec<Vec<u8>>,
    number: c_int,
}

impl Protocol {
    fn of(entry: &libc::protoent) -> Protocol {
        Protocol { name: owned(entry.p_name), aliases: unsafe { host_strings(entry.p_aliases.cast_const().cast()) }, number: entry.p_proto }
    }

    fn record(&self, place: &mut Place) -> Result<Record, OutOfRoom> {
        let mut record = Record::new(24);
        record.ptr(0, place.string(self.name.as_deref())?).ptr(8, place.strings(&self.aliases)?).i32(16, self.number);
        Ok(record)
    }
}

/// A host `_r` lookup's outcome: the entry, none, or an error number (with
/// `h_errno` for the host functions that have one).
struct Found<T> {
    entry: Result<Option<T>, c_int>,
    h_errno: c_int,
}

macro_rules! host_lookup {
    ($entry:ty, $convert:path, |$e:ident, $buffer:ident, $size:ident, $result:ident, $h:ident| $call:expr) => {{
        let mut $h: c_int = 0;
        let entry = growing(|buffer| {
            let mut $e: $entry = unsafe { std::mem::zeroed() };
            let mut $result: *mut $entry = null_mut();
            let ($buffer, $size) = (buffer.as_mut_ptr().cast::<c_char>(), buffer.len());
            #[allow(unused_unsafe)]
            let status = unsafe { $call };
            match status {
                0 if $result.is_null() => Ok(None),
                0 => Ok(Some($convert(&$e))),
                error => Err(error),
            }
        });
        Found { entry, h_errno: $h }
    }};
}

unsafe extern "C" {
    fn getservbyname_r(name: *const c_char, proto: *const c_char, entry: *mut libc::servent, buffer: *mut c_char, size: usize, result: *mut *mut libc::servent) -> c_int;
    fn getservbyport_r(port: c_int, proto: *const c_char, entry: *mut libc::servent, buffer: *mut c_char, size: usize, result: *mut *mut libc::servent) -> c_int;
    fn getprotobyname_r(name: *const c_char, entry: *mut libc::protoent, buffer: *mut c_char, size: usize, result: *mut *mut libc::protoent) -> c_int;
    fn getprotobynumber_r(number: c_int, entry: *mut libc::protoent, buffer: *mut c_char, size: usize, result: *mut *mut libc::protoent) -> c_int;
    fn gethostbyname2_r(name: *const c_char, family: c_int, entry: *mut libc::hostent, buffer: *mut c_char, size: usize, result: *mut *mut libc::hostent, h_errno: *mut c_int) -> c_int;
    fn gethostbyaddr_r(address: *const c_void, length: u32, family: c_int, entry: *mut libc::hostent, buffer: *mut c_char, size: usize, result: *mut *mut libc::hostent, h_errno: *mut c_int) -> c_int;
    fn gethostbyname_r(name: *const c_char, entry: *mut libc::hostent, buffer: *mut c_char, size: usize, result: *mut *mut libc::hostent, h_errno: *mut c_int) -> c_int;
    fn inet_network(text: *const c_char) -> u32;
    fn inet_aton(text: *const c_char, address: *mut libc::in_addr) -> c_int;
    fn inet_ntop(family: c_int, source: *const c_void, destination: *mut c_char, size: u32) -> *const c_char;
    fn inet_pton(family: c_int, source: *const c_char, destination: *mut c_void) -> c_int;
}

fn service_by_name(name: &CString, protocol: &Option<CString>) -> Found<Service> {
    host_lookup!(libc::servent, Service::of, |e, b, n, r, _h| getservbyname_r(name.as_ptr(), raw(protocol), &mut e, b, n, &mut r))
}

fn service_by_port(port: c_int, protocol: &Option<CString>) -> Found<Service> {
    host_lookup!(libc::servent, Service::of, |e, b, n, r, _h| getservbyport_r(port, raw(protocol), &mut e, b, n, &mut r))
}

fn protocol_by_name(name: &CString) -> Found<Protocol> {
    host_lookup!(libc::protoent, Protocol::of, |e, b, n, r, _h| getprotobyname_r(name.as_ptr(), &mut e, b, n, &mut r))
}

fn protocol_by_number(number: c_int) -> Found<Protocol> {
    host_lookup!(libc::protoent, Protocol::of, |e, b, n, r, _h| getprotobynumber_r(number, &mut e, b, n, &mut r))
}

fn host_by_name(name: &CString, family: Option<c_int>) -> Found<HostEntry> {
    match family {
        Some(family) => host_lookup!(libc::hostent, HostEntry::of, |e, b, n, r, h| gethostbyname2_r(name.as_ptr(), family, &mut e, b, n, &mut r, &mut h)),
        None => host_lookup!(libc::hostent, HostEntry::of, |e, b, n, r, h| gethostbyname_r(name.as_ptr(), &mut e, b, n, &mut r, &mut h)),
    }
}

fn host_by_address(address: &[u8], family: c_int) -> Found<HostEntry> {
    host_lookup!(libc::hostent, HostEntry::of, |e, b, n, r, h| gethostbyaddr_r(address.as_ptr().cast(), address.len() as u32, family, &mut e, b, n, &mut r, &mut h))
}

/// The entry in new objects, or null, setting `errno` and `h_errno`.
unsafe fn new_entry<T>(me: *mut Thread, found: Found<T>, build: impl FnOnce(&T, &mut Place) -> Result<Record, OutOfRoom>) -> Ptr {
    match found.entry {
        Ok(Some(entry)) => {
            let Ok(record) = build(&entry, &mut Place::New(me)) else { unreachable!("new objects always have room") };
            unsafe { record.allocate(me) }
        }
        Ok(None) => {
            unsafe { set_h_errno(me, found.h_errno) };
            Ptr::NULL
        }
        Err(error) => {
            unsafe {
                set_errno(me, error);
                set_h_errno(me, found.h_errno);
            }
            Ptr::NULL
        }
    }
}

/// The entry in the caller's struct and buffer, `*result`, and the status.
#[allow(clippy::too_many_arguments)]
unsafe fn buffer_entry<T>(
    me: *mut Thread,
    found: Found<T>,
    entry: Ptr,
    buffer: Ptr,
    size: usize,
    result: Ptr,
    h_errno: Option<Ptr>,
    build: impl FnOnce(&T, &mut Place) -> Result<Record, OutOfRoom>,
) -> c_int {
    object::check_word_access(result, Access::Write);
    let made = match found.entry {
        Ok(Some(value)) => {
            let mut arena = Arena::new(buffer, size);
            match build(&value, &mut Place::Buffer(me, &mut arena)) {
                Ok(record) => {
                    unsafe { record.write(me, entry) };
                    Ok(entry)
                }
                Err(OutOfRoom) => Err(libc::ERANGE),
            }
        }
        Ok(None) => Ok(Ptr::NULL),
        Err(error) => Err(error),
    };
    if let Some(h_errno) = h_errno {
        let value = if matches!(made, Err(libc::ERANGE)) && found.h_errno == 0 { -1 } else { found.h_errno };
        unsafe { crate::sys::one_out::<c_int>(h_errno).write(value) };
    }
    unsafe { ptrs::store(me, result, made.unwrap_or(Ptr::NULL)) };
    made.err().unwrap_or(0)
}

/// The size of an address of `family`, for `inet_pton` and `inet_ntop`.
fn inet_size(family: c_int) -> Option<usize> {
    match family {
        libc::AF_INET => Some(4),
        libc::AF_INET6 => Some(16),
        _ => None,
    }
}

static INET_NTOA: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);
/// `in6addr_any` and `in6addr_loopback`: read-only, as they're `const`.
unsafe extern "C" fn in6addr_any(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { interned(me, &[0; 16]) }
}

unsafe extern "C" fn in6addr_loopback(me: *mut Thread, _: *const Origin) -> Ptr {
    let mut loopback = [0u8; 16];
    loopback[15] = 1;
    unsafe { interned(me, &loopback) }
}

/// An `ifaddrs` node: the struct, then its name, addresses and data, all in
/// one object.
struct InterfaceAddress {
    name: Vec<u8>,
    flags: u32,
    addresses: [Option<Vec<u8>>; 3],
    data: Option<Vec<u8>>,
}

/// glibc's `ifa_data` for a link-level entry: a `struct rtnl_link_stats`, of
/// which the 23 fields every glibc has are copied.
const LINK_STATS_SIZE: usize = 23 * 4;

unsafe fn interface_addresses(list: *const libc::ifaddrs) -> Vec<InterfaceAddress> {
    let mut found = Vec::new();
    let mut at = list;
    while let Some(entry) = unsafe { at.as_ref() } {
        let packet = !entry.ifa_addr.is_null() && unsafe { (*entry.ifa_addr).sa_family } as c_int == libc::AF_PACKET;
        found.push(InterfaceAddress {
            name: owned(entry.ifa_name).unwrap_or_default(),
            flags: entry.ifa_flags,
            addresses: unsafe { [host_address(entry.ifa_addr), host_address(entry.ifa_netmask), host_address(entry.ifa_ifu)] },
            data: (packet && !entry.ifa_data.is_null())
                .then(|| unsafe { std::slice::from_raw_parts(entry.ifa_data.cast::<u8>(), LINK_STATS_SIZE) }.to_vec()),
        });
        at = entry.ifa_next;
    }
    found
}

unsafe fn new_interface_address(me: *mut Thread, entry: &InterfaceAddress, next: Ptr) -> Ptr {
    const NODE: usize = 56;
    let mut size = NODE;
    let mut place = |length: usize| {
        let at = size.next_multiple_of(WORD_SIZE);
        size = at + length;
        at
    };
    let name_at = place(entry.name.len() + 1);
    let address_at = entry.addresses.each_ref().map(|address| address.as_ref().map(|bytes| place(bytes.len())));
    let data_at = entry.data.as_ref().map(|data| place(data.len()));
    unsafe {
        let object = object::allocate(me, size, 0);
        crate::thread::track(me, object);
        let node = Ptr::for_object(object);
        let inside = |offset: usize| node.with_ptr(node.ptr.add(offset));
        let mut record = Record::new(size);
        record.ptr(0, next).ptr(8, inside(name_at)).bytes(name_at, &entry.name).u32(16, entry.flags);
        for (index, (at, bytes)) in address_at.iter().zip(&entry.addresses).enumerate() {
            if let (Some(at), Some(bytes)) = (at, bytes) {
                record.ptr(24 + index * WORD_SIZE, inside(*at)).bytes(*at, bytes);
            }
        }
        if let (Some(at), Some(data)) = (data_at, &entry.data) {
            record.ptr(48, inside(at)).bytes(at, data);
        }
        record.write(me, node);
        node
    }
}

natives! {
    fn getaddrinfo(thread: *mut Thread, node: Ptr, service: Ptr, hints: Ptr, result: Ptr) -> c_int {
        let node = unsafe { maybe_text(node) };
        let service = unsafe { maybe_text(service) };
        let hints = (!hints.ptr.is_null()).then(|| {
            let numbers = crate::view::Bytes::exactly(hints, ADDRINFO_SIZE, Access::Read);
            let int = |offset: usize| c_int::from_le_bytes(std::array::from_fn(|index| numbers.get(offset + index)));
            libc::addrinfo { ai_flags: int(0), ai_family: int(4), ai_socktype: int(8), ai_protocol: int(12), ..unsafe { std::mem::zeroed() } }
        });
        object::check_word_access(result, Access::Write);
        let looked_up = unsafe {
            sys(thread, || {
                let mut list = null_mut();
                let status = libc::getaddrinfo(raw(&node), raw(&service), hints.as_ref().map_or(null(), |hints| hints), &mut list);
                if status != 0 {
                    return Err(status);
                }
                let mut found = Vec::new();
                let mut at = list.cast_const();
                while let Some(entry) = at.as_ref() {
                    let address = if entry.ai_addr.is_null() { Vec::new() } else { std::slice::from_raw_parts(entry.ai_addr.cast::<u8>(), entry.ai_addrlen as usize).to_vec() };
                    found.push(AddressInfo { numbers: [entry.ai_flags, entry.ai_family, entry.ai_socktype, entry.ai_protocol], address, canonical: owned(entry.ai_canonname) });
                    at = entry.ai_next;
                }
                libc::freeaddrinfo(list);
                Ok(found)
            })
        };
        let found = match looked_up {
            Ok(found) => found,
            Err(status) => return status,
        };
        let mut next = Ptr::NULL;
        for entry in found.iter().rev() {
            unsafe {
                let object = object::allocate(thread, ADDRINFO_SIZE + entry.address.len(), 0);
                crate::thread::track(thread, object);
                let node = Ptr::for_object(object);
                let mut record = Record::new(ADDRINFO_SIZE + entry.address.len());
                for (index, &number) in entry.numbers.iter().enumerate() {
                    record.i32(index * 4, number);
                }
                record.u32(16, entry.address.len() as u32).bytes(ADDRINFO_SIZE, &entry.address);
                if !entry.address.is_empty() {
                    record.ptr(24, node.with_ptr(node.ptr.add(ADDRINFO_SIZE)));
                }
                record.ptr(32, crate::glibc::records::string(thread, entry.canonical.as_deref())).ptr(40, next);
                record.write(thread, node);
                next = node;
            }
        }
        unsafe { ptrs::store(thread, result, next) };
        0
    }

    fn freeaddrinfo(thread: *mut Thread, list: Ptr) -> () {
        let mut at = list;
        while !at.ptr.is_null() {
            object::check_access(at, ADDRINFO_SIZE, Access::Read);
            let next = unsafe { ptrs::load(at.with_ptr(at.ptr.add(40))) };
            let canonical = unsafe { ptrs::load(at.with_ptr(at.ptr.add(32))) };
            unsafe {
                if !canonical.ptr.is_null() {
                    object::free(canonical);
                }
                object::free(at);
            }
            at = next;
        }
    }

    fn gai_strerror(thread: *mut Thread, code: c_int) -> Ptr {
        let message = unsafe { CStr::from_ptr(libc::gai_strerror(code)) }.to_bytes();
        unsafe { interned(thread, message) }
    }

    fn getnameinfo(thread: *mut Thread, address: Ptr, length: u32, host: Ptr, host_size: u32, service: Ptr, service_size: u32, flags: c_int) -> c_int {
        let address: Vec<u8> = crate::view::Bytes::exactly(address, length as usize, Access::Read).to_vec(length as usize);
        let mut host_text = vec![0 as c_char; if host.ptr.is_null() { 0 } else { host_size.min(1 << 16) as usize }];
        let mut service_text = vec![0 as c_char; if service.ptr.is_null() { 0 } else { service_size.min(1 << 16) as usize }];
        let status = unsafe {
            sys(thread, || {
                let host = if host_text.is_empty() { null_mut() } else { host_text.as_mut_ptr() };
                let service = if service_text.is_empty() { null_mut() } else { service_text.as_mut_ptr() };
                libc::getnameinfo(address.as_ptr().cast(), length, host, host_text.len() as u32, service, service_text.len() as u32, flags)
            })
        };
        if status == 0 {
            for (destination, text) in [(host, &host_text), (service, &service_text)] {
                if !text.is_empty() {
                    let text = unsafe { CStr::from_ptr(text.as_ptr()) }.to_bytes_with_nul();
                    view::write(destination, text);
                }
            }
        }
        status
    }

    fn getservbyname(thread: *mut Thread, name: Ptr, protocol: Ptr) -> Ptr {
        let (name, protocol) = unsafe { (text(name), maybe_text(protocol)) };
        unsafe { new_entry(thread, plain(thread, || service_by_name(&name, &protocol)), Service::record) }
    }

    fn getservbyport(thread: *mut Thread, port: c_int, protocol: Ptr) -> Ptr {
        let protocol = unsafe { maybe_text(protocol) };
        unsafe { new_entry(thread, plain(thread, || service_by_port(port, &protocol)), Service::record) }
    }

    fn getservbyname_r(thread: *mut Thread, name: Ptr, protocol: Ptr, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let (name, protocol) = unsafe { (text(name), maybe_text(protocol)) };
        let found = unsafe { plain(thread, || service_by_name(&name, &protocol)) };
        unsafe { buffer_entry(thread, found, entry, buffer, size, result, None, Service::record) }
    }

    fn getservbyport_r(thread: *mut Thread, port: c_int, protocol: Ptr, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let protocol = unsafe { maybe_text(protocol) };
        let found = unsafe { plain(thread, || service_by_port(port, &protocol)) };
        unsafe { buffer_entry(thread, found, entry, buffer, size, result, None, Service::record) }
    }

    fn getprotobyname(thread: *mut Thread, name: Ptr) -> Ptr {
        let name = unsafe { text(name) };
        unsafe { new_entry(thread, plain(thread, || protocol_by_name(&name)), Protocol::record) }
    }

    fn getprotobynumber(thread: *mut Thread, number: c_int) -> Ptr {
        unsafe { new_entry(thread, plain(thread, || protocol_by_number(number)), Protocol::record) }
    }

    fn getprotobyname_r(thread: *mut Thread, name: Ptr, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let name = unsafe { text(name) };
        let found = unsafe { plain(thread, || protocol_by_name(&name)) };
        unsafe { buffer_entry(thread, found, entry, buffer, size, result, None, Protocol::record) }
    }

    fn getprotobynumber_r(thread: *mut Thread, number: c_int, entry: Ptr, buffer: Ptr, size: usize, result: Ptr) -> c_int {
        let found = unsafe { plain(thread, || protocol_by_number(number)) };
        unsafe { buffer_entry(thread, found, entry, buffer, size, result, None, Protocol::record) }
    }

    fn gethostbyname(thread: *mut Thread, name: Ptr) -> Ptr {
        let name = unsafe { text(name) };
        unsafe { new_entry(thread, plain(thread, || host_by_name(&name, None)), HostEntry::record) }
    }

    fn gethostbyname2(thread: *mut Thread, name: Ptr, family: c_int) -> Ptr {
        let name = unsafe { text(name) };
        unsafe { new_entry(thread, plain(thread, || host_by_name(&name, Some(family))), HostEntry::record) }
    }

    fn gethostbyaddr(thread: *mut Thread, address: Ptr, length: u32, family: c_int) -> Ptr {
        let address = crate::view::Bytes::exactly(address, length as usize, Access::Read).to_vec(length as usize);
        unsafe { new_entry(thread, plain(thread, || host_by_address(&address, family)), HostEntry::record) }
    }

    fn gethostbyname_r(thread: *mut Thread, name: Ptr, entry: Ptr, buffer: Ptr, size: usize, result: Ptr, h_errno: Ptr) -> c_int {
        let name = unsafe { text(name) };
        let found = unsafe { plain(thread, || host_by_name(&name, None)) };
        unsafe { buffer_entry(thread, found, entry, buffer, size, result, Some(h_errno), HostEntry::record) }
    }

    fn gethostbyname2_r(thread: *mut Thread, name: Ptr, family: c_int, entry: Ptr, buffer: Ptr, size: usize, result: Ptr, h_errno: Ptr) -> c_int {
        let name = unsafe { text(name) };
        let found = unsafe { plain(thread, || host_by_name(&name, Some(family))) };
        unsafe { buffer_entry(thread, found, entry, buffer, size, result, Some(h_errno), HostEntry::record) }
    }

    fn gethostbyaddr_r(thread: *mut Thread, address: Ptr, length: u32, family: c_int, entry: Ptr, buffer: Ptr, size: usize, result: Ptr, h_errno: Ptr) -> c_int {
        let address = crate::view::Bytes::exactly(address, length as usize, Access::Read).to_vec(length as usize);
        let found = unsafe { plain(thread, || host_by_address(&address, family)) };
        unsafe { buffer_entry(thread, found, entry, buffer, size, result, Some(h_errno), HostEntry::record) }
    }

    fn __h_errno_location(thread: *mut Thread) -> Ptr {
        Ptr::for_object(unsafe { h_errno_object(thread) })
    }

    fn hstrerror(thread: *mut Thread, code: c_int) -> Ptr {
        unsafe extern "C" {
            fn hstrerror(code: c_int) -> *const c_char;
        }
        unsafe { interned(thread, CStr::from_ptr(hstrerror(code)).to_bytes()) }
    }

    fn inet_pton(thread: *mut Thread, family: c_int, source: Ptr, destination: Ptr) -> c_int {
        let Some(size) = inet_size(family) else {
            unsafe { set_errno(thread, libc::EAFNOSUPPORT) };
            return -1;
        };
        let source = unsafe { text(source) };
        let mut address = [0u8; 16];
        let result = unsafe { inet_pton(family, source.as_ptr(), address.as_mut_ptr().cast()) };
        if result == 1 {
            object::check_access(destination, size, Access::Write);
            view::write(destination, &address[..size]);
        }
        result
    }

    fn inet_ntop(thread: *mut Thread, family: c_int, source: Ptr, destination: Ptr, size: u32) -> Ptr {
        let Some(length) = inet_size(family) else {
            unsafe { set_errno(thread, libc::EAFNOSUPPORT) };
            return Ptr::NULL;
        };
        let source = input::<u8>(source, length);
        let mut text = [0 as c_char; 64];
        let room = (size as usize).min(text.len()) as u32;
        if unsafe { inet_ntop(family, source.cast(), text.as_mut_ptr(), room) }.is_null() {
            unsafe { set_errno(thread, *libc::__errno_location()) };
            return Ptr::NULL;
        }
        let text = unsafe { CStr::from_ptr(text.as_ptr()) }.to_bytes_with_nul();
        object::check_access(destination, text.len(), Access::Write);
        view::write(destination, text);
        destination
    }

    fn inet_aton(thread: *mut Thread, source: Ptr, address: Ptr) -> c_int {
        let source = unsafe { text(source) };
        let mut found = libc::in_addr { s_addr: 0 };
        let result = unsafe { inet_aton(source.as_ptr(), &mut found) };
        if result != 0 && !address.ptr.is_null() {
            object::check_access(address, 4, Access::Write);
            view::write(address, &found.s_addr.to_ne_bytes());
        }
        result
    }

    fn inet_addr(thread: *mut Thread, source: Ptr) -> u32 {
        let source = unsafe { text(source) };
        unsafe extern "C" {
            fn inet_addr(text: *const c_char) -> u32;
        }
        unsafe { inet_addr(source.as_ptr()) }
    }

    fn inet_network(thread: *mut Thread, source: Ptr) -> u32 {
        let source = unsafe { text(source) };
        unsafe { inet_network(source.as_ptr()) }
    }

    fn inet_ntoa(thread: *mut Thread, address: u32) -> Ptr {
        let bytes = address.to_ne_bytes();
        let mut text = format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3]).into_bytes();
        text.push(0);
        let storage = unsafe { crate::glibc::static_storage(thread, &INET_NTOA, 18) };
        view::write(storage, &text);
        storage
    }

    fn inet_makeaddr(thread: *mut Thread, network: u32, host: u32) -> u32 {
        unsafe extern "C" {
            fn inet_makeaddr(network: u32, host: u32) -> libc::in_addr;
        }
        unsafe { inet_makeaddr(network, host) }.s_addr
    }

    fn inet_lnaof(thread: *mut Thread, address: u32) -> u32 {
        unsafe extern "C" {
            fn inet_lnaof(address: libc::in_addr) -> u32;
        }
        unsafe { inet_lnaof(libc::in_addr { s_addr: address }) }
    }

    fn inet_netof(thread: *mut Thread, address: u32) -> u32 {
        unsafe extern "C" {
            fn inet_netof(address: libc::in_addr) -> u32;
        }
        unsafe { inet_netof(libc::in_addr { s_addr: address }) }
    }

    fn if_nametoindex(thread: *mut Thread, name: Ptr) -> u32 {
        let name = unsafe { text(name) };
        unsafe { sys(thread, || libc::if_nametoindex(name.as_ptr())) }
    }

    fn if_indextoname(thread: *mut Thread, index: u32, name: Ptr) -> Ptr {
        let mut found = [0 as c_char; libc::IF_NAMESIZE];
        object::check_access(name, libc::IF_NAMESIZE, Access::Write);
        if unsafe { sys(thread, || libc::if_indextoname(index, found.as_mut_ptr())) }.is_null() {
            return Ptr::NULL;
        }
        view::write(name, unsafe { CStr::from_ptr(found.as_ptr()) }.to_bytes_with_nul());
        name
    }

    fn if_nameindex(thread: *mut Thread) -> Ptr {
        let found = unsafe {
            sys(thread, || {
                let list = libc::if_nameindex();
                if list.is_null() {
                    return None;
                }
                let mut found = Vec::new();
                let mut at = list;
                while (*at).if_index != 0 {
                    found.push(((*at).if_index, CStr::from_ptr((*at).if_name).to_bytes().to_vec()));
                    at = at.add(1);
                }
                libc::if_freenameindex(list);
                Some(found)
            })
        };
        let Some(found) = found else { return Ptr::NULL };
        let mut array = Record::new((found.len() + 1) * 16);
        for (index, (number, name)) in found.iter().enumerate() {
            array.u32(index * 16, *number).ptr(index * 16 + 8, unsafe { view::new_c_string(thread, name) });
        }
        unsafe { array.allocate(thread) }
    }

    fn if_freenameindex(thread: *mut Thread, list: Ptr) -> () {
        let mut at = list;
        loop {
            object::check_access(at, 16, Access::Read);
            let name = unsafe { ptrs::load(at.with_ptr(at.ptr.add(8))) };
            if name.ptr.is_null() {
                break;
            }
            unsafe { object::free(name) };
            at = at.with_ptr(unsafe { at.ptr.add(16) });
        }
        unsafe { object::free(list) };
    }

    fn getifaddrs(thread: *mut Thread, result: Ptr) -> c_int {
        object::check_word_access(result, Access::Write);
        let found = unsafe {
            sys(thread, || {
                let mut list = null_mut();
                if libc::getifaddrs(&mut list) != 0 {
                    return None;
                }
                let found = interface_addresses(list);
                libc::freeifaddrs(list);
                Some(found)
            })
        };
        let Some(found) = found else { return -1 };
        let mut next = Ptr::NULL;
        for entry in found.iter().rev() {
            next = unsafe { new_interface_address(thread, entry, next) };
        }
        unsafe { ptrs::store(thread, result, next) };
        0
    }

    fn freeifaddrs(thread: *mut Thread, list: Ptr) -> () {
        let mut at = list;
        while !at.ptr.is_null() {
            let next = unsafe { ptrs::load(at) };
            unsafe { object::free(at) };
            at = next;
        }
    }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![
        ("pizlonated_in6addr_any", in6addr_any as *const ()),
        ("pizlonated_in6addr_loopback", in6addr_loopback as *const ()),
        ("pizlonated___inet_pton", inet_pton::getter as *const ()),
        ("pizlonated___inet_ntop", inet_ntop::getter as *const ()),
        ("pizlonated___inet_aton", inet_aton::getter as *const ()),
        ("pizlonated___gai_strerror", gai_strerror::getter as *const ()),
    ]
}
