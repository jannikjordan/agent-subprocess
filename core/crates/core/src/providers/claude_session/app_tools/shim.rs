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
const TOKEN: &str = "AGENT_SUBPROCESS_APP_MCP_TOKEN";
const READY: &[u8] = b"{\"type\":\"ready\"}\n";

pub(super) struct Endpoint {
    directory: Option<TemporaryDirectory>,
    path: PathBuf,
    token: [u8; 32],
}

impl Endpoint {
    pub(super) fn for_operation(operation: &str) -> Result<Self> {
        if !crate::protocol::is_wire_id(operation) || matches!(operation, "." | "..") {
            return Err(handoff_failure().into());
        }
        Ok(Self {
            directory: None,
            path: PathBuf::from("/run/agent-subprocess/app-tools").join(operation).join("relay.sock"),
            token: random()?,
        })
    }

    #[cfg(test)]
    pub(super) fn reserve() -> Result<Self> {
        let directory = TemporaryDirectory::new_unicode()?;
        let path = directory.path().join("relay.sock");
        Ok(Self {
            directory: Some(directory),
            path,
            token: random()?,
        })
    }

    pub(super) fn listen(&self) -> Result<std::os::unix::net::UnixListener> {
        if self.directory.is_none() {
            let directory = self.path.parent().ok_or_else(handoff_failure)?;
            let root = directory.parent().ok_or_else(handoff_failure)?;
            let root = std::fs::symlink_metadata(root)?;
            let directory = std::fs::symlink_metadata(directory)?;
            if !root.is_dir() || root.uid() != 0 || root.mode() & 0o022 != 0
                || !directory.is_dir() || directory.uid() != unsafe { libc::geteuid() }
                || directory.mode() & 0o777 != 0o700 {
                return Err(handoff_failure().into());
            }
        }
        let listener = std::os::unix::net::UnixListener::bind(&self.path)?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    }

    pub(super) fn config(&self, name: &str) -> Result<Value> {
        let executable = std::env::current_exe()?;
        let command = executable.to_str().ok_or_else(handoff_failure)?;
        let socket = self.path.to_str().ok_or_else(handoff_failure)?;
        let token = self
            .token
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(json!({(name):{
            "type":"stdio", "command":command, "args":[ARGUMENT],
            "env":{(SOCKET):socket, (CORE_PID):std::process::id().to_string(), (TOKEN):token}
        }}))
    }

    pub(super) async fn accept(
        mut self,
        listener: UnixListener,
        expected_parent: u32,
        policy: &Arc<Policy>,
        stop: &Stop,
        deadline: Instant,
    ) -> Result<tokio::net::UnixStream> {
        let (mut link, _) = process::before_stop(listener.accept(), stop, deadline).await??;
        let peer = link.peer_cred()?;
        let pid = peer_pid(peer.uid(), peer.pid()).ok_or_else(handoff_failure)?;
        let peer_policy = Arc::clone(policy);
        process::bounded_fs(
            "app-shim-peer",
            deadline,
            "The app MCP peer could not be verified.",
            move || {
                if !same_executable(pid) || parent_pid(pid) != Some(expected_parent) {
                    return Err(handoff_failure());
                }
                peer_policy.check_member(pid)
            },
        )
        .await?;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut token = [0; 32];
        process::before_stop(link.read_exact(&mut token), stop, deadline).await??;
        if token != self.token {
            return Err(handoff_failure().into());
        }
        // Closing the one-use listener precedes any authority on the connection.
        drop(listener);
        let directory = self.directory.take();
        process::bounded_fs(
            "app-shim-unlink",
            deadline,
            "The app MCP endpoint could not be retired.",
            move || {
                if directory.is_none() {
                    std::fs::remove_file(&self.path).map_err(|_| handoff_failure())?;
                }
                drop(directory);
                if self
                    .path
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
                {
                    Ok(())
                } else {
                    Err(handoff_failure())
                }
            },
        )
        .await?;
        let mut link = super::PolicyInput::new(link, Arc::clone(policy));
        process::before_stop(link.write_all(READY), stop, deadline).await??;
        Ok(link.inner)
    }
}

pub(super) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Some(directory) = self.directory.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                drop(runtime.spawn_blocking(move || drop(directory)));
            } else {
                drop(directory);
            }
        }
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
    let token = std::env::var(TOKEN).map_err(|_| invalid())?;
    let token = decode_token(&token).ok_or_else(invalid)?;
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
    link.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
    link.write_all(&token)?;
    let mut ready = [0; READY.len()];
    link.read_exact(&mut ready)?;
    if ready != READY {
        return Err(invalid());
    }
    link.set_read_timeout(None)?;
    link.set_write_timeout(None)?;
    bridge(link)
}

fn decode_token(token: &str) -> Option<[u8; 32]> {
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&token[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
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

#[cfg(test)]
#[tokio::test]
async fn authenticated_peer_needs_the_operation_token_and_cannot_reconnect() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    let fixture = TemporaryDirectory::for_test();
    let exe = crate::platform::resolve(&std::env::current_exe().unwrap()).unwrap();
    let sources = super::policy::fixture(fixture.path(), &exe, "fixture".into());
    let argv = [exe.to_str().unwrap().to_owned(), "fixture".into()];
    let (_handle, stop) = process::stop_channel();
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    let policy = super::policy::TEST_SOURCES
        .scope(
            sources,
            Policy::acquire(
                crate::platform::current().unwrap(),
                Some(&argv),
                None,
                &stop,
                deadline,
            ),
        )
        .await
        .unwrap();
    let parent = parent_pid(std::process::id()).unwrap();
    for correct in [false, true] {
        let endpoint = Endpoint::reserve().unwrap();
        let listener = UnixListener::from_std(endpoint.listen().unwrap()).unwrap();
        let path = endpoint.path.clone();
        let config = endpoint.config("fixture").unwrap();
        assert_eq!(config["fixture"]["args"], json!([ARGUMENT]));
        let mut token = decode_token(config["fixture"]["env"][TOKEN].as_str().unwrap()).unwrap();
        if !correct {
            token[0] ^= 1;
        }
        let fixture = async {
            let mut socket = UnixStream::connect(&path).await.unwrap();
            socket.write_all(&token).await.unwrap();
            let mut ready = vec![0; READY.len()];
            assert_eq!(socket.read_exact(&mut ready).await.is_ok(), correct);
            if correct {
                assert_eq!(ready, READY);
            }
        };
        let (result, ()) = tokio::join!(
            endpoint.accept(listener, parent, &policy, &stop, deadline),
            fixture
        );
        assert_eq!(result.is_ok(), correct);
        assert!(UnixStream::connect(&path).await.is_err());
    }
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
                    if state.0.starting()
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
            // Sharing this lock puts the marker after every stamped call.
            let mut state = output.lock().unwrap();
            let reply = state.0.control(&frame)?;
            send(&mut state.1, &reply)?;
        }
    }
    Ok(())
}
