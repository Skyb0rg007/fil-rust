//! Differential tests: a fixture built for the host as well as with Fil-C,
//! each writing a transcript of what its libc calls returned, which must
//! match line for line. Cases that are meant to fail run in a process of
//! their own, through the test binary's ignored `child` test.

use std::ffi::{CString, c_int, c_void};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use fil_rust::{Fil, Library};

/// The fixture built for the host, loaded.
pub struct Host {
    handle: *mut c_void,
}

impl Host {
    /// Builds `tests/fixtures/<fixture>` for the host with `extra` arguments,
    /// and loads it.
    pub fn build(fixture: &str, extra: &[&str]) -> Host {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture);
        let stem = Path::new(fixture).file_stem().unwrap().to_str().unwrap();
        let out = scratch(&format!("{stem}_host.so"));
        let cc = ["FILC_TARGET_CC", "CC"].into_iter().find_map(|v| std::env::var(v).ok()).unwrap_or_else(|| "cc".into());
        let status = Command::new(cc).args(["-shared", "-fPIC", "-O1", "-w", "-o"]).arg(&out).arg(&src).args(extra).status().unwrap();
        assert!(status.success(), "compiling {fixture} for the host failed");
        let path = CString::new(out.to_str().unwrap()).unwrap();
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        assert!(!handle.is_null(), "loading the host build of {fixture}");
        std::fs::remove_file(&out).unwrap();
        Host { handle }
    }

    /// The function `name`, as a `T`, which has to be its type.
    pub unsafe fn function<T: Copy>(&self, name: &str) -> T {
        assert_eq!(size_of::<T>(), size_of::<*mut c_void>());
        let symbol = CString::new(name).unwrap();
        let address = unsafe { libc::dlsym(self.handle, symbol.as_ptr()) };
        assert!(!address.is_null(), "the host build has no {name}");
        unsafe { std::mem::transmute_copy(&address) }
    }

    /// What the fixture has written to its transcript.
    pub fn transcript(&self) -> String {
        let length: extern "C" fn() -> usize = unsafe { self.function("transcript_length") };
        let byte: extern "C" fn(usize) -> c_int = unsafe { self.function("transcript_byte") };
        String::from_utf8((0..length()).map(|index| byte(index) as u8).collect()).unwrap()
    }
}

/// What the Fil-C build has written to its transcript.
pub fn fil_transcript(fil: &Fil<'_>, library: &Library) -> String {
    let length = library.function::<fn() -> usize>(fil, "transcript_length").unwrap().call(fil, ()).unwrap();
    let byte = library.function::<fn(usize) -> i32>(fil, "transcript_byte").unwrap();
    String::from_utf8((0..length).map(|index| byte.call(fil, (index,)).unwrap() as u8).collect()).unwrap()
}

/// Checks that the transcripts match, and that there's enough of them to
/// mean something.
pub fn assert_same(host: &str, fil: &str, at_least: usize) {
    let lines = host.lines().count();
    assert!(lines >= at_least, "a short transcript: {lines} lines");
    for (number, (host, fil)) in host.lines().zip(fil.lines()).enumerate() {
        assert_eq!(fil, host, "line {number} differs from the host's");
    }
    assert_eq!(fil.lines().count(), lines, "the transcripts differ in length");
}

/// A path for this process to use, under the test target's directory.
pub fn scratch(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.{}", std::process::id()))
}

/// Runs the test binary's ignored `child` test in a process of its own, with
/// `variable` naming the case and `extra` in its environment.
pub fn run_child(variable: &str, case: &str, extra: &[(&str, &str)]) -> Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "child", "--nocapture", "--ignored", "--test-threads=1"]).env(variable, case);
    command.envs(extra.iter().copied());
    super::without_core_dumps(&mut command).output().unwrap()
}

/// Runs `case` as [`run_child`] does; it must fail saying `message`.
pub fn fails(variable: &str, case: &str, message: &str) {
    let output = run_child(variable, case, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{case} succeeded");
    assert!(stderr.contains(message), "{case} failed some other way:\n{stderr}");
}
