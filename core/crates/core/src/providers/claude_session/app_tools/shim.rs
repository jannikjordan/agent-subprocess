//! Linux handoff for a single-use app MCP shim.

use super::{Policy, shim_turn::Turn, unsupported};
use crate::failure::{Failure, Result};
use crate::platform::TemporaryDirectory;
use crate::process::{self, Stop};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::net::UnixListener;
use tokio::time::Instant;

pub(crate) const ARGUMENT: &str = "--internal-app-mcp-shim";
tokio::task_local! {
    pub(crate) static CLI_PID: tokio::sync::watch::Sender<u32>;
}
const SOCKET: &str = "AGENT_SUBPROCESS_APP_MCP_SOCKET";
const CORE_PID: &str = "AGENT_SUBPROCESS_APP_MCP_CORE_PID";
const READY: &[u8] = b"{\"type\":\"ready\"}\n";

pub(super) struct Endpoint {
    _directory: TemporaryDirectory,
    path: PathBuf,
    listener: UnixListener,
}

impl Endpoint {
    pub(super) fn bind() -> Result<Self> {
        let directory = TemporaryDirectory::new_unicode()?;
        let path = directory.path().join("relay.sock");
        let listener = UnixListener::bind(&path)?;
        Ok(Self {
            _directory: directory,
            path,
            listener,
        })
    }

    pub(super) fn config(&self, name: &str) -> Result<String> {
        let executable = std::env::current_exe()?;
        let command = executable.to_str().ok_or_else(handoff_failure)?;
        let socket = self.path.to_str().ok_or_else(handoff_failure)?;
        Ok(json!({"mcpServers":{(name):{
            "type":"stdio", "command":command, "args":[ARGUMENT],
            "env":{(SOCKET):socket, (CORE_PID):std::process::id().to_string()}
        }}})
        .to_string())
    }

    pub(super) async fn accept(
        self,
        expected_parent: u32,
        policy: &Arc<Policy>,
        stop: &Stop,
        deadline: Instant,
    ) -> Result<tokio::net::UnixStream> {
        let (mut link, _) = process::before_stop(self.listener.accept(), stop, deadline).await??;
        let peer = link.peer_cred()?;
        let pid = peer_pid(peer.uid(), peer.pid()).ok_or_else(handoff_failure)?;
        let policy = Arc::clone(policy);
        process::bounded_fs(
            "app-shim-peer",
            deadline,
            "The app MCP peer could not be verified.",
            move || {
                if !same_executable(pid) || parent_pid(pid) != Some(expected_parent) {
                    return Err(handoff_failure());
                }
                policy.check_member(pid)
            },
        )
        .await?;
        // Closing the one-use listener precedes any authority on the connection.
        drop(self);
        use tokio::io::AsyncWriteExt;
        process::before_stop(link.write_all(READY), stop, deadline).await??;
        Ok(link)
    }
}

fn handoff_failure() -> Failure {
    unsupported("The app MCP shim handoff could not be authenticated.")
}

fn peer_pid(uid: u32, pid: Option<i32>) -> Option<u32> {
    // SAFETY: geteuid has no memory effects.
    (uid == unsafe { libc::geteuid() })
        .then_some(u32::try_from(pid?).ok()?)
        .filter(|pid| *pid > 0)
}

fn parent_pid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:")?.trim().parse().ok())
}

fn same_executable(pid: u32) -> bool {
    let identity = |path| std::fs::metadata(path).map(|meta| (meta.dev(), meta.ino()));
    std::env::current_exe()
        .and_then(identity)
        .ok()
        .is_some_and(|expected| {
            identity(PathBuf::from(format!("/proc/{pid}/exe"))).ok() == Some(expected)
        })
}

/// Internal entry point. Parent connections carrying any other executable
/// identity are rejected before this process reads Claude's stdin.
pub(crate) fn stdio() -> i32 {
    if connect_and_serve().is_ok() { 0 } else { 2 }
}

fn connect_and_serve() -> io::Result<()> {
    let socket = PathBuf::from(std::env::var_os(SOCKET).ok_or_else(invalid)?);
    let core_pid = std::env::var(CORE_PID)
        .ok()
        .and_then(|pid| pid.parse::<u32>().ok())
        .ok_or_else(invalid)?;
    if !socket.is_absolute()
        || socket.file_name().and_then(|name| name.to_str()) != Some("relay.sock")
        || !same_executable(core_pid)
    {
        return Err(invalid());
    }
    let parent = std::fs::symlink_metadata(socket.parent().ok_or_else(invalid)?)?;
    let node = std::fs::symlink_metadata(&socket)?;
    // SAFETY: geteuid has no memory effects.
    let uid = unsafe { libc::geteuid() };
    if !parent.is_dir()
        || parent.uid() != uid
        || parent.mode() & 0o077 != 0
        || !node.file_type().is_socket()
        || node.uid() != uid
    {
        return Err(invalid());
    }
    let mut link = UnixStream::connect(&socket)?;
    // SAFETY: link is open and credentials has room for SO_PEERCRED.
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    use std::os::fd::AsRawFd;
    if unsafe {
        libc::getsockopt(
            link.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut size,
        )
    } != 0
        || size as usize != std::mem::size_of::<libc::ucred>()
        || peer_pid(credentials.uid, Some(credentials.pid)) != Some(core_pid)
        || !same_executable(core_pid)
    {
        return Err(invalid());
    }
    link.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let mut ready = [0; READY.len()];
    link.read_exact(&mut ready)?;
    if ready != READY {
        return Err(invalid());
    }
    link.set_read_timeout(None)?;
    bridge(link)
}

fn invalid() -> io::Error {
    io::Error::other("invalid app MCP shim channel")
}

fn read_message(input: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut line = Vec::new();
    input
        .take(process::MAX_RECORD as u64)
        .read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        return Err(invalid());
    }
    crate::providers::parse_object(
        std::str::from_utf8(&line).map_err(|_| invalid())?,
        &crate::providers::Shape::Unique,
    )
    .map(Value::Object)
    .map(Some)
    .ok_or_else(invalid)
}

fn send(output: &mut impl Write, frame: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(frame)?;
    bytes.push(b'\n');
    if bytes.len() > process::MAX_RECORD {
        return Err(invalid());
    }
    output.write_all(&bytes)?;
    output.flush()
}

fn bridge(link: UnixStream) -> io::Result<()> {
    let mut input = BufReader::new(link.try_clone()?);
    let output = Arc::new(Mutex::new((Turn::default(), link)));
    let worker = Arc::clone(&output);
    std::thread::Builder::new()
        .name("mcp-stdin".into())
        .spawn(move || {
            let work = || -> io::Result<()> {
                let mut input = io::stdin().lock();
                while let Some(frame) = read_message(&mut input)? {
                    let mut state = worker.lock().unwrap();
                    // The client tries a negotiation extension before classic initialize.
                    if matches!(state.0, Turn::Startup)
                        && frame["method"].as_str().is_some_and(|method| {
                            !matches!(
                                method,
                                "initialize"
                                    | "ping"
                                    | "tools/list"
                                    | "notifications/initialized"
                                    | "tools/call"
                            )
                        })
                        && let Some(id) = frame
                            .get("id")
                            .filter(|id| id.is_string() || id.is_number())
                    {
                        send(
                            &mut io::stdout().lock(),
                            &json!({"jsonrpc":"2.0","id":id,
                        "error":{"code":-32601,"message":"Unsupported MCP method"}}),
                        )?;
                        continue;
                    }
                    let request = state.0.request(frame)?;
                    send(&mut state.1, &request)?;
                }
                Ok(())
            };
            let direction = if work().is_ok() {
                Shutdown::Write
            } else {
                Shutdown::Both
            };
            let _ = worker.lock().unwrap().1.shutdown(direction);
        })?;
    while let Some(frame) = read_message(&mut input)? {
        if frame["type"] == "mcp_reply" {
            send(&mut io::stdout().lock(), &frame["frame"])?;
        } else {
            // Sharing this lock orders the marker after previously stamped calls,
            // and permanently refuses any later call on this single-turn shim.
            let mut state = output.lock().unwrap();
            let reply = state.0.control(&frame)?;
            send(&mut state.1, &reply)?;
        }
    }
    Ok(())
}
