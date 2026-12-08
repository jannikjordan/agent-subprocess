//! Writing an executable that a test runs right away, for the test suites of
//! both crates.
//!
//! Linux refuses to run a file that any process holds open for writing
//! (`ETXTBSY`). A test process that writes the file itself holds such a
//! descriptor, and a child that another test thread forks meanwhile inherits
//! a copy and keeps it until its own exec. The test's exec of the file can
//! then fail although its write has long returned. No flag prevents the
//! inheritance: close-on-exec acts only at exec. So the file is written by a
//! short-lived child process instead: the test process never holds the
//! descriptor, and once the writer has exited nobody does.

use std::fs;
use std::io;
use std::path::Path;

/// Write `contents` to `path` as an executable only its owner may use.
#[cfg(unix)]
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};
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
