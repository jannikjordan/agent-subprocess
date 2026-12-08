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

/// Write `contents` to `path` as an executable only its owner may use. The
/// bytes go through a sibling file first, which nobody executes.
#[cfg(unix)]
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".source");
    let source = path.with_file_name(name);
    fs::write(&source, contents)?;
    let copied = copy(&source, path);
    fs::remove_file(&source)?;
    copied
}

/// Copy the executable `source` to `path`, as [`write`] does.
#[cfg(unix)]
pub fn copy(source: &Path, path: &Path) -> io::Result<()> {
    copy_while(source, path, || {})
}

/// std opens files on Windows without handle inheritance, so no child can
/// keep the file open and a plain write is enough.
#[cfg(windows)]
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    fs::write(path, contents)
}

/// Copy the executable `source` to `path`, as [`write`] does.
#[cfg(windows)]
pub fn copy(source: &Path, path: &Path) -> io::Result<()> {
    fs::copy(source, path).map(drop)
}

/// [`copy`], calling `meanwhile` while the destination is open for writing:
/// the writer opens it, says so on stdout and waits for a line on stdin
/// before it copies, so a test can fork at exactly that moment.
#[cfg(unix)]
fn copy_while(source: &Path, path: &Path, meanwhile: impl FnOnce()) -> io::Result<()> {
    use std::io::{BufRead, BufReader, Write};
    const SCRIPT: &str = r#"exec 3>"$1" && echo && read -r go && cat "$2" >&3 && chmod 700 "$1""#;
    let mut writer = Command::new("/bin/sh")
        .args(["-c", SCRIPT, "sh"])
        .arg(path)
        .arg(source)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut line = String::new();
    let opened = BufReader::new(writer.stdout.take().expect("the writer's stdout is piped"))
        .read_line(&mut line);
    meanwhile();
    let released = writer
        .stdin
        .take()
        .expect("the writer's stdin is piped")
        .write_all(b"\n");
    let status = writer.wait()?;
    if !status.success() {
        // The writer's own error is on stderr; a broken pipe here says less.
        return Err(io::Error::other(format!(
            "writing {} failed: {status}",
            path.display()
        )));
    }
    opened.and(released)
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
/// the destination is open for writing and held before any exec, so it keeps
/// every descriptor it inherited, and the fixture must run while it lives.
/// An in-process write under the same schedule must fail, which shows that
/// the check can see the race at all.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::copy_while;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitStatus};

    const SOURCE: &str = "/bin/true";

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

    /// Write a copy of `SOURCE` with `write`, which calls its hook while the
    /// destination is open, fork a held child there, and run the copy while
    /// that child lives.
    fn run_written_copy(
        name: &str,
        write: impl FnOnce(&Path, &mut dyn FnMut()) -> io::Result<()>,
    ) -> io::Result<ExitStatus> {
        let directory: PathBuf =
            std::env::temp_dir().join(format!("executable-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let fixture = directory.join("true");
        let mut held = None;
        write(&fixture, &mut || held = Some(HeldChild::fork())).unwrap();
        assert!(held.is_some(), "the hook never ran");
        let ran = Command::new(&fixture).status();
        drop(held);
        std::fs::remove_dir_all(&directory).unwrap();
        ran
    }

    #[test]
    fn a_written_executable_runs_while_a_child_forked_during_the_write_lives() {
        let ran = run_written_copy("child", |path, hook| {
            copy_while(Path::new(SOURCE), path, hook)
        });
        assert!(ran.unwrap().success());
    }

    #[test]
    fn an_in_process_write_fails_under_the_same_schedule() {
        let ran = run_written_copy("parent", |path, hook| {
            use std::os::unix::fs::PermissionsExt;
            let mut file = std::fs::File::create(path)?;
            file.write_all(&std::fs::read(SOURCE)?)?;
            hook();
            drop(file);
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        });
        assert_eq!(ran.unwrap_err().kind(), io::ErrorKind::ExecutableFileBusy);
    }
}
