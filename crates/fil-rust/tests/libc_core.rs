//! The glibc flavor's libc core against the host's: the same fixture, built
//! for each, must write the same transcript of string, memory, ctype, parsing,
//! allocation, error text, environment, time and system call results. Misuse
//! fails as compiled code would, other threads moving a string's terminator
//! change answers, never safety, and the environment is the one Rust sees.
#![cfg(feature = "glibc")]

mod common;

use std::sync::OnceLock;

use common::differential::{self, Host};
use common::{fixture_with, flavor};
use fil_rust::{Config, Flavor, Library, Runtime};

const FIXTURE: &str = "libc_core.c";

fn runtime() -> Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    *RUNTIME.get_or_init(|| Runtime::start(Config::from_env_for(flavor()).unwrap()).unwrap())
}

fn library() -> &'static Library {
    static LIBRARY: OnceLock<Library> = OnceLock::new();
    LIBRARY.get_or_init(|| runtime().load(fixture_with(FIXTURE, &["-fno-builtin"])).unwrap())
}

fn glibc() -> bool {
    flavor() == Flavor::Glibc
}

fn host_transcript() -> String {
    // As a program would link it, so libm's functions bind to their current
    // versions rather than the oldest.
    Host::build(FIXTURE, &["-fno-builtin", "-lm"]).transcript()
}

fn fil_transcript() -> String {
    runtime().run(|fil| differential::fil_transcript(fil, library()))
}

#[test]
fn matches_the_host_libc() {
    if !glibc() {
        return;
    }
    differential::assert_same(&host_transcript(), &fil_transcript(), 500);
}

#[test]
fn numbers_can_end_before_an_unterminated_buffer() {
    if !glibc() {
        return;
    }
    let library = library();
    let parsed = runtime().run(|fil| library.function::<fn() -> i64>(fil, "parse_in_a_buffer").unwrap().call(fil, ()).unwrap());
    assert_eq!(parsed, 122);
}

const CHILD: &str = "FIL_RUST_LIBC_CORE_CHILD";

#[test]
#[ignore = "run by the other tests, in a process of its own"]
fn child() {
    let library = library();
    let name = std::env::var(CHILD).unwrap();
    runtime().run(|fil| {
        let _ = library.function::<fn() -> i64>(fil, &name).unwrap().call(fil, ());
    });
}

/// Runs the fixture's `case` in a process of its own, which must fail saying
/// `message`.
fn fails(case: &str, message: &str) {
    differential::fails(CHILD, case, message);
}

#[test]
fn misuse_fails_as_compiled_code_would() {
    if !glibc() {
        return;
    }
    fails("length_of_unterminated", "string is not null-terminated");
    fails("copy_past_the_end", "cannot write 29 bytes");
    fails("move_past_the_end", "cannot write destination 100 bytes");
    fails("parse_unterminated", "cannot read");
}

#[test]
fn moving_terminators_change_answers_not_safety() {
    if !glibc() {
        return;
    }
    let library = library();
    const ROUNDS: i32 = 2000;
    let mover = std::thread::spawn(move || {
        runtime().run(|fil| library.function::<fn(i32)>(fil, "move_terminators").unwrap().call(fil, (ROUNDS,)).unwrap())
    });
    let total = runtime().run(|fil| library.function::<fn(i32) -> i64>(fil, "read_moving").unwrap().call(fil, (ROUNDS * 10,)).unwrap());
    mover.join().unwrap();
    assert!(total >= 0, "a length past the buffer");
}

#[test]
fn the_environment_is_shared_with_rust() {
    if !glibc() {
        return;
    }
    let library = library();
    let call = |name: &str| runtime().run(|fil| library.function::<fn() -> i32>(fil, name).unwrap().call(fil, ()).unwrap());
    // SAFETY: the tests here touch only their own variables.
    unsafe { std::env::set_var("FIL_RUST_FROM_RUST", "rust-value") };
    assert_eq!(call("sees_from_rust"), 1, "getenv doesn't see what Rust set");
    assert_eq!(call("set_from_c"), 0);
    assert_eq!(std::env::var("FIL_RUST_FROM_C").as_deref(), Ok("c-value"), "Rust doesn't see what setenv set");
    // environ is made again when Fil-C code changes the environment.
    assert_eq!(call("environ_sees_from_rust"), 1, "environ doesn't have what Rust set");
    unsafe { std::env::remove_var("FIL_RUST_FROM_RUST") };
    assert_eq!(call("sees_from_rust"), 0, "getenv still sees what Rust removed");
}
