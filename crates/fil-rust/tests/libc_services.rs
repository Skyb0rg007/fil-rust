//! The glibc flavor's libc services against the host's: the same fixture,
//! built for each, must write the same transcript of message catalogs, names
//! and addresses, users, terminals, patterns, character sets, option parsing,
//! stream scanning, temporary files, path names, random numbers, obstacks,
//! directory scans and child processes. What the libc hands out stands for the
//! host's by identity, so made-up or freed ones trap.
#![cfg(feature = "glibc")]

mod common;

use std::ffi::{CString, c_char};
use std::path::PathBuf;
use std::sync::OnceLock;

use common::differential::{self, Host};
use common::{fixture, flavor};
use fil_rust::{Config, Flavor, Library, Runtime};

const FIXTURE: &str = "libc_services.c";
const CHILD: &str = "FIL_RUST_LIBC_SERVICES_CHILD";

fn runtime() -> Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    *RUNTIME.get_or_init(|| Runtime::start(Config::from_env_for(flavor()).unwrap()).unwrap())
}

fn library() -> &'static Library {
    static LIBRARY: OnceLock<Library> = OnceLock::new();
    LIBRARY.get_or_init(|| runtime().load(fixture(FIXTURE)).unwrap())
}

fn glibc() -> bool {
    flavor() == Flavor::Glibc
}

fn scratch(name: &str) -> PathBuf {
    differential::scratch(&format!("libc_services.{name}"))
}

/// Where the fixture finds a shell for the spawns that need a path.
fn find_shell() {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let shell = std::env::split_paths(&path).map(|dir| dir.join("sh")).find(|candidate| candidate.exists());
    if let Some(shell) = shell {
        // SAFETY: set before either build runs, and read only by them.
        unsafe { std::env::set_var("FIL_RUST_SH", shell) };
    }
}

fn host_transcript() -> String {
    let host = Host::build(FIXTURE, &[]);
    let write: extern "C" fn(*const c_char) = unsafe { host.function("write_transcript") };
    let directory = CString::new(scratch("host").to_str().unwrap()).unwrap();
    write(directory.as_ptr());
    host.transcript()
}

fn fil_transcript() -> String {
    let library = library();
    runtime().run(|fil| {
        let directory = fil.c_str(scratch("fil").to_str().unwrap()).unwrap();
        library.function::<fn(fil_rust::Ptr<c_char>)>(fil, "write_transcript").unwrap().call(fil, (directory,)).unwrap();
        differential::fil_transcript(fil, library)
    })
}

#[test]
fn matches_the_host_libc() {
    if !glibc() {
        return;
    }
    find_shell();
    let (host, fil) = (host_transcript(), fil_transcript());
    for dir in ["host", "fil"] {
        std::fs::remove_dir_all(scratch(dir)).unwrap();
    }
    differential::assert_same(&host, &fil, 150);
}

#[test]
#[ignore = "run by the other tests, in a process of its own"]
fn child() {
    let library = library();
    let name = std::env::var(CHILD).unwrap();
    runtime().run(|fil| {
        let _ = library.function::<fn() -> i32>(fil, &name).unwrap().call(fil, ());
    });
}

#[test]
fn handles_are_known_by_identity() {
    if !glibc() {
        return;
    }
    let fails = |case, message| differential::fails(CHILD, case, message);
    fails("regex_never_compiled", "not a regex_t this libc made");
    fails("regex_after_free", "not a regex_t this libc made");
    fails("iconv_made_up", "not an iconv_t this libc made");
    fails("iconv_after_close", "not an iconv_t this libc made");
    fails("spawn_actions_never_initialized", "not a posix_spawn_file_actions_t this libc made");
}

#[test]
fn misuse_fails_as_compiled_code_would() {
    if !glibc() {
        return;
    }
    let fails = |case, message| differential::fails(CHILD, case, message);
    fails("obstack_free_foreign", "obstack_free of an object not in the obstack");
    fails("glob_result_overrun", "cannot read");
    fails("iconv_output_too_long", "cannot write 4096 bytes");
    fails("exec_list_unterminated", "no null at its end");
}
