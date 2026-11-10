//! Building the C structs the libc hands out (`struct passwd`, `struct
//! addrinfo` and the like) from what the host returns: bytes, and pointers
//! stored with their capabilities.

use crate::abi::*;
use crate::object::{self, Access};
use crate::{ptrs, thread, view};

/// A struct's contents: its bytes, and the pointers to store over them.
pub(crate) struct Record {
    bytes: Vec<u8>,
    ptrs: Vec<(usize, Ptr)>,
}

impl Record {
    pub fn new(size: usize) -> Record {
        Record { bytes: vec![0; size], ptrs: Vec::new() }
    }

    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    pub fn bytes(&mut self, offset: usize, data: &[u8]) -> &mut Record {
        self.bytes[offset..offset + data.len()].copy_from_slice(data);
        self
    }

    pub fn i32(&mut self, offset: usize, value: i32) -> &mut Record {
        self.bytes(offset, &value.to_le_bytes())
    }

    pub fn u32(&mut self, offset: usize, value: u32) -> &mut Record {
        self.bytes(offset, &value.to_le_bytes())
    }

    pub fn i64(&mut self, offset: usize, value: i64) -> &mut Record {
        self.bytes(offset, &value.to_le_bytes())
    }

    pub fn ptr(&mut self, offset: usize, value: Ptr) -> &mut Record {
        assert!(offset.is_multiple_of(WORD_SIZE) && offset + WORD_SIZE <= self.bytes.len());
        self.ptrs.push((offset, value));
        self
    }

    /// Writes the struct at `dst`, which must have room.
    pub unsafe fn write(&self, me: *mut Thread, dst: Ptr) {
        object::check_access(dst, self.bytes.len(), Access::Write);
        view::write(dst, &self.bytes);
        for &(offset, value) in &self.ptrs {
            unsafe { ptrs::store(me, dst.with_ptr(dst.ptr.add(offset)), value) };
        }
    }

    /// The struct in an object of its own, tracked by this native.
    pub unsafe fn allocate(&self, me: *mut Thread) -> Ptr {
        unsafe {
            let object = object::allocate(me, self.bytes.len().max(1), 0);
            thread::track(me, object);
            let ptr = Ptr::for_object(object);
            self.write(me, ptr);
            ptr
        }
    }
}

/// A new terminated copy of `bytes`, or null for `None`, tracked by this
/// native.
pub(crate) unsafe fn string(me: *mut Thread, bytes: Option<&[u8]>) -> Ptr {
    match bytes {
        Some(bytes) => unsafe { view::new_c_string(me, bytes) },
        None => Ptr::NULL,
    }
}

/// A new null-terminated array of new strings, tracked by this native.
pub(crate) unsafe fn strings(me: *mut Thread, items: &[Vec<u8>]) -> Ptr {
    let mut array = Record::new((items.len() + 1) * WORD_SIZE);
    for (index, item) in items.iter().enumerate() {
        array.ptr(index * WORD_SIZE, unsafe { view::new_c_string(me, item) });
    }
    unsafe { array.allocate(me) }
}

/// The strings of a host `char **` array, up to its null.
pub(crate) unsafe fn host_strings(mut array: *const *const std::ffi::c_char) -> Vec<Vec<u8>> {
    let mut items = Vec::new();
    if array.is_null() {
        return items;
    }
    unsafe {
        while !(*array).is_null() {
            items.push(std::ffi::CStr::from_ptr(*array).to_bytes().to_vec());
            array = array.add(1);
        }
    }
    items
}

/// A host string, if it isn't null.
pub(crate) unsafe fn host_string<'a>(text: *const std::ffi::c_char) -> Option<&'a [u8]> {
    (!text.is_null()).then(|| unsafe { std::ffi::CStr::from_ptr(text) }.to_bytes())
}

/// The caller's buffer, for the `_r` functions that put a struct's strings
/// there: each one goes after the last, and running out of room is `ERANGE`.
pub(crate) struct Arena {
    buffer: Ptr,
    size: usize,
    used: usize,
}

pub(crate) struct OutOfRoom;

impl Arena {
    pub fn new(buffer: Ptr, size: usize) -> Arena {
        object::check_access(buffer, size, Access::Write);
        Arena { buffer, size, used: 0 }
    }

    fn take(&mut self, size: usize, alignment: usize) -> Result<Ptr, OutOfRoom> {
        let address = (self.buffer.ptr as usize + self.used).next_multiple_of(alignment);
        let start = address - self.buffer.ptr as usize;
        if start.checked_add(size).is_none_or(|end| end > self.size) {
            return Err(OutOfRoom);
        }
        self.used = start + size;
        Ok(self.buffer.with_ptr(address as *mut u8))
    }

    /// A terminated copy of `bytes`, or null for `None`.
    pub fn string(&mut self, bytes: Option<&[u8]>) -> Result<Ptr, OutOfRoom> {
        let Some(bytes) = bytes else { return Ok(Ptr::NULL) };
        let at = self.take(bytes.len() + 1, 1)?;
        let mut copy = bytes.to_vec();
        copy.push(0);
        view::write(at, &copy);
        Ok(at)
    }

    /// A null-terminated array of copies of `items`.
    pub unsafe fn strings(&mut self, me: *mut Thread, items: &[Vec<u8>]) -> Result<Ptr, OutOfRoom> {
        let array = self.take((items.len() + 1) * WORD_SIZE, WORD_SIZE)?;
        let copies = items.iter().map(|item| self.string(Some(item))).collect::<Result<Vec<_>, _>>()?;
        let mut record = Record::new((items.len() + 1) * WORD_SIZE);
        for (index, &copy) in copies.iter().enumerate() {
            record.ptr(index * WORD_SIZE, copy);
        }
        unsafe { record.write(me, array) };
        Ok(array)
    }

    /// Room for `size` bytes at `alignment`, filled with `bytes`.
    pub fn bytes(&mut self, bytes: &[u8], alignment: usize) -> Result<Ptr, OutOfRoom> {
        let at = self.take(bytes.len(), alignment)?;
        view::write(at, bytes);
        Ok(at)
    }
}

/// Calls a host `_r` function with a buffer that grows while it answers
/// `ERANGE`. `call` turns what it gets into owned values before the buffer
/// goes.
pub(crate) fn growing<R>(mut call: impl FnMut(&mut [u8]) -> Result<R, std::ffi::c_int>) -> Result<R, std::ffi::c_int> {
    let mut size = 1024;
    loop {
        let mut buffer = vec![0u8; size];
        match call(&mut buffer) {
            Err(libc::ERANGE) if size < 1 << 24 => size *= 2,
            result => return result,
        }
    }
}

/// Where a struct's strings and arrays go: new objects, for the functions
/// that return static storage, or the caller's buffer, for the `_r` ones.
pub(crate) enum Place<'a> {
    New(*mut Thread),
    Buffer(*mut Thread, &'a mut Arena),
}

impl Place<'_> {
    pub fn string(&mut self, bytes: Option<&[u8]>) -> Result<Ptr, OutOfRoom> {
        match self {
            Place::New(me) => Ok(unsafe { string(*me, bytes) }),
            Place::Buffer(_, arena) => arena.string(bytes),
        }
    }

    /// A null-terminated array of strings.
    pub fn strings(&mut self, items: &[Vec<u8>]) -> Result<Ptr, OutOfRoom> {
        match self {
            Place::New(me) => Ok(unsafe { strings(*me, items) }),
            Place::Buffer(me, arena) => unsafe { arena.strings(*me, items) },
        }
    }

    /// A null-terminated array of pointers to copies of `blocks`, each
    /// aligned to a word.
    pub fn blocks(&mut self, blocks: &[Vec<u8>]) -> Result<Ptr, OutOfRoom> {
        let (me, copies) = match self {
            Place::New(me) => (*me, blocks.iter().map(|block| unsafe { Record::new(block.len()).bytes(0, block).allocate(*me) }).collect()),
            Place::Buffer(me, arena) => (*me, blocks.iter().map(|block| arena.bytes(block, WORD_SIZE)).collect::<Result<Vec<_>, _>>()?),
        };
        let mut array = Record::new((blocks.len() + 1) * WORD_SIZE);
        for (index, &copy) in copies.iter().enumerate() {
            array.ptr(index * WORD_SIZE, copy);
        }
        self.record(me, &array)
    }

    /// `record` where its strings went.
    pub fn record(&mut self, me: *mut Thread, record: &Record) -> Result<Ptr, OutOfRoom> {
        match self {
            Place::New(_) => Ok(unsafe { record.allocate(me) }),
            Place::Buffer(_, arena) => {
                let at = arena.bytes(&vec![0; record.size()], WORD_SIZE)?;
                unsafe { record.write(me, at) };
                Ok(at)
            }
        }
    }
}

/// Host resources a program holds through objects that stand for them: a
/// resource is found by its object's identity, never by what the program
/// wrote anywhere. Removing one drops the table's reference; a call still
/// using it holds its own until it's done.
pub(crate) struct Handles<T> {
    map: std::sync::Mutex<Option<std::collections::HashMap<usize, std::sync::Arc<T>>>>,
    what: &'static str,
}

impl<T> Handles<T> {
    pub const fn new(what: &'static str) -> Handles<T> {
        Handles { map: std::sync::Mutex::new(None), what }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<std::collections::HashMap<usize, std::sync::Arc<T>>>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new object standing for `value`, tracked by this native.
    pub unsafe fn insert(&self, me: *mut Thread, value: T) -> Ptr {
        unsafe {
            let object = object::allocate(me, WORD_SIZE, 0);
            thread::track(me, object);
            let handle = Ptr::for_object(object);
            self.lock().get_or_insert_with(Default::default).insert(handle.lower as usize, std::sync::Arc::new(value));
            handle
        }
    }

    fn find(&self, handle: Ptr) -> Option<std::sync::Arc<T>> {
        if handle.ptr != handle.lower {
            return None;
        }
        self.lock().as_ref().and_then(|map| map.get(&(handle.lower as usize)).cloned())
    }

    /// What `handle` stands for, which has to be one of these.
    pub fn get(&self, handle: Ptr) -> std::sync::Arc<T> {
        self.find(handle).unwrap_or_else(|| crate::failure::safety_panic(format_args!("not {} this libc made (ptr = {:p}).", self.what, handle.ptr)))
    }

    /// Forgets `handle` and frees its object.
    pub unsafe fn remove(&self, handle: Ptr) -> std::sync::Arc<T> {
        let value = self.get(handle);
        self.lock().as_mut().unwrap().remove(&(handle.lower as usize));
        unsafe { object::free(handle) };
        value
    }

    pub fn for_each_root(&self, visit: &mut impl FnMut(*mut Object)) {
        for &lower in self.lock().iter().flat_map(|map| map.keys()) {
            visit(object_for_lower(lower as *mut u8));
        }
    }
}
