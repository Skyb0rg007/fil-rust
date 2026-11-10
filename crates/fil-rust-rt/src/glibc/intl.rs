//! `<libintl.h>`. The libc has only the C locale, where nothing is
//! translated: each function hands back the message it was given, as glibc's
//! do when no catalog applies. Domains, their directories and codesets are
//! remembered, so what's read back is what was set.

use std::collections::HashMap;
use std::ffi::{c_int, c_ulong};
use std::sync::Mutex;

use crate::abi::*;
use crate::natives::natives;
use crate::view;

use super::interned;

struct Domains {
    current: Vec<u8>,
    directories: HashMap<Vec<u8>, Vec<u8>>,
    codesets: HashMap<Vec<u8>, Vec<u8>>,
}

static DOMAINS: Mutex<Option<Domains>> = Mutex::new(None);

/// Where catalogs are looked for unless a domain is bound elsewhere: the
/// host glibc's, as `bindtextdomain` reports it.
fn default_directory() -> Vec<u8> {
    unsafe extern "C" {
        fn bindtextdomain(domain: *const std::ffi::c_char, directory: *const std::ffi::c_char) -> *mut std::ffi::c_char;
    }
    let directory = unsafe { bindtextdomain(c"fil-rust: no such domain".as_ptr(), std::ptr::null()) };
    if directory.is_null() { b"/usr/share/locale".to_vec() } else { unsafe { std::ffi::CStr::from_ptr(directory) }.to_bytes().to_vec() }
}

fn with<R>(body: impl FnOnce(&mut Domains) -> R) -> R {
    let mut domains = DOMAINS.lock().unwrap_or_else(|e| e.into_inner());
    body(domains.get_or_insert_with(|| Domains { current: b"messages".to_vec(), directories: HashMap::new(), codesets: HashMap::new() }))
}

fn plural(singular: Ptr, plural: Ptr, count: c_ulong) -> Ptr {
    if count == 1 { singular } else { plural }
}

natives! {
    fn gettext(thread: *mut Thread, message: Ptr) -> Ptr {
        message
    }

    fn dgettext(thread: *mut Thread, domain: Ptr, message: Ptr) -> Ptr {
        message
    }

    fn dcgettext(thread: *mut Thread, domain: Ptr, message: Ptr, category: c_int) -> Ptr {
        message
    }

    fn ngettext(thread: *mut Thread, singular: Ptr, plural_form: Ptr, count: c_ulong) -> Ptr {
        plural(singular, plural_form, count)
    }

    fn dngettext(thread: *mut Thread, domain: Ptr, singular: Ptr, plural_form: Ptr, count: c_ulong) -> Ptr {
        plural(singular, plural_form, count)
    }

    fn dcngettext(thread: *mut Thread, domain: Ptr, singular: Ptr, plural_form: Ptr, count: c_ulong, category: c_int) -> Ptr {
        plural(singular, plural_form, count)
    }

    fn textdomain(thread: *mut Thread, domain: Ptr) -> Ptr {
        let name = if domain.ptr.is_null() {
            with(|domains| domains.current.clone())
        } else {
            let mut name = view::c_string(domain);
            if name.is_empty() {
                name = b"messages".to_vec();
            }
            with(|domains| domains.current = name.clone());
            name
        };
        unsafe { interned(thread, &name) }
    }

    fn bindtextdomain(thread: *mut Thread, domain: Ptr, directory: Ptr) -> Ptr {
        if domain.ptr.is_null() {
            return Ptr::NULL;
        }
        let domain = view::c_string(domain);
        if domain.is_empty() {
            return Ptr::NULL;
        }
        let directory = if directory.ptr.is_null() {
            with(|domains| domains.directories.get(&domain).cloned()).unwrap_or_else(default_directory)
        } else {
            let directory = view::c_string(directory);
            with(|domains| domains.directories.insert(domain, directory.clone()));
            directory
        };
        unsafe { interned(thread, &directory) }
    }

    fn bind_textdomain_codeset(thread: *mut Thread, domain: Ptr, codeset: Ptr) -> Ptr {
        if domain.ptr.is_null() {
            return Ptr::NULL;
        }
        let domain = view::c_string(domain);
        if domain.is_empty() {
            return Ptr::NULL;
        }
        let codeset = if codeset.ptr.is_null() {
            with(|domains| domains.codesets.get(&domain).cloned())
        } else {
            let codeset = view::c_string(codeset);
            with(|domains| domains.codesets.insert(domain, codeset.clone()));
            Some(codeset)
        };
        match codeset {
            Some(codeset) => unsafe { interned(thread, &codeset) },
            None => Ptr::NULL,
        }
    }
}

/// `_libc_intl_domainname`: the libc's own domain, as a `char[]`.
unsafe extern "C" fn libc_domain(me: *mut Thread, _: *const Origin) -> Ptr {
    unsafe { interned(me, b"libc") }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![
        ("pizlonated___dcgettext", dcgettext::getter as *const ()),
        ("pizlonated___dgettext", dgettext::getter as *const ()),
        ("pizlonated___gettext", gettext::getter as *const ()),
        ("pizlonated___dcngettext", dcngettext::getter as *const ()),
        ("pizlonated___dngettext", dngettext::getter as *const ()),
        ("pizlonated___ngettext", ngettext::getter as *const ()),
        ("pizlonated___textdomain", textdomain::getter as *const ()),
        ("pizlonated___bindtextdomain", bindtextdomain::getter as *const ()),
        ("pizlonated___bind_textdomain_codeset", bind_textdomain_codeset::getter as *const ()),
        ("pizlonated__libc_intl_domainname", libc_domain as *const ()),
    ]
}
