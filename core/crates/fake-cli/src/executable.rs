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
use std::fs::{self, OpenOptions};
use std::hash::{DefaultHasher, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
#[cfg(target_os = "macos")]
use std::sync::Mutex;

#[cfg(unix)]
use crate::staging::Staging;

#[cfg(windows)]
mod junction;

// On macOS, std sets close-on-exec after creating the pipe. A concurrent
// spawn in that window can inherit an end that a test expects to close.
#[cfg(target_os = "macos")]
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// Launch a fixture without racing another fixture's pipe setup.
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    #[cfg(target_os = "macos")]
    let _launch = SPAWN_LOCK.lock().unwrap();
    command.spawn()
}

/// Close the fixture's stdout reader once concurrent launches have finished.
pub fn close_stdout_reader(stdout: ChildStdout) {
    // A fork can briefly hold even a close-on-exec end until it execs.
    #[cfg(target_os = "macos")]
    let _launch = SPAWN_LOCK.lock().unwrap();
    drop(stdout);
}

/// Make a directory alias using a POSIX symlink or an unprivileged Windows junction.
pub fn link_directory(link: &Path, target: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("create directory symlink");
    #[cfg(windows)]
    junction::create(link, target).unwrap_or_else(|error| {
        panic!(
            "create directory junction {} -> {}: {error}",
            link.display(),
            target.display()
        )
    });
}

/// Write `contents` to `path` as an executable only its owner may use. The
/// bytes go through a new staging file beside it first, which nobody
/// executes and which is removed however the copy ends.
#[cfg(unix)]
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let (staging, mut file) = Staging::create(path)?;
    file.write_all(contents)?;
    drop(file);
    copy(staging.path(), path)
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
    let mut writer = spawn(
        Command::new("/bin/sh")
            .args(["-c", SCRIPT, "sh"])
            .arg(path)
            .arg(source)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    )?;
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

/// Use the supplied fake CLI or build and retain one inside the Cargo workspace.
pub fn fake_cli(workspace: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("AGENT_SUBPROCESS_FAKE_CLI") {
        return PathBuf::from(path);
    }
    let target = std::path::absolute(workspace)
        .expect("an absolute Cargo workspace")
        .join("target/rust-fixtures");
    fs::create_dir_all(&target).expect("create the fake CLI build directory");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(target.join("fixture.lock"))
        .expect("open the fake CLI build lock");
    // Cargo republishes its named executable even on fresh builds. Keep other
    // builders out of this target until we have copied the executable.
    lock.lock().expect("lock the fake CLI build");
    let built = build_fake_cli(workspace, &target);
    let binary = fs::read(&built).expect("read the built fake CLI");
    let mut hash = DefaultHasher::new();
    hash.write(&binary);
    let suffix = std::env::consts::EXE_SUFFIX;
    let fixture = target.join(format!("fake-cli-{:016x}{suffix}", hash.finish()));
    match fs::read(&fixture) {
        Ok(existing) => assert!(
            existing == binary,
            "a different fake CLI uses the same fixture path"
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let staging = target.join("fixture.staging");
            // A killed builder can leave a partial copy here.
            if let Err(error) = fs::remove_file(&staging)
                && error.kind() != io::ErrorKind::NotFound
            {
                panic!("clear the partial fake CLI: {error}");
            }
            copy(&built, &staging).expect("copy the built fake CLI");
            fs::rename(staging, &fixture).expect("publish the retained fake CLI");
        }
        Err(error) => panic!("read the retained fake CLI: {error}"),
    }
    fixture
}

fn build_fake_cli(workspace: &Path, target: &Path) -> PathBuf {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["build", "--locked", "--quiet", "--package", "fake-cli"])
        .arg("--target-dir")
        .arg(target)
        .args(["--message-format", "json"])
        .current_dir(workspace)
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
#[cfg(all(test, unix))]
mod tests {
    use super::write;
    use std::path::PathBuf;

    /// A fresh directory for one test.
    fn directory(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("executable-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// Writing `foo` stages its bytes under a new name, so a file that is
    /// already called like a staging file stays as it was.
    #[test]
    fn a_write_leaves_existing_sibling_files_alone() {
        let directory = directory("sibling");
        let fixture = directory.join("foo");
        let sibling = directory.join("foo.source");
        std::fs::write(&sibling, "keep").unwrap();
        write(&fixture, b"#!/bin/sh\n").unwrap();
        assert_eq!(std::fs::read(&sibling).unwrap(), b"keep");
        assert_eq!(std::fs::read(&fixture).unwrap(), b"#!/bin/sh\n");
        let mut names: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["foo", "foo.source"], "a staging file was left");
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(target_os = "linux")]
    mod fork {
        use super::super::copy_while;
        use super::directory;
        use std::io::{self, Write};
        use std::path::Path;
        use std::process::{Command, ExitStatus};
        use std::sync::Mutex;
        use std::time::{Duration, Instant};

        const SOURCE: &str = "/bin/true";
        /// How long a released child may take to exit before it is killed.
        const REAP_LIMIT: Duration = Duration::from_secs(10);
        /// One held child at a time, so no held child inherits another's
        /// release pipe.
        static HOLDING: Mutex<()> = Mutex::new(());

        /// A child of this process forked at the moment `fork` is called and
        /// held there, before any exec, until the value is dropped.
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
                // async-signal-safe, so a fork of this threaded process is
                // sound. It must keep every other inherited descriptor: they
                // are what the test is about.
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

            fn exited(&self) -> bool {
                // SAFETY: reaps only this child, without blocking.
                unsafe { libc::waitpid(self.pid, std::ptr::null_mut(), libc::WNOHANG) != 0 }
            }
        }

        impl Drop for HeldChild {
            /// Release the child with a byte, which reaches it even when
            /// another process holds a copy of the write end, then reap it
            /// within `REAP_LIMIT` or kill it.
            fn drop(&mut self) {
                // SAFETY: the write end is this struct's; one byte from a
                // valid buffer.
                unsafe {
                    libc::write(self.release, [0u8].as_ptr().cast(), 1);
                    libc::close(self.release);
                }
                let started = Instant::now();
                while !self.exited() {
                    if started.elapsed() > REAP_LIMIT {
                        // SAFETY: the child is ours and not reaped yet.
                        unsafe {
                            libc::kill(self.pid, libc::SIGKILL);
                            libc::waitpid(self.pid, std::ptr::null_mut(), 0);
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }

        /// Write a copy of `SOURCE` with `write`, which calls its hook while
        /// the destination is open, fork a held child there, and run the copy
        /// while that child lives.
        fn run_written_copy(
            name: &str,
            write: impl FnOnce(&Path, &mut dyn FnMut()) -> io::Result<()>,
        ) -> io::Result<ExitStatus> {
            let _holding = HOLDING.lock().unwrap_or_else(|error| error.into_inner());
            let directory = directory(name);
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
}
