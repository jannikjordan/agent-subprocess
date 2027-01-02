//! Claude Code's persistent stream-json adapter.

mod adapter;
mod agents;
pub(crate) mod app_tools;
pub(crate) mod chats;
mod approvals;
mod attribution;
mod checked;
#[cfg(all(test, unix))]
mod checked_tests;
#[cfg(all(test, unix))]
pub(crate) use checked_tests::give_up_beside_a_sub_agent;
mod clear;
#[cfg(all(test, unix))]
mod clear_tests;
pub(crate) mod closed_check;
pub(crate) mod codec;
mod command;
mod compact_proof;
mod compaction_records;
pub(crate) mod configured;
#[cfg(test)]
mod configured_tests;
mod connection;
mod context_usage;
mod control;
mod drive;
mod events;
mod file_scope;
pub(crate) mod guarded;
mod handoff;
pub(crate) mod images;
pub(crate) mod proof;
mod prompt;
mod provider_turns;
mod cli_lane;
mod turn_results;
mod receive;
mod replay;
mod title;
#[cfg(test)]
mod verification_tests;
mod verify;

pub(crate) use command::{configured_requirements, requirements, requirements_for, supported};

use crate::system::policy::LocalOnly;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Poll, ready};
use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};
use crate::base::failure::{Error, Failure, Result};
use crate::run::operation::{check_executable, check_platform, find_installation};
use crate::session::approval::Owner;
use crate::session::authority::{Asker, ChildRequests};
use crate::session::{
    Adapter, CONTROL_QUEUE, CONTROL_TIMEOUT, Control, OpenSession, ProviderEvent, ProviderEvents,
    Replacement, TitleControl, Transport, control_deadline, transport,
};
use crate::system::claims::Store;
use crate::system::process::{self, ChildOutput, Spec, Stop};
use crate::wire::protocol::ModelSelection;
use super::session_events::PromptIds;
use super::{
    Launch, Provider, is_model_token, is_session_id, is_token, missing_session_failure,
    recognized_error, session_events, usage,
};
use codec::Approval;
use command::{OPT_IN_MODES, check_mode, configured_overlay, launch, sub_agent_launch};
pub(crate) use command::add_window;
use connection::{connection_closed, read_failure, result_failure};
#[cfg(test)]
use drive::checked;
use prompt::{Input, Prompt, check_prompt_policy, verify_child_store};
use title::{Rename, invalid_title, rename_unavailable, valid_title};

const STORE_FAILURE: &str = "The Claude session store lookup failed.";
const RENAME_NOTICE_IDS: usize = 4096;

struct Claude {
    executable: Vec<OsString>,
    store: Store,
    policy: Option<configured::Policy>,
    local_only: LocalOnly,
}

pub(crate) async fn prepare(
    request: &OpenSession,
    policy: Option<configured::Policy>,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    let platform = check_platform()?;
    let executable = request.executable.as_deref();
    check_executable(executable)?;
    let cwd = Path::new(&request.cwd);
    if let Some(title) = &request.title
        && (!valid_title(title) || title.starts_with('-'))
    {
        return Err(invalid_title());
    }
    let mut requirements = if policy.is_some() {
        configured_requirements()
    } else {
        requirements_for(request.ephemeral, request.title.is_some())
    };
    // A CLI whose help lacks the flag is refused before the start.
    add_window(&mut requirements, request.context_window);
    let required = [&requirements];
    let discovery = find_installation(
        policy.is_some(),
        Provider::Claude,
        platform,
        executable,
        &required,
        cwd,
        stop,
        startup,
    );
    let discovered = if policy.is_some() {
        process::CHILD_ENVIRONMENT
            .scope(request.environment.clone(), discovery)
            .await
    } else {
        discovery.await
    };

    let installation = discovered.map_err(Error::into_failure)?;
    if let Some(problem) = installation.problem {
        return Err(Failure::unsupported(problem));
    }
    if let Some(policy) = &policy {
        policy
            .admit(&installation.argv, request, stop, startup)
            .await
            .map_err(Error::into_failure)?;
    }
    if request.ephemeral {
        installation
            .require_ephemeral_session_version()
            .await
            .map_err(Error::into_failure)?;
    }
    let store = crate::account::folder::store(Provider::Claude, &request.environment, cwd);
    #[cfg(test)]
    let store = if policy.is_some() {
        store.with_fixture_namespace(PathBuf::from(&request.cwd))
    } else {
        store
    };
    let resume = request.resume.is_some();
    let bind = process::bounded_fs(
        hook_label!("claude-store-bind"),
        startup,
        STORE_FAILURE,
        move || {
            store.bind(resume, !resume)?;
            Ok(store)
        },
    );
    let store = process::before_stop(bind, stop, startup)
        .await?
        .map_err(Error::into_failure)?;
    Ok(Claude {
        executable: installation.argv,
        store,
        policy,
        local_only: request.local_only,
    })
}

/// One sweep can refuse every request that waits, all at once.
const WRITE_QUEUE: usize = 2 * CONTROL_QUEUE;

struct Settings {
    configured: Option<configured::Policy>,
    child_requests: ChildRequests,
    /// The SDK accepts turns the CLI starts by itself.
    provider_turns: bool,
    /// The SDK accepts context and compaction events.
    context_events: bool,
    /// The window every process of the session is started with.
    context_window: Option<u64>,
    sub_agents: crate::rules::sub_agents::SubAgents,
    cwd: String,
    selection: ModelSelection,
    environment: Vec<(OsString, OsString)>,
    mode: String,
    resume: Option<String>,
    title: Option<String>,
    generation: u64,
    ephemeral: bool,
}

impl Settings {
    fn requires_initialize_mode(&self) -> bool {
        if self.configured.is_some() {
            return true;
        }
        self.resume.is_some() || OPT_IN_MODES.contains(&self.mode.as_str())
    }
}

enum Next {
    Close,
    Reopen {
        mode: String,
        deadline: Instant,
        id: String,
        selection: ModelSelection,
        title: Option<String>,
    },
}

struct Turn {
    id: u64,
    prompt_id: String,
    interrupt: Option<String>,
    interrupt_ack: bool,
    outcome: Option<&'static str>,
    pending_usage: Option<crate::run::run_usage::RunUsage>,
    /// The turn has reported its `init`.
    initialized: bool,
    /// Claude refused the text as a command, so no answer is shown.
    refused: bool,
    /// Text of an answer reached the app.
    answered: bool,
    /// The app's text starts with "/", so Claude may take it as a command.
    slash: bool,
    compaction: crate::providers::compaction::Compaction,
    /// Set on the turn of `compact()`.
    requested: Option<compaction_records::Requested>,
}

type StoreCheck = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

struct Connection<'a> {
    /// The relay checks of an app-only session.
    app: Option<app_tools::session::App<'a>>,
    deferred: Vec<Value>,
    configured_turn: configured::Turn,
    settings: &'a Settings,
    events: &'a Arc<ProviderEvents>,
    store: &'a Store,
    pinned: bool,
    prompt_gate: Arc<transport::PromptGate>,
    writer: transport::Writer,
    reader: transport::Reader<BufReader<ChildOutput>, Value>,
    workspace: Option<crate::session::approval::filesystem::Workspace>,
    native_id: Option<String>,
    model: Option<String>,
    title: Option<String>,
    rename: Option<Rename>,
    rename_builtin: bool,
    compact_proof: compact_proof::CompactProof,
    /// What the driver was last told about `compact`.
    compact_reported: Option<bool>,
    records: compaction_records::Records,
    pending_commands: Option<(Option<String>, bool)>,
    prompt_ids: PromptIds,
    // At most one terminal result per admitted command.
    result_ids: HashSet<String>,
    rename_notice_ids: HashSet<String>,
    effort: Option<String>,
    turn: Option<Turn>,
    turns: attribution::Attribution,
    /// How many stops were repeated in this session.
    stop_repeats: u64,
    cleared: clear::Cleared,
    /// The frames of requests that are not shown yet, by their ticket.
    asked: BTreeMap<u64, Value>,
    output: events::Events,
    context: context_usage::ContextUsage,
    pending: HashMap<String, Option<Arc<Value>>>,
    attest_by: Option<Instant>,
    verification: Option<StoreCheck>,
    prompt: Option<Prompt>,
    attested: bool,
    ready: bool,
    failed: bool,
}

/// The driver sends a mode change once no run is open. A record read at the
/// same time can still report one, which the new process would never end.
#[cfg(all(test, unix))]
#[tokio::test]
async fn a_run_reported_before_the_reopen_ends_with_the_old_process() {
    let settings = Settings {
        configured: None,
        child_requests: ChildRequests::Detached,
        provider_turns: false,
        context_events: false,
        context_window: None,
        sub_agents: Default::default(),
        cwd: String::new(),
        selection: ModelSelection {
            model: None,
            effort: None,
        },
        environment: Vec::new(),
        mode: "plan".into(),
        resume: Some("00000000-0000-4000-8000-000000000001".into()),
        title: None,
        generation: 1,
        ephemeral: false,
    };
    let (input, _peer) = tokio::io::duplex(1024);
    // A reopened process claims its session in this store.
    let sessions = std::env::temp_dir().join(format!("reopen-{}", std::process::id()));
    std::fs::create_dir_all(&sessions).unwrap();
    let sessions = sessions.canonicalize().unwrap();
    let store = Store::new(Provider::Claude, Some(sessions.clone()));
    let (events, _received) = ProviderEvents::for_test_with_store(store.clone());
    let (control, mut controls) = mpsc::channel(1);
    // The accepted plan stopped the tree; its child is reported only now.
    events.ledger(|ledger| {
        ledger.stop();
        ledger.close_turns();
        ledger.started(
            "task",
            "run",
            crate::session::authority::Origin::Call(None),
            Instant::now(),
        );
    });
    let deadline = Instant::now() + CONTROL_TIMEOUT;
    let change = Control::SetMode {
        mode: "ask".into(),
        deadline,
    };
    assert!(control.send(change).await.is_ok());
    let output = Box::new(std::io::Cursor::new(Vec::new()));
    let next = Connection::new(&settings, &events, &store, false, input, output)
        .drive(&mut controls)
        .await;
    assert!(matches!(next, Ok(Next::Reopen { .. })));
    assert!(!events.ledger(|ledger| ledger.holds_new_turn()));
    let _ = std::fs::remove_dir_all(sessions);
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn stdout_eof_drains_a_queued_startup_refusal() {
    use tokio::io::AsyncReadExt;

    let settings = Settings {
        configured: None,
        child_requests: ChildRequests::AsBefore,
        provider_turns: false,
        context_events: false,
        context_window: None,
        sub_agents: Default::default(),
        cwd: String::new(),
        selection: ModelSelection {
            model: None,
            effort: None,
        },
        environment: Vec::new(),
        mode: "ask".into(),
        resume: None,
        title: None,
        generation: 1,
        ephemeral: false,
    };
    let approval = json!({"type":"control_request","request_id":"startup-tool",
        "request":{"subtype":"can_use_tool","tool_name":"Write"}});
    let mismatch = json!({"type":"system","subtype":"status","permissionMode":"auto"});
    // Both frames and EOF are ready before the writer task can be polled.
    let output = std::io::Cursor::new(format!("{approval}\n{mismatch}\n").into_bytes());
    let (input, mut peer) = tokio::io::duplex(1024);
    let (events, mut received) = ProviderEvents::for_test();
    let store = Store::new(Provider::Claude, None);
    let (_control, mut controls) = mpsc::channel(1);
    let result = Connection::new(&settings, &events, &store, false, input, Box::new(output))
        .exchange(
            &mut controls,
            Instant::now() + CONTROL_TIMEOUT,
            &AtomicBool::new(false),
        )
        .await;
    assert!(matches!(result, Err(error) if error.code() == Some("provider_error")));
    assert!(
        matches!(received.try_recv(), Ok(ProviderEvent::Failed(error)) if error.code == "unsupported_setting")
    );

    let mut wire = String::new();
    peer.read_to_string(&mut wire).await.unwrap();
    let frames: Vec<Value> = wire
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        frames,
        [
            codec::control("initialize", "initialize"),
            codec::deny("startup-tool", None, false)
        ]
    );
}
