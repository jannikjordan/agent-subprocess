//! Executables for the test suites of both crates: the fake CLI itself, and
//! files a test writes and then runs right away.
//!
//! Linux refuses to run a file that any process holds open for writing
//! (`ETXTBSY`). A test process that writes the file itself holds such a
//! descriptor, and a child that another test thread forks meanwhile inherits
//! a copy and keeps it until its own exec. The test's exec of the file can
//! then fail although its write has long returned. No flag prevents the
//! inheritance: close-on-exec acts only at exec. So the file is written by a
//! short-lived child process instead: the test process never holds the
//! descriptor, and once the writer has exited nobody does.

use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Write `contents` to `path` as an executable only its owner may use.
#[cfg(unix)]
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_while(path, contents, || {})
}

/// std opens files on Windows without handle inheritance, so no child can
/// keep the file open and a plain write is enough.
#[cfg(windows)]
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    fs::write(path, contents)
}

/// Copy the executable `source` to `path`, as [`write`] does.
pub fn copy(source: &Path, path: &Path) -> io::Result<()> {
    write(path, &fs::read(source)?)
}

/// [`write`], calling `meanwhile` while the write is in progress: the moment
/// at which another test thread may fork.
#[cfg(unix)]
fn write_while(path: &Path, contents: &[u8], meanwhile: impl FnOnce()) -> io::Result<()> {
    use std::io::Write;
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()?;
    let written = writer
        .stdin
        .take()
        .expect("the writer's stdin is piped")
        .write_all(contents);
    // After the pipe is closed, so a child forked here cannot keep the
    // writer waiting for the end of its input.
    meanwhile();
    let status = writer.wait()?;
    if !status.success() {
        // The writer's own error is on stderr; a broken pipe here says less.
        return Err(io::Error::other(format!(
            "writing {} failed: {status}",
            path.display()
        )));
    }
    written
}

/// The fake CLI for a test suite: the file `AGENT_SUBPROCESS_FAKE_CLI`
/// names, else the executable cargo reports after building it with the
/// locked dependencies in the workspace that holds `directory`.
pub fn fake_cli(directory: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("AGENT_SUBPROCESS_FAKE_CLI") {
        return PathBuf::from(path);
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["build", "--locked", "--quiet", "--package", "fake-cli"])
        .args(["--message-format", "json"])
        .current_dir(directory)
        .stderr(Stdio::inherit())
        .output()
        .expect("run cargo build for fake-cli");
    assert!(output.status.success(), "building fake-cli failed");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|message| {
            let built =
                message["reason"] == "compiler-artifact" && message["target"]["name"] == "fake-cli";
            built.then(|| message["executable"].as_str().map(PathBuf::from))?
        })
        .expect("cargo reports the fake-cli executable")
}

/// The regression for issue #30, made deterministic: a child is forked while
/// the write is in progress and held before any exec, so it keeps every
/// descriptor it inherited, and the fixture must run while it lives.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::write_while;
    use std::path::Path;
    use std::process::Command;

    /// A child of this process forked at the moment `fork` is called and held
    /// there, before any exec, until the value is dropped.
    struct HeldChild {
        pid: libc::pid_t,
        release: libc::c_int,
    }

    impl HeldChild {
        fn fork() -> Self {
            let mut ends = [0; 2];
            // SAFETY: pipe fills the two-element array.
            assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
            // SAFETY: the child only blocks in read and calls _exit, both
            // async-signal-safe, so a fork of this threaded process is sound.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                let mut byte = 0u8;
                // SAFETY: reads at most one byte into a valid buffer.
                unsafe {
                    libc::close(ends[1]);
                    libc::read(ends[0], (&raw mut byte).cast(), 1);
                    libc::_exit(0);
                }
            }
            // SAFETY: the read end belongs to the child alone now.
            unsafe { libc::close(ends[0]) };
            Self {
                pid,
                release: ends[1],
            }
        }
    }

    impl Drop for HeldChild {
        fn drop(&mut self) {
            // SAFETY: closing the write end lets the child's read return, and
            // waitpid reaps it; both act on values this struct owns.
            unsafe {
                libc::close(self.release);
                libc::waitpid(self.pid, std::ptr::null_mut(), 0);
            }
        }
    }

    #[test]
    fn a_written_executable_runs_while_a_child_forked_during_the_write_lives() {
        let directory = std::env::temp_dir().join(format!("executable-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let fixture = directory.join("true");
        let contents = std::fs::read(Path::new("/bin/true")).unwrap();
        let mut held = None;
        write_while(&fixture, &contents, || held = Some(HeldChild::fork())).unwrap();
        let ran = Command::new(&fixture).status();
        drop(held);
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(ran.unwrap().success());
    }
}
