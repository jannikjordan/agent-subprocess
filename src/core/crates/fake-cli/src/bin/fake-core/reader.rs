//! The observations file, the stdin reader and what ties them together.

use fake_cli::scenario::Observer;
use fake_cli::stdio::{self, Readiness};
use serde_json::{Map, Value, json};
use std::fs::File;
use std::io::{self, Read};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;

/// The longest request line `check_frame` keeps: the protocol's 8 MiB cap.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

const READ_CHUNK: usize = 8192;

/// How long the reader waits for input before it looks at its state again.
/// It bounds how long shutdown waits for a read that is just starting.
const READ_POLL_MS: u64 = 10;

/// Why a scenario cannot read an unsupported stdin.
const UNSUPPORTED_STDIN: &str = "stdin is a console, a socket or another device the fake cannot wait on; read_stdin needs a pipe, a file or the null device";

/// How much stdin the reader may take.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Allowance {
    Unlimited,
    /// This many more bytes; 0 parks the reader.
    Bytes(u64),
    /// One byte at a time until this many more line feeds were read, so the
    /// read ends exactly after the last of them; 0 parks the reader.
    Lines(u64),
}

struct Reader {
    allowance: Allowance,
    started: bool,
    /// The reader is between deciding to read and having logged what it read.
    busy: bool,
    eof: bool,
    /// The reader stopped without reading because stdin is a handle it
    /// cannot wait on; see `stdio::Readiness::Unsupported`.
    unsupported: bool,
    done: bool,
    closing: bool,
    failure: Option<String>,
}

/// How the reader reaches stdin: its readiness, and the unbuffered
/// duplicate it reads from. A test replaces them.
struct StdinAccess {
    wait: fn(u64) -> io::Result<Readiness>,
    open: fn() -> io::Result<File>,
}

/// The observations file, the stdin reader and what ties them together.
pub(crate) struct Shared {
    observer: Observer,
    stdin: StdinAccess,
    on_demand: bool,
    /// The next sequence number; its lock also orders the appends.
    next: Mutex<u64>,
    reader: Mutex<Reader>,
    /// The first line the reader took, up to its line feed, kept only for a
    /// scenario with `check_frame` and at most `MAX_FRAME_BYTES` long.
    pub(crate) first_line: Mutex<Option<Vec<u8>>>,
    changed: Condvar,
}

impl Shared {
    pub(crate) fn new(observer: Observer, on_demand: bool, checks_frame: bool) -> Self {
        Self {
            observer,
            stdin: StdinAccess {
                wait: stdio::wait_for_stdin,
                open: stdio::unbuffered_stdin,
            },
            on_demand,
            next: Mutex::new(0),
            reader: Mutex::new(Reader {
                allowance: if on_demand {
                    Allowance::Bytes(0)
                } else {
                    Allowance::Unlimited
                },
                started: false,
                busy: false,
                eof: false,
                unsupported: false,
                done: false,
                closing: false,
                failure: None,
            }),
            changed: Condvar::new(),
            first_line: Mutex::new(checks_frame.then(Vec::new)),
        }
    }

    pub(crate) fn record(&self, event: &str, detail: Value) -> Result<(), String> {
        let mut next = lock(&self.next);
        let mut entry = match detail {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        entry.insert("seq".to_owned(), json!(*next));
        entry.insert("event".to_owned(), json!(event));
        self.observer.record(Value::Object(entry))?;
        *next += 1;
        Ok(())
    }

    /// Record the checkpoint and start the reader, once. Called before the
    /// fake's first output or read, so the pipe still holds everything the
    /// SDK sent so far.
    pub(crate) fn start_reader(self: &Arc<Self>) -> Result<(), String> {
        if lock(&self.reader).started {
            return Ok(());
        }
        self.record("checkpoint", json!({ "pending": stdio::stdin_pending() }))?;
        // Set only once the thread exists, so a failed checkpoint leaves
        // nothing for shutdown to wait for.
        lock(&self.reader).started = true;
        let reader = Arc::clone(self);
        thread::spawn(move || reader.run_reader());
        Ok(())
    }

    /// Run the reader and keep how it ended, so the steps can fail on it.
    fn run_reader(&self) {
        let result = self.read_loop();
        let mut reader = lock(&self.reader);
        reader.done = true;
        reader.busy = false;
        if let Err(message) = result {
            reader.failure.get_or_insert(message);
        }
        drop(reader);
        self.changed.notify_all();
    }

    /// Read stdin in chunks, never more than the allowance, and log each
    /// chunk before the allowance shrinks. A read starts only when stdin has
    /// data or has ended, so it never blocks and shutdown can wait for it.
    /// On a handle it cannot wait on no read can be known not to block, so
    /// the reader records `stdin_unsupported` and stops before the first: an
    /// output-only run goes on, and `read_until` fails. Stdin is duplicated
    /// only for the first read: a socket may refuse the duplication.
    fn read_loop(&self) -> Result<(), String> {
        let mut input: Option<File> = None;
        let mut buffer = [0u8; READ_CHUNK];
        while let Some((limit, line)) = self.begin_read() {
            let readiness = (self.stdin.wait)(READ_POLL_MS)
                .map_err(|error| format!("wait for stdin: {error}"))?;
            if readiness == Readiness::Unsupported {
                self.record("stdin_unsupported", Value::Null)?;
                lock(&self.reader).unsupported = true;
                return Ok(());
            }
            let mut taken = 0;
            let mut newlines = 0;
            if readiness == Readiness::Ready {
                let input = match &mut input {
                    Some(input) => input,
                    None => input.insert(
                        (self.stdin.open)().map_err(|error| format!("open stdin: {error}"))?,
                    ),
                };
                match self.read_chunk(input, &mut buffer[..limit], line) {
                    Ok(0) => {
                        self.record("eof", Value::Null)?;
                        lock(&self.reader).eof = true;
                        return Ok(());
                    }
                    Ok(count) => {
                        let hex: String = buffer[..count]
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect();
                        self.record("read", json!({ "hex": hex }))?;
                        if let Some(line) = lock(&self.first_line).as_mut() {
                            keep_first_line(line, &buffer[..count]);
                        }
                        taken = count as u64;
                        newlines = buffer[..count]
                            .iter()
                            .filter(|byte| **byte == b'\n')
                            .count() as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(format!("read stdin: {error}")),
                }
            }
            self.end_read(taken, newlines);
        }
        Ok(())
    }

    /// Batch a line's observations without taking any bytes beyond its LF.
    /// Poll between bytes so a partial line cannot block shutdown or a checkpoint.
    fn read_chunk(&self, input: &mut File, buffer: &mut [u8], line: bool) -> io::Result<usize> {
        if !line {
            return input.read(buffer);
        }
        let mut count = 0;
        while count < buffer.len() {
            match input.read(&mut buffer[count..count + 1]) {
                Ok(0) => break,
                Ok(_) => count += 1,
                Err(error) if count == 0 => return Err(error),
                Err(_) => break,
            }
            if buffer[count - 1] == b'\n' || (self.stdin.wait)(0)? != Readiness::Ready {
                break;
            }
        }
        Ok(count)
    }

    /// Wait for permission to read. `None` when the fake is shutting down.
    fn begin_read(&self) -> Option<(usize, bool)> {
        let mut reader = lock(&self.reader);
        loop {
            if reader.closing {
                return None;
            }
            let limit = match reader.allowance {
                Allowance::Unlimited => READ_CHUNK,
                Allowance::Bytes(0) => {
                    reader = self.changed.wait(reader).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                Allowance::Bytes(bytes) => {
                    usize::try_from(bytes).map_or(READ_CHUNK, |bytes| bytes.min(READ_CHUNK))
                }
                Allowance::Lines(0) => {
                    reader = self.changed.wait(reader).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                Allowance::Lines(_) => READ_CHUNK,
            };
            reader.busy = true;
            return Some((limit, matches!(reader.allowance, Allowance::Lines(_))));
        }
    }

    fn end_read(&self, taken: u64, newlines: u64) {
        let mut reader = lock(&self.reader);
        match reader.allowance {
            Allowance::Bytes(bytes) => reader.allowance = Allowance::Bytes(bytes - taken),
            Allowance::Lines(lines) => reader.allowance = Allowance::Lines(lines - newlines),
            Allowance::Unlimited => {}
        }
        reader.busy = false;
        drop(reader);
        self.changed.notify_all();
    }

    /// Let the reader take `allowance` more of stdin (bytes, lines or all of
    /// it) and wait for it. Fails when stdin ends first or the reader fails.
    pub(crate) fn read_until(&self, allowance: Allowance) -> Result<(), String> {
        if allowance != Allowance::Unlimited && !self.on_demand {
            return Err("a read of a given size needs \"stdin\": \"on_demand\"".to_owned());
        }
        let mut reader = lock(&self.reader);
        reader.allowance = allowance;
        self.changed.notify_all();
        loop {
            if let Some(message) = &reader.failure {
                return Err(message.clone());
            }
            let satisfied = match allowance {
                Allowance::Bytes(_) => reader.allowance == Allowance::Bytes(0),
                Allowance::Lines(_) => reader.allowance == Allowance::Lines(0),
                Allowance::Unlimited => reader.eof,
            };
            if satisfied {
                return Ok(());
            }
            if reader.unsupported {
                return Err(UNSUPPORTED_STDIN.to_owned());
            }
            if reader.done {
                return Err(match allowance {
                    Allowance::Bytes(bytes) => {
                        format!("stdin ended before {bytes} bytes were read")
                    }
                    Allowance::Lines(lines) => {
                        format!("stdin ended before {lines} lines were read")
                    }
                    Allowance::Unlimited => {
                        "the stdin reader stopped before the end of stdin".to_owned()
                    }
                });
            }
            reader = self.changed.wait(reader).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Stop the reader once the read it may be in the middle of is logged.
    /// Waits at most one poll interval plus that read, never on an open pipe.
    pub(crate) fn shutdown(&self) -> Result<(), String> {
        let mut reader = lock(&self.reader);
        reader.closing = true;
        self.changed.notify_all();
        while reader.started && !reader.done {
            reader = self.changed.wait(reader).unwrap_or_else(|e| e.into_inner());
        }
        reader.failure.clone().map_or(Ok(()), Err)
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Append to `line` up to and including its first line feed, within the cap.
fn keep_first_line(line: &mut Vec<u8>, read: &[u8]) {
    if line.ends_with(b"\n") {
        return;
    }
    let end = read
        .iter()
        .position(|byte| *byte == b'\n')
        .map_or(read.len(), |index| index + 1);
    let room = MAX_FRAME_BYTES.saturating_sub(line.len());
    line.extend_from_slice(&read[..end.min(room)]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;

    /// Stdin the reader must not touch is classified on the original
    /// handle; the duplicate, which a socket's provider may refuse, is
    /// never made.
    #[test]
    fn unsupported_stdin_is_never_duplicated() {
        let directory = std::env::temp_dir().join(format!("fake-core-dup-{}", process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut shared = Shared::new(
            Observer::new(directory.join("observations.jsonl"), "core"),
            false,
            false,
        );
        shared.stdin = StdinAccess {
            wait: |_| Ok(Readiness::Unsupported),
            open: || panic!("stdin was duplicated before it was classified"),
        };
        assert_eq!(shared.read_loop(), Ok(()));
        assert!(lock(&shared.reader).unsupported);
        let observed = std::fs::read_to_string(directory.join("observations.jsonl")).unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(observed.contains("stdin_unsupported"), "{observed}");
    }
}
