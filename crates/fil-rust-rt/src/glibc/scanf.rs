//! The `scanf` family: the input is a copy of the string, up to its
//! terminator, which has to be in the object, or what's read from the stream;
//! numbers go through the host's parsers on copies bounded by the field width.
//! Scanning finds every value first, then each is stored through a checked
//! pointer, so a `%s` too long for its buffer traps as the store would. A
//! stream is scanned exited, under its lock, and what was read past the last
//! match goes back to it.

use std::ffi::{CString, c_char, c_int};

use crate::abi::*;
use crate::natives::{Rest, f64_to_x87, natives};
use crate::view;

use super::varargs::Arguments;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Length {
    None,
    Char,
    Short,
    Long,
    LongLong,
    LongDouble,
    Size,
}

/// Why scanning stopped early.
enum Stop {
    /// The input ran out: `EOF` if nothing was stored yet.
    Input,
    /// It didn't match.
    Matching,
}

/// Where scanning reads from: a copy of a string, or bytes pulled from a
/// stream as they're needed.
pub(crate) struct Scanner<'a> {
    input: Vec<u8>,
    at: usize,
    more: Option<&'a mut dyn FnMut() -> Option<u8>>,
}

impl<'a> Scanner<'a> {
    pub fn of(input: Vec<u8>) -> Scanner<'a> {
        Scanner { input, at: 0, more: None }
    }

    pub fn streaming(more: &'a mut dyn FnMut() -> Option<u8>) -> Scanner<'a> {
        Scanner { input: Vec::new(), at: 0, more: Some(more) }
    }

    /// What was read but not consumed.
    pub fn rest(self) -> Vec<u8> {
        self.input[self.at..].to_vec()
    }

    fn pull(&mut self) -> bool {
        match self.more.as_mut().and_then(|more| more()) {
            Some(byte) => {
                self.input.push(byte);
                true
            }
            None => false,
        }
    }

    fn peek(&mut self) -> Option<u8> {
        if self.at == self.input.len() && !self.pull() {
            return None;
        }
        self.input.get(self.at).copied()
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    /// Up to `width` bytes from here, as a terminated copy for a host parser.
    /// From a stream, it reads ahead only bytes a number can hold.
    fn field(&mut self, width: usize) -> CString {
        let number = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.');
        if self.more.is_some() && self.input[self.at..].iter().all(number) {
            while self.input.len() - self.at < width.min(4096) && self.pull() {
                if !number(self.input.last().unwrap()) {
                    break;
                }
            }
        }
        let end = self.input.len().min(self.at.saturating_add(width));
        let field = &self.input[self.at..end];
        let field = &field[..field.iter().position(|&byte| byte == 0).unwrap_or(field.len())];
        CString::new(field).unwrap()
    }
}

/// A scanset, `%[...]`: which bytes it takes.
fn scanset(format: &[u8], at: &mut usize) -> [bool; 256] {
    let mut set = [false; 256];
    let negated = format.get(*at) == Some(&b'^');
    if negated {
        *at += 1;
    }
    let start = *at;
    while let Some(&byte) = format.get(*at) {
        if byte == b']' && *at > start {
            break;
        }
        if byte == b'-' && *at > start && format.get(*at + 1).is_some_and(|&next| next != b']') {
            let (low, high) = (format[*at - 1], format[*at + 1]);
            for value in low.min(high)..=low.max(high) {
                set[value as usize] = true;
            }
            *at += 2;
            continue;
        }
        set[byte as usize] = true;
        *at += 1;
    }
    *at += 1;
    if negated {
        for value in set.iter_mut() {
            *value = !*value;
        }
    }
    set
}

fn store_integer(target: Ptr, length: Length, value: u64) {
    let size = match length {
        Length::Char => 1,
        Length::Short => 2,
        Length::None => 4,
        _ => 8,
    };
    view::write(target, &value.to_le_bytes()[..size]);
}

fn store_float(target: Ptr, length: Length, value: f64) {
    match length {
        Length::Long => view::write(target, &value.to_le_bytes()),
        Length::LongDouble => {
            let (mantissa, sign_exponent) = f64_to_x87(value);
            let mut bytes = [0u8; 16];
            bytes[..8].copy_from_slice(&mantissa.to_le_bytes());
            bytes[8..10].copy_from_slice(&sign_exponent.to_le_bytes());
            view::write(target, &bytes);
        }
        _ => view::write(target, &(value as f32).to_le_bytes()),
    }
}

/// A value scanning found, to store through the next pointer argument.
pub(crate) enum Found {
    Integer(Length, u64),
    Pointer(u64),
    Float(Length, f64),
    /// Bytes, into a wide string if `wide`, terminated if `terminate`.
    Text { bytes: Vec<u8>, wide: bool, terminate: bool },
}

/// Scans by `format`. Returns the values to store, in order, and what the
/// call returns: how many there are, or `EOF` if the input ran out first.
pub(crate) fn parse(scanner: &mut Scanner, format: &[u8]) -> (Vec<Found>, c_int) {
    let mut found = Vec::new();
    let mut stored = 0;
    let mut converted_any = false;
    let mut at = 0;
    let result = (|| -> Result<(), Stop> {
        while at < format.len() {
            let byte = format[at];
            if byte.is_ascii_whitespace() {
                scanner.skip_space();
                at += 1;
                continue;
            }
            if byte != b'%' {
                if scanner.peek().is_none() {
                    return Err(Stop::Input);
                }
                if scanner.peek() != Some(byte) {
                    return Err(Stop::Matching);
                }
                scanner.at += 1;
                at += 1;
                continue;
            }
            at += 1;
            if format.get(at) == Some(&b'%') {
                at += 1;
                scanner.skip_space();
                match scanner.peek() {
                    None => return Err(Stop::Input),
                    Some(b'%') => scanner.at += 1,
                    Some(_) => return Err(Stop::Matching),
                }
                continue;
            }
            let suppress = format.get(at) == Some(&b'*');
            if suppress {
                at += 1;
            }
            let start = at;
            while format.get(at).is_some_and(|byte| byte.is_ascii_digit()) {
                at += 1;
            }
            let width = std::str::from_utf8(&format[start..at]).unwrap().parse::<usize>().ok().filter(|&width| width > 0);
            let mut length = Length::None;
            loop {
                length = match (format.get(at), length) {
                    (Some(b'h'), Length::Short) => Length::Char,
                    (Some(b'h'), _) => Length::Short,
                    (Some(b'l'), Length::Long) => Length::LongLong,
                    (Some(b'l'), _) => Length::Long,
                    (Some(b'q'), _) => Length::LongLong,
                    (Some(b'L'), _) => Length::LongDouble,
                    (Some(b'j' | b'z' | b't'), _) => Length::Size,
                    _ => break,
                };
                at += 1;
            }
            let Some(&conversion) = format.get(at) else { return Err(Stop::Matching) };
            at += 1;
            match conversion {
                b'n' => {
                    if !suppress {
                        found.push(Found::Integer(length, scanner.at as u64));
                    }
                }
                b'd' | b'i' | b'u' | b'o' | b'x' | b'X' | b'p' | b'b' => {
                    scanner.skip_space();
                    if scanner.peek().is_none() {
                        return Err(Stop::Input);
                    }
                    let base = match conversion {
                        b'd' | b'u' => 10,
                        b'i' => 0,
                        b'o' => 8,
                        b'b' => 2,
                        _ => 16,
                    };
                    let field = scanner.field(width.unwrap_or(usize::MAX));
                    let mut end = std::ptr::null_mut::<c_char>();
                    let value = unsafe {
                        if conversion == b'd' || conversion == b'i' {
                            libc::strtoll(field.as_ptr(), &mut end, base) as u64
                        } else {
                            libc::strtoull(field.as_ptr(), &mut end, base)
                        }
                    };
                    let consumed = end as usize - field.as_ptr() as usize;
                    if consumed == 0 {
                        return Err(Stop::Matching);
                    }
                    scanner.at += consumed;
                    converted_any = true;
                    if !suppress {
                        found.push(if conversion == b'p' { Found::Pointer(value) } else { Found::Integer(length, value) });
                        stored += 1;
                    }
                }
                b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
                    scanner.skip_space();
                    if scanner.peek().is_none() {
                        return Err(Stop::Input);
                    }
                    let field = scanner.field(width.unwrap_or(usize::MAX));
                    let mut end = std::ptr::null_mut::<c_char>();
                    let value = unsafe { libc::strtod(field.as_ptr(), &mut end) };
                    let consumed = end as usize - field.as_ptr() as usize;
                    if consumed == 0 {
                        return Err(Stop::Matching);
                    }
                    scanner.at += consumed;
                    converted_any = true;
                    if !suppress {
                        found.push(Found::Float(length, value));
                        stored += 1;
                    }
                }
                b's' | b'c' | b'[' => {
                    let set = (conversion == b'[').then(|| scanset(format, &mut at));
                    if conversion == b's' {
                        scanner.skip_space();
                    }
                    if scanner.peek().is_none() {
                        return Err(Stop::Input);
                    }
                    let width = width.unwrap_or(if conversion == b'c' { 1 } else { usize::MAX });
                    let start = scanner.at;
                    while scanner.at - start < width
                        && let Some(byte) = scanner.peek()
                    {
                        let takes = match &set {
                            Some(set) => set[byte as usize],
                            None => conversion == b'c' || !byte.is_ascii_whitespace(),
                        };
                        if !takes {
                            break;
                        }
                        scanner.at += 1;
                    }
                    let taken = scanner.input[start..scanner.at].to_vec();
                    if taken.is_empty() || conversion == b'c' && taken.len() < width {
                        return Err(if scanner.peek().is_none() { Stop::Input } else { Stop::Matching });
                    }
                    converted_any = true;
                    if !suppress {
                        found.push(Found::Text { bytes: taken, wide: length == Length::Long, terminate: conversion != b'c' });
                        stored += 1;
                    }
                }
                _ => return Err(Stop::Matching),
            }
        }
        Ok(())
    })();
    let result = match result {
        Err(Stop::Input) if stored == 0 && !converted_any => libc::EOF,
        _ => stored,
    };
    (found, result)
}

/// Stores what `parse` found through pointers from `arguments`.
pub(crate) unsafe fn store(thread: *mut Thread, found: Vec<Found>, mut arguments: Arguments) {
    for value in found {
        let target = unsafe { arguments.pointer(thread) };
        match value {
            Found::Integer(length, value) => store_integer(target, length, value),
            Found::Pointer(value) => unsafe { crate::ptrs::store(thread, target, Ptr { ptr: value as *mut u8, lower: std::ptr::null_mut() }) },
            Found::Float(length, value) => store_float(target, length, value),
            Found::Text { mut bytes, wide, terminate } => {
                if wide {
                    // Into a wide string, a character for each byte.
                    let mut units: Vec<u8> = bytes.iter().flat_map(|&byte| (byte as u32).to_le_bytes()).collect();
                    if terminate {
                        units.extend_from_slice(&[0; 4]);
                    }
                    view::write(target, &units);
                } else {
                    if terminate {
                        bytes.push(0);
                    }
                    view::write(target, &bytes);
                }
            }
        }
    }
}

unsafe fn scan_string(thread: *mut Thread, input: Ptr, format: Ptr, arguments: Arguments) -> c_int {
    let (input, format) = (view::c_string(input), view::c_string(format));
    let (found, result) = parse(&mut Scanner::of(input), &format);
    unsafe { store(thread, found, arguments) };
    result
}

natives! {
    fn sscanf(thread: *mut Thread, input: Ptr, format: Ptr, rest: Rest) -> c_int {
        unsafe { scan_string(thread, input, format, Arguments::Call(rest)) }
    }

    fn vsscanf(thread: *mut Thread, input: Ptr, format: Ptr, list: Ptr) -> c_int {
        unsafe { scan_string(thread, input, format, Arguments::List(list)) }
    }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![
        ("pizlonated___isoc99_sscanf", sscanf::getter as *const ()),
        ("pizlonated___isoc23_sscanf", sscanf::getter as *const ()),
        ("pizlonated__IO_sscanf", sscanf::getter as *const ()),
        ("pizlonated___isoc99_vsscanf", vsscanf::getter as *const ()),
        ("pizlonated___isoc23_vsscanf", vsscanf::getter as *const ()),
        ("pizlonated__IO_vsscanf", vsscanf::getter as *const ()),
    ]
}
