//! The `exec` family, `posix_spawn` and `system`, over the host's, with the
//! arguments copied first. The environment is the process's, so the forms
//! without one pass the host's on.
//!
//! A `posix_spawn_file_actions_t` holds an object standing for its list of
//! actions where glibc keeps its pointer; the list is built into a host one
//! for each spawn. A `posix_spawnattr_t` is plain data in the host's layout.

use std::ffi::{CString, c_int, c_short};
use std::sync::Mutex;

use crate::abi::*;
use crate::natives::{Rest, natives};
use crate::object::{self, Access};
use crate::process::{Strings, strings, strings_or_null};
use crate::ptrs;
use crate::sys::{one_in, one_out, plain, sys, text};

use super::records::Handles;

const _: () = assert!(size_of::<libc::posix_spawnattr_t>() == 336);
const _: () = assert!(size_of::<libc::posix_spawn_file_actions_t>() == 80);

const ACTIONS_SIZE: usize = 80;
const ACTIONS_HANDLE: usize = 8;

enum Action {
    Open { fd: c_int, path: CString, flags: c_int, mode: libc::mode_t },
    Close(c_int),
    Dup2(c_int, c_int),
    Chdir(CString),
    Fchdir(c_int),
    Closefrom(c_int),
    Tcsetpgrp(c_int),
}

static ACTIONS: Handles<Mutex<Vec<Action>>> = Handles::new("a posix_spawn_file_actions_t");

pub fn for_each_root(visit: &mut impl FnMut(*mut Object)) {
    ACTIONS.for_each_root(visit);
}

fn handle_at(actions: Ptr) -> Ptr {
    object::check_access(actions, ACTIONS_SIZE, Access::Read);
    unsafe { ptrs::load(actions.with_ptr(actions.ptr.add(ACTIONS_HANDLE))) }
}

fn add(actions: Ptr, action: Action) -> c_int {
    ACTIONS.get(handle_at(actions)).lock().unwrap_or_else(|e| e.into_inner()).push(action);
    0
}

/// A host list of `actions`, destroyed when dropped.
struct HostActions(libc::posix_spawn_file_actions_t);

impl HostActions {
    unsafe fn of(actions: &[Action]) -> Result<HostActions, c_int> {
        let mut host = HostActions(unsafe { std::mem::zeroed() });
        unsafe { libc::posix_spawn_file_actions_init(&mut host.0) };
        for action in actions {
            let list = &mut host.0;
            let status = unsafe {
                match action {
                    Action::Open { fd, path, flags, mode } => libc::posix_spawn_file_actions_addopen(list, *fd, path.as_ptr(), *flags, *mode),
                    Action::Close(fd) => libc::posix_spawn_file_actions_addclose(list, *fd),
                    Action::Dup2(fd, new) => libc::posix_spawn_file_actions_adddup2(list, *fd, *new),
                    Action::Chdir(path) => libc::posix_spawn_file_actions_addchdir_np(list, path.as_ptr()),
                    Action::Fchdir(fd) => libc::posix_spawn_file_actions_addfchdir_np(list, *fd),
                    Action::Closefrom(fd) => libc::posix_spawn_file_actions_addclosefrom_np(list, *fd),
                    Action::Tcsetpgrp(fd) => libc::posix_spawn_file_actions_addtcsetpgrp_np(list, *fd),
                }
            };
            if status != 0 {
                return Err(status);
            }
        }
        Ok(host)
    }
}

impl Drop for HostActions {
    fn drop(&mut self) {
        unsafe { libc::posix_spawn_file_actions_destroy(&mut self.0) };
    }
}

type Spawner = unsafe extern "C" fn(
    *mut libc::pid_t,
    *const std::ffi::c_char,
    *const libc::posix_spawn_file_actions_t,
    *const libc::posix_spawnattr_t,
    *const *mut std::ffi::c_char,
    *const *mut std::ffi::c_char,
) -> c_int;

#[allow(clippy::too_many_arguments)]
unsafe fn spawn(thread: *mut Thread, spawner: Spawner, pid: Ptr, path: Ptr, actions: Ptr, attributes: Ptr, arguments: Ptr, environment: Ptr) -> c_int {
    let path = unsafe { text(path) };
    let host_actions = if actions.ptr.is_null() {
        None
    } else {
        let list = ACTIONS.get(handle_at(actions));
        let list = list.lock().unwrap_or_else(|e| e.into_inner());
        match unsafe { HostActions::of(&list) } {
            Ok(host) => Some(host),
            Err(error) => return error,
        }
    };
    let attributes = if attributes.ptr.is_null() { None } else { Some(unsafe { one_in::<libc::posix_spawnattr_t>(attributes).read_unaligned() }) };
    let arguments = unsafe { strings(thread, arguments) };
    let environment = unsafe { strings_or_null(thread, environment) };
    let environment = environment.as_ref().map_or_else(|| unsafe { host_environ() }, |environment| environment.pointers.as_ptr());
    let pid = if pid.ptr.is_null() { std::ptr::null_mut() } else { one_out::<libc::pid_t>(pid) };
    let mut child = 0;
    let status = unsafe {
        plain(thread, || {
            spawner(
                &mut child,
                path.as_ptr(),
                host_actions.as_ref().map_or(std::ptr::null(), |host| &host.0),
                attributes.as_ref().map_or(std::ptr::null(), |attributes| attributes),
                arguments.pointers.as_ptr().cast(),
                environment.cast(),
            )
        })
    };
    if status == 0 && !pid.is_null() {
        unsafe { pid.write_unaligned(child) };
    }
    status
}

unsafe fn host_environ() -> *const *const std::ffi::c_char {
    unsafe extern "C" {
        static environ: *const *const std::ffi::c_char;
    }
    unsafe { environ }
}

/// The list arguments of `execl` and its kin, up to the null that ends them.
unsafe fn listed(thread: *mut Thread, first: Ptr, rest: &mut Rest) -> Strings {
    let mut items = Vec::new();
    let mut next = first;
    while !next.ptr.is_null() {
        items.push(unsafe { text(next) });
        if !rest.has_next() {
            crate::failure::safety_panic(format_args!("exec's argument list has no null at its end."));
        }
        next = unsafe { rest.next::<Ptr>(thread) };
    }
    Strings::of(items)
}

/// Runs a host `exec` call, which only returns if it fails.
unsafe fn exec(thread: *mut Thread, call: impl FnOnce() -> c_int) -> c_int {
    unsafe { sys(thread, call) };
    -1
}

/// One spawn attribute, edited on a copy and written back.
fn edit_attributes(attributes: Ptr, edit: impl FnOnce(&mut libc::posix_spawnattr_t) -> c_int) -> c_int {
    let place = one_out::<libc::posix_spawnattr_t>(attributes);
    let mut value = unsafe { place.read_unaligned() };
    let status = edit(&mut value);
    if status == 0 {
        unsafe { place.write_unaligned(value) };
    }
    status
}

fn read_attributes(attributes: Ptr) -> libc::posix_spawnattr_t {
    unsafe { one_in::<libc::posix_spawnattr_t>(attributes).read_unaligned() }
}

natives! {
    fn execv(thread: *mut Thread, path: Ptr, arguments: Ptr) -> c_int {
        let path = unsafe { text(path) };
        let arguments = unsafe { strings(thread, arguments) };
        unsafe { exec(thread, || libc::execv(path.as_ptr(), arguments.pointers.as_ptr())) }
    }

    fn execvp(thread: *mut Thread, file: Ptr, arguments: Ptr) -> c_int {
        let file = unsafe { text(file) };
        let arguments = unsafe { strings(thread, arguments) };
        unsafe { exec(thread, || libc::execvp(file.as_ptr(), arguments.pointers.as_ptr())) }
    }

    fn execvpe(thread: *mut Thread, file: Ptr, arguments: Ptr, environment: Ptr) -> c_int {
        let file = unsafe { text(file) };
        let arguments = unsafe { strings(thread, arguments) };
        let environment = unsafe { strings(thread, environment) };
        unsafe { exec(thread, || libc::execvpe(file.as_ptr(), arguments.pointers.as_ptr(), environment.pointers.as_ptr())) }
    }

    fn execl(thread: *mut Thread, path: Ptr, first: Ptr, rest: Rest) -> c_int {
        let mut rest = rest;
        let path = unsafe { text(path) };
        let arguments = unsafe { listed(thread, first, &mut rest) };
        unsafe { exec(thread, || libc::execv(path.as_ptr(), arguments.pointers.as_ptr())) }
    }

    fn execlp(thread: *mut Thread, file: Ptr, first: Ptr, rest: Rest) -> c_int {
        let mut rest = rest;
        let file = unsafe { text(file) };
        let arguments = unsafe { listed(thread, first, &mut rest) };
        unsafe { exec(thread, || libc::execvp(file.as_ptr(), arguments.pointers.as_ptr())) }
    }

    // The environment comes after the list's null.
    fn execle(thread: *mut Thread, path: Ptr, first: Ptr, rest: Rest) -> c_int {
        let mut rest = rest;
        let path = unsafe { text(path) };
        let arguments = unsafe { listed(thread, first, &mut rest) };
        if !rest.has_next() {
            crate::failure::safety_panic(format_args!("execle has no environment after its argument list."));
        }
        let environment = unsafe { strings(thread, rest.next::<Ptr>(thread)) };
        unsafe { exec(thread, || libc::execve(path.as_ptr(), arguments.pointers.as_ptr(), environment.pointers.as_ptr())) }
    }

    fn system(thread: *mut Thread, command: Ptr) -> c_int {
        if command.ptr.is_null() {
            return unsafe { plain(thread, || libc::system(std::ptr::null())) };
        }
        let command = unsafe { text(command) };
        unsafe { sys(thread, || libc::system(command.as_ptr())) }
    }

    fn posix_spawn(thread: *mut Thread, pid: Ptr, path: Ptr, actions: Ptr, attributes: Ptr, arguments: Ptr, environment: Ptr) -> c_int {
        unsafe { spawn(thread, libc::posix_spawn, pid, path, actions, attributes, arguments, environment) }
    }

    fn posix_spawnp(thread: *mut Thread, pid: Ptr, file: Ptr, actions: Ptr, attributes: Ptr, arguments: Ptr, environment: Ptr) -> c_int {
        unsafe { spawn(thread, libc::posix_spawnp, pid, file, actions, attributes, arguments, environment) }
    }

    fn posix_spawn_file_actions_init(thread: *mut Thread, actions: Ptr) -> c_int {
        object::check_access(actions, ACTIONS_SIZE, Access::Write);
        crate::view::write(actions, &[0; ACTIONS_SIZE]);
        let handle = unsafe { ACTIONS.insert(thread, Mutex::new(Vec::new())) };
        unsafe { ptrs::store(thread, actions.with_ptr(actions.ptr.add(ACTIONS_HANDLE)), handle) };
        0
    }

    fn posix_spawn_file_actions_destroy(thread: *mut Thread, actions: Ptr) -> c_int {
        drop(unsafe { ACTIONS.remove(handle_at(actions)) });
        unsafe { ptrs::store(thread, actions.with_ptr(actions.ptr.add(ACTIONS_HANDLE)), Ptr::NULL) };
        0
    }

    fn posix_spawn_file_actions_addopen(thread: *mut Thread, actions: Ptr, fd: c_int, path: Ptr, flags: c_int, mode: u32) -> c_int {
        if fd < 0 {
            return libc::EBADF;
        }
        let path = unsafe { text(path) };
        add(actions, Action::Open { fd, path, flags, mode })
    }

    fn posix_spawn_file_actions_addclose(thread: *mut Thread, actions: Ptr, fd: c_int) -> c_int {
        if fd < 0 { libc::EBADF } else { add(actions, Action::Close(fd)) }
    }

    fn posix_spawn_file_actions_adddup2(thread: *mut Thread, actions: Ptr, fd: c_int, new: c_int) -> c_int {
        if fd < 0 || new < 0 { libc::EBADF } else { add(actions, Action::Dup2(fd, new)) }
    }

    fn posix_spawn_file_actions_addchdir_np(thread: *mut Thread, actions: Ptr, path: Ptr) -> c_int {
        let path = unsafe { text(path) };
        add(actions, Action::Chdir(path))
    }

    fn posix_spawn_file_actions_addfchdir_np(thread: *mut Thread, actions: Ptr, fd: c_int) -> c_int {
        if fd < 0 { libc::EBADF } else { add(actions, Action::Fchdir(fd)) }
    }

    fn posix_spawn_file_actions_addclosefrom_np(thread: *mut Thread, actions: Ptr, fd: c_int) -> c_int {
        if fd < 0 { libc::EBADF } else { add(actions, Action::Closefrom(fd)) }
    }

    fn posix_spawn_file_actions_addtcsetpgrp_np(thread: *mut Thread, actions: Ptr, fd: c_int) -> c_int {
        if fd < 0 { libc::EBADF } else { add(actions, Action::Tcsetpgrp(fd)) }
    }

    fn posix_spawnattr_init(thread: *mut Thread, attributes: Ptr) -> c_int {
        let place = one_out::<libc::posix_spawnattr_t>(attributes);
        let mut value = unsafe { std::mem::zeroed() };
        unsafe { libc::posix_spawnattr_init(&mut value) };
        unsafe { place.write_unaligned(value) };
        0
    }

    fn posix_spawnattr_destroy(thread: *mut Thread, attributes: Ptr) -> c_int {
        one_out::<libc::posix_spawnattr_t>(attributes);
        0
    }

    fn posix_spawnattr_getflags(thread: *mut Thread, attributes: Ptr, flags: Ptr) -> c_int {
        let flags = one_out::<c_short>(flags);
        let mut value = 0;
        unsafe { libc::posix_spawnattr_getflags(&read_attributes(attributes), &mut value) };
        unsafe { flags.write_unaligned(value) };
        0
    }

    fn posix_spawnattr_setflags(thread: *mut Thread, attributes: Ptr, flags: c_short) -> c_int {
        edit_attributes(attributes, |value| unsafe { libc::posix_spawnattr_setflags(value, flags) })
    }

    fn posix_spawnattr_getpgroup(thread: *mut Thread, attributes: Ptr, group: Ptr) -> c_int {
        let group = one_out::<libc::pid_t>(group);
        let mut value = 0;
        unsafe { libc::posix_spawnattr_getpgroup(&read_attributes(attributes), &mut value) };
        unsafe { group.write_unaligned(value) };
        0
    }

    fn posix_spawnattr_setpgroup(thread: *mut Thread, attributes: Ptr, group: c_int) -> c_int {
        edit_attributes(attributes, |value| unsafe { libc::posix_spawnattr_setpgroup(value, group) })
    }

    fn posix_spawnattr_getsigdefault(thread: *mut Thread, attributes: Ptr, set: Ptr) -> c_int {
        let set = one_out::<libc::sigset_t>(set);
        let mut value = unsafe { std::mem::zeroed() };
        unsafe { libc::posix_spawnattr_getsigdefault(&read_attributes(attributes), &mut value) };
        unsafe { set.write_unaligned(value) };
        0
    }

    fn posix_spawnattr_setsigdefault(thread: *mut Thread, attributes: Ptr, set: Ptr) -> c_int {
        let set = unsafe { one_in::<libc::sigset_t>(set).read_unaligned() };
        edit_attributes(attributes, |value| unsafe { libc::posix_spawnattr_setsigdefault(value, &set) })
    }

    fn posix_spawnattr_getsigmask(thread: *mut Thread, attributes: Ptr, set: Ptr) -> c_int {
        let set = one_out::<libc::sigset_t>(set);
        let mut value = unsafe { std::mem::zeroed() };
        unsafe { libc::posix_spawnattr_getsigmask(&read_attributes(attributes), &mut value) };
        unsafe { set.write_unaligned(value) };
        0
    }

    fn posix_spawnattr_setsigmask(thread: *mut Thread, attributes: Ptr, set: Ptr) -> c_int {
        let set = unsafe { one_in::<libc::sigset_t>(set).read_unaligned() };
        edit_attributes(attributes, |value| unsafe { libc::posix_spawnattr_setsigmask(value, &set) })
    }

    fn posix_spawnattr_getschedpolicy(thread: *mut Thread, attributes: Ptr, policy: Ptr) -> c_int {
        let policy = one_out::<c_int>(policy);
        let mut value = 0;
        unsafe { libc::posix_spawnattr_getschedpolicy(&read_attributes(attributes), &mut value) };
        unsafe { policy.write_unaligned(value) };
        0
    }

    fn posix_spawnattr_setschedpolicy(thread: *mut Thread, attributes: Ptr, policy: c_int) -> c_int {
        edit_attributes(attributes, |value| unsafe { libc::posix_spawnattr_setschedpolicy(value, policy) })
    }

    fn posix_spawnattr_getschedparam(thread: *mut Thread, attributes: Ptr, parameter: Ptr) -> c_int {
        let parameter = one_out::<libc::sched_param>(parameter);
        let mut value = unsafe { std::mem::zeroed() };
        unsafe { libc::posix_spawnattr_getschedparam(&read_attributes(attributes), &mut value) };
        unsafe { parameter.write_unaligned(value) };
        0
    }

    fn posix_spawnattr_setschedparam(thread: *mut Thread, attributes: Ptr, parameter: Ptr) -> c_int {
        let parameter = unsafe { one_in::<libc::sched_param>(parameter).read_unaligned() };
        edit_attributes(attributes, |value| unsafe { libc::posix_spawnattr_setschedparam(value, &parameter) })
    }
}

pub fn aliases() -> Vec<(&'static str, *const ())> {
    vec![("pizlonated___libc_system", system::getter as *const ())]
}
