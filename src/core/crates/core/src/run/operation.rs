//! The two operations: one provider run and one provider inventory.

use crate::base::failure::{Error, Failure, Result};
use crate::install::compat::{HelpCache, Installation};
use crate::install::discovery;
use crate::providers::{Decoder, Launch, Provider, claude_session};
use crate::system::platform::schema_file::profile_directory::ProfileDirectory;
use crate::system::platform::{self, Platform};
use crate::system::policy::LocalOnly;
use crate::system::process::{Stop, check_deadline, command, restricted_environment};
use crate::wire::protocol::{RunFrame, Writer};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;

#[cfg(test)]
#[path = "../../tests/conformance/run_producer_barrier.rs"]
mod run_producer_barrier;

mod admission;
mod compact;
mod execute;
mod held;
mod inventory;
mod outcome;
mod probe;
mod record;
mod resume;
mod request;

use admission::new_admission;
use execute::execute;
pub(crate) use probe::base_launches;
#[cfg(any(test, target_os = "linux", target_os = "macos", windows))]
pub(crate) use inventory::provider_info_for;
pub(crate) use inventory::inventory;
pub(crate) use inventory::failed_inventory;
pub(crate) use inventory::probe_environment;
pub use inventory::{ProviderInfo, finish_inventory, invalid_inventory};
pub(crate) use outcome::RunCleanup;
#[cfg(test)]
pub(crate) use outcome::TEST_KILLED_BEFORE_FINISH;
pub use outcome::RunOutcome;
use record::RunState;
pub(crate) use request::configured_feature_refusal;

// What the tests of this module reach into.
#[cfg(test)]
use {
    crate::account::auth::account_launch,
    crate::base::failure::os_failure,
    crate::providers::{
        EventKind, Permission, Session, claude_launch, codex_app_server, codex_run_launch,
        config_path,
    },
    crate::rules::evidence::{self, Retention, RunOptIn, RunRoute},
    crate::run::artifacts::Staging,
    crate::run::reports::ReportSpec,
    crate::system::process::{Invocation, Reply, StopReason, run_child},
    serde_json::value::RawValue,
    serde_json::{Value, json},
    outcome::publish,
    request::run_mode_refusal,
    outcome::{FailureOrder, generation_unavailable, settle_provider, usable_run_answer},
};

use crate::rules::run_rules::MAX_PROMPT_BYTES;
pub(crate) const MAX_ANSWER_BYTES: usize = 4_194_304;

pub(crate) fn check_answer_bytes(
    bytes: usize,
    remaining: usize,
) -> std::result::Result<(), Failure> {
    if bytes > remaining {
        return Err(Failure::protocol(
            "The CLI exceeded the 4 MiB answer limit.",
        ));
    }
    Ok(())
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_RUN_DELAY: Duration;
    pub(crate) static TEST_DISCOVERY_CANDIDATES: Vec<std::path::PathBuf>;
    static BEFORE_OUTPUT_VALIDATION: std::cell::RefCell<Option<ValidationHook>>;
    static OBSERVE_SCHEMA_EXIT: Arc<tokio::sync::Notify>;
    static OBSERVE_VALIDATION: Arc<ValidationObservation>;
}

#[cfg(test)]
type ValidationHook = Box<dyn FnOnce(&Stop, Instant) + Send>;

#[cfg(test)]
#[derive(Default)]
struct ValidationObservation {
    calls: std::sync::atomic::AtomicUsize,
    drain_cut_off: std::sync::atomic::AtomicBool,
    finished: tokio::sync::Notify,
}

/// What every step of one run reads.
#[derive(Clone, Copy)]
struct Run<'a> {
    request: &'a RunFrame,
    stop: &'a Stop,
    deadline: Instant,
    cleanup: &'a RunCleanup<'a>,
    local_only: LocalOnly,
    /// Set right before the prompt goes to the CLI, and never cleared.
    sent: &'a Arc<AtomicBool>,
    /// The private folder a Codex run of "local calls only" works in.
    private: &'a OnceLock<PathBuf>,
}

/// How a run that was carried to its end left things.
pub(crate) struct Ended {
    /// The prompt was about to be written, whatever became of it.
    pub(crate) prompt_sent: bool,
    /// The failure shows a defect of the CLI.
    pub(crate) defect: bool,
    /// The provider's API refused the account.
    pub(crate) api_refused: bool,
    /// The private folder a Codex chat of "local calls only" works in.
    pub(crate) private: Option<PathBuf>,
}

/// Run, settle and finish one run: the one way for a `run` frame and for `self_test`.
pub(crate) async fn run_to_end(
    request: RunFrame,
    writer: &Writer,
    stop: &Stop,
    deadline: Instant,
    local_only: LocalOnly,
) -> Ended {
    let sent = Arc::new(AtomicBool::new(false));
    let private = OnceLock::new();
    let mut outcome = run(request, writer, stop, deadline, (local_only, &sent, &private)).await;
    let defect = outcome.error.as_ref().is_some_and(Failure::shows_a_defect);
    let api_refused = outcome.error.is_some() && outcome.decoder.api_refused;
    let cleanup = outcome.settle(writer, stop, deadline).await;
    outcome.finish(writer, stop, cleanup, deadline);
    Ended { prompt_sent: sent.load(Ordering::SeqCst), defect, api_refused, private: private.into_inner() }
}

/// The latest deadline the core schedules, far beyond any real budget.
const LONGEST_DEADLINE: Duration = Duration::from_secs(10 * 365 * 24 * 3600);

/// The operation deadline, counted from `start`, the receipt of the request
/// frame whose budget the SDK measured at its write.
pub fn deadline_after(seconds: f64, start: Instant) -> Instant {
    let budget = Duration::try_from_secs_f64(seconds).unwrap_or(LONGEST_DEADLINE);
    start + budget.min(LONGEST_DEADLINE)
}

/// Python's `str.isspace`, which also counts the ASCII separators.
pub(crate) fn is_python_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

pub(crate) fn isolated_claude_environment(profiles: &ProfileDirectory) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env = restricted_environment();
    isolate_profile(&mut env, profiles);
    env
}

/// Point Claude at an empty Anthropic profile.
pub(crate) fn isolate_profile(
    env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>,
    profiles: &ProfileDirectory,
) {
    env.retain(|(key, _)| {
        !key.eq_ignore_ascii_case("ANTHROPIC_CONFIG_DIR")
            && !key.eq_ignore_ascii_case("ANTHROPIC_PROFILE")
    });
    env.push(("ANTHROPIC_CONFIG_DIR".into(), profiles.path().as_os_str().into()));
}

#[cfg(test)]
tokio::task_local! { pub(crate) static TEST_IMAGE_ROUTE: (); }

pub(crate) fn check_platform() -> std::result::Result<Platform, Failure> {
    platform::current().ok_or_else(|| {
        Failure::unsupported("Provider processes require macOS, Windows or Linux.")
    })
}

pub(crate) async fn find_installation<'a>(
    configured: bool,
    provider: Provider,
    platform: Platform,
    executable: Option<&[String]>,
    launches: &[&Launch],
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    select_installation(
        configured,
        provider,
        platform,
        executable,
        (launches, HelpCache::default()),
        LocalOnly::Off,
        cwd,
        stop,
        deadline,
    )
    .await
}

/// Select a CLI for these launches using the supplied operation probe cache.
/// `configured` adds the version floor of configured runs, for each candidate.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn select_installation<'a>(
    configured: bool,
    provider: Provider,
    platform: Platform,
    executable: Option<&[String]>,
    (launches, help): (&[&Launch], HelpCache),
    local_only: LocalOnly,
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
) -> Result<Installation<'a>> {
    let candidate = |argv| {
        Installation::new(provider, argv, cwd, stop, deadline, help.clone()).local_only(local_only)
    };
    if let Some(executable) = executable {
        let binary = platform::resolve(Path::new(&executable[0]))?;
        if platform == Platform::Win32
            && !binary
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        {
            return Err(Failure::native_launcher_required().into());
        }
        let argv = command(&[binary.into_os_string()], &executable[1..]);
        let mut installation = candidate(argv);
        installation.check(launches).await?;
        if configured {
            configured_version(provider, &installation).await?;
        }
        return Ok(installation);
    }
    let mut first_incompatible = None;
    let mut denial = None;
    let mut launch_error = None;
    for binary in discovery_candidates(provider, platform) {
        let mut installation = candidate(vec![binary.into_os_string()]);
        match installation.check(launches).await {
            Ok(()) => {}
            // A later candidate may still work; a vanished one explains nothing.
            Err(Error::Os(error)) => {
                match error.kind() {
                    std::io::ErrorKind::NotFound => {}
                    std::io::ErrorKind::PermissionDenied => {
                        denial.get_or_insert(error);
                    }
                    _ => {
                        launch_error.get_or_insert(error);
                    }
                }
                continue;
            }
            Err(error) => return Err(error),
        }
        if installation.compatible() && configured {
            match configured_version(provider, &installation).await {
                Ok(()) => {}
                Err(Error::Fail(failure)) if failure.code == "unsupported_setting" => {
                    installation.problem = Some(failure.message)
                }
                Err(error) => return Err(error),
            }
        }
        if installation.compatible() {
            return Ok(installation);
        }
        first_incompatible.get_or_insert(installation);
    }
    without_compatible(first_incompatible, denial.or(launch_error))
}

/// The host's CLIs in the order they are tried.
pub(crate) fn discovery_candidates(provider: Provider, platform: Platform) -> Vec<std::path::PathBuf> {
    #[cfg(test)]
    if let Ok(candidates) = TEST_DISCOVERY_CANDIDATES.try_with(Clone::clone) {
        return candidates;
    }
    discovery::host_candidates(provider, platform)
}

/// What discovery reports when no candidate is compatible.
pub(super) fn without_compatible<T>(incompatible: Option<T>, error: Option<std::io::Error>) -> Result<T> {
    match (incompatible, error) {
        (Some(installation), _) => Ok(installation),
        (None, Some(error)) => Err(error.into()),
        (None, None) => Err(Failure::cli_missing()
        .into()),
    }
}

/// A configured route has its own floor, independent of chat support.
pub(super) async fn configured_version(provider: Provider, installation: &Installation<'_>) -> Result<()> {
    installation
        .require_version(
            crate::install::compat::configured_minimum(provider),
            crate::install::compat::CONFIGURED_FEATURE,
        )
        .await
}

/// The private directory the probes of `provider` run in. Codex settings
/// name it in text, so only Codex needs a Unicode path.
pub(crate) fn probe_directory(provider: Provider) -> std::io::Result<platform::TemporaryDirectory> {
    match provider {
        Provider::Codex => platform::TemporaryDirectory::new_unicode(),
        Provider::Claude => platform::TemporaryDirectory::new(),
    }
}

/// Validate an executable override from the SDK: an absolute path without NUL.
pub(crate) fn check_executable(executable: Option<&[String]>) -> std::result::Result<(), Failure> {
    let valid = executable.is_none_or(|argv| {
        Path::new(&argv[0]).is_absolute() && argv.iter().all(|arg| !arg.contains('\0'))
    });
    if valid {
        Ok(())
    } else {
        Err(Failure::invalid_request(
            "Use a trusted provider command with an absolute executable path.",
        ))
    }
}

/// `env` with what "local calls only" adds for `provider`.
fn restricted(
    mut env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    provider: Provider,
    local_only: LocalOnly,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    crate::providers::restrict_environment(&mut env, provider, local_only);
    env
}

/// Run one provider session and return its outcome.
pub(crate) async fn run(
    request: RunFrame,
    writer: &Writer,
    stop: &Stop,
    deadline: Instant,
    (local_only, sent, private): (LocalOnly, &Arc<AtomicBool>, &OnceLock<PathBuf>),
) -> RunOutcome {
    let permissions = if request.permissions == "workspace_read" {
        crate::providers::Permission::WorkspaceRead
    } else {
        crate::providers::Permission::PromptOnly
    };
    let mut state = RunState {
        decoder: Decoder::new(request.provider, permissions)
            .persistent(request.persistent, request.resume_session_id.as_deref()).one_session(local_only != LocalOnly::Off || request.compact).compaction(request.compact)
            .collect_usage(request.run_usage)
            .expect_max_turns(request.max_turns).with_api_key(request.auth.key().is_some()),
        answer_bytes: 0,
        partial_text: request.max_turns.map(|_| String::new()),
        inventory_events: request.inventory_events,
        writer,
        claim: None,
        chat: None,
        schema: None,
        private_file: None,
        structured_output: None,
        usage_readings: Vec::new(),
        auth_source: None,
        staging: None,
        resolved_model: None,
    };
    let guarded = request.artifact_dir.is_some()
            || request.output_schema.is_some() || request.reports.is_some() || request.answer_deltas
            || request.max_turns.is_some()
            || request.app_tools.is_some()
            || request.usage_guard.is_some() || !request.images.is_empty();
    let mut claude_profile_directory = None;
    let cleanup = RunCleanup::new(writer, &request.run_id, request.provider, stop);
    let run = Run { request: &request, stop, deadline, cleanup: &cleanup, local_only, sent, private };
    let execution = async {
        check_deadline(deadline)?;
        let image_route = new_admission(&request)?;
        let folder = crate::account::folder::environment(request.provider, stop, deadline).await?;
        if request.provider != Provider::Claude {
            let env = restricted(folder.environment.clone(), request.provider, local_only);
            let execution = folder.keep(execute(run, &mut state, image_route));
            return crate::system::process::CHILD_ENVIRONMENT.scope(env, execution).await;
        }
        check_deadline(deadline)?;
        // Claude can load Anthropic profiles even with --safe-mode --restricted.
        // Keep subscription credentials in their usual store and isolate profiles.
        let profiles = claude_profile_directory.insert(ProfileDirectory::new()?);
        let isolated = || restricted(isolated_claude_environment(profiles), request.provider, local_only);
        let mut env = crate::system::process::CHILD_ENVIRONMENT.sync_scope(folder.environment.clone(), isolated);
        if image_route.is_some() {
            let (name, value) = claude_session::images::NO_COMPACTION;
            env.push((name.into(), value.into()));
        }
        crate::system::process::CHILD_ENVIRONMENT
            .scope(env, folder.keep(execute(run, &mut state, image_route)))
            .await
    };
    let outcome = if guarded {
        crate::system::process::CHECK_RUN_ARGUMENTS
            .scope((), execution)
            .await
    } else {
        execution.await
    };
    if outcome.is_err() {
        let pending = state.decoder.interrupt_reports();
        state.publish_report_updates(pending);
    }
    let early_reported = cleanup.reported();
    // A guarded drain can time out after the decoder received an auth failure.
    let auth_source = state.auth_source.filter(|_| {
        !state.decoder.error.as_ref().is_some_and(|failure| crate::account::auth::invalidates_source(failure.code))
    });
    RunOutcome {
        run_id: request.run_id,
        resolved_model: state.resolved_model.or(request.selection.model),
        provider: request.provider,
        error: outcome.err().map(Error::into_failure),
        decoder: state.decoder,
        claim: state.claim,
        chat: state.chat,
        private_file: state.private_file,
        claude_profile_directory,
        app_tools: request.app_tools.is_some(),
        inventory_events: state.inventory_events,
        structured_output: state.structured_output,
        partial_text: state.partial_text,
        // A generation run with template images settles like a generation run.
        image_run: !request.images.is_empty() && request.artifact_dir.is_none(),
        early_reported,
        usage_readings: state.usage_readings,
        auth_source,
        staging: state.staging,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    async fn provider_info(
        provider: Provider,
        executable: Option<&[String]>,
        include_usage: bool,
        stop: &Stop,
        deadline: Instant,
    ) -> ProviderInfo {
        provider_info_for(
            provider,
            executable,
            include_usage,
            Some("run"),
            stop,
            deadline,
        )
        .await
    }

    fn inventory_candidate(root: &Path, slot: &str, version: &str, omit: &[&str]) -> PathBuf {
        let directory = root.join(slot);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("claude.exe");
        fake_cli::executable::copy(evidence::schema_fake_cli(), &path).unwrap();
        std::fs::write(
            directory.join("claude.exe.scenario.json"),
            json!({
                "help": {"omit": omit},
                "version": version,
                "account": {"result": {
                    "loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty",
                    "subscriptionType": "pro",
                }},
            })
            .to_string(),
        )
        .unwrap();
        path
    }

    #[test]
    fn only_a_setting_refusal_carries_the_image_tool() {
        for (code, tool) in [("unsupported_setting", true), ("cancelled", false), ("timeout", false),
            ("provider_error", false)]
        {
            let failure = generation_unavailable(Failure::new(code, "Synthetic."));
            assert_eq!(failure.to_json().get("tool").is_some(), tool, "{code}");
        }
    }

    #[test]
    fn a_stop_or_the_deadline_before_the_commit_publishes_nothing() {
        let base = platform::TemporaryDirectory::for_test();
        let later = Instant::now() + Duration::from_secs(60);
        for (reason, deadline, code) in [
            (Some(StopReason::Cancel), later, Some("cancelled")),
            (Some(StopReason::Invalid), later, Some("invalid_request")),
            (None, Instant::now(), Some("timeout")),
            (None, later, None),
        ] {
            let (request, stop) = crate::system::process::stop_channel();
            if let Some(reason) = reason {
                request.request(reason);
            }
            let mut staging = Staging::create(base.path()).unwrap();
            staging.add_png(b"image").unwrap();
            let published = publish(&mut staging, &stop, deadline);
            drop(staging);
            assert_eq!(published.err().map(|failure| failure.code), code);
            assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), usize::from(code.is_none()));
        }
    }

    /// Whether the delivered default chat answers call `interactive` available.
    fn chat_offered(entries: &mut [Value]) -> bool {
        let features = json!(crate::wire::protocol::FEATURES);
        let platform = platform::current().unwrap();
        crate::rules::status::delivery::attach(entries, &features, Some("interactive"), platform);
        let delivered = &entries[0]["status_answers"];
        let key = json!(["interactive", "user_cli", null, false, "ask"]);
        let queries = delivered["queries"].as_array().unwrap();
        let numbers = &queries.iter().find(|query| query[0] == key).unwrap()[1];
        let mut rows = numbers
            .as_array()
            .unwrap()
            .iter()
            .map(|number| &delivered["answers"][number.as_u64().unwrap() as usize]);
        rows.find(|row| row["name"] == "interactive").unwrap()["available"] == true
    }

    #[tokio::test]
    async fn a_failed_settlement_closes_chats() {
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        let binary = inventory_candidate(root.path(), "inventory", "2.1.352 (Claude Code)", &[]);
        let executable = [binary.to_str().unwrap().to_owned()];
        let deadline = Instant::now() + Duration::from_secs(15);
        for failed in [false, true] {
            let (_handle, stop) = crate::system::process::stop_channel();
            let info = provider_info_for(Provider::Claude, Some(&executable), false, Some("interactive"), &stop, deadline).await;
            let mut entries = finish_inventory(vec![info], &stop, failed.then(Failure::timeout), None);
            let chat = entries[0]["feature_checks"]["interactive"].clone();
            assert_eq!(chat["compatible"], !failed, "{chat}");
            if failed {
                assert_eq!(chat["probe_error"]["message"], Failure::timeout().message);
            }
            assert_eq!(chat_offered(&mut entries), !failed, "{chat}");
        }
    }

    /// A signed-in CLI of `provider` that takes no argument of its own, as sign-in requires.
    fn settled_candidate(root: &Path, provider: Provider, operation: &str) -> PathBuf {
        if provider == Provider::Claude {
            let binary = inventory_candidate(root, operation, "2.1.400 (Claude Code)", &[]);
            // Sign-in also asks for the agents, which it does not list by itself.
            let path = binary.with_file_name("claude.exe.scenario.json");
            let mut scenario: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            scenario["agents"] = json!({"result": []});
            // Sign-in trusts only the store it was started with.
            let store = std::env::var("CLAUDE_CONFIG_DIR").unwrap();
            scenario["account"]["result"]["configDirectory"] = json!(store);
            std::fs::write(path, scenario.to_string()).unwrap();
            return binary;
        }
        let help = concat!(
            include_str!("../../../../../../tests/conformance/help/codex-exec.txt"),
            "\n",
            include_str!("../../../../../../tests/conformance/help/codex-app-server.txt"),
        );
        let account = json!({"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": true});
        let mut scenario = json!({"version": "codex-cli 0.200.0", "help": {"raw": help}});
        if operation == "auth" {
            scenario["session"] = json!({"script": [
                {"expect": {"id": 1, "method": "initialize"}},
                {"send": {"id": 1, "result": {"userAgent": "fake/1", "codexHome": {"$var": "codex_home"},
                                              "platformFamily": "synthetic", "platformOs": "synthetic"}}},
                {"expect": {"method": "initialized"}},
                {"expect": {"id": 2, "method": "account/read"}},
                {"send": {"id": 2, "result": account}},
            ]});
        } else {
            scenario["account"] = json!({"result": account});
        }
        let directory = root.join(operation);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("codex.exe");
        fake_cli::executable::copy(evidence::schema_fake_cli(), &path).unwrap();
        std::fs::write(directory.join("codex.exe.scenario.json"), scenario.to_string()).unwrap();
        path
    }

    /// The default answers of `entry` that depend on it, each key with its rows.
    /// A question without an operation reads the static rules only.
    fn delivered_rows(entry: &Value, operation: &str) -> Vec<(Value, Vec<Value>)> {
        let mut entries = [entry.clone()];
        let features = json!(crate::wire::protocol::FEATURES);
        let platform = platform::current().unwrap();
        crate::rules::status::delivery::attach(&mut entries, &features, Some(operation), platform);
        let delivered = &entries[0]["status_answers"];
        let queries = delivered["queries"].as_array().unwrap_or_else(|| panic!("unreadable: {entry}"));
        queries
            .iter()
            .filter(|query| !query[0][0].is_null())
            .map(|query| {
                let numbers = query[1].as_array().unwrap().iter();
                let rows = numbers.map(|number| delivered["answers"][number.as_u64().unwrap() as usize].clone());
                (query[0].clone(), rows.collect())
            })
            .collect()
    }

    fn open_rows(answers: &[(Value, Vec<Value>)]) -> Vec<String> {
        let rows = answers.iter().flat_map(|(key, rows)| rows.iter().map(move |row| (key, row)));
        rows.filter(|(_, row)| row["available"] == true)
            .map(|(key, row)| format!("{key} {}", row["name"]))
            .collect()
    }

    #[tokio::test]
    async fn a_failed_settlement_offers_nothing() {
        const CHILD: &str = "AGENT_SUBPROCESS_TEST_SETTLEMENT";
        if std::env::var_os(CHILD).is_none() {
            // Sign-in reads the provider homes, which a fresh system lacks.
            let home = platform::TemporaryDirectory::for_test();
            let [claude, codex] = [".claude", ".codex"].map(|name| home.path().join(name));
            for store in [&claude, &codex] {
                platform::create_private_directory(store).unwrap();
            }
            let home = home.path().as_os_str();
            crate::child_test::run_in_child(
                "run::operation::tests::a_failed_settlement_offers_nothing",
                &[
                    (CHILD, "1".as_ref()),
                    ("HOME", home),
                    ("USERPROFILE", home),
                    ("CLAUDE_CONFIG_DIR", claude.as_os_str()),
                    ("CODEX_HOME", codex.as_os_str()),
                ],
            );
            return;
        }
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        for provider in [Provider::Claude, Provider::Codex] {
            // A sign-in inventory carries the installer's facts only where the SDK asks for them.
            for (operation, negotiated) in [("run", false), ("interactive", false), ("auth", true), ("auth", false)] {
                let directory = root.path().join(provider.name()).join(negotiated.to_string());
                let binary = settled_candidate(&directory, provider, operation);
                let executable = [binary.to_str().unwrap().to_owned()];
                for cause in [None, Some("cleanup"), Some("invalid frame")] {
                    let (handle, stop) = crate::system::process::stop_channel();
                    let deadline = Instant::now() + Duration::from_secs(30);
                    // As [`inventory`] asks Claude when the entry carries sign-in facts.
                    let probed = if negotiated && provider == Provider::Claude { "auth_with_gui" } else { operation };
                    let info = provider_info_for(provider, Some(&executable), false, Some(probed), &stop, deadline).await;
                    if cause == Some("invalid frame") {
                        handle.request(StopReason::Invalid);
                    }
                    let failure = match cause {
                        Some("cleanup") => Some(Failure::timeout()),
                        Some(_) => Some(Failure::invalid_frame()),
                        None => None,
                    };
                    let installers = negotiated.then(|| {
                        [(); 2].map(|()| json!({"reason": null, "source": null, "setup_url": null, "remedy": null}))
                    });
                    let cleanup = (cause == Some("cleanup")).then(Failure::timeout);
                    let entries = finish_inventory(vec![info], &stop, cleanup, installers);
                    let answers = delivered_rows(&entries[0], operation);
                    let case = format!("{} {operation} {negotiated} {cause:?}", provider.name());
                    let Some(failure) = failure else {
                        let open = open_rows(&answers);
                        let expected = if operation == "auth" { "\"auth_status\"" } else { "" };
                        assert!(open.iter().any(|row| row.ends_with(expected)), "{case}: {}", entries[0]);
                        continue;
                    };
                    assert_eq!(open_rows(&answers), Vec::<String>::new(), "{case}");
                    let (key, name) = match operation {
                        "run" => (json!([operation, "prompt_only", null, false, "ask"]), "text"),
                        "interactive" => (json!([operation, "user_cli", null, false, "ask"]), "interactive"),
                        _ => (json!([operation, null, null, null, null]), "auth_status"),
                    };
                    let rows = &answers.iter().find(|(known, _)| *known == key).unwrap().1;
                    let row = rows.iter().find(|row| row["name"] == name).unwrap();
                    let code = match (operation, negotiated) {
                        ("auth", true) => "auth_check_failed",
                        ("auth", false) => "unsupported_setting",
                        _ => failure.code,
                    };
                    assert_eq!(row["code"], code, "{case}: {row}");
                    assert_eq!(row["message"], failure.message, "{case}: {row}");
                }
            }
        }
    }

    #[tokio::test]
    async fn unknown_inventory_status_omits_auth_source_and_plan() {
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        let binary = inventory_candidate(root.path(), "inventory", "2.1.352 (Claude Code)", &[]);
        let directory = binary.parent().unwrap();
        let scenario = directory.join("claude.exe.scenario.json");
        let observations = directory.join("observed.jsonl");
        let mut fixture: Value = serde_json::from_slice(&std::fs::read(&scenario).unwrap()).unwrap();
        let executable = [binary.to_str().unwrap().to_owned()];
        let deadline = || Instant::now() + Duration::from_secs(15);
        for invalid in [false, true] {
            let (handle, stop) = crate::system::process::stop_channel();
            let info = provider_info_for(Provider::Claude, Some(&executable), false, None, &stop, deadline()).await;
            assert_eq!(info.to_json()["auth_source"], "subscription");
            assert_eq!(info.to_json()["plan"], "pro");
            let cleanup = if invalid {
                handle.request(StopReason::Invalid);
                None
            } else {
                Some(Failure::timeout())
            };
            let entries = finish_inventory(vec![info], &stop, cleanup, None);
            let row = &entries[0];
            assert_eq!(row["error"]["code"], if invalid { "invalid_request" } else { "timeout" });
            assert_eq!(row["auth_status"], "unknown");
            assert!(row.get("auth_source").is_none(), "{row}");
            assert_eq!(row["plan"], Value::Null);
        }

        fixture["version"] = json!({"hang":true});
        fixture["observe"] = json!("observed.jsonl");
        std::fs::write(&scenario, fixture.to_string()).unwrap();
        let (handle, stop) = crate::system::process::stop_channel();
        let during_version = async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let log = std::fs::read_to_string(&observations).unwrap_or_default();
                    if log.contains(r#""kind":"version""#) {
                        assert!(log.contains(r#""kind":"account""#), "{log}");
                        handle.request(StopReason::Cancel);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.expect("version probe launched");
        };
        let (info, _) = tokio::join!(
            provider_info_for(Provider::Claude, Some(&executable), false, None, &stop, deadline()),
            during_version,
        );
        let row = info.to_json();
        assert_eq!(row["error"]["code"], "cancelled", "{row}");
        assert_eq!(row["auth_status"], "unknown");
        assert!(row.get("auth_source").is_none(), "{row}");
        assert_eq!(row["plan"], Value::Null);
    }

    #[tokio::test]
    async fn max_turns_discovery_and_inventory_check_the_same_candidates() {
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        // The default fake help has no --max-turns.
        let old = inventory_candidate(root.path(), "old", "2.1.352+build.9 (Claude Code)", &[]);
        let newer_version = "2.2.0+build.1 (Claude Code)";
        let missing_print = inventory_candidate(root.path(), "missing-print", newer_version, &["--print"]);
        let newer = inventory_candidate(root.path(), "newer", newer_version, &[]);
        let mut launch = claude_launch(Permission::WorkspaceRead, None, None, "text", Session::Ephemeral);
        crate::rules::turn_limit::add_to_launch(&mut launch, 1);
        let (_handle, stop) = crate::system::process::stop_channel();
        let platform = platform::current().unwrap();
        let deadline = || Instant::now() + Duration::from_secs(8);
        let route = RunRoute::new(Provider::Claude, platform, Permission::WorkspaceRead, Session::Ephemeral);
        let candidates = vec![old.clone(), missing_print, newer.clone()];
        TEST_DISCOVERY_CANDIDATES.scope(candidates, evidence::TEST_RUN_ROUTES.scope(vec![route], async {
            let installation = find_installation(
                false,
                Provider::Claude, platform, None, &[&launch], root.path(), &stop, deadline(),
            ).await.unwrap();
            assert!(installation.compatible(), "{:?}", installation.problem);
            assert_eq!(installation.argv[0], newer.as_os_str());

            for (path, accepted) in [(old, false), (newer, true)] {
                let executable = [path.to_str().unwrap().to_owned()];
                let info = provider_info(Provider::Claude, Some(&executable), false, &stop, deadline()).await;
                assert!(info.compatible, "{}", info.to_json());
                let json = info.to_json();
                let checks = &json["feature_checks"]["run"]["route_checks"];
                let problem = checks.get("workspace_read/ephemeral/max_turns").unwrap();
                if accepted {
                    assert_eq!(info.version.as_deref(), Some(newer_version));
                    assert!(problem.is_null(), "{json}");
                } else {
                    assert!(problem.as_str().unwrap().contains("Detected 2.1.352."), "{json}");
                }
            }
        })).await;
    }

    #[tokio::test]
    async fn inventory_opt_ins_belong_to_the_base_candidate() {
        for opt_in in RunOptIn::ALL {
            inventory_opt_in_belongs_to_the_base_candidate(opt_in).await;
        }
    }

    #[tokio::test]
    async fn inventory_keeps_the_base_candidate_when_its_reader_is_slow() {
        crate::system::process::TEST_RECORD_PAUSE
            .scope(
                std::cell::RefCell::new(vec![Duration::from_millis(750); 2]),
                inventory_opt_in_belongs_to_the_base_candidate(RunOptIn::OutputSchema),
            )
            .await;
    }

    #[tokio::test]
    async fn inventory_keeps_candidates_when_the_first_read_is_delayed_after_exit() {
        crate::system::process::TEST_FIRST_READ_DELAY
            .scope(
                std::cell::RefCell::new(Some(Duration::from_millis(750))),
                inventory_opt_in_belongs_to_the_base_candidate(RunOptIn::OutputSchema),
            )
            .await;
    }

    async fn inventory_opt_in_belongs_to_the_base_candidate(opt_in: RunOptIn) {
        let feature = opt_in.name();
        crate::system::process::start_test_spawner();
        let provider = Provider::Claude;
        let platform = platform::current().unwrap();
        let a_version = "2.1.350 (Claude Code)";
        let b_version = "2.1.351 (Claude Code)";
        let flag = opt_in.flag(provider);
        let route = RunRoute::new(
            provider,
            platform,
            Permission::PromptOnly,
            Session::Ephemeral,
        );
        // D uses the baseline streaming switch, so its absence excludes the
        // whole candidate rather than only an optional payload feature.
        let cases = if opt_in == RunOptIn::AnswerDeltas {
            [
                (vec!["--resume"], vec![], true, true, true),
                (vec!["--resume", flag], vec![], false, false, true),
                (vec!["--resume", "--safe-mode"], vec![], false, false, true),
            ]
        } else {
            [
                (vec!["--resume", flag], vec![], true, false, true),
                (vec!["--resume"], vec![flag], true, true, false),
                (vec!["--resume", "--safe-mode"], vec![], false, false, true),
            ]
        };
        for (a_options, b_options, a_base, a_schema, b_schema) in cases {
            let root = platform::TemporaryDirectory::for_test();
            let a = inventory_candidate(root.path(), "a", a_version, &a_options);
            let b = inventory_candidate(root.path(), "b", b_version, &b_options);
            let (_handle, stop) = crate::system::process::stop_channel();
            // Each independent operation gets its own request budget.
            let deadline = || Instant::now() + Duration::from_secs(15);
            TEST_DISCOVERY_CANDIDATES
                .scope(
                    vec![a.clone(), b.clone()],
                    evidence::TEST_RUN_ROUTES.scope(vec![route], async {
                        let info = provider_info(provider, None, false, &stop, deadline()).await;
                        let (base, version, has_schema) = if a_base {
                            (&a, a_version, a_schema)
                        } else {
                            (&b, b_version, b_schema)
                        };
                        assert_eq!(
                            info.executable.as_deref(),
                            base.to_str(),
                            "{}",
                            info.to_json()
                        );
                        assert_eq!(info.version.as_deref(), Some(version));
                        assert!(info.compatible);
                        assert_eq!(info.features.contains(&feature), has_schema);
                        assert!(info.interactive, "{}", info.to_json());
                        let run_json = info.to_json();
                        let chat = provider_info_for(provider, None, false, Some("interactive"), &stop, deadline()).await.to_json();
                        let checks = json!({"run": run_json["feature_checks"]["run"], "interactive": chat["feature_checks"]["interactive"]});
                        assert_eq!(checks["run"]["source"], "base");
                        assert_eq!(checks["run"]["version"], version);
                        assert_eq!(checks["interactive"]["version"], b_version);
                        assert_eq!(
                            checks["interactive"]["source"],
                            if a_base { "fallback" } else { "base" }
                        );
                        assert_eq!(checks["interactive"]["minimum_version"], "2.1.346");

                        for (binary, version, base, schema, interactive) in [
                            (&a, a_version, a_base, a_schema, false),
                            (&b, b_version, true, b_schema, true),
                        ] {
                            let argv = [binary.to_str().unwrap().to_owned()];
                            let info =
                                provider_info(provider, Some(&argv), false, &stop, deadline())
                                    .await;
                            assert_eq!(info.executable.as_deref(), binary.to_str());
                            assert_eq!(info.version.as_deref(), Some(version));
                            assert_eq!(info.compatible, base);
                            assert_eq!(info.interactive, interactive);
                            let entry = info.to_json();
                            assert_eq!(
                                entry["features"].as_array().is_some_and(|names| {
                                    names.iter().any(|name| name == feature)
                                }),
                                schema
                            );
                        }

                        let mut run = claude_launch(
                            Permission::PromptOnly,
                            None,
                            None,
                            "text",
                            Session::Ephemeral,
                        );
                        run.add_opt_in_option(provider, opt_in);
                        let account = account_launch(provider, root.path(), crate::system::policy::LocalOnly::Off).unwrap();
                        let direct = find_installation(
                            false,
                            provider,
                            platform,
                            None,
                            &[&account, &run],
                            root.path(),
                            &stop,
                            deadline(),
                        )
                        .await
                        .unwrap();
                        assert!(direct.compatible());
                        assert_eq!(
                            direct.argv[0],
                            if a_schema {
                                a.as_os_str()
                            } else {
                                b.as_os_str()
                            }
                        );
                    }),
                )
                .await;
        }
    }

    #[tokio::test]
    async fn inventory_chat_fallback_keeps_its_own_minimum_remedy() {
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        let a = inventory_candidate(root.path(), "a", "2.1.350 (Claude Code)", &["--resume"]);
        let b = inventory_candidate(root.path(), "b", "2.1.345 (Claude Code)", &[]);
        let (_handle, stop) = crate::system::process::stop_channel();
        TEST_DISCOVERY_CANDIDATES
            .scope(vec![a.clone(), b], async {
                let info = provider_info_for(
                    Provider::Claude,
                    None,
                    false,
                    Some("interactive"),
                    &stop,
                    Instant::now() + Duration::from_secs(15),
                )
                .await;
                assert_eq!(info.executable.as_deref(), a.to_str());
                assert_eq!(info.version.as_deref(), Some("2.1.350 (Claude Code)"));
                let entry = info.to_json();
                let chat = &entry["feature_checks"]["interactive"];
                assert_eq!(chat["source"], "fallback");
                assert_eq!(chat["version"], "2.1.345 (Claude Code)");
                assert_eq!(chat["minimum_version"], "2.1.346");
                assert_eq!(chat["ephemeral_error"]["code"], "unsupported_setting");
                assert!(
                    chat["ephemeral_error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("Detected 2.1.345.")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn version_probe_run_inventory_does_not_repeat_optional_failure() {
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        let (_handle, stop) = crate::system::process::stop_channel();
        let platform = platform::current().unwrap();
        let binary = inventory_candidate(root.path(), "inventory", "2.1.351 (Claude Code)", &[]);
        let argv = [binary.to_str().unwrap().to_owned()];
        // Inject the routes so every OS runs their version-gated checks.
        let route = RunRoute::new(Provider::Claude, platform, Permission::WorkspaceRead, Session::Ephemeral);
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = calls.clone();
        let inventory = async {
            let info = provider_info_for(Provider::Claude, Some(&argv), false, Some("run"), &stop, Instant::now() + Duration::from_secs(15)).await;
            assert!(info.version.is_none());
            let json = info.to_json();
            let checks = &json["feature_checks"]["run"]["route_checks"];
            assert!(checks["user_cli/ephemeral"].is_string(), "{json}");
            assert!(checks["workspace_read/ephemeral/max_turns"].is_string(), "{json}");
            let app_tools = &json["feature_checks"]["run"]["app_tools"];
            assert_eq!(app_tools["minimum_version"], "2.1.353");
            assert_eq!(calls.get(), 1, "inventory must not retry optional metadata as required qualification");
            assert!(
                app_tools["problem"].as_str().unwrap().contains("The installed version could not be verified."),
                "{json}"
            );
        };
        crate::install::compat::VERSION_CAPTURE.scope(Box::new(move |_| {
            seen.set(seen.get() + 1);
            Err(Failure::timeout().into())
        }), evidence::TEST_CONFIGURED_ROUTES.scope(vec![(Provider::Claude, platform)],
            TEST_DISCOVERY_CANDIDATES.scope(vec![binary.clone()],
                evidence::TEST_RUN_ROUTES.scope(vec![route],
                    evidence::APP_TOOLS_TEST_MINIMUM.scope([2, 1, 353], inventory))))).await;
    }

    #[tokio::test]
    async fn app_tools_run_inventory_reuses_successful_probes_and_checks_requirements() {
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        let (_handle, stop) = crate::system::process::stop_channel();
        for (slot, version, omit, expected) in [
            ("ready", "2.1.353 (Claude Code)", &[][..], None),
            (
                "old",
                "2.1.352 (Claude Code)",
                &[][..],
                Some("Detected 2.1.352."),
            ),
            (
                "missing",
                "2.1.353 (Claude Code)",
                &["--setting-sources"][..],
                Some("--setting-sources"),
            ),
        ] {
            let binary = inventory_candidate(root.path(), slot, version, omit);
            let directory = binary.parent().unwrap();
            let scenario_path = directory.join("claude.exe.scenario.json");
            let mut scenario: Value =
                serde_json::from_slice(&std::fs::read(&scenario_path).unwrap()).unwrap();
            scenario["observe"] = json!("observations.jsonl");
            std::fs::write(&scenario_path, scenario.to_string()).unwrap();
            let argv = [binary.to_str().unwrap().to_owned()];
            let info = evidence::APP_TOOLS_TEST_MINIMUM
                .scope(
                    [2, 1, 353],
                    provider_info_for(
                        Provider::Claude,
                        Some(&argv),
                        false,
                        Some("run"),
                        &stop,
                        Instant::now() + Duration::from_secs(15),
                    ),
                )
                .await;
            let json = info.to_json();
            assert!(info.compatible, "{json}");
            let app_tools = &json["feature_checks"]["run"]["app_tools"];
            assert_eq!(app_tools["minimum_version"], "2.1.353");
            match expected {
                Some(fragment) => assert!(
                    app_tools["problem"].as_str().unwrap().contains(fragment),
                    "{json}"
                ),
                None => assert!(app_tools["problem"].is_null(), "{json}"),
            }
            let observations =
                std::fs::read_to_string(directory.join("observations.jsonl")).unwrap();
            let calls: Vec<Value> = observations
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|row| row.get("argv").is_some())
                .map(|row| row["kind"].clone())
                .collect();
            assert_eq!(calls, ["help", "help", "account", "version"], "{slot}");
        }
    }

    #[tokio::test]
    async fn app_tools_run_inventory_checks_the_candidate_selected_for_the_route() {
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        let missing = inventory_candidate(
            root.path(),
            "missing",
            "2.1.353 (Claude Code)",
            &["--setting-sources"],
        );
        let old = inventory_candidate(root.path(), "old", "2.1.352 (Claude Code)", &[]);
        let ready = inventory_candidate(root.path(), "ready", "2.1.353 (Claude Code)", &[]);
        let (_handle, stop) = crate::system::process::stop_channel();
        for (candidates, expected) in [
            (vec![missing.clone(), ready.clone()], None),
            (vec![missing.clone(), old, ready], Some("Detected 2.1.352.")),
        ] {
            let info = TEST_DISCOVERY_CANDIDATES
                .scope(
                    candidates,
                    evidence::APP_TOOLS_TEST_MINIMUM.scope(
                        [2, 1, 353],
                        provider_info_for(
                            Provider::Claude,
                            None,
                            false,
                            Some("run"),
                            &stop,
                            Instant::now() + Duration::from_secs(15),
                        ),
                    ),
                )
                .await;
            assert_eq!(info.executable.as_deref(), missing.to_str());
            let json = info.to_json();
            let problem = &json["feature_checks"]["run"]["app_tools"]["problem"];
            match expected {
                Some(fragment) => assert!(problem.as_str().unwrap().contains(fragment), "{json}"),
                None => assert!(problem.is_null(), "{json}"),
            }
        }
    }

    struct PrivateSelector<'a> {
        provider: Provider,
        platform: Platform,
        required: &'a Launch,
        root: &'a Path,
        stop: &'a Stop,
        floor: [u32; 3],
        enabled: bool,
    }

    impl PrivateSelector<'_> {
        async fn select(&self, candidates: &[PathBuf], explicit: Option<&Path>) -> Option<PathBuf> {
            let key = (
                self.platform.name(),
                "user_cli",
                "ephemeral",
                "synthetic",
                "text",
            );
            let rows = if self.enabled { vec![key] } else { Vec::new() };
            if !rows.contains(&key) {
                return None;
            }
            let inputs = explicit
                .map(|path| vec![path.to_owned()])
                .unwrap_or_else(|| candidates.to_vec());
            for path in inputs {
                let argv = [path.to_str().unwrap().to_owned()];
                let candidate = find_installation(
                    false,
                    self.provider,
                    self.platform,
                    Some(&argv),
                    &[self.required],
                    self.root,
                    self.stop,
                    Instant::now() + Duration::from_secs(15),
                )
                .await
                .unwrap();
                let qualified = candidate
                    .require_version(self.floor, "synthetic configured route")
                    .await
                    .is_ok();
                if candidate.compatible() && qualified {
                    return Some(path);
                }
            }
            None
        }
    }

    #[tokio::test]
    async fn public_configured_discovery_uses_the_provider_floor_and_flags() {
        crate::system::process::start_test_spawner();
        for provider in [Provider::Claude, Provider::Codex] {
            let platform = platform::current().unwrap();
            let root = platform::TemporaryDirectory::for_test();
            let (_handle, stop) = crate::system::process::stop_channel();
            let (old, floor, newer, missing) = match provider {
                Provider::Claude => (
                    "2.1.347 (Claude Code)",
                    "2.1.348 (Claude Code)",
                    "2.1.349 (Claude Code)",
                    "--permission-prompts",
                ),
                Provider::Codex => (
                    "codex-cli 0.177.9",
                    "codex-cli 0.178.0",
                    "codex-cli 0.178.1",
                    "--strict-config",
                ),
            };
            let launch = match provider {
                Provider::Claude => claude_session::configured_requirements(),
                Provider::Codex => codex_app_server::configured_launch(),
            };
            for (index, (b_version, omitted, success)) in [
                (floor, false, true),
                (newer, false, true),
                ("unknown", false, false),
                (floor, true, false),
            ]
            .into_iter()
            .enumerate()
            {
                let a = inventory_candidate(root.path(), &format!("a{index}"), old, &[]);
                let missing_flags = [missing];
                let b = inventory_candidate(
                    root.path(),
                    &format!("b{index}"),
                    b_version,
                    if omitted { &missing_flags } else { &[] },
                );
                // The fake CLI chooses the native vocabulary from its executable name.
                let rename = |path: PathBuf| {
                    if provider == Provider::Claude {
                        return path;
                    }
                    let target = path.with_file_name("codex.exe");
                    std::fs::rename(&path, &target).unwrap();
                    std::fs::rename(
                        path.with_file_name("claude.exe.scenario.json"),
                        target.with_file_name("codex.exe.scenario.json"),
                    )
                    .unwrap();
                    target
                };
                let a = rename(a);
                let b = rename(b);
                if index == 0 {
                    TEST_DISCOVERY_CANDIDATES.scope(vec![a.clone(), b.clone()], evidence::TEST_CONFIGURED_ROUTES.scope(vec![(provider, platform)], async {
                        let info = provider_info(provider, None, false, &stop, Instant::now()+Duration::from_secs(15)).await;
                        assert_eq!(info.executable.as_deref(), a.to_str());
                        assert_eq!(info.version.as_deref(), Some(old));
                        let facts = info.to_json();
                        assert_eq!(facts["feature_checks"]["run"]["source"], "base");
                        assert!(facts["feature_checks"]["run"]["route_checks"]["user_cli/ephemeral"].is_string(), "base candidate cannot borrow B's configured floor: {facts}");
                    })).await;
                }
                for candidates in [vec![a.clone(), b.clone()], vec![b.clone(), a.clone()]] {
                    TEST_DISCOVERY_CANDIDATES.scope(candidates, async {
                        let selected = find_installation(true, provider, platform, None, &[&launch], root.path(), &stop, Instant::now()+Duration::from_secs(15)).await.unwrap();
                        assert_eq!(selected.compatible(), success, "{}", selected.problem.unwrap_or_default());
                        if success { assert_eq!(Path::new(&selected.argv[0]), b); }
                        let explicit = [a.to_str().unwrap().to_owned()];
                        let rejected = find_installation(true, provider, platform, Some(&explicit), &[&launch], root.path(), &stop, Instant::now()+Duration::from_secs(15)).await;
                        assert!(matches!(rejected, Err(Error::Fail(failure)) if failure.code == "unsupported_setting"));
                    }).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn private_configured_selection_uses_its_own_floor_and_help() {
        // Future configured routes remain private synthetic selectors. They do
        // not activate worker evidence, inference or any public feature name.
        crate::system::process::start_test_spawner();
        let provider = Provider::Claude;
        let platform = platform::current().unwrap();
        let root = platform::TemporaryDirectory::for_test();
        let (_handle, stop) = crate::system::process::stop_channel();
        let floor = [9, 0, 10];
        #[rustfmt::skip]
        let cases = [
            ("9.0.9 (Claude Code)", "9.0.10 (Claude Code)", false, true, Some(1)),
            ("9.0.9 (Claude Code)", "9.1.0 (Claude Code)", false, true, Some(1)),
            ("9.0.10 (Claude Code)", "9.0.11 (Claude Code)", false, true, Some(0)),
            ("9.0.9 (Claude Code)", "unknown", false, true, None),
            ("9.0.9 (Claude Code)", "9.0.10 (Claude Code)", true, true, None),
            ("9.0.9 (Claude Code)", "9.0.10 (Claude Code)", false, false, None),
        ];
        for (a_version, b_version, omit, enabled, expected) in cases {
            let a = inventory_candidate(root.path(), "a", a_version, &[]);
            let b = inventory_candidate(
                root.path(),
                "b",
                b_version,
                if omit {
                    &["--json-schema", "--resume"]
                } else {
                    &["--resume"]
                },
            );
            let mut required = claude_launch(
                Permission::PromptOnly,
                None,
                None,
                "text",
                Session::Ephemeral,
            );
            required.add_opt_in_option(provider, RunOptIn::OutputSchema);
            let selector = PrivateSelector {
                provider,
                platform,
                required: &required,
                root: root.path(),
                stop: &stop,
                floor,
                enabled,
            };
            let inputs = [a.clone(), b.clone()];
            let winner = selector.select(&inputs, None).await;
            assert_eq!(winner, expected.map(|index| inputs[index].clone()));
            let reversed = [b.clone(), a.clone()];
            let reverse_expected = if expected.is_some() {
                Some(b.clone())
            } else {
                None
            };
            assert_eq!(selector.select(&reversed, None).await, reverse_expected);
            let explicit_expected = if expected == Some(0) {
                Some(a.clone())
            } else {
                None
            };
            assert_eq!(selector.select(&inputs, Some(&a)).await, explicit_expected);
            // B qualifies independently of interactive help; A's base facts stay A's.
            let argv = [a.to_str().unwrap().to_owned()];
            let info = provider_info(
                provider,
                Some(&argv),
                false,
                &stop,
                Instant::now() + Duration::from_secs(15),
            )
            .await;
            assert_eq!(info.version.as_deref(), Some(a_version));
            assert_eq!(info.to_json()["feature_checks"]["run"]["source"], "base");
        }
    }

    #[tokio::test]
    async fn run_rules_use_shared_test_route_evidence_outside_macos() {
        let argv = vec![evidence::schema_fake_cli().to_str().unwrap().to_owned()];
        for platform in [Platform::Linux, Platform::Win32] {
            for provider in Provider::ALL {
                let selection = (Permission::PromptOnly, Session::Ephemeral);
                let route = RunRoute::new(provider, platform, selection.0, selection.1);
                for feature in RunOptIn::ALL {
                    let features = [feature.name()];
                    // Fixture evidence can satisfy a missing receipt, not a static exclusion.
                    let expected = crate::rules::run_rules::refusal(
                        crate::rules::run_rules::RunMode {
                            provider: provider.name(),
                            os: platform.name(),
                            permissions: selection.0.name(),
                            retention: route.retention.name(),
                            features: &features,
                        },
                        &|feature, mode| {
                            mode.permissions != "user_cli"
                                || crate::rules::run_rules::EVIDENCE.contains(&(
                                    feature,
                                    mode.provider,
                                    mode.os,
                                    mode.permissions,
                                    mode.retention,
                                ))
                        },
                    );
                    let refusal = |executable| {
                        run_mode_refusal(&features, provider, platform, selection, executable)
                    };
                    let packaged = crate::rules::run_rules::EVIDENCE.contains(&(
                        feature.name(),
                        provider.name(),
                        platform.name(),
                        selection.0.name(),
                        route.retention.name(),
                    ));
                    assert_eq!(refusal(Some(&argv)).is_none(), packaged);
                    evidence::TEST_RUN_ROUTES
                        .scope(vec![], async {
                            assert!(refusal(Some(&argv)).is_some());
                        })
                        .await;
                    evidence::TEST_RUN_ROUTES
                        .scope(vec![route], async {
                            assert!(evidence::supports_route(feature, route, Some(&argv)));
                            assert_eq!(refusal(Some(&argv)), expected);
                            assert!(refusal(None).is_some());
                        })
                        .await;
                }
            }
        }
    }

    #[tokio::test]
    async fn codex_inventory_never_lists_unprobeable_reports() {
        crate::system::process::start_test_spawner();
        let root = platform::TemporaryDirectory::for_test();
        let scenario = root.path().join("codex.json");
        let help = concat!(
            include_str!("../../../../../../tests/conformance/help/codex-exec.txt"),
            "\n",
            include_str!("../../../../../../tests/conformance/help/codex-app-server.txt"),
        );
        let account =
            json!({"account":{"type":"chatgpt","planType":"plus"},"requiresOpenaiAuth":true});
        let fixture =
            json!({"help":{"raw":help},"version":"codex-cli 0.177.4","account":{"result":account}});
        std::fs::write(&scenario, fixture.to_string()).unwrap();
        let argv = [
            evidence::schema_fake_cli().to_str().unwrap().to_owned(),
            scenario.to_str().unwrap().to_owned(),
        ];
        let route = RunRoute::new(
            Provider::Codex,
            platform::current().unwrap(),
            Permission::PromptOnly,
            Session::Ephemeral,
        );
        let (_handle, stop) = crate::system::process::stop_channel();
        let deadline = Instant::now() + Duration::from_secs(15);
        let info = evidence::TEST_RUN_ROUTES
            .scope(vec![route], async {
                provider_info(Provider::Codex, Some(&argv), false, &stop, deadline).await
            })
            .await;
        assert!(info.compatible, "{:?}", info.error.map(|f| f.message));
        assert_eq!(info.features, [evidence::OUTPUT_SCHEMA]);
    }

    #[test]
    fn a_denied_candidate_is_not_reported_as_missing() {
        let code = |denial| match without_compatible::<()>(None, denial) {
            Err(Error::Os(error)) => os_failure(&error).code,
            Err(Error::Fail(failure)) => failure.code,
            Ok(()) => "ok",
        };
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(code(Some(denied)), "permission_denied");
        assert_eq!(code(None), "cli_missing");
    }

    #[test]
    fn huge_deadlines_are_clamped() {
        let start = Instant::now();
        assert_eq!(deadline_after(f64::MAX, start), start + LONGEST_DEADLINE);
        assert_eq!(
            deadline_after(1.5, start),
            start + Duration::from_millis(1500)
        );
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;
    use crate::wire::protocol::{Inbound, ModelSelection, parse_frame, read_line};
    use std::cell::RefCell;
    use std::future::{Future, ready};
    use std::io::{self, BufReader, Read, Write};
    use tokio::sync::{Notify, mpsc, oneshot};

    const SCHEMA: &str = r#"{"type":"object","properties":{"n":{"type":"number"}},"required":["n"],"additionalProperties":false}"#;
    const PRECISE: &str = r#"{"n":0.1234567890123456789012345678901234}"#;
    const RETRIES: &str = "error_max_structured_output_retries";
    const STARTUP_REJECTION: &str =
        "Error: --json-schema is not a valid JSON Schema: synthetic diagnostic";

    struct CloseWriter(Writer);

    impl Drop for CloseWriter {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    async fn run_wire<F: Future<Output = ()>>(
        provider: Provider,
        schema: Option<&str>,
        steps: Vec<Value>,
        budget: Duration,
        control: impl FnOnce(mpsc::Sender<Inbound>, std::path::PathBuf) -> F,
    ) -> Vec<u8> {
        run_wire_with(
            provider,
            schema,
            steps,
            budget,
            |sink| sink,
            |input, root, mut output| async move {
                let bytes = tokio::task::spawn_blocking(move || {
                    let mut bytes = Vec::new();
                    output.read_to_end(&mut bytes).unwrap();
                    bytes
                });
                control(input, root).await;
                bytes.await.unwrap()
            },
        )
        .await
    }

    tokio::task_local! {
        /// The report specification a wire test sends in its run frame.
        pub(super) static WIRE_REPORTS: Box<RawValue>;
        static WIRE_NATIVE_SEARCH: ();
        static WIRE_TURN_VERSION: &'static str;
        static WIRE_TURN_VALUE: i32;
        pub(super) static WIRE_SESSION: Session<'static>;
        static WIRE_RUN_EXPECT: Value;
    }

    pub(super) async fn run_wire_with<W: Write, F: Future<Output = Vec<u8>>>(
        provider: Provider,
        schema: Option<&str>,
        steps: Vec<Value>,
        budget: Duration,
        wrap_sink: impl FnOnce(io::PipeWriter) -> W + Send + 'static,
        control: impl FnOnce(mpsc::Sender<Inbound>, std::path::PathBuf, io::PipeReader) -> F,
    ) -> Vec<u8> {
        let platform = platform::current().unwrap();
        let root = platform::TemporaryDirectory::for_test();
        let cwd = root.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        let native_store = root.path().join("native-store");
        platform::create_private_directory(&native_store).unwrap();
        let claims = root.path().join("claims");
        platform::create_private_directory(&claims).unwrap();
        let mut environment = restricted_environment();
        environment.extend(["CODEX_HOME", "CLAUDE_CONFIG_DIR"].map(|variable| {
            (variable.into(), native_store.as_os_str().to_owned())
        }));
        let scenario_path = root.path().join("scenario.json");
        let (help, account) = match provider {
            Provider::Codex => (
                concat!(
                    include_str!("../../../../../../tests/conformance/help/codex-exec.txt"),
                    "\n",
                    include_str!("../../../../../../tests/conformance/help/codex-app-server.txt"),
                ),
                json!({"account":{"type":"chatgpt","planType":"plus"},"requiresOpenaiAuth":true}),
            ),
            Provider::Claude => (
                concat!(
                    include_str!("../../../../../../tests/conformance/help/claude.txt"),
                    "\n",
                    include_str!("../../../../../../tests/conformance/help/claude-auth-status.txt"),
                ),
                json!({"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"pro"}),
            ),
        };
        let session = WIRE_SESSION.try_with(|session| *session).unwrap_or(Session::Ephemeral);
        let max_turns = WIRE_TURN_VERSION.try_with(|_| WIRE_TURN_VALUE.try_with(|value| *value).unwrap_or(1)).ok();
        let help = if provider == Provider::Codex && matches!(session, Session::Resume(_)) {
            format!("{}\n{help}", include_str!("../../../../../../tests/conformance/help/codex-exec-resume.txt"))
        } else {
            help.to_owned()
        };
        let mut scenario = json!({
            "help": {"raw": help},
            "account": {"result": account, "report_config_dir": true},
            "run": {"steps": steps},
        });
        if let Some(value) = max_turns {
            scenario["version"] = json!(WIRE_TURN_VERSION.with(|version| *version));
            scenario["run"]["expect_argv"] = json!({"options":{"--max-turns":value.to_string()}});
            scenario["observe"] = json!("observed.jsonl");
        }
        if let Ok(expect) = WIRE_RUN_EXPECT.try_with(Clone::clone) {
            scenario["run"]["expect_argv"] = expect;
            scenario["observe"] = json!("observed.jsonl");
            if provider == Provider::Codex {
                scenario["run"]["record_file_arg"] = json!("--output-schema");
            }
        }
        std::fs::write(&scenario_path, scenario.to_string()).unwrap();
        let request = RunFrame {
            compact: false,
            model_family: None,
            event_window: None,
            workspace_trusted: false,
            approval_timeout_seconds: None,
            approval_policy: None,
            policy_decision: false,
            run_id: "schema-wire".to_owned(),
            provider,
            cwd: cwd.to_str().unwrap().to_owned(),
            prompt: "Synthetic request".to_owned(),
            selection: ModelSelection {
                model: None,
                effort: None,
            },
            permissions: if max_turns.is_some() { "workspace_read" } else { "prompt_only" }.to_owned(),
            deadline_seconds: budget.as_secs_f64(),
            executable: Some(vec![
                evidence::schema_fake_cli().to_str().unwrap().to_owned(),
                scenario_path.to_str().unwrap().to_owned(),
            ]),
            persistent: session != Session::Ephemeral,
            resume_session_id: match session { Session::Resume(id) => Some(id.to_owned()), _ => None },
            auth: Default::default(),
            selector_failure: None,
            native_web_search: WIRE_NATIVE_SEARCH.try_with(|_| ()).is_ok(),
            output_schema: schema.map(|schema| RawValue::from_string(schema.to_owned()).unwrap()),
            reports: WIRE_REPORTS.try_with(Clone::clone).ok(),
            answer_deltas: false,
            run_usage: false,
            usage_guard: None,
            images: Vec::new(),
            artifact_dir: None,
            max_turns,
            inventory_events: false,
            app_tools: None,
        };
        let (output, sink) = io::pipe().unwrap();
        crate::system::process::start_test_spawner();
        let (opened, input) = oneshot::channel();
        let serve = crate::serve(|identity, sender, _, _| {
            let (writer, thread) = Writer::start_sink(identity, || wrap_sink(sink))?;
            let close = CloseWriter(writer.clone());
            sender.try_send(Inbound::Run(request)).expect("send run");
            assert!(opened.send(sender).is_ok());
            Ok((writer, move || {
                drop(close);
                thread.join().unwrap();
            }))
        });
        let routes = vec![RunRoute {
            provider,
            platform,
            permission: if max_turns.is_some() { Permission::WorkspaceRead } else { Permission::PromptOnly },
            retention: match session {
                Session::Ephemeral => Retention::Ephemeral,
                Session::Persistent => Retention::Persistent,
                Session::Resume(_) => Retention::Resume,
            },
        }];
        let control = async {
            // Hold stdin open after the controller returns so EOF cannot decide the run.
            let input = input.await.unwrap();
            let bytes = control(input.clone(), root.path().to_path_buf(), output).await;
            (input, bytes)
        };
        let serve = Box::pin(crate::system::process::CHILD_ENVIRONMENT.scope(environment,
            crate::system::claims::TEST_NAMESPACE.scope(claims,
                evidence::TEST_RUN_ROUTES.scope(routes, Box::pin(serve)))));
        let (code, (_input, bytes)) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(serve, control)
        })
        .await
        .expect("run or controller stalled");
        assert_eq!(code, 0);
        bytes
    }

    pub(super) fn terminal(wire: &[u8]) -> Value {
        let body = wire.strip_suffix(b"\n").expect("newline terminated frames");
        let mut frames = body.split(|byte| *byte == b'\n').map(|line| {
            assert!(line.len() < crate::wire::protocol::MAX_CORE_FRAME);
            serde_json::from_slice::<Value>(line).unwrap()
        });
        assert_eq!(frames.next().unwrap()["type"], "hello");
        let mut sequence = 0;
        while let Some(frame) = frames.next() {
            if frame["type"] == "finished" {
                assert!(
                    frames.next().is_none(),
                    "multiple terminal or trailing frames"
                );
                return frame["result"].clone();
            }
            sequence += 1;
            assert_eq!(frame["sequence"], sequence);
        }
        panic!("no terminal frame");
    }

    fn assert_error(result: &Value, code: &str) {
        assert_eq!(result["error"]["code"], code, "{result}");
        assert!(result["text"].is_null());
        assert!(result.get("structured_output").is_none());
    }

    pub(super) fn emit(event: Value) -> Value {
        json!({"emit": event})
    }

    pub(super) fn codex_item(id: &str, phase: Option<&str>, text: &str) -> Value {
        let mut event = json!({"type":"item.completed","item":{
            "type":"agent_message","id":id,"text":text
        }});
        if let Some(phase) = phase {
            event["item"]["phase"] = json!(phase);
        }
        event
    }

    pub(super) async fn wire(
        provider: Provider,
        schema: Option<&str>,
        steps: Vec<Value>,
    ) -> Vec<u8> {
        run_wire(provider, schema, steps, Duration::from_secs(18), |_, _| {
            ready(())
        })
        .await
    }

    #[tokio::test]
    async fn claude_max_turns_requires_a_native_cutoff_and_matching_exit() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        let init = emit(json!({"type":"system","subtype":"init","session_id":"fixture",
                              "tools":["Read"],"mcp_servers":[],"permissionMode":"dontAsk"}));
        let delta = emit(json!({"type":"stream_event","session_id":"fixture","event":{
            "type":"content_block_delta","delta":{"type":"text_delta","text":"Partial."}
        }}));
        for (subtype, session_id, turns, exit, show_text, expected) in [
            ("error_max_turns", "fixture", Some(1), 1, true, "limit_turns"),
            ("error_max_turns", "fixture", Some(1), 1, false, "limit_turns"),
            ("error_max_turns", "fixture", Some(1), 0, true, "protocol_error"),
            ("error_max_turns", "fixture", None, 1, false, "protocol_error"),
            ("error_max_turns", "fixture", Some(2), 1, false, "protocol_error"),
            ("error_max_turns", "other", Some(1), 1, false, "protocol_error"),
            ("error_during_execution", "fixture", Some(1), 1, true, "provider_error"),
            ("error_during_execution", "fixture", Some(2), 1, true, "protocol_error"),
            ("success", "fixture", Some(2), 0, true, "protocol_error"),
        ] {
            let mut steps = vec![init.clone(), json!({"hold_lock":"running"})];
            if show_text {
                steps.extend(std::iter::repeat_n(delta.clone(), 300));
            }
            let mut result = json!({"type":"result","subtype":subtype,"is_error":subtype!="success",
                                    "session_id":session_id,"result":"Synthetic."});
            if let Some(turns) = turns {
                result["num_turns"] = json!(turns);
            }
            steps.extend([emit(result), json!({"exit":exit})]);
            let bytes = WIRE_TURN_VERSION.scope("2.1.353 (Claude Code)",
                run_wire_with(Provider::Claude, None, steps, Duration::from_secs(8), |sink| sink,
                    |_, root, mut output| async move {
                        tokio::task::spawn_blocking(move || {
                            let mut bytes = Vec::new();
                            output.read_to_end(&mut bytes).unwrap();
                            std::fs::File::open(root.join("running")).unwrap().try_lock().unwrap();
                            bytes
                        }).await.unwrap()
                    },
                )
            ).await;
            let result = terminal(&bytes);
            assert_error(&result, expected);
            if expected == "limit_turns" {
                assert_eq!(result["limits_hit"], json!(["max_turns"]));
                assert_eq!(result["partial_text"], if show_text { "Partial.".repeat(300) } else { String::new() });
            } else {
                assert!(result.get("limits_hit").is_none());
                assert!(result.get("partial_text").is_none());
            }
        }
    }

    #[tokio::test]
    async fn restricted_auth_failure_remains_invalidated_after_drain_timeout() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        let init = emit(json!({"type":"system","subtype":"init","session_id":"fixture",
            "tools":["Read"],"mcp_servers":[],"permissionMode":"dontAsk"}));
        let auth_failure = emit(json!({"type":"result","subtype":"error_during_execution","is_error":true,
            "session_id":"fixture","num_turns":1,"result":"login required"}));
        for (next, code) in [
            (json!({"exit":1}), "auth_required"),
            (json!({"wait_for_file":"unreleased","timeout_ms":15000}), "timeout"),
        ] {
            let bytes = WIRE_TURN_VERSION.scope("2.1.353 (Claude Code)", run_wire(
                Provider::Claude, None, vec![init.clone(), auth_failure.clone(), next],
                Duration::from_secs(4), |_, _| ready(()),
            )).await;
            let result = terminal(&bytes);
            assert_error(&result, code);
            assert!(result.get("auth_source").is_none(), "{result}");
        }
    }

    #[tokio::test]
    async fn claude_max_turns_keeps_only_attributed_answers_before_cutoff() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        let delta = |session: &str, replay: bool, text: &str| emit(json!({
            "type":"stream_event","session_id":session,"isReplay":replay,
            "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":text}},
        }));
        let snapshot = |session: &str, replay: bool, model: &str, text: &str| emit(json!({
            "type":"assistant","session_id":session,"isReplay":replay,
            "message":{"model":model,"content":[{"type":"text","text":text},{"type":"thinking","text":"Hidden"}]},
        }));
        let init = emit(json!({"type":"system","subtype":"init","session_id":"fixture",
                              "tools":["Read"],"mcp_servers":[],"permissionMode":"dontAsk"}));
        let cutoff = emit(json!({"type":"result","subtype":"error_max_turns",
                                "is_error":true,"session_id":"fixture","num_turns":1}));
        for with_delta in [false, true] {
            let mut steps = vec![init.clone()];
            if with_delta {
                steps.push(delta("fixture", false, "Draft. "));
            }
            steps.extend([
                snapshot("fixture", false, "claude-test", "Complete"),
                snapshot("another", false, "claude-test", "Unrelated"),
                snapshot("fixture", true, "claude-test", "Replay"),
                snapshot("fixture", false, "<synthetic>", "Synthetic"),
                delta("", false, "Unattributed"),
                delta("another", false, "Unrelated"),
                delta("fixture", true, "Replay"),
            ]);
            if with_delta {
                steps.push(delta("fixture", false, " answer"));
            }
            steps.extend([
                cutoff.clone(),
                delta("fixture", false, "Late"),
                snapshot("fixture", false, "claude-test", "Late"),
                json!({"exit":1}),
            ]);
            let bytes = WIRE_TURN_VERSION.scope("2.1.353 (Claude Code)",
                run_wire(Provider::Claude, None, steps, Duration::from_secs(8), |_, _| ready(()))
            ).await;
            let result = terminal(&bytes);
            assert_error(&result, "limit_turns");
            let expected = if with_delta { "Draft. Complete answer" } else { "Complete" };
            assert_eq!(result["partial_text"], expected);
            let wire = String::from_utf8(bytes).unwrap();
            for discarded in ["Unrelated", "Unattributed", "Replay", "Late", "Hidden", "Synthetic"] {
                assert!(!wire.contains(discarded), "{wire}");
            }
        }
    }

    #[tokio::test]
    async fn claude_max_turns_reconciles_assistant_blocks_and_preserves_tool_start() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        let native = |event| emit(json!({"type":"stream_event","session_id":"fixture","event":event}));
        let assistant = |uuid, message, content| emit(json!({
            "type":"assistant","session_id":"fixture","uuid":uuid,
            "message":{"id":message,"model":"claude-test","content":content},
        }));
        for with_stream in [false, true] {
            let mut steps = vec![emit(json!({
                "type":"system","subtype":"init","session_id":"fixture",
                "tools":["Read"],"mcp_servers":[],"permissionMode":"dontAsk",
            }))];
            if with_stream {
                steps.push(native(json!({"type":"message_start","message":{"id":"msg-1"}})));
            }
            for (index, uuid, text) in [
                (0, "00000000-0000-7000-8000-000000000001", "First. "),
                (1, "00000000-0000-7000-8000-000000000002", "Second. "),
            ] {
                if with_stream {
                    steps.extend([
                        native(json!({"type":"content_block_start","index":index,
                                      "content_block":{"type":"text","text":""}})),
                        native(json!({"type":"content_block_delta","index":index,
                                      "delta":{"type":"text_delta","text":"Draft. "}})),
                        native(json!({"type":"content_block_stop","index":index})),
                    ]);
                }
                steps.push(assistant(uuid, "msg-1", json!([{"type":"text","text":text}])));
            }
            if with_stream {
                steps.push(native(json!({"type":"message_stop"})));
            }
            steps.extend([
                assistant("00000000-0000-7000-8000-000000000003", "msg-2", json!([
                    {"type":"text","text":"Reading."},{"type":"tool_use","name":"Read"},
                ])),
                emit(json!({"type":"user","session_id":"fixture",
                            "message":{"content":[{"type":"tool_result"}]}})),
                emit(json!({"type":"result","subtype":"error_max_turns","is_error":true,
                            "session_id":"fixture","num_turns":1})),
                json!({"exit":1}),
            ]);
            let bytes = WIRE_TURN_VERSION.scope("2.1.353 (Claude Code)",
                run_wire(Provider::Claude, None, steps, Duration::from_secs(8), |_, _| ready(()))
            ).await;
            let result = terminal(&bytes);
            assert_error(&result, "limit_turns");
            assert_eq!(result["partial_text"], "First. Second. Reading.");
            let wire = String::from_utf8(bytes).unwrap();
            let started = wire.find("\"activity\":\"tool_started\"").expect("tool start");
            let snapshot = wire.find("\"text\":\"First. Second. Reading.\"").expect("tool answer");
            let completed = wire.find("\"activity\":\"tool_completed\"").expect("tool completion");
            assert!(started < snapshot && snapshot < completed, "{wire}");
        }
    }

    #[tokio::test]
    async fn claude_max_turns_refuses_unqualified_versions_before_inference() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        for version in ["2.1.352 (Claude Code)", ""] {
            let bytes = WIRE_TURN_VERSION.scope(version, run_wire_with(
                Provider::Claude, None, vec![], Duration::from_secs(8), |sink| sink,
                |_, root, mut output| async move {
                    tokio::task::spawn_blocking(move || {
                        let mut bytes = Vec::new();
                        output.read_to_end(&mut bytes).unwrap();
                        let records = std::fs::read_to_string(root.join("observed.jsonl")).unwrap();
                        assert!(!records.contains("--print"), "{records}");
                        bytes
                    }).await.unwrap()
                },
            )).await;
            let result = terminal(&bytes);
            assert_error(&result, "limit_unsupported");
            assert_eq!(result["error"]["remedy"], crate::rules::turn_limit::REMEDY);
            assert!(!bytes.windows(b"\"kind\":\"started\"".len()).any(|part| part == b"\"kind\":\"started\""));
        }
    }

    #[tokio::test]
    async fn capped_claude_reconciles_late_and_repeated_singletons() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        let native = |event| emit(json!({"type":"stream_event","session_id":"fixture","event":event}));
        let singleton = |uuid, message, text| emit(json!({
            "type":"assistant","uuid":uuid,"session_id":"fixture",
            "message":{"id":message,"content":[{"type":"text","text":text}]},
        }));
        let id = "00000000-0000-7000-8000-000000000001";
        for (stream_blocks, conflict, expected) in [
            (0, None, "Complete. Complete. "),
            (1, None, "Complete. Complete. "),
            (2, None, "Draft. Draft. Complete. "),
            (0, Some(("m", "Changed")), ""),
            (0, Some(("different", "Complete. ")), ""),
        ] {
            let mut steps = vec![emit(json!({"type":"system","subtype":"init",
                "session_id":"fixture","tools":["Read"],"mcp_servers":[]}))];
            if stream_blocks > 0 {
                steps.push(native(json!({"type":"message_start","message":{"id":"m"}})));
                for index in 0..stream_blocks {
                    steps.extend([
                        native(json!({"type":"content_block_start","index":index,
                            "content_block":{"type":"text","text":"Draft. "}})),
                        native(json!({"type":"content_block_stop","index":index})),
                    ]);
                }
                steps.push(native(json!({"type":"message_stop"})));
            }
            steps.extend([
                singleton(id, "m", "Complete. "),
                singleton(id, "m", "Complete. "),
                singleton("00000000-0000-7000-8000-000000000002", "other", "Complete. "),
            ]);
            if let Some((message, text)) = conflict {
                steps.push(singleton(id, message, text));
            }
            steps.extend([
                emit(json!({"type":"result","subtype":"error_max_turns","is_error":true,
                            "session_id":"fixture","num_turns":1})),
                json!({"exit":1}),
            ]);
            let bytes = WIRE_TURN_VERSION.scope("2.1.353 (Claude Code)",
                wire(Provider::Claude, None, steps)).await;
            let result = terminal(&bytes);
            if conflict.is_some() {
                assert_error(&result, "protocol_error");
                assert!(result.get("partial_text").is_none());
            } else {
                assert_error(&result, "limit_turns");
                assert_eq!(result["partial_text"], expected);
            }
        }
    }

    #[tokio::test]
    async fn capped_claude_reconciles_a_late_singleton_without_closing_the_next_message() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        let native = |event| emit(json!({"type":"stream_event","session_id":"fixture","event":event}));
        for explicit_stop in [false, true] {
            let mut steps = vec![
                emit(json!({"type":"system","subtype":"init",
                    "session_id":"fixture","tools":["Read"],"mcp_servers":[]})),
                native(json!({"type":"message_start","message":{"id":"first"}})),
                native(json!({"type":"content_block_start","index":1,
                    "content_block":{"type":"text","text":"Draft. "}})),
                native(json!({"type":"content_block_stop","index":1})),
            ];
            if explicit_stop {
                steps.push(native(json!({"type":"message_stop"})));
            }
            steps.extend([
                native(json!({"type":"message_start","message":{"id":"second"}})),
                native(json!({"type":"content_block_start","index":0,
                    "content_block":{"type":"text","text":"Second"}})),
                emit(json!({"type":"assistant","uuid":"00000000-0000-7000-8000-000000000001",
                    "session_id":"fixture","message":{"id":"first","content":[
                        {"type":"text","text":"First. "}
                    ]}})),
                native(json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"text_delta","text":" continues."}})),
                native(json!({"type":"content_block_stop","index":0})),
                native(json!({"type":"message_stop"})),
                emit(json!({"type":"result","subtype":"error_max_turns","is_error":true,
                    "session_id":"fixture","num_turns":1})),
                json!({"exit":1}),
            ]);
            let bytes = WIRE_TURN_VERSION.scope("2.1.353 (Claude Code)",
                wire(Provider::Claude, None, steps)).await;
            let result = terminal(&bytes);
            assert_error(&result, "limit_turns");
            assert_eq!(result["partial_text"], "First. Second continues.");
        }
    }

    #[tokio::test]
    async fn claude_max_turns_allows_one_extra_turn_only_with_cutoff_reason() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        for cap in [1, 2, 3, i32::MAX] {
            for (subtype, extra, reason, expected) in [
                ("error_max_turns", 0, Some("max_turns"), "limit_turns"),
                ("error_max_turns", 1, Some("max_turns"), "limit_turns"),
                ("error_max_turns", 2, Some("max_turns"), "protocol_error"),
                ("error_max_turns", 1, None, "protocol_error"),
                ("error_max_turns", 1, Some("aborted_tools"), "protocol_error"),
                ("error_during_execution", 1, Some("max_turns"), "protocol_error"),
            ] {
                let mut result = json!({"type":"result","subtype":subtype,"is_error":true,
                    "session_id":"fixture","num_turns":i64::from(cap) + extra});
                if let Some(reason) = reason {
                    result["terminal_reason"] = json!(reason);
                }
                let steps = vec![
                    emit(json!({"type":"system","subtype":"init","session_id":"fixture","tools":["Read"],"mcp_servers":[]})),
                    emit(result),
                    json!({"exit":1}),
                ];
                let bytes = WIRE_TURN_VALUE.scope(cap, WIRE_TURN_VERSION.scope("2.1.353 (Claude Code)",
                    wire(Provider::Claude, None, steps))).await;
                let result = terminal(&bytes);
                assert_eq!(result["error"]["code"], expected, "subtype={subtype}, cap={cap}, extra={extra}, reason={reason:?}: {result}");
                assert_error(&result, expected);
            }
        }
    }

    #[test]
    fn claude_max_turns_partial_text_replaces_snapshots_even_after_queue_overflow() {
        let mut state = RunState {
            decoder: Decoder::new(Provider::Claude, Permission::WorkspaceRead),
            answer_bytes: 0,
            partial_text: Some(String::new()),
            inventory_events: false,
            writer: &Writer::new(),
            claim: None,
            chat: None,
            schema: None,
            private_file: None,
            structured_output: None,
            usage_readings: Vec::new(),
            auth_source: None,
            staging: None,
            resolved_model: None,
        };
        for _ in 0..crate::wire::protocol::WRITER_QUEUE {
            state.publish(Some((EventKind::AnswerDelta, "x".to_owned())), true).unwrap();
        }
        for (kind, text) in [
            (EventKind::AnswerSnapshot, "Discard"),
            (EventKind::AnswerDelta, " this"),
            (EventKind::AnswerSnapshot, "Keep"),
            (EventKind::AnswerDelta, " this"),
        ] {
            state.publish(Some((kind, text.to_owned())), true).unwrap();
        }
        assert_eq!(state.partial_text.as_deref(), Some("Keep this"));
    }

    #[tokio::test]
    async fn codex_schema_selects_one_completed_authority() {
        let comment = codex_item("comment", Some("commentary"), PRECISE);
        let partial = codex_item("partial", Some("partial_answer"), PRECISE);
        let final_answer = codex_item("final", Some("final_answer"), PRECISE);
        let first = codex_item("first", None, PRECISE);
        let other = codex_item("other", None, r#"{"n":4}"#);
        let cases = [
            (
                "phased",
                vec![comment.clone(), partial.clone(), final_answer.clone()],
                true,
            ),
            (
                "phased replay",
                vec![final_answer.clone(), final_answer.clone()],
                true,
            ),
            ("commentary only", vec![comment.clone()], false),
            (
                "commentary then invalid final",
                vec![
                    comment.clone(),
                    codex_item("final", Some("final_answer"), "invalid"),
                ],
                false,
            ),
            ("partial then unphased", vec![partial, first.clone()], false),
            ("no assistant", vec![], false),
            ("one unphased", vec![first.clone()], true),
            ("unphased replay", vec![first.clone(), first.clone()], true),
            ("two unphased", vec![first.clone(), other.clone()], false),
            (
                "two phased finals",
                vec![
                    final_answer,
                    codex_item("other", Some("final_answer"), PRECISE),
                ],
                false,
            ),
        ];
        let turn = json!({"type":"turn.completed","thread_id":"thread","turn_id":"turn"});
        for (case, items, good) in cases {
            let mut steps = vec![emit(
                json!({"type":"turn.started","thread_id":"thread","turn_id":"turn"}),
            )];
            steps.extend(items.into_iter().map(emit));
            steps.push(emit(turn.clone()));
            let wire = wire(Provider::Codex, Some(SCHEMA), steps).await;
            let result = terminal(&wire);
            if good {
                assert_eq!(result["text"], PRECISE, "{case}");
                assert!(
                    String::from_utf8_lossy(&wire)
                        .contains(&format!(r#""structured_output":{PRECISE}"#)),
                    "{case}"
                );
            } else {
                assert_eq!(
                    result["error"]["code"], "output_invalid",
                    "{case}: {result}"
                );
                assert!(result.get("structured_output").is_none());
            }
        }
        let baseline = wire(
            Provider::Codex,
            None,
            vec![emit(first), emit(other), emit(turn)],
        )
        .await;
        let result = terminal(&baseline);
        assert_eq!(result["text"], r#"{"n":4}"#);
        assert!(result.get("structured_output").is_none());
    }

    #[tokio::test]
    async fn codex_schema_remembers_phase_before_item_completion() {
        for (stage, id) in [("item.started", "unfinished"), ("item.updated", "answer")] {
            let mut commentary = codex_item(id, Some("commentary"), PRECISE);
            commentary["type"] = json!(stage);
            let steps = vec![
                emit(commentary),
                emit(codex_item("answer", None, PRECISE)),
                emit(json!({"type":"turn.completed"})),
            ];
            assert_error(
                &terminal(&wire(Provider::Codex, Some(SCHEMA), steps).await),
                "output_invalid",
            );
        }
    }

    #[tokio::test]
    async fn codex_schema_replay_preserves_reported_phase_presence() {
        let final_phase = Some("final_answer");
        for (phase, replay_phase) in [
            (final_phase, final_phase),
            (None, None),
            (final_phase, None),
            (None, final_phase),
        ] {
            let mut start = codex_item("answer", final_phase, PRECISE);
            start["type"] = json!("item.started");
            let steps = vec![
                emit(start),
                emit(codex_item("answer", phase, PRECISE)),
                emit(codex_item("answer", replay_phase, PRECISE)),
                emit(json!({"type":"turn.completed"})),
            ];
            let bytes = wire(Provider::Codex, Some(SCHEMA), steps).await;
            let result = terminal(&bytes);
            if phase == replay_phase {
                assert_eq!(result["text"], PRECISE);
                assert_eq!(
                    String::from_utf8_lossy(&bytes)
                        .matches(r#""kind":"answer_snapshot""#)
                        .count(),
                    1
                );
            } else {
                assert_error(&result, "protocol_error");
            }
        }
    }

    #[tokio::test]
    async fn codex_schema_stops_a_forbidden_tool_with_a_conflicting_id() {
        let steps = vec![
            emit(codex_item("reused", None, PRECISE)),
            emit(json!({"type":"item.started","item":{"type":"command_execution","id":"reused"}})),
            json!({"wait_for_file":"never-released","timeout_ms":19000}),
        ];
        let bytes = run_wire(
            Provider::Codex,
            Some(SCHEMA),
            steps,
            Duration::from_secs(6),
            |_, _| ready(()),
        )
        .await;
        assert_error(&terminal(&bytes), "permission_denied");
    }

    #[tokio::test]
    async fn codex_schema_requires_a_native_failure_message() {
        for (error, code) in [
            (None, "protocol_error"),
            (Some(Value::Null), "protocol_error"),
            (Some(json!({"message":null})), "protocol_error"),
            (Some(json!({"message":9})), "protocol_error"),
            (
                Some(json!({"message":"Synthetic failure"})),
                "provider_error",
            ),
            (Some(json!({"message":"please log in"})), "auth_required"),
        ] {
            let mut event = json!({"type":"turn.failed"});
            if let Some(error) = error {
                event["error"] = error;
            }
            let steps = vec![emit(event), json!({"exit":1})];
            assert_error(
                &terminal(&wire(Provider::Codex, Some(SCHEMA), steps).await),
                code,
            );
        }
        let steps = vec![emit(json!({"type":"turn.failed"})), json!({"exit":1})];
        assert_error(
            &terminal(&wire(Provider::Codex, None, steps).await),
            "provider_error",
        );
    }

    #[tokio::test]
    async fn plain_and_schema_settlement_prefer_specific_diagnostics() {
        let steps = vec![
            emit(json!({"type":"turn.failed","error":{"message":"Synthetic failure"}})),
            json!({"stderr":"Please log in"}),
            json!({"exit":1}),
        ];
        for schema in [None, Some(SCHEMA)] {
            assert_error(
                &terminal(&wire(Provider::Codex, schema, steps.clone()).await),
                "auth_required",
            );
        }
    }

    #[tokio::test]
    async fn codex_schema_rejects_conflicting_identity_and_terminals() {
        let item = codex_item("a", Some("final_answer"), PRECISE);
        let done = json!({"type":"turn.completed","thread_id":"thread","turn_id":"turn"});
        let events = [
            vec![codex_item("", None, PRECISE), done.clone()],
            vec![
                item.clone(),
                codex_item("a", Some("commentary"), PRECISE),
                done.clone(),
            ],
            vec![
                item.clone(),
                codex_item("a", Some("final_answer"), r#"{"n":2}"#),
                done.clone(),
            ],
            vec![
                item.clone(),
                json!({"type":"item.updated","item":{"id":"a","type":"agent_message","text":"late"}}),
                done.clone(),
            ],
            vec![
                item.clone(),
                json!({"type":"thread.started","thread_id":"foreign"}),
                done.clone(),
            ],
            vec![
                json!({"type":"item.completed","item":{"id":"a","type":"agent_message","text":PRECISE,"turn_id":"foreign"}}),
                done.clone(),
            ],
            vec![
                item.clone(),
                done.clone(),
                json!({"type":"turn.failed","error":{"message":"failed"}}),
            ],
            vec![json!({"type":"turn.failed","error":false})],
            vec![item.clone(), done.clone(), codex_item("b", None, PRECISE)],
            vec![item, json!({"type":"turn.completed","turn_id":"foreign"})],
        ];
        for events in events {
            let mut steps = vec![emit(
                json!({"type":"turn.started","thread_id":"thread","turn_id":"turn"}),
            )];
            steps.extend(events.into_iter().map(emit));
            assert_error(
                &terminal(&wire(Provider::Codex, Some(SCHEMA), steps).await),
                "protocol_error",
            );
        }
    }

    const SCHEMA_SESSION: &str = "01234567-89ab-cdef-0123-456789abcdef";

    fn claude_init() -> Value {
        emit(
            json!({"type":"system","subtype":"init","session_id":SCHEMA_SESSION,"tools":["StructuredOutput"],"mcp_servers":[]}),
        )
    }

    fn claude_output(text: &str, raw: &str) -> Value {
        let text = json!(text);
        json!({"stdout": format!(
            "{{\"type\":\"result\",\"subtype\":\"success\",\"session_id\":\"{SCHEMA_SESSION}\",\"is_error\":false,\"result\":{text}{raw}}}\n"
        )})
    }

    #[tokio::test]
    async fn claude_schema_filters_unattributed_records_after_tool_checks() {
        for (key, value) in [
            ("isReplay", json!(true)),
            ("agent_id", json!("nested")),
            ("session_id", json!("different")),
        ] {
            let mut stale = json!({"type":"result","subtype":"success","session_id":SCHEMA_SESSION,
                "is_error":false,"result":"Stale","structured_output":{"n":1}});
            stale[key] = value.clone();
            let mut tool = json!({"type":"assistant","session_id":SCHEMA_SESSION,"message":{"content":[
                {"type":"tool_use","name":"Bash"}
            ]}});
            tool[key] = value;
            for forbidden in [false, true] {
                let mut steps = vec![claude_init(), emit(stale.clone())];
                if forbidden {
                    steps.push(emit(tool.clone()));
                }
                steps.push(claude_output("Current", r#","structured_output":{"n":2}"#));
                let bytes = WIRE_SESSION.scope(Session::Resume(SCHEMA_SESSION),
                    wire(Provider::Claude, Some(SCHEMA), steps)).await;
                let result = terminal(&bytes);
                assert!(!String::from_utf8_lossy(&bytes).contains("Stale"));
                if forbidden {
                    assert_error(&result, "permission_denied");
                } else {
                    assert_eq!(result["structured_output"], json!({"n":2}), "{result}");
                    assert_eq!(result["native_session_id"], SCHEMA_SESSION);
                }
            }
        }
    }

    #[tokio::test]
    async fn claude_persistent_schema_is_supplied_again_on_resume() {
        const NEXT_SCHEMA: &str =
            r#"{"type":"object","properties":{"stage":{"type":"string"}},"required":["stage"],"additionalProperties":false}"#;
        for (session, schema, output) in [
            (Session::Persistent, SCHEMA, json!({"n":1})),
            (Session::Resume(SCHEMA_SESSION), NEXT_SCHEMA, json!({"stage":"reviewed"})),
        ] {
            let mut options = json!({"--json-schema":schema, "--system-prompt-snapshot":"off"});
            if matches!(session, Session::Resume(_)) {
                options["--resume"] = json!(SCHEMA_SESSION);
            }
            let steps = vec![claude_init(), claude_output("Current", &format!(",\"structured_output\":{output}"))];
            let bytes = WIRE_SESSION.scope(session, WIRE_RUN_EXPECT.scope(
                json!({"options":options,"absent":["--no-session-persistence"]}),
                wire(Provider::Claude, Some(schema), steps),
            )).await;
            let result = terminal(&bytes);
            assert_eq!(result["structured_output"], output, "{result}");
            assert_eq!(result["native_session_id"], SCHEMA_SESSION);
        }
    }

    #[tokio::test]
    async fn claude_schema_preserves_exact_missing_session_before_init() {
        for (id, initialized, code) in [
            (SCHEMA_SESSION, false, "session_not_found"),
            ("11234567-89ab-cdef-0123-456789abcdef", false, "provider_error"),
            (SCHEMA_SESSION, true, "provider_error"),
        ] {
            for stderr in [false, true] {
                let mut steps = vec![];
                if initialized {
                    steps.push(claude_init());
                }
                let diagnostic = format!("No conversation found with session ID: {id}");
                steps.push(if stderr {
                    json!({"stderr":diagnostic})
                } else {
                    emit(json!({"type":"result","subtype":"error_during_execution","is_error":true,
                        "session_id":SCHEMA_SESSION,"errors":[diagnostic]}))
                });
                steps.push(json!({"exit":1}));
                let bytes = WIRE_SESSION.scope(Session::Resume(SCHEMA_SESSION),
                    wire(Provider::Claude, Some(SCHEMA), steps)).await;
                let expected = if stderr && code == "provider_error" { "protocol_error" } else { code };
                assert_error(&terminal(&bytes), expected);
            }
        }
    }

    #[tokio::test]
    async fn codex_persistent_schema_uses_ordered_exec_without_item_turn_ids() {
        for (session, schema, value) in [
            (Session::Persistent, SCHEMA, json!(2)),
            (Session::Resume(SCHEMA_SESSION),
                r#"{"type":"object","properties":{"n":{"type":"string"}},"required":["n"],"additionalProperties":false}"#,
                json!("new")),
        ] {
            for case in ["ordered", "scoped start", "old before turn", "wrong thread", "second turn",
                "missing thread", "invalid object", "root turn ID", "item turn ID", "terminal turn ID"] {
                let mut item = codex_item("same-id", Some("final_answer"),
                    &json!({"n":if case == "invalid object" { json!(false) } else { value.clone() }}).to_string());
                if matches!(case, "scoped start" | "root turn ID") {
                    item["turn_id"] = json!("item-turn");
                }
                if case == "item turn ID" {
                    item["item"]["turn_id"] = json!("item-turn");
                }
                let completed = emit(item);
                let mut steps = vec![];
                if case != "missing thread" {
                    steps.push(emit(json!({"type":"thread.started","thread_id":
                        if case == "wrong thread" && matches!(session, Session::Resume(_)) {
                            "another"
                        } else { SCHEMA_SESSION }})));
                }
                if case == "old before turn" {
                    steps.push(completed.clone());
                }
                steps.push(emit(if case == "scoped start" {
                    json!({"type":"turn.started","turn_id":"item-turn"})
                } else {
                    json!({"type":"turn.started"})
                }));
                if case == "second turn" {
                    steps.push(emit(json!({"type":"turn.started"})));
                }
                let mut done = json!({"type":"turn.completed"});
                if case == "terminal turn ID" {
                    done["turn_id"] = json!("item-turn");
                }
                steps.extend([completed.clone(), completed, emit(done)]);
                let suffix = if matches!(session, Session::Resume(_)) {
                    json!(["resume", SCHEMA_SESSION, "-"])
                } else {
                    json!(["-"])
                };
                let bytes = WIRE_SESSION.scope(session, WIRE_RUN_EXPECT.scope(
                    json!({"contains":["--output-schema","--sandbox","read-only"],
                           "absent":["--ephemeral"],"suffix":suffix}),
                    run_wire_with(Provider::Codex, Some(schema), steps, Duration::from_secs(8), |sink| sink,
                        |_, root, mut output| async move {
                            tokio::task::spawn_blocking(move || {
                                let mut bytes = Vec::new();
                                output.read_to_end(&mut bytes).unwrap();
                                let records = std::fs::read_to_string(root.join("observed.jsonl")).unwrap();
                                let file = records.lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
                                    .find_map(|frame| frame.get("file_arg").cloned())
                                    .unwrap_or_else(|| panic!("missing schema operand: {}", terminal(&bytes)));
                                assert_eq!(serde_json::from_str::<Value>(file["content"].as_str().unwrap()).unwrap(),
                                    serde_json::from_str::<Value>(schema).unwrap());
                                assert!(!Path::new(file["path"].as_str().unwrap()).exists());
                                bytes
                            }).await.unwrap()
                        },
                    ),
                )).await;
                let result = terminal(&bytes);
                match case {
                    "ordered" | "scoped start" => assert_eq!(result["structured_output"], json!({"n":value}), "{result}"),
                    "wrong thread" if session == Session::Persistent =>
                        assert_eq!(result["structured_output"], json!({"n":value}), "{result}"),
                    "invalid object" => assert_error(&result, "output_invalid"),
                    _ => assert_error(&result, "protocol_error"),
                }
            }
        }
    }

    #[tokio::test]
    async fn persistent_schema_requires_a_resumable_canonical_uuid() {
        for id in ["synthetic-session", &SCHEMA_SESSION.to_ascii_uppercase()] {
            let claude = vec![
                emit(json!({"type":"system","subtype":"init","session_id":id,
                    "tools":["StructuredOutput"],"mcp_servers":[]})),
                emit(json!({"type":"result","subtype":"success","session_id":id,
                    "is_error":false,"result":"Done","structured_output":{"n":1}})),
            ];
            let codex = vec![
                emit(json!({"type":"thread.started","thread_id":id})),
                emit(json!({"type":"turn.started"})),
                emit(codex_item("answer", Some("final_answer"), r#"{"n":1}"#)),
                emit(json!({"type":"turn.completed"})),
            ];
            for (provider, steps) in [(Provider::Claude, claude), (Provider::Codex, codex)] {
                let bytes = WIRE_SESSION.scope(Session::Persistent, wire(provider, Some(SCHEMA), steps)).await;
                let result = terminal(&bytes);
                assert_error(&result, "protocol_error");
                assert!(result["native_session_id"].is_null(), "{result}");
            }
        }
    }

    #[tokio::test]
    async fn claude_schema_requires_terminal_object_after_tool_retry() {
        let tool = |id: &str, n: Value, failed: bool| {
            [
                emit(json!({"type":"assistant","session_id":SCHEMA_SESSION,"message":{"content":[{
                    "type":"tool_use","id":id,"name":"StructuredOutput","input":{"n":n}
                }]}})),
                emit(json!({"type":"user","session_id":SCHEMA_SESSION,"message":{"content":[{
                    "type":"tool_result","tool_use_id":id,"is_error":failed,"content":"synthetic tool response"
                }]}})),
            ]
        };
        let mut steps = vec![claude_init()];
        steps.extend(tool("first", json!("wrong"), true));
        steps.extend(tool("retry", json!(5), false));
        steps.push(claude_output(
            "",
            &format!(r#","structured_output":{PRECISE}"#),
        ));
        let bytes = wire(Provider::Claude, Some(SCHEMA), steps).await;
        assert_eq!(terminal(&bytes)["text"], "");
        assert_eq!(
            String::from_utf8_lossy(&bytes)
                .matches(r#""activity":"tool_completed""#)
                .count(),
            2
        );
        assert!(
            String::from_utf8_lossy(&bytes).contains(&format!(r#""structured_output":{PRECISE}"#))
        );

        for (raw, code) in [
            ("", "output_invalid"),
            (r#","structured_output":null"#, "output_invalid"),
            (r#","structured_output":{"n":"wrong"}"#, "output_invalid"),
            (
                r#","structured_output":{"n":1,"\u006e":2}"#,
                "output_invalid",
            ),
            (r#","structured_output":{"n":1e309}"#, "output_invalid"),
            (
                r#","structured_output":{"n":1},"structured_\u006futput":{"n":2}"#,
                "protocol_error",
            ),
        ] {
            let mut steps = vec![claude_init()];
            steps.extend(tool("intermediate", json!(5), false));
            steps.push(claude_output("ordinary text", raw));
            assert_error(
                &terminal(&wire(Provider::Claude, Some(SCHEMA), steps).await),
                code,
            );
        }
    }

    #[tokio::test]
    async fn claude_schema_preserves_terminal_only_api_failures() {
        for (status, code) in [
            (401, "auth_required"),
            (429, "quota_exceeded"),
            (502, "provider_error"),
        ] {
            let steps = vec![emit(json!({
                "type":"result","subtype":"success","is_error":true,
                "api_error_status":status,"result":"Synthetic upstream failure","structured_output":{"n":5}
            }))];
            let bytes = wire(Provider::Claude, Some(SCHEMA), steps).await;
            assert_error(&terminal(&bytes), code);
            assert!(!String::from_utf8_lossy(&bytes).contains("Synthetic upstream failure"));
        }
    }

    #[tokio::test]
    async fn claude_schema_distinguishes_retry_errors_from_validator_text() {
        let diagnostic = "synthetic validator diagnostic: invalid value for property status 429";
        for (subtype, errors, code) in [
            (RETRIES, None, "protocol_error"),
            (RETRIES, Some(Value::Null), "protocol_error"),
            (RETRIES, Some(json!(["message", 1])), "protocol_error"),
            (RETRIES, Some(json!([diagnostic])), "output_invalid"),
            (
                RETRIES,
                Some(json!([diagnostic, "API Error: 401 unauthorized"])),
                "auth_required",
            ),
            (
                RETRIES,
                Some(json!([diagnostic, "status 429"])),
                "quota_exceeded",
            ),
            (
                "error_max_structured_output_retry",
                Some(json!(["synthetic failure"])),
                "provider_error",
            ),
        ] {
            let mut event = json!({"type":"result","subtype":subtype,"is_error":true});
            if let Some(errors) = errors {
                event["errors"] = errors;
            }
            let mut steps = vec![emit(event)];
            if code == "output_invalid" {
                steps.push(json!({"stderr":diagnostic}));
            }
            steps.push(json!({"exit":1}));
            let bytes = wire(Provider::Claude, Some(SCHEMA), steps).await;
            assert_error(&terminal(&bytes), code);
            let wire = String::from_utf8_lossy(&bytes);
            assert!(!wire.contains(diagnostic));
            assert!(!wire.contains("API Error: 401 unauthorized"));
        }
    }

    #[tokio::test]
    async fn claude_schema_non_retry_result_uses_narrow_diagnostics() {
        let diagnostic = "synthetic validator diagnostic: invalid value";
        for (field, value) in [
            ("result", json!(diagnostic)),
            ("errors", json!([diagnostic])),
        ] {
            let mut event =
                json!({"type":"result","subtype":"error_during_execution","is_error":true});
            event[field] = value;
            for (schema, code) in [
                (Some(SCHEMA), "provider_error"),
                (None, "unsupported_setting"),
            ] {
                let bytes = wire(
                    Provider::Claude,
                    schema,
                    vec![emit(event.clone()), json!({"exit":1})],
                )
                .await;
                assert_error(&terminal(&bytes), code);
                assert!(!String::from_utf8_lossy(&bytes).contains(diagnostic));
            }
        }
    }

    #[tokio::test]
    async fn claude_schema_malformed_retry_uses_narrow_stderr_diagnostics() {
        let diagnostic = "synthetic validator diagnostic: invalid value";
        let steps = vec![
            emit(json!({"type":"result","subtype":RETRIES,"is_error":true,"errors":null})),
            json!({"stderr":diagnostic}),
            json!({"exit":1}),
        ];
        for (schema, code) in [
            (Some(SCHEMA), "protocol_error"),
            (None, "unsupported_setting"),
        ] {
            let bytes = wire(Provider::Claude, schema, steps.clone()).await;
            assert_error(&terminal(&bytes), code);
            assert!(!String::from_utf8_lossy(&bytes).contains(diagnostic));
        }
    }

    #[tokio::test]
    async fn schema_failure_precedence_uses_only_native_diagnostics() {
        let retry = || {
            emit(
                json!({"type":"result","subtype":RETRIES,"is_error":true,"errors":["synthetic validation failure"]}),
            )
        };
        let invalid = || claude_output("prose", r#","structured_output":{"n":false}"#);
        let malformed = || emit(json!({"type":"result","subtype":RETRIES,"is_error":false}));
        let startup = || json!({"stderr": STARTUP_REJECTION});
        for (steps, code) in [
            (vec![retry(), json!({"exit":1})], "output_invalid"),
            (
                vec![
                    retry(),
                    json!({"stderr":"Please log in"}),
                    json!({"exit":1}),
                ],
                "auth_required",
            ),
            (
                vec![
                    emit(
                        json!({"type":"result","subtype":RETRIES,"is_error":true,"errors":["status 429"]}),
                    ),
                    json!({"exit":1}),
                ],
                "quota_exceeded",
            ),
            (
                vec![claude_init(), invalid(), json!({"exit":7})],
                "provider_error",
            ),
            (
                vec![claude_init(), invalid(), json!({"stderr":"quota exceeded"})],
                "quota_exceeded",
            ),
            (
                vec![
                    claude_init(),
                    invalid(),
                    emit(
                        json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}),
                    ),
                ],
                "permission_denied",
            ),
            (vec![malformed(), json!({"exit":1})], "protocol_error"),
            (
                vec![
                    malformed(),
                    json!({"stderr":"Please log in"}),
                    json!({"exit":1}),
                ],
                "auth_required",
            ),
            (vec![startup(), json!({"exit":1})], "unsupported_setting"),
            (vec![startup(), json!({"exit":2})], "protocol_error"),
            (
                vec![claude_init(), startup(), json!({"exit":1})],
                "protocol_error",
            ),
            (
                vec![claude_init(), claude_output(STARTUP_REJECTION, "")],
                "output_invalid",
            ),
        ] {
            let bytes = wire(Provider::Claude, Some(SCHEMA), steps).await;
            assert_error(&terminal(&bytes), code);
            assert!(
                !String::from_utf8_lossy(&bytes)
                    .lines()
                    .last()
                    .unwrap()
                    .contains("synthetic diagnostic")
            );
        }
        let plain = wire(Provider::Claude, None, vec![retry(), json!({"exit":1})]).await;
        assert_error(&terminal(&plain), "provider_error");
    }

    #[tokio::test]
    async fn schema_precedence_survives_delayed_preflight_reads() {
        assert_delayed_preflight_reads().await;
    }

    #[tokio::test]
    async fn schema_precedence_survives_pending_iocp_completions() {
        crate::system::process::TEST_COMPLETION_READ
            .scope((), assert_delayed_preflight_reads())
            .await;
    }

    async fn assert_delayed_preflight_reads() {
        // Hold the first read until exit, then delay beyond both cleanup grace
        // windows. Buffered preflight output must still reach the decoder.
        let mut results = Vec::new();
        for label in ["help", "account"] {
            let bytes = crate::system::process::TEST_DELAYED_READ_LABEL
                .scope(
                    label,
                    crate::system::process::TEST_FIRST_READ_DELAY.scope(
                        RefCell::new(Some(Duration::from_millis(750))),
                        wire(
                            Provider::Claude,
                            Some(SCHEMA),
                            vec![
                                emit(json!({"type":"result","subtype":RETRIES,"is_error":false})),
                                json!({"exit":1}),
                            ],
                        ),
                    ),
                )
                .await;
            results.push(terminal(&bytes));
        }
        assert_eq!(
            results
                .iter()
                .map(|result| result["error"]["code"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["protocol_error", "protocol_error"],
            "help and account readers: {results:?}",
        );
    }

    fn valid_claude() -> Vec<Value> {
        vec![
            claude_init(),
            claude_output("", &format!(r#","structured_output":{PRECISE}"#)),
        ]
    }

    struct ValidationGate {
        hook: RefCell<Option<ValidationHook>>,
        entered: oneshot::Receiver<(Stop, Instant)>,
        release: std::sync::mpsc::Sender<()>,
    }

    fn validation_gate() -> ValidationGate {
        let (entered, observed) = oneshot::channel();
        let (release, hold) = std::sync::mpsc::channel();
        let hook: ValidationHook = Box::new(move |stop, deadline| {
            assert!(entered.send((stop.clone(), deadline)).is_ok());
            // A regression that blocks stdin on this runtime must fail
            // the test instead of holding the runtime indefinitely.
            hold.recv_timeout(Duration::from_secs(8))
                .expect("validation barrier");
        });
        ValidationGate {
            hook: RefCell::new(Some(hook)),
            entered: observed,
            release,
        }
    }

    #[tokio::test]
    async fn cancel_crosses_stdin_pipe_while_terminal_validation_is_held() {
        let ValidationGate {
            hook,
            entered,
            release,
        } = validation_gate();
        let bytes = BEFORE_OUTPUT_VALIDATION
            .scope(
                hook,
                run_wire(
                    Provider::Claude,
                    Some(SCHEMA),
                    valid_claude(),
                    Duration::from_secs(18),
                    |sender, _| async move {
                        let (stop, _) = entered.await.unwrap();
                        let (pipe, mut sdk) = io::pipe().unwrap();
                        let reader = tokio::task::spawn_blocking(move || {
                            let line = read_line(&mut BufReader::new(pipe)).unwrap().unwrap();
                            sender.blocking_send(parse_frame(&line, false)).unwrap();
                        });
                        sdk.write_all(b"{\"type\":\"cancel\"}\n").unwrap();
                        reader.await.unwrap();
                        stop.wait().await;
                        assert_eq!(stop.reason(), Some(StopReason::Cancel));
                        release.send(()).unwrap();
                    },
                ),
            )
            .await;
        assert_error(&terminal(&bytes), "cancelled");
    }

    #[tokio::test]
    async fn paired_exit_and_validation_must_finish_before_deadline() {
        let budget = Duration::from_secs(18);
        let late = |deadline| async move {
            tokio::time::pause();
            tokio::time::advance(deadline - Instant::now() + Duration::from_millis(1)).await;
        };
        let ValidationGate {
            hook,
            entered,
            release,
        } = validation_gate();
        let observed_exit = Arc::new(Notify::new());
        let bytes = OBSERVE_SCHEMA_EXIT
            .scope(
                Arc::clone(&observed_exit),
                BEFORE_OUTPUT_VALIDATION.scope(
                    hook,
                    run_wire(
                        Provider::Claude,
                        Some(SCHEMA),
                        valid_claude(),
                        budget,
                        |_, _| async {
                            let (_, deadline) = entered.await.unwrap();
                            // This signal follows a successfully observed CLI exit.
                            observed_exit.notified().await;
                            late(deadline).await;
                            release.send(()).unwrap();
                        },
                    ),
                ),
            )
            .await;
        assert_error(&terminal(&bytes), "timeout");
        tokio::time::resume();

        let observed = Arc::new(ValidationObservation::default());
        let (entered, deadline) = oneshot::channel();
        let hook: ValidationHook = Box::new(move |_, deadline| entered.send(deadline).unwrap());
        let mut steps = valid_claude();
        steps.push(json!({"wait_for_file":"never-released","timeout_ms":19000}));
        let bytes = OBSERVE_VALIDATION
            .scope(
                Arc::clone(&observed),
                BEFORE_OUTPUT_VALIDATION.scope(
                    RefCell::new(Some(hook)),
                    run_wire(
                        Provider::Claude,
                        Some(SCHEMA),
                        steps,
                        budget,
                        |_, _| async {
                            let deadline = deadline.await.unwrap();
                            observed.finished.notified().await;
                            late(deadline).await;
                            tokio::time::resume();
                        },
                    ),
                ),
            )
            .await;
        assert_error(&terminal(&bytes), "timeout");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn timely_validation_survives_late_provider_drain_once() {
        let Some(gate) = crate::base::hooks::exit_gate_directory("run") else {
            // The debug hook reads the environment. Isolate it from other tests.
            let gate = platform::TemporaryDirectory::for_test();
            crate::child_test::run_in_child(
                "run::operation::schema_tests::timely_validation_survives_late_provider_drain_once",
                &[(
                    crate::base::hooks::EXIT_GATE,
                    format!("run:{}", gate.path().display()).as_ref(),
                )],
            );
            return;
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let observed = Arc::new(ValidationObservation::default());
                let (entered, deadline) = oneshot::channel();
                let hook: ValidationHook =
                    Box::new(move |_, deadline| entered.send(deadline).unwrap());
                let mut steps = valid_claude();
                // The descendant holds stdout open after the main fake exits.
                steps.insert(0, json!({"spawn":{"steps":[{"sleep_ms":15000}]}}));
                steps.push(json!({"wait_for_file":"allow-exit","timeout_ms":15000}));
                let bytes = OBSERVE_VALIDATION
                    .scope(
                        Arc::clone(&observed),
                        BEFORE_OUTPUT_VALIDATION.scope(
                            RefCell::new(Some(hook)),
                            run_wire(
                                Provider::Claude,
                                Some(SCHEMA),
                                steps,
                                Duration::from_secs(5),
                                |_, fixture| async {
                                    let deadline = deadline.await.unwrap().into_std();
                                    observed.finished.notified().await;
                                    tokio::task::spawn_blocking(move || {
                                        std::fs::write(fixture.join("allow-exit"), b"").unwrap();
                                        let marker = gate.join("exited");
                                        while !marker.exists()
                                            && std::time::Instant::now() < deadline
                                        {
                                            std::thread::sleep(Duration::from_millis(5));
                                        }
                                        let exited_before_deadline =
                                            marker.exists() && std::time::Instant::now() < deadline;
                                        std::thread::sleep(
                                            (deadline + Duration::from_millis(20))
                                                .saturating_duration_since(
                                                    std::time::Instant::now(),
                                                ),
                                        );
                                        std::fs::write(gate.join("resume"), b"").unwrap();
                                        assert!(
                                            exited_before_deadline,
                                            "provider exit was not observed within budget"
                                        );
                                    })
                                    .await
                                    .unwrap();
                                },
                            ),
                        ),
                    )
                    .await;
                assert_eq!(terminal(&bytes)["status"], "succeeded");
                assert_eq!(observed.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
                assert!(
                    observed
                        .drain_cut_off
                        .load(std::sync::atomic::Ordering::Relaxed)
                );
            });
    }

    #[cfg(debug_assertions)]
    #[test]
    fn native_tools_reject_a_trailing_record_held_across_drain_cutoff() {
        assert_run_rejects_incomplete_drain(
            "run::operation::schema_tests::native_tools_reject_a_trailing_record_held_across_drain_cutoff",
            false,
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn claude_max_turns_rejects_incomplete_drain_after_matching_exit() {
        if platform::current() != Some(Platform::Darwin) {
            return;
        }
        assert_run_rejects_incomplete_drain(
            "run::operation::schema_tests::claude_max_turns_rejects_incomplete_drain_after_matching_exit",
            true,
        );
    }

    #[cfg(debug_assertions)]
    fn assert_run_rejects_incomplete_drain(test: &str, capped: bool) {
        let Some(gate) = crate::base::hooks::exit_gate_directory("run") else {
            let gate = platform::TemporaryDirectory::for_test();
            crate::child_test::run_in_child(
                test,
                &[(
                    crate::base::hooks::EXIT_GATE,
                    format!("run:{}", gate.path().display()).as_ref(),
                )],
            );
            return;
        };
        use std::io::BufRead;
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let budget = Duration::from_secs(3);
            let tool = if capped { "Read" } else { "WebSearch" };
            let mut steps = vec![
                emit(json!({"type":"system","subtype":"init","session_id":"fixture","tools":[tool],"mcp_servers":[],"permissionMode":"dontAsk"})),
            ];
            let exit = if capped {
                let answer = json!({"type":"assistant","session_id":"fixture",
                    "message":{"id":"answer","content":[{"type":"text","text":"Ready."}]}});
                let cutoff = json!({"type":"result","subtype":"error_max_turns","is_error":true,
                                    "session_id":"fixture","num_turns":1});
                // Buffer the cutoff with the answer that tells the controller
                // it can release the CLI to exit.
                steps.push(json!({"stdout":format!("{answer}\n{cutoff}\n")}));
                1
            } else {
                steps.push(emit(json!({"type":"result","subtype":"success","is_error":false,"result":"Ready."})));
                0
            };
            steps.extend([
                json!({"wait_for_file":"allow-exit","timeout_ms":4000}),
                json!({"spawn":{"steps":[
                    {"stdout":r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash""#},
                    {"touch":"partial-written"},
                    {"wait_for_file":"release-tail","timeout_ms":8000},
                    {"stdout":"}]}}\n"}
                ]}}),
                json!({"wait_for_file":"partial-written","timeout_ms":4000}),
                json!({"exit":exit}),
            ]);
            let run = run_wire_with(
                Provider::Claude, None, steps, budget, |sink| sink,
                |_, fixture, output| async move {
                    tokio::task::spawn_blocking(move || {
                        let mut reader = std::io::BufReader::new(output);
                        let mut bytes = Vec::new();
                        loop {
                            let mut line = Vec::new();
                            assert!(reader.read_until(b'\n', &mut line).unwrap() > 0);
                            let frame: Value = serde_json::from_slice(&line).unwrap();
                            bytes.extend(line);
                            assert_ne!(frame["type"], "finished");
                            if frame["kind"] == "answer_snapshot" { break; }
                        }
                        std::fs::write(fixture.join("allow-exit"), b"").unwrap();
                        let until = std::time::Instant::now() + budget;
                        while !gate.join("exited").exists() && std::time::Instant::now() < until {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        let exited = gate.join("exited").exists();
                        std::thread::sleep(budget);
                        std::fs::write(gate.join("resume"), b"").unwrap();
                        assert!(exited, "provider never reached the drain gate");
                        reader.read_to_end(&mut bytes).unwrap();
                        bytes
                    }).await.unwrap()
                },
            );
            let bytes = if capped {
                WIRE_TURN_VERSION.scope("2.1.353 (Claude Code)", run).await
            } else {
                WIRE_NATIVE_SEARCH.scope((), run).await
            };
            let result = terminal(&bytes);
            assert_error(&result, "timeout");
            assert!(result.get("limits_hit").is_none());
            assert!(result.get("partial_text").is_none());
        });
    }

    #[tokio::test]
    async fn schema_writer_keeps_escaped_prose_and_raw_object_at_native_record_cap() {
        let schema = r#"{"type":"object","properties":{"n":{"type":"number"},"blob":{"type":"string"}},"required":["n","blob"],"additionalProperties":false}"#;
        let prose = "\"\\\n\u{1}".repeat(8192);
        let raw = |size| {
            format!(
                r#","structured_output":{{"n":9007199254740993.0,"blob":"{}"}}"#,
                "x".repeat(size)
            )
        };
        let overhead = claude_output(&prose, &raw(0))["stdout"]
            .as_str()
            .unwrap()
            .len();
        let blob_bytes = crate::system::process::MAX_RECORD - overhead;
        for extra in [0, 1] {
            let steps = vec![
                claude_init(),
                claude_output(&prose, &raw(blob_bytes + extra)),
            ];
            let bytes = wire(Provider::Claude, Some(schema), steps).await;
            let result = terminal(&bytes);
            if extra == 0 {
                assert_eq!(result["text"], prose);
                assert_eq!(
                    result["structured_output"]["blob"].as_str().unwrap().len(),
                    blob_bytes
                );
                assert!(
                    String::from_utf8_lossy(&bytes)
                        .contains(r#""structured_output":{"n":9007199254740993.0,"blob":"#)
                );
            } else {
                assert_error(&result, "protocol_error");
            }
        }
    }

    #[tokio::test]
    async fn schema_run_enforces_existing_answer_budget() {
        let delta = json!({
            "type":"stream_event","session_id":SCHEMA_SESSION,"event":{
                "type":"content_block_delta","delta":{"type":"text_delta","text":"x".repeat(MAX_ANSWER_BYTES / 8)}
            }
        });
        for count in [8, 9] {
            let steps = vec![
                claude_init(),
                json!({"emit":delta,"repeat":count}),
                claude_output("", &format!(r#","structured_output":{PRECISE}"#)),
            ];
            let result = terminal(&wire(Provider::Claude, Some(SCHEMA), steps).await);
            if count == 8 {
                assert_eq!(result["status"], "succeeded");
            } else {
                assert_error(&result, "protocol_error");
            }
        }
    }
}

#[cfg(test)]
mod report_tests {
    use super::run_producer_barrier::RunProducerBarrier;
    use super::schema_tests::{WIRE_REPORTS, WIRE_SESSION, codex_item, emit, run_wire_with, terminal, wire};
    use super::*;
    use crate::wire::protocol::Inbound;
    use crate::run::reports::Output;
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::sync::mpsc as thread_channel;

    const SPEC: &str = r#"{"reports":[{"name":"checked","fields":{"name":"string"}}]}"#;
    const MARKER: &str = r#"@@report {"name":"checked","fields":{"name":"café"}}"#;
    const ID: &str = "01234567-89ab-cdef-0123-456789abcdef";

    fn report_spec(spec: &str) -> Box<RawValue> {
        RawValue::from_string(spec.to_owned()).unwrap()
    }

    fn all_frames(bytes: &[u8]) -> impl Iterator<Item = Value> {
        bytes
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
    }

    fn read_frame(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> Value {
        let start = bytes.len();
        assert_ne!(
            reader.read_until(b'\n', bytes).unwrap(),
            0,
            "core stdout ended"
        );
        assert_eq!(bytes.last(), Some(&b'\n'));
        serde_json::from_slice(&bytes[start..]).unwrap()
    }

    const PRECISE_NUMBER: &str = "0.1234567890123456789012345678901234";

    async fn report_barrier_wire(release: bool) -> Vec<u8> {
        const RELEASE_FILE: &str = "allow-completion";
        const PRECISE_SPEC: &str = r#"{"reports":[{"name":"checked","fields":{"name":"string"}},{"name":"precision","fields":{"number":"number"}}]}"#;
        let precise_marker =
            format!(r#"@@report {{"name":"precision","fields":{{"number":{PRECISE_NUMBER}}}}}"#);
        WIRE_REPORTS
            .scope(
                report_spec(PRECISE_SPEC),
                run_wire_with(
                    Provider::Codex,
                    None,
                    vec![
                        emit(codex_item(
                            "first",
                            Some("commentary"),
                            &format!("{MARKER}\n{precise_marker}\nWorking"),
                        )),
                        json!({"wait_for_file":RELEASE_FILE,"timeout_ms":if release {15000} else {2000}}),
                        emit(codex_item("second", Some("final_answer"), "Answer")),
                        emit(json!({"type":"turn.completed"})),
                    ],
                    Duration::from_secs(18),
                    |sink| sink,
                    move |_, root, output| async move {
                        tokio::task::spawn_blocking(move || {
                            let number: Value = serde_json::from_str(PRECISE_NUMBER).unwrap();
                            let mut barrier = RunProducerBarrier::new(
                                json!({"kind":"report","report":{
                                    "name":"precision","fields":{"number":number}
                                }}),
                                root.join(RELEASE_FILE),
                                release,
                            );
                            let mut reader = BufReader::new(output);
                            let mut bytes = Vec::new();
                            loop {
                                let frame = read_frame(&mut reader, &mut bytes);
                                let received = std::time::Instant::now();
                                if frame["type"] == "finished" {
                                    barrier.check(received, &frame["result"]).unwrap();
                                    break;
                                }
                                barrier.observe(&frame, received).unwrap();
                            }
                            reader.read_to_end(&mut bytes).unwrap();
                            bytes
                        })
                        .await
                        .unwrap()
                    },
                ),
            )
            .await
    }

    #[tokio::test]
    async fn ordered_exact_reports_cross_stdout_before_fake_completion() {
        let bytes = report_barrier_wire(true).await;
        let result = terminal(&bytes);
        assert_eq!(result["status"], "succeeded", "{result}");
        assert_eq!(result["text"], "Answer");
        let events: Vec<_> = all_frames(&bytes)
            .filter(|frame| frame["type"] == "event")
            .collect();
        assert_eq!(
            events
                .iter()
                .map(|event| event["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "started",
                "report",
                "report",
                "answer_snapshot",
                "answer_snapshot"
            ]
        );
        for event in &events[1..3] {
            assert_eq!(event.get("text"), Some(&Value::Null));
            assert_eq!(event.get("activity"), Some(&Value::Null));
        }
        assert_eq!(events[1]["report"], milestone("café"));
        assert_eq!(events[2]["report"]["name"], "precision");
        assert!(String::from_utf8_lossy(&bytes).contains(&format!(r#""number":{PRECISE_NUMBER}"#)));
        assert_eq!(events[3]["text"], "Working");
        assert_eq!(events[4]["text"], "Answer");
        assert!(
            events
                .iter()
                .enumerate()
                .all(|(index, event)| { [1, 2].contains(&index) == event.get("report").is_some() })
        );
    }

    #[tokio::test]
    async fn held_report_producer_cannot_complete() {
        let bytes = report_barrier_wire(false).await;
        assert_eq!(terminal(&bytes)["status"], "failed");
        assert!(all_frames(&bytes).all(|frame| frame["text"] != "Answer"));
    }

    #[tokio::test]
    async fn cancellation_flushes_pending_report_text_without_another_report() {
        let bytes = WIRE_REPORTS
            .scope(
                report_spec(SPEC),
                run_wire_with(
                    Provider::Claude,
                    None,
                    vec![
                        emit(init()),
                        emit(message_start(Some("primary"))),
                        emit(block_start(0, "text")),
                        emit(delta(0, &format!("Before\n{MARKER}\n@@rep"))),
                        json!({"wait_for_file":"never-release","timeout_ms":15000}),
                    ],
                    Duration::from_secs(18),
                    |sink| sink,
                    |input, _, output| async move {
                        tokio::task::spawn_blocking(move || {
                            let mut reader = BufReader::new(output);
                            let mut bytes = Vec::new();
                            loop {
                                let frame = read_frame(&mut reader, &mut bytes);
                                assert_ne!(frame["type"], "finished", "{frame}");
                                if frame["kind"] == "report" {
                                    input.blocking_send(Inbound::Cancel).unwrap();
                                    break;
                                }
                            }
                            reader.read_to_end(&mut bytes).unwrap();
                            bytes
                        })
                        .await
                        .unwrap()
                    },
                ),
            )
            .await;
        let result = terminal(&bytes);
        assert_eq!(result["status"], "cancelled", "{result}");
        let reports = all_frames(&bytes).filter(|frame| frame["kind"] == "report");
        assert_eq!(reports.count(), 1);
        let text: String = all_frames(&bytes)
            .filter(|frame| frame["kind"] == "answer_delta")
            .map(|frame| frame["text"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(text, "Before\n@@rep");
    }

    /// Pause after a flushed frame independently of the reader and run task.
    struct PausedSink {
        output: io::PipeWriter,
        remaining: usize,
        resume: thread_channel::Receiver<()>,
    }

    impl Write for PausedSink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.output.write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.output.flush()?;
            if self.remaining > 0 {
                self.remaining -= 1;
                if self.remaining == 0 {
                    self.resume
                        .recv_timeout(Duration::from_secs(30))
                        .map_err(io::Error::other)?;
                }
            }
            Ok(())
        }
    }

    const EXPECTED_REPORT_QUEUE_CAPACITY: usize = 256;

    async fn report_overflow_wire(later_snapshot: Option<&str>) -> Vec<u8> {
        let burst: String = (0..EXPECTED_REPORT_QUEUE_CAPACITY + 20)
            .map(|index| format!("{}\n", MARKER.replace("café", &index.to_string())))
            .collect();
        let burst = burst + "Old snapshot";
        let first_phase = if later_snapshot.is_some() {
            "commentary"
        } else {
            "final_answer"
        };
        // The writer must have taken `started`: one still queued holds a report's place.
        let mut steps = vec![
            json!({"wait_for_file":"started-read"}),
            emit(codex_item("burst", Some(first_phase), &burst)),
        ];
        if let Some(text) = later_snapshot {
            steps.push(emit(codex_item("last", Some("final_answer"), text)));
        }
        steps.push(emit(json!({"type":"turn.completed"})));
        let (resume, paused) = thread_channel::channel();
        let (settled, wait_for_settlement) = thread_channel::channel();
        crate::run_test_hooks::BEFORE_FINISHED
            .scope(
                Box::new(move || settled.send(()).unwrap()),
                WIRE_REPORTS.scope(
                    report_spec(SPEC),
                    run_wire_with(
                        Provider::Codex,
                        None,
                        steps,
                        Duration::from_secs(18),
                        |output| PausedSink {
                            output,
                            remaining: 2,
                            resume: paused,
                        },
                        |_, fixture, output| async move {
                            tokio::task::spawn_blocking(move || {
                                let mut reader = BufReader::new(output);
                                let mut bytes = Vec::new();
                                assert_eq!(read_frame(&mut reader, &mut bytes)["type"], "hello");
                                assert_eq!(read_frame(&mut reader, &mut bytes)["kind"], "started");
                                std::fs::write(fixture.join("started-read"), b"").unwrap();
                                wait_for_settlement
                                    .recv_timeout(Duration::from_secs(25))
                                    .unwrap();
                                resume.send(()).unwrap();
                                reader.read_to_end(&mut bytes).unwrap();
                                bytes
                            })
                            .await
                            .unwrap()
                        },
                    ),
                ),
            )
            .await
    }

    fn assert_report_overflow(bytes: &[u8], snapshot: &str) {
        let result = terminal(bytes);
        assert_eq!(result["status"], "succeeded", "{result}");
        assert_eq!(result["text"], snapshot);
        let frames: Vec<_> = all_frames(bytes).collect();
        let snapshot_index = 2 + EXPECTED_REPORT_QUEUE_CAPACITY - 1;
        assert_eq!(frames.len(), snapshot_index + 2);
        for (index, frame) in frames[2..snapshot_index].iter().enumerate() {
            assert_eq!(frame["kind"], "report");
            assert_eq!(frame["report"], milestone(&index.to_string()));
        }
        let latest = &frames[snapshot_index];
        assert_eq!(latest["kind"], "answer_snapshot");
        assert_eq!(latest["text"], result["text"]);
        assert_eq!(frames.last().unwrap()["truncated"], true);
    }

    #[tokio::test]
    async fn report_overflow_keeps_exactly_256_queued_frames_and_one_terminal() {
        let bytes = report_overflow_wire(Some("Latest snapshot")).await;
        assert_report_overflow(&bytes, "Latest snapshot");
    }

    #[tokio::test]
    async fn dropped_reports_truncate_with_only_one_parked_snapshot() {
        let bytes = report_overflow_wire(None).await;
        assert_report_overflow(&bytes, "Old snapshot");
    }

    #[tokio::test]
    async fn report_answer_budget_counts_source_and_not_reconciled_snapshots() {
        let answer = "Answer";
        let tail = "Tail";
        let chunk = (MAX_ANSWER_BYTES - answer.len() - tail.len()) / 5;
        let body = format!("{MARKER}\n{}", "x".repeat(chunk - MARKER.len() - 1));
        let remainder = MAX_ANSWER_BYTES - 5 * body.len() - answer.len() - tail.len();
        for extra in [0, 1] {
            let mut repeat = emit(codex_item("repeat", Some("commentary"), &body));
            repeat["repeat"] = json!(5);
            let tail = format!("{tail}{}", "z".repeat(remainder + extra));
            let bytes = WIRE_REPORTS
                .scope(
                    report_spec(SPEC),
                    wire(
                        Provider::Codex,
                        None,
                        vec![
                            repeat,
                            emit(codex_item("final", Some("final_answer"), answer)),
                            emit(codex_item("tail", Some("partial_answer"), &tail)),
                            emit(json!({"type":"turn.completed"})),
                        ],
                    ),
                )
                .await;
            let result = terminal(&bytes);
            let snapshots: Vec<_> = all_frames(&bytes)
                .filter(|frame| frame["kind"] == "answer_snapshot")
                .map(|frame| frame["text"].as_str().unwrap().len())
                .collect();
            if extra == 0 {
                assert_eq!(result["status"], "succeeded", "{result}");
                assert_eq!(result["text"], answer);
                assert_eq!(
                    snapshots,
                    [
                        chunk - MARKER.len() - 1,
                        answer.len(),
                        tail.len(),
                        answer.len()
                    ]
                );
            } else {
                assert_eq!(result["error"]["code"], "protocol_error");
                assert!(
                    result["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("4 MiB")
                );
                assert_eq!(snapshots, [chunk - MARKER.len() - 1, answer.len()]);
            }
        }
    }

    #[tokio::test]
    async fn over_budget_claude_record_preserves_pending_text() {
        let pending = "@@rep";
        let prose_bytes = MAX_ANSWER_BYTES - pending.len() - 1;
        let chunk = "x".repeat(prose_bytes / 5);
        let mut repeat = emit(delta(0, &chunk));
        repeat["repeat"] = json!(5);
        let remainder = "x".repeat(prose_bytes % 5);
        for rejected in [
            result("Rejected result"),
            delta(1, "Rejected mismatched delta"),
            completed(Some("other"), &["Rejected replacement"]),
        ] {
            let bytes = WIRE_REPORTS
                .scope(
                    report_spec(SPEC),
                    wire(
                        Provider::Claude,
                        None,
                        vec![
                            emit(init()),
                            emit(message_start(Some("primary"))),
                            emit(block_start(0, "text")),
                            repeat.clone(),
                            emit(delta(0, &format!("{remainder}\n{pending}"))),
                            emit(rejected),
                        ],
                    ),
                )
                .await;
            let result = terminal(&bytes);
            assert_eq!(result["error"]["code"], "protocol_error");
            assert_eq!(
                result["error"]["message"],
                "The CLI exceeded the 4 MiB answer limit."
            );
            let mut deltas = Vec::new();
            for frame in all_frames(&bytes) {
                match frame["kind"].as_str() {
                    Some("answer_delta") => deltas.push(frame["text"].as_str().unwrap().to_owned()),
                    Some("report" | "answer_snapshot") => panic!("unexpected answer frame"),
                    _ => {}
                }
            }
            let text = deltas.concat();
            assert_eq!(text.len(), MAX_ANSWER_BYTES);
            assert_eq!(deltas.last().map(String::as_str), Some(pending));
            assert!(text[..prose_bytes].bytes().all(|byte| byte == b'x'));
            assert_eq!(&text[prose_bytes..], "\n@@rep");
        }
    }

    #[derive(Default)]
    struct Observed {
        text: String,
        reports: Vec<Value>,
        activity: Vec<String>,
        source_bytes: usize,
    }

    impl Observed {
        fn output(&mut self, parts: Vec<Output>) {
            for part in parts {
                match part {
                    Output::Delta(text) => self.text.push_str(&text),
                    Output::Snapshot(text) => self.text = text,
                    Output::Report(report) => {
                        self.reports.push(serde_json::to_value(report).unwrap())
                    }
                }
            }
        }

        fn read(
            &mut self,
            decoder: &mut Decoder,
            bytes: &[u8],
        ) -> std::result::Result<Reply, Failure> {
            if let Some((kind, text)) = decoder.decode(bytes)? {
                match kind {
                    EventKind::Activity => self.activity.push(text),
                    EventKind::AnswerDelta => self.text.push_str(&text),
                    EventKind::AnswerSnapshot => self.text = text,
                    EventKind::Started => unreachable!("not a native record"),
                }
            }
            let record = decoder.take_report_record();
            self.source_bytes += record.original_answer_bytes;
            self.output(record.events);
            Ok(Reply::Nothing)
        }

        fn feed(&mut self, decoder: &mut Decoder, records: impl IntoIterator<Item = Value>) {
            for record in records {
                self.read(decoder, record.to_string().as_bytes()).unwrap();
            }
        }
    }

    fn decoder(provider: Provider) -> Decoder {
        let mut decoder = Decoder::new(provider, Permission::PromptOnly);
        decoder.enable_reports(ReportSpec::read(SPEC.as_bytes()).unwrap());
        decoder
    }

    fn init() -> Value {
        json!({"type":"system","subtype":"init","session_id":ID,"tools":[],"mcp_servers":[]})
    }

    fn stream(event: Value) -> Value {
        json!({"type":"stream_event","session_id":ID,"parent_tool_use_id":null,"event":event})
    }

    fn message_start(id: Option<&str>) -> Value {
        stream(json!({"type":"message_start","message":{"id":id}}))
    }

    fn block_start(index: usize, kind: &str) -> Value {
        stream(json!({"type":"content_block_start","index":index,"content_block":{"type":kind}}))
    }

    fn delta(index: usize, text: &str) -> Value {
        stream(
            json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}),
        )
    }

    fn block_end(index: usize) -> Value {
        stream(json!({"type":"content_block_stop","index":index}))
    }

    fn assistant(id: Option<&str>, text: &str) -> Value {
        json!({"type":"assistant","session_id":ID,"parent_tool_use_id":null,"message":{
            "id":id,"content":[{"type":"text","text":text}]
        }})
    }

    fn completed(id: Option<&str>, blocks: &[&str]) -> Value {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let mut event = assistant(id, "");
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        event["uuid"] = json!(format!("00000000-0000-0000-0000-{sequence:012x}"));
        let mut content: Vec<_> = blocks
            .iter()
            .map(|text| json!({"type":"text","text":text}))
            .collect();
        if content.len() == 1 {
            content.push(json!({"type":"thinking"}));
        }
        event["message"]["content"] = json!(content);
        event
    }

    fn completion(id: &str, text: &str) -> Value {
        let mut event = assistant(Some(id), text);
        event["uuid"] = json!(ID);
        event
    }

    fn result(text: &str) -> Value {
        json!({"type":"result","subtype":"success","session_id":ID,"is_error":false,"result":text})
    }

    fn milestone(name: &str) -> Value {
        json!({"name":"checked","fields":{"name":name}})
    }

    #[tokio::test]
    async fn claude_native_byte_chunks_and_authoritative_block_index() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        let body = format!("Préface\n{MARKER}\nFinal prose");
        let records = [
            init(),
            message_start(Some("primary")),
            block_start(0, "thinking"),
            delta(0, &format!("{MARKER}\n")),
            block_end(0),
            block_start(1, "text"),
            delta(1, "Préface\n@@rep"),
            delta(1, MARKER.strip_prefix("@@rep").unwrap()),
            completion("primary", &body),
            block_end(1),
            stream(json!({"type":"message_stop"})),
            result(&body),
        ];
        let steps: Vec<_> = records
            .iter()
            .map(|record| json!({"emit":record,"chunk_bytes":1}))
            .collect();
        let root = platform::TemporaryDirectory::for_test();
        let argv = fake_reports_command(root.path(), json!({"run":{"steps":steps}}));
        crate::system::process::start_test_spawner();
        let (_handle, stop) = crate::system::process::stop_channel();
        let exit = run_child(
            (Invocation {
                argv: &argv,
                cwd: root.path(),
                input: Vec::new(),
                interactive: false,
                records: crate::system::process::RecordMode::Json,
                label: "run",
            }, crate::system::process::StartGate::off()),
            &mut |record: &[u8]| seen.read(&mut decoder, record),
            &stop,
            Instant::now() + Duration::from_secs(10),
            None,
        )
        .await
        .unwrap();
        settle_provider(
            &decoder,
            &exit,
            None,
            usable_run_answer(&decoder),
            FailureOrder::Plain,
        )
        .unwrap();
        assert_eq!(seen.reports, vec![milestone("café")]);
        assert_eq!(seen.text, "Préface\nFinal prose");
        assert_eq!(decoder.text.as_deref(), Some(seen.text.as_str()));
        assert_eq!(seen.source_bytes, body.len() * 3 - "\nFinal prose".len());
    }

    #[test]
    fn claude_missing_or_mismatched_identity_can_only_display_text() {
        for (start, completed, index) in [
            (Some(message_start(None)), None, 0),
            (None, Some("late"), 0),
            (Some(message_start(Some("primary"))), Some("other"), 0),
            (Some(message_start(Some("primary"))), Some("primary"), 7),
        ] {
            let mut decoder = decoder(Provider::Claude);
            let mut seen = Observed::default();
            seen.feed(&mut decoder, [init()]);
            seen.feed(&mut decoder, start);
            seen.feed(
                &mut decoder,
                [
                    block_start(0, "text"),
                    delta(index, MARKER),
                    assistant(completed, MARKER),
                    block_end(0),
                ],
            );
            assert!(seen.text.contains(MARKER));
            assert!(seen.reports.is_empty());
            seen.feed(&mut decoder, [result(MARKER)]);
            assert_eq!(seen.text, MARKER);
            assert_eq!(decoder.text.as_deref(), Some(MARKER));
            assert!(seen.reports.is_empty());
        }
    }

    #[test]
    fn claude_message_boundary_and_interruption_flush_as_prose() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [
                init(),
                message_start(Some("one")),
                block_start(0, "text"),
                delta(0, "@@rep"),
            ],
        );
        assert!(seen.text.is_empty());
        seen.feed(&mut decoder, [stream(json!({"type":"message_stop"}))]);
        assert_eq!(seen.text, "@@rep");
        seen.feed(
            &mut decoder,
            [
                message_start(Some("two")),
                block_start(0, "text"),
                delta(0, MARKER.strip_prefix("@@rep").unwrap()),
                block_end(0),
                stream(json!({"type":"message_stop"})),
                message_start(Some("three")),
                block_start(0, "text"),
                delta(0, MARKER),
            ],
        );
        assert_eq!(seen.text, MARKER);
        seen.output(decoder.interrupt_reports());
        assert_eq!(seen.text, format!("{MARKER}{MARKER}"));
        assert!(seen.reports.is_empty());
        assert!(!decoder.terminal);
        assert!(decoder.text.is_none());
    }

    #[test]
    fn claude_confirmed_block_end_and_replacement_use_the_same_occurrence() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        let first = format!("{MARKER}\nOriginal prose");
        let corrected = format!("Corrected prose\n{MARKER}");
        seen.feed(
            &mut decoder,
            [
                init(),
                message_start(Some("primary")),
                block_start(0, "text"),
                delta(0, &first),
                completion("primary", &corrected),
                block_end(0),
            ],
        );
        assert_eq!(seen.text, "Corrected prose\n");
        assert_eq!(seen.reports, vec![milestone("café"), milestone("café")]);

        let repeated = format!("{MARKER}\n{MARKER}\nMore");
        seen.feed(
            &mut decoder,
            [block_start(1, "text"), delta(1, MARKER), block_end(1)],
        );
        assert_eq!(seen.reports, vec![milestone("café"); 3]);
        let mut next = completion("primary", &repeated);
        next["uuid"] = json!("11234567-89ab-cdef-0123-456789abcdef");
        seen.feed(&mut decoder, [next]);
        assert_eq!(seen.text, "Corrected prose\nMore");
        assert_eq!(seen.reports, vec![milestone("café"); 4]);
    }

    #[test]
    fn claude_full_snapshot_orders_blocks_by_native_index() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [
                init(),
                message_start(Some("primary")),
                block_start(1, "text"),
                delta(1, MARKER),
            ],
        );
        assert!(seen.text.is_empty());
        decoder
            .decode(
                completed(Some("primary"), &["First", MARKER])
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        let events = decoder.take_report_record().events;
        assert!(
            matches!(events.as_slice(), [Output::Report(_), Output::Snapshot(text)] if text == "First")
        );
        seen.output(events);
        assert_eq!(seen.reports, vec![milestone("café")]);
    }

    #[tokio::test]
    async fn claude_legacy_reports_ignore_blocks_in_a_streamed_message_start() {
        let bytes = WIRE_REPORTS
            .scope(
                report_spec(SPEC),
                wire(Provider::Claude, None, vec![
                    emit(init()),
                    emit(stream(json!({
                        "type": "message_start",
                        "message": {"id": "m", "content": [{"type": "tool_use", "name": "Bash"}]}
                    }))),
                    emit(result("Queued success.")),
                ]),
            )
            .await;
        let result = terminal(&bytes);
        assert_eq!(result["status"], "succeeded", "{result}");
        assert_eq!(result["text"], "Queued success.");
    }

    #[test]
    fn claude_unresolved_singletons_and_duplicate_ids_preserve_prose() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [
                init(),
                assistant(Some("m"), &format!("One\n{MARKER}")),
                assistant(Some("m"), &format!("Two\n{MARKER}")),
                completed(None, &["Three ", "Four "]),
                message_start(None),
                block_start(0, "text"),
                delta(0, "Five "),
                block_end(0),
                stream(json!({"type":"message_stop"})),
                assistant(Some("late"), MARKER),
            ],
        );
        assert_eq!(
            seen.text,
            format!("One\n{MARKER}Two\n{MARKER}Three Four Five {MARKER}")
        );
        assert!(seen.reports.is_empty());
        decoder = self::decoder(Provider::Claude);
        seen = Observed::default();
        seen.feed(&mut decoder, [init()]);
        let duplicated = |event: Value| {
            event
                .to_string()
                .replace(r#""id":"m""#, r#""id":"m","id":"m""#)
        };
        for event in [
            duplicated(message_start(Some("m"))),
            block_start(0, "text").to_string(),
            delta(0, &format!("{MARKER}\n")).to_string(),
            duplicated(completed(Some("m"), &["Six ", MARKER])),
        ] {
            seen.read(&mut decoder, event.as_bytes()).unwrap();
        }
        assert!(seen.text.ends_with(&format!("{MARKER}\nSix {MARKER}")));
        assert!(seen.reports.is_empty());
    }

    #[test]
    fn claude_non_tail_replay_publishes_one_snapshot_per_record() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [
                init(),
                message_start(Some("m")),
                block_start(0, "text"),
                delta(0, "Old"),
                block_end(0),
                block_start(1, "text"),
            ],
        );
        let chunk = "z".repeat(768 * 1024);
        let later = chunk.repeat(3);
        seen.feed(&mut decoder, std::iter::repeat_n(delta(1, &chunk), 3));
        seen.feed(
            &mut decoder,
            [
                block_end(1),
                message_start(Some("m")),
                block_start(0, "text"),
            ],
        );
        seen.feed(&mut decoder, [block_end(0)]);
        assert_eq!(seen.text, format!("Old{later}"));

        let body: String = (0..1024)
            .map(|index| format!("Prose\n{}\n", MARKER.replace("café", &index.to_string())))
            .collect();
        seen.feed(&mut decoder, [block_start(0, "text"), delta(0, &body)]);
        assert_eq!(seen.text, format!("Old{later}"));
        decoder
            .decode(completion("m", &body).to_string().as_bytes())
            .unwrap();
        let mut events = decoder.take_report_record().events;
        let prose = "Prose\n".repeat(1024);
        assert!(
            matches!(events.pop(), Some(Output::Snapshot(text)) if text == format!("{prose}{later}"))
        );
        assert_eq!(events.len(), 1024);
        for (index, event) in events.into_iter().enumerate() {
            assert!(matches!(event, Output::Report(report)
                if serde_json::to_value(&report).unwrap() == milestone(&index.to_string())));
        }
        seen.feed(&mut decoder, [block_start(0, "text"), delta(0, "@@rep")]);
        assert!(matches!(decoder.interrupt_reports().as_slice(),
            [Output::Snapshot(text)] if text == &format!("{prose}@@rep{later}")));
        assert!(decoder.interrupt_reports().is_empty());
    }

    #[test]
    fn claude_replayed_completion_cannot_replace_the_open_block() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        let first = completion("m", &format!("First\n{MARKER}"));
        seen.feed(
            &mut decoder,
            [
                init(),
                message_start(Some("m")),
                block_start(0, "text"),
                first.clone(),
                block_end(0),
                block_start(1, "text"),
                delta(1, "Second"),
                first,
                delta(1, " continues"),
                block_end(1),
            ],
        );
        assert_eq!(seen.text, "First\nSecond continues");
        assert_eq!(seen.reports, vec![milestone("café")]);
    }

    #[test]
    fn claude_conflicting_snapshot_freezes_before_any_block_claims() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [
                init(),
                message_start(Some("a")),
                block_start(0, "text"),
                delta(0, MARKER),
                completed(Some("b"), &["Snapshot\n", MARKER]),
            ],
        );
        assert_eq!(seen.text, format!("{MARKER}Snapshot\n{MARKER}"));
        assert!(seen.reports.is_empty());
    }

    #[test]
    fn claude_freeze_survives_a_new_valid_message_and_completion() {
        for (unknown, raw_text) in [
            (
                assistant(Some("a"), "No completion identity"),
                "No completion identity",
            ),
            (json!({"type":"assistant","session_id":ID}), ""),
        ] {
            let mut decoder = decoder(Provider::Claude);
            let mut seen = Observed::default();
            seen.feed(
                &mut decoder,
                [
                    init(),
                    message_start(Some("a")),
                    block_start(0, "text"),
                    delta(0, &format!("{MARKER}\n")),
                    block_end(0),
                    block_start(1, "text"),
                    delta(1, "@@rep"),
                    unknown,
                    block_end(1),
                    stream(json!({"type":"message_stop"})),
                    message_start(Some("b")),
                    block_start(0, "text"),
                    delta(0, &format!("{MARKER}\n")),
                    completion("b", &format!("{MARKER}\n")),
                ],
            );
            assert_eq!(seen.text, format!("@@rep{raw_text}{MARKER}\n"));
            assert_eq!(seen.reports, vec![milestone("café")]);
        }
    }

    #[test]
    fn claude_partial_replay_keeps_the_completed_revision() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [
                init(),
                message_start(Some("m")),
                block_start(0, "text"),
                completion("m", "Completed"),
                block_end(0),
                block_start(0, "text"),
                delta(0, "@@rep"),
            ],
        );
        assert_eq!(seen.text, "Completed");
        seen.output(decoder.interrupt_reports());
        assert_eq!(seen.text, "Completed@@rep");
        assert!(seen.reports.is_empty());
    }

    #[test]
    fn claude_tail_output_and_terminal_flush_follow_parser_order() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [init(), message_start(Some("m")), block_start(0, "text")],
        );
        let mut read = |native: Value| {
            decoder.decode(native.to_string().as_bytes()).unwrap();
            decoder.take_report_record().events
        };
        assert!(
            matches!(read(delta(0, &format!("Before\n{MARKER}\nAfter\n"))).as_slice(),
            [Output::Delta(before), Output::Report(_), Output::Delta(after)]
            if before == "Before\n" && after == "After\n")
        );
        assert!(read(delta(0, "@@rep")).is_empty());
        assert!(matches!(read(result("Final")).as_slice(),
            [Output::Delta(pending), Output::Snapshot(answer)]
            if pending == "@@rep" && answer == "Final"));
    }

    #[test]
    fn claude_rewritten_aggregate_keeps_the_mid_line_competing_origin() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [
                init(),
                completed(Some("one"), &[&format!("{MARKER}\n")]),
                assistant(None, "Ordinary prose without a newline"),
                assistant(None, "@@rep"),
                assistant(None, MARKER.strip_prefix("@@rep").unwrap()),
            ],
        );
        assert_eq!(seen.reports, vec![milestone("café")]);
        let aggregate = format!("Revised prose\n{MARKER}\n");
        seen.feed(&mut decoder, [result(&aggregate)]);
        assert_eq!(seen.text, aggregate);
        assert_eq!(decoder.text, Some(aggregate));
        assert_eq!(seen.reports, vec![milestone("café")]);
    }

    #[test]
    fn claude_aggregate_reconciles_only_unambiguous_surviving_markers() {
        let single = completed(Some("one"), &[MARKER]);
        let ordinary = format!("Different final prose\r\n{MARKER}\r\n");
        let duplicates = format!("{MARKER}\n{MARKER}");
        let repeated = format!("{duplicates}\nAnswer");
        let fenced = format!("```\n{MARKER}\n```\n");
        let separate_copy = vec![
            completed(Some("one"), &[&format!("{MARKER}\n")]),
            assistant(None, MARKER),
            assistant(None, "Tail"),
        ];
        for (history, aggregate, expected, count) in [
            (
                vec![single.clone()],
                ordinary.as_str(),
                ordinary.as_str(),
                1,
            ),
            (vec![single.clone()], &duplicates, &duplicates, 1),
            (
                vec![single.clone(), completed(Some("one"), &["Corrected"])],
                &ordinary,
                &ordinary,
                1,
            ),
            (
                vec![completed(Some("one"), &[&repeated])],
                &repeated,
                "Answer",
                2,
            ),
            (separate_copy, &ordinary, &ordinary, 1),
            (vec![single], &fenced, &fenced, 1),
            (vec![], &ordinary, &ordinary, 0),
        ] {
            let mut decoder = decoder(Provider::Claude);
            let mut seen = Observed::default();
            seen.feed(&mut decoder, [init()]);
            seen.feed(&mut decoder, history);
            assert_eq!(seen.reports.len(), count);
            seen.feed(&mut decoder, [result(aggregate)]);
            assert_eq!(seen.text, expected);
            assert_eq!(decoder.text.as_deref(), Some(expected));
            assert_eq!(seen.reports.len(), count);
        }
    }

    #[test]
    fn claude_nested_reasoning_tools_and_diagnostics_do_not_report() {
        let mut decoder = decoder(Provider::Claude).persistent(false, None);
        let mut seen = Observed::default();
        let mut nested = assistant(Some("nested"), MARKER);
        nested["parent_tool_use_id"] = json!("tool");
        let mut diagnostic = assistant(Some("failure"), MARKER);
        diagnostic["error"] = json!("unknown");
        let mut nested_result = result(MARKER);
        nested_result["parent_tool_use_id"] = json!("tool");
        let reasoning = json!({"type":"assistant","session_id":ID,"message":{"id":"primary","content":[
            {"type":"thinking","text":MARKER}
        ]}});
        let tool_result = json!({"type":"user","session_id":ID,"message":{"content":[
            {"type":"tool_result","text":MARKER}
        ]}});
        seen.feed(
            &mut decoder,
            [
                init(),
                nested.clone(),
                reasoning,
                tool_result,
                diagnostic,
                nested_result,
            ],
        );
        assert!(seen.reports.is_empty());
        assert!(seen.text.is_empty());
        assert!(!decoder.terminal);
        seen.feed(
            &mut decoder,
            [
                message_start(Some("primary")),
                block_start(0, "thinking"),
                delta(0, "Hidden"),
                delta(1, MARKER),
                block_end(1),
            ],
        );
        assert_eq!(seen.text, MARKER);
        assert!(seen.reports.is_empty());
        assert!(seen.activity.contains(&"tool_completed".to_owned()));
        nested["message"]["content"] = json!([{"type":"tool_use","name":"Bash","text":MARKER}]);
        let error = decoder.decode(nested.to_string().as_bytes()).err().unwrap();
        assert_eq!(error.code, "permission_denied");
    }

    #[test]
    fn codex_reports_share_completed_item_authority_and_preserve_todos() {
        let plan =
            |kind| json!({"type":kind,"item":{"id":"plan","type":"todo_list","text":MARKER}});
        let earlier = codex_item("earlier", Some("commentary"), MARKER);
        let final_item = codex_item("final", Some("final_answer"), &format!("{MARKER}\nAnswer"));
        let tail = codex_item("later", Some("partial_answer"), "Partial prose");
        for enabled in [false, true] {
            let mut decoder = if enabled {
                decoder(Provider::Codex)
            } else {
                Decoder::new(Provider::Codex, Permission::PromptOnly)
            };
            let mut seen = Observed::default();
            seen.feed(
                &mut decoder,
                [
                    plan("item.started"),
                    plan("item.completed"),
                    earlier.clone(),
                    earlier.clone(),
                ],
            );
            assert_eq!(seen.activity, ["plan_started", "plan_completed"]);
            assert_eq!(seen.reports.len(), usize::from(enabled));
            seen.feed(&mut decoder, [final_item.clone(), final_item.clone()]);
            assert_eq!(
                seen.text,
                if enabled {
                    "Answer".to_owned()
                } else {
                    format!("{MARKER}\nAnswer")
                }
            );
            seen.feed(
                &mut decoder,
                [tail.clone(), json!({"type":"turn.completed"})],
            );
            assert_eq!(
                decoder.text.as_deref(),
                Some(if enabled { "Answer" } else { "Partial prose" })
            );
            assert_eq!(decoder.text.as_deref(), Some(seen.text.as_str()));
            assert_eq!(seen.reports.len(), usize::from(enabled) * 2);
            assert_eq!(
                seen.source_bytes,
                if enabled {
                    MARKER.len() * 4 + "\nAnswer".len() * 2 + "Partial prose".len()
                } else {
                    0
                },
            );
        }

        let mut decoder = decoder(Provider::Codex);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [
                earlier,
                codex_item("final", Some("final_answer"), MARKER),
                json!({"type":"turn.completed"}),
            ],
        );
        assert_eq!(
            usable_run_answer(&decoder).unwrap_err().code,
            "protocol_error"
        );
    }

    #[test]
    fn report_only_claude_answer_is_a_protocol_failure() {
        let mut decoder = decoder(Provider::Claude);
        let mut seen = Observed::default();
        seen.feed(
            &mut decoder,
            [init(), completed(Some("only"), &[MARKER]), result(MARKER)],
        );
        assert!(seen.text.is_empty());
        assert_eq!(seen.reports, vec![milestone("café")]);
        assert_eq!(
            usable_run_answer(&decoder).unwrap_err().code,
            "protocol_error"
        );
    }

    fn fake_reports_command(cwd: &Path, scenario: Value) -> Vec<std::ffi::OsString> {
        let path = cwd.join("report-scenario.json");
        std::fs::write(&path, scenario.to_string()).unwrap();
        vec![
            evidence::schema_fake_cli().as_os_str().to_owned(),
            path.into_os_string(),
        ]
    }

    fn report_argv(
        provider: Provider,
        session: Session<'_>,
        cwd: &Path,
        raw: Option<&str>,
    ) -> std::result::Result<Launch, Failure> {
        let mut launch = match provider {
            Provider::Claude => claude_launch(Permission::PromptOnly, None, None, "text", session),
            Provider::Codex => codex_run_launch(
                Permission::PromptOnly,
                None,
                None,
                config_path(cwd)?,
                session,
            ),
        };
        if let Some(raw) = raw {
            launch.add_reports(provider, &ReportSpec::read(raw.as_bytes())?);
        }
        Ok(launch)
    }

    #[test]
    fn report_instruction_rebuilds_on_claude_resume_and_is_absent_on_opt_out() {
        let root = platform::TemporaryDirectory::for_test();
        let changed = SPEC.replace("checked", "reviewed");
        for (session, spec, expected) in [
            (Session::Persistent, Some(SPEC), "checked"),
            (Session::Resume(ID), Some(changed.as_str()), "reviewed"),
            (Session::Resume(ID), None, ""),
        ] {
            let launch = report_argv(Provider::Claude, session, root.path(), spec).unwrap();
            let argv: Vec<_> = launch.argv().map(String::as_str).collect();
            assert!(
                argv.windows(2)
                    .any(|pair| pair == ["--system-prompt-snapshot", "off"])
            );
            let instructions: Vec<_> = argv
                .windows(2)
                .filter(|pair| pair[0] == "--append-system-prompt")
                .collect();
            assert_eq!(instructions.len(), usize::from(spec.is_some()));
            if let Some(pair) = instructions.first() {
                assert!(pair[1].contains(&format!(r#""{expected}":{{"name":"string"}}"#)));
                assert!(pair[1].lines().any(|line| line.starts_with("@@report ") && line.contains(expected)));
                assert_eq!(pair[1].contains("\"checked\""), expected == "checked");
                assert!(
                    launch
                        .required()
                        .any(|scope| scope.options.contains(&"--append-system-prompt"))
                );
                assert!(!argv.contains(&"--allowedTools"));
            }
        }
    }

    #[tokio::test]
    async fn claude_reports_ignore_stale_results_but_enforce_tool_profile() {
        for (key, value) in [
            ("isReplay", json!(true)),
            ("parent_tool_use_id", json!("nested")),
            ("session_id", json!("different")),
        ] {
            let mut stale = completed(Some("stale"), &[MARKER]);
            stale[key] = value.clone();
            let mut stale_result = result("Stale");
            stale_result[key] = value.clone();
            let mut forbidden = stream(json!({"type":"content_block_start","index":1,
                "content_block":{"type":"tool_use","name":"Bash"}}));
            forbidden[key] = value;
            for use_tool in [false, true] {
                let mut steps = vec![emit(init()), emit(stale.clone()), emit(stale_result.clone())];
                if use_tool {
                    steps.push(emit(forbidden.clone()));
                }
                steps.extend([emit(completed(Some("current"), &[MARKER, "Current"])), emit(result("Current"))]);
                let bytes = WIRE_SESSION.scope(Session::Resume(ID),
                    WIRE_REPORTS.scope(report_spec(SPEC), wire(Provider::Claude, None, steps))).await;
                let result = terminal(&bytes);
                assert!(!String::from_utf8_lossy(&bytes).contains("Stale"));
                assert_eq!(String::from_utf8_lossy(&bytes).matches(r#""kind":"report""#).count(),
                    usize::from(!use_tool));
                if use_tool {
                    assert_eq!(result["error"]["code"], "permission_denied", "{result}");
                } else {
                    assert_eq!(result["native_session_id"], ID);
                    assert_eq!(result["text"], "Current");
                }
            }
        }
    }

    #[tokio::test]
    async fn report_static_refusals_precede_spec_validation() {
        let platform = platform::current().unwrap();
        for session in [Session::Persistent, Session::Resume(ID)] {
            let selection = (Permission::PromptOnly, session);
            let error =
                run_mode_refusal(&["reports"], Provider::Codex, platform, selection, None).unwrap();
            assert_eq!(error.code, "unsupported_setting");
            assert!(error.message.contains("fresh ephemeral exec instructions"));
            assert!(
                error.message.ends_with("omit output_schema, keep reports, answer_deltas=False, omit approval_policy, omit approval_timeout_seconds."),
                "{}",
                error.message
            );
        }
        for provider in [Provider::Claude, Provider::Codex] {
            // Combined with a schema, even an invalid spec is a static refusal.
            let combined = WIRE_REPORTS
                .scope(
                    report_spec("{}"),
                    wire(provider, Some(r#"{"type":"string"}"#), vec![]),
                )
                .await;
            let error = &terminal(&combined)["error"];
            assert_eq!(error["code"], "unsupported_setting", "{error}");
            assert!(
                error["message"]
                    .as_str()
                    .unwrap()
                    .contains("cannot combine")
            );
            let invalid = WIRE_REPORTS
                .scope(report_spec("{}"), wire(provider, None, vec![]))
                .await;
            assert_eq!(terminal(&invalid)["error"]["code"], "invalid_request");
        }
    }

    #[tokio::test]
    async fn report_arguments_use_guarded_native_launch_with_strict_codex_config() {
        let root = platform::TemporaryDirectory::for_test();
        let cwd = root.path();
        let launch = report_argv(Provider::Codex, Session::Ephemeral, cwd, Some(SPEC)).unwrap();
        let argv: Vec<_> = launch.argv().map(String::as_str).collect();
        let key = "developer_instructions=";
        let instruction = argv
            .windows(2)
            .filter(|pair| pair[0] == "--config")
            .find_map(|pair| pair[1].strip_prefix(key))
            .expect("one encoded instruction");
        assert_eq!(
            serde_json::from_str::<String>(instruction).unwrap(),
            ReportSpec::read(SPEC.as_bytes()).unwrap().instruction()
        );
        assert!(argv.contains(&"--strict-config") && argv.contains(&"features.shell_tool=false"));
        let fixture = json!({"run":{"steps":[{"read_stdin":{"expect":"Synthetic prompt"}}]}});
        let prefix = fake_reports_command(cwd, fixture);
        let argv = command(&prefix, launch.argv());
        crate::system::process::start_test_spawner();
        let (_handle, stop) = crate::system::process::stop_channel();
        let run = async |argv: &[std::ffi::OsString]| {
            run_child(
                (Invocation {
                    argv,
                    cwd,
                    input: b"Synthetic prompt".to_vec(),
                    interactive: false,
                    records: crate::system::process::RecordMode::Json,
                    label: "run",
                }, crate::system::process::StartGate::off()),
                &mut |_| Ok(Reply::Nothing),
                &stop,
                Instant::now() + Duration::from_secs(10),
                None,
            )
            .await
        };
        let guarded = async |argv: &[std::ffi::OsString]| {
            crate::system::process::CHECK_RUN_ARGUMENTS
                .scope((), run(argv))
                .await
        };
        assert_eq!(guarded(&argv).await.unwrap().code, 0);

        let padding = "x".repeat(256);
        let padded = |count| command(&prefix, std::iter::repeat_n(&padding, count));
        let unchanged = report_argv(Provider::Codex, Session::Ephemeral, cwd, None).unwrap();
        assert!(!unchanged.argv().any(|arg| arg.starts_with(key)));
        let fits = |count| {
            crate::system::process::Spec {
                argv: command(&padded(count), unchanged.argv()),
                cwd: cwd.to_owned(),
                env: restricted_environment(),
                label: "run",
            }
            .check_argument_size()
            .is_ok()
        };
        let mut low = 0;
        for bit in (0..15).rev() {
            let count = low + (1 << bit);
            if fits(count) {
                low = count;
            }
        }
        assert!(low > 0 && !fits(low + 1));
        let near_limit = padded(low);
        let oversized = command(&near_limit, launch.argv());
        let refused = guarded(&oversized).await;
        assert_eq!(
            refused.err().unwrap().into_failure().code,
            "invalid_request"
        );
    }

    #[tokio::test]
    async fn claude_report_launch_requires_instruction_flag_in_native_help() {
        let root = platform::TemporaryDirectory::for_test();
        let cwd = root.path();
        let baseline = report_argv(Provider::Claude, Session::Ephemeral, cwd, None).unwrap();
        let opted_in = report_argv(Provider::Claude, Session::Ephemeral, cwd, Some(SPEC)).unwrap();
        let argv = fake_reports_command(cwd, json!({"help":{"omit":["--append-system-prompt"]}}));
        crate::system::process::start_test_spawner();
        let (_handle, stop) = crate::system::process::stop_channel();
        let mut installation = Installation::new(
            Provider::Claude,
            argv,
            cwd,
            &stop,
            Instant::now() + Duration::from_secs(10),
            HelpCache::default(),
        );
        assert!(installation.missing(&[&baseline]).await.unwrap().is_none());
        let problem = installation.missing(&[&opted_in]).await.unwrap().unwrap();
        assert_eq!(
            problem,
            "Claude task reports (reports) requires --append-system-prompt on claude. This CLI does not declare it. Upgrade the CLI or select a compatible installation with Client(executables=...)."
        );
    }
}

/// Private preflight seam. Public selectors still refuse every configured run.
#[cfg(test)]
pub(crate) async fn screened_fixture<T>(
    screen: &crate::screening::user_cli::screen::Screen,
    environment: &crate::system::platform::Environment,
    handle: &crate::system::process::StopHandle,
    stop: &Stop,
    launch: impl std::future::Future<Output = std::result::Result<T, Failure>>,
) -> std::result::Result<T, Failure> {
    if stop.is_set() {
        return Err(Failure::cancelled());
    }
    screen.check_async(environment.clone()).await?;
    tokio::pin!(launch);
    tokio::select! {
        biased;
        failure = screen.watch(|| environment.clone()) => {
            let stopped = stop.is_set();
            handle.request(StopReason::Cancel);
            let _ = launch.await; // The runner confirms tree cleanup before returning the refusal.
            Err(if stopped { Failure::cancelled() } else { failure })
        },
        result = &mut launch => {
            if stop.is_set() { return Err(Failure::cancelled()); }
            if result.as_ref().is_err_and(|e| matches!(e.code, "timeout" | "cancelled")) { return result; }
            screen.check_async(environment.clone()).await?;
            result
        },
    }
}
