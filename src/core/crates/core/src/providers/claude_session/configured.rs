//! Configured Claude model attestation and informational init metadata checks.

use super::checked::{Checked, Kind};
use super::*;
use crate::providers::split_variant;
use crate::screening::user_cli::screen::Screen;
use crate::screening::user_cli::screen::claude::ShortNames;

const UNRESOLVED: &str = "Claude user configuration could not establish the administrator-managed model before launch. Use a worker that can resolve the applicable managed policy; no CLI was launched.";
const CONFLICT: &str = "Claude user configuration selects an administrator-managed model that conflicts with model. Omit model or request the same verified managed model; no CLI was launched.";

/// The CLI resolves aliases itself and reports the canonical ID in system/init.
/// Full IDs require equality; bare lowercase aliases match only their own family.
pub(super) fn model_matches(requested: &str, reported: &str) -> bool {
    let valid = |model| super::super::is_model_token(crate::providers::Provider::Claude, model);
    if !valid(requested) || !valid(reported) {
        return false;
    }
    let (requested, requested_variant) = split_variant(requested);
    let (reported, reported_variant) = split_variant(reported);
    if requested_variant != reported_variant {
        return false;
    }
    if let Some(id) = requested.strip_prefix("claude-") {
        return !id.is_empty() && requested == reported;
    }
    let Some((family, rest)) = reported
        .strip_prefix("claude-")
        .and_then(|v| v.split_once('-'))
    else {
        return false;
    };
    !requested.is_empty()
        && requested.bytes().all(|c| c.is_ascii_lowercase())
        && requested == family
        && !rest.is_empty()
}

/// Read the CLI's own model list, without a prompt, to learn what short names
/// stand for. Only a run that an effort limit would otherwise refuse does this.
pub(crate) async fn short_names(
    executable: Option<&[String]>,
    environment: &crate::system::platform::Environment,
    stop: &crate::system::process::Stop,
    deadline: tokio::time::Instant,
) -> Result<ShortNames> {
    let platform = crate::run::operation::check_platform()?;
    let directory = crate::system::platform::TemporaryDirectory::new()?;
    let read = async {
        let requirements = configured_requirements();
        let installation = crate::run::operation::find_installation(
            true,
            crate::providers::Provider::Claude,
            platform,
            executable,
            &[&requirements],
            directory.path(),
            stop,
            deadline,
        )
        .await?;
        if let Some(problem) = installation.problem {
            return Err(Failure::unsupported(problem).into());
        }
        let provider = crate::providers::Provider::Claude;
        let models = crate::account::auth::inventory_models(
            provider, &installation.argv, directory.path(), stop, deadline,
        )
        .await?;
        Ok(ShortNames::listed(crate::rules::model_catalog::selector_ids(models)))
    };
    let environment = environment.clone().into_iter().collect();
    crate::system::process::CHILD_ENVIRONMENT.scope(environment, read).await
}

/// Model identifiers are bounded and quoted so diagnostics cannot inject log lines.
pub(super) fn model_mismatch(requested: &str, reported: &str) -> Failure {
    let requested: String = requested.chars().take(200).collect();
    let reported: String = reported.chars().take(200).collect();
    Failure::unsupported(
        format!(
            "Claude reported model {reported:?}, which differs from requested model {requested:?}."
        ),
    )
}

/// Init tools and connectors are informational here, not executable identifiers.
pub(super) fn init_metadata(frame: &Value) -> Result<()> {
    let display = |v: &Value| v.as_str().is_some_and(|s| s.len() <= 4096);
    let list = |field: &'static str| {
        frame[field]
            .as_array()
            .filter(|items| items.len() <= 4096)
            .ok_or_else(|| {
                codec::invalid_field(if field == "tools" {
                    "system/init.tools"
                } else {
                    "system/init.mcp_servers"
                })
            })
    };
    if !list("tools")?.iter().all(display) {
        return Err(codec::invalid_field("system/init.tools[]").into());
    }
    for server in list("mcp_servers")? {
        if !server.is_object() {
            return Err(codec::invalid_field("system/init.mcp_servers[]").into());
        }
        if !display(&server["name"]) {
            return Err(codec::invalid_field("system/init.mcp_servers[].name").into());
        }
        if !display(&server["status"]) {
            return Err(codec::invalid_field("system/init.mcp_servers[].status").into());
        }
    }
    if frame["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| matches!(v.as_str(), Some("TeamCreate" | "TeamDelete")))
    {
        return Err(Failure::unsupported(
            "Claude configured runs require agent teams to be disabled.",
        )
        .into());
    }
    // Plugins, slash commands, agents and skills are unused metadata. Unknown
    // fields are ignored, with their total size bounded by the native frame reader.
    Ok(())
}

/// The private fixture may substitute the system directory, never a wire field.
#[derive(Clone, Default)]
pub(crate) struct Sources(pub Option<PathBuf>);

impl Sources {
    /// Resolve file policy without trusting a caller-supplied Windows environment variable.
    pub(crate) fn root(&self) -> Option<PathBuf> {
        if let Some(root) = &self.0 {
            return Some(root.clone());
        }
        #[cfg(windows)]
        {
            crate::system::platform::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles)
                .map(|p| p.join("ClaudeCode"))
        }
        #[cfg(target_os = "macos")]
        {
            Some("/Library/Application Support/ClaudeCode".into())
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            Some("/etc/claude-code".into())
        }
    }
}

#[derive(Clone)]
pub(crate) struct Policy {
    pub model: Option<String>,
    pub screen: Arc<Screen>,
    environment: Vec<(OsString, OsString)>,
    #[cfg(test)]
    prompt_check: Option<Arc<crate::session::transport::ApprovalHold>>,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_PROMPT_CHECK: Arc<crate::session::transport::ApprovalHold>;
}

impl Policy {
    /// Read only the model selection, with bounded duplicate-aware parsing and witnesses.
    pub(crate) fn resolve(
        screen: &mut Screen,
        sources: &Sources,
        selection: &ModelSelection,
        environment: &crate::system::platform::Environment,
        names: &ShortNames,
    ) -> std::result::Result<Option<String>, Failure> {
        let unresolved = || Failure::unsupported(UNRESOLVED);
        let source_failure = |failure: Failure| {
            if failure.code == "timeout" {
                failure
            } else {
                unresolved()
            }
        };
        let root = sources.root().ok_or_else(unresolved)?;
        let mut paths = vec![root.join("managed-settings.json")];
        paths.extend(
            screen
                .json_directory(&root.join("managed-settings.d"))
                .map_err(source_failure)?,
        );
        let mut model = None;
        for path in paths {
            if let Some(bytes) = screen.read(&path).map_err(source_failure)? {
                let object =
                    crate::screening::user_cli::screen::claude::parse(&bytes).map_err(source_failure)?;
                crate::screening::user_cli::screen::claude::effort_caps(
                    &object,
                    selection.model.as_deref(),
                    selection.effort.as_deref(),
                    crate::screening::user_cli::screen::Source::System,
                    names,
                )?;
                if let Some(value) = object.get("model") {
                    model = Some(
                        value
                            .as_str()
                            .filter(|s| super::super::is_model_token(crate::providers::Provider::Claude, s))
                            .ok_or_else(unresolved)?
                            .to_owned(),
                    );
                }
            }
        }
        if model.as_ref().is_some_and(|model| {
            selection
                .model
                .as_ref()
                .is_some_and(|caller| caller != model && !model_matches(caller, model))
        }) {
            return Err(Failure::unsupported(CONFLICT));
        }
        screen.recheck(environment)?;
        Ok(model)
    }

    pub(crate) fn new(
        model: Option<String>,
        screen: Arc<Screen>,
        environment: &crate::system::platform::Environment,
    ) -> Self {
        Self {
            model,
            screen,
            environment: environment.clone().into_iter().collect(),
            #[cfg(test)]
            prompt_check: TEST_PROMPT_CHECK.try_with(Clone::clone).ok(),
        }
    }
    pub(crate) async fn check(&self) -> Result<()> {
        self.screen
            .check_async(self.environment.clone().into_iter().collect())
            .await?;
        Ok(())
    }

    /// Verify the subscription of a configured run, with the screened sources
    /// rechecked before and after.
    pub(super) async fn admit(
        &self,
        argv: &[std::ffi::OsString],
        request: &crate::session::OpenSession,
        stop: &crate::system::process::Stop,
        deadline: tokio::time::Instant,
    ) -> Result<()> {
        self.check().await?;
        let account = crate::account::auth::check_subscription(
            crate::providers::Provider::Claude,
            argv,
            std::path::Path::new(&request.cwd),
            stop,
            deadline,
            false,
        );
        #[cfg(test)]
        let account = crate::account::auth::CONFIGURED_STATUS.scope((), account);
        crate::system::process::CHILD_ENVIRONMENT
            .scope(request.environment.clone(), account)
            .await?;
        self.check().await
    }

    pub(super) async fn check_prompt(&self) -> Result<()> {
        #[cfg(test)]
        if let Some(hold) = &self.prompt_check {
            hold.entered.notify_one();
            hold.resume.notified().await;
        }
        self.check().await
    }
    pub(crate) fn selection(&self, caller: &ModelSelection) -> ModelSelection {
        ModelSelection {
            model: if self.model.is_some() {
                None
            } else {
                caller.model.clone()
            },
            effort: caller.effort.clone(),
        }
    }
    pub(crate) fn model(&self, value: &Value, selection: &ModelSelection) -> Result<()> {
        let actual = value.as_str().unwrap_or("<invalid>");
        if !model_matches(actual, actual) {
            return Err(model_mismatch(
                self.model
                    .as_deref()
                    .or(selection.model.as_deref())
                    .unwrap_or("<default>"),
                actual,
            )
            .into());
        }
        if let Some(requested) = self.model.as_ref().or(selection.model.as_ref())
            && !model_matches(requested, actual)
        {
            return Err(model_mismatch(requested, actual).into());
        }
        Ok(())
    }
}

/// Retain the single turn's authority through EOF, after the session driver ends the turn.
#[derive(Default)]
pub(super) struct Turn {
    pub prompt: Option<String>,
    pub terminal: Option<Value>,
    pub failure: Option<Failure>,
    snapshot: Option<String>,
    final_assistant: Option<String>,
    pub answer_update: Option<String>,
    usage_observed: bool,
    /// The CLI started a turn of its own after the result.
    followed: bool,
}

pub(super) struct UsageAuthority<'a> {
    native: &'a str,
    events: &'a ProviderEvents,
}

impl<'a> UsageAuthority<'a> {
    pub fn new(
        attested: bool,
        native: Option<&'a str>,
        events: &'a ProviderEvents,
    ) -> Option<Self> {
        if attested && events.collect_usage {
            native.map(|native| Self { native, events })
        } else {
            None
        }
    }

    /// The submitted prompt keeps its accounting authority through close,
    /// even after native outcome handling has retired the active turn.
    pub(super) async fn observe(&self, turn: &mut Turn, frame: &Checked) -> Result<()> {
        if !turn.usage_observed
            && frame.kind() == Kind::Result
            && frame["session_id"] == self.native
            && codec::id(&frame["uuid"]).is_ok()
            && turn
                .prompt
                .as_deref()
                .is_some_and(|id| codec::prompt_match(frame, id) == Some(true))
            && let Some(result) = frame.as_object()
            && result.get("subtype").and_then(Value::as_str).is_some()
            && result.get("is_error").and_then(Value::as_bool).is_some()
        {
            turn.usage_observed = true;
            self.events
                .send(ProviderEvent::RunUsage(crate::run::run_usage::RunUsage::claude(result).into()))
                .await?;
        }
        Ok(())
    }
}

/// Structured assistant errors outrank later prose or a nominal successful result.
pub(super) fn assistant_error(value: &Value) -> Option<Failure> {
    if value.is_null() {
        return None;
    }
    let (code, message) = match value.as_str() {
        Some("rate_limit" | "billing_error") => (
            "quota_exceeded",
            "The provider reported a usage or rate limit.",
        ),
        Some("authentication_failed") => {
            ("auth_required", "Sign in with claude auth login and retry.")
        }
        Some("oauth_org_not_allowed" | "cloud_credential_error") => (
            "subscription_required",
            "Sign in to the provider CLI with a supported subscription.",
        ),
        _ => ("provider_error", "Claude reported an assistant error."),
    };
    Some(Failure::new(code, message))
}

impl Turn {
    /// Check authority before dispatch, including records received after turn completion.
    pub fn observe(
        &mut self,
        frame: &Checked,
        native: Option<&str>,
        model: Option<&str>,
    ) -> Result<bool> {
        if self.terminal.is_some() && frame["type"] == "system" && frame["subtype"] == "init" {
            self.followed = true;
        }
        if !matches!(frame["type"].as_str(), Some("assistant" | "result")) {
            return Ok(false);
        }
        // The run ended with its result; the process is closed after it. What
        // names the prompt still has to agree with that result.
        if !self.names_prompt(frame)
            && (self.followed
                || frame["type"] == "result" && super::provider_turns::of_background_work(frame))
        {
            return Ok(true);
        }
        if frame.kind() == Kind::Child {
            return Ok(true);
        }
        if frame["type"] == "result" {
            if frame["session_id"].as_str() != native
                || self
                    .prompt
                    .as_deref()
                    .is_none_or(|id| codec::prompt_match(frame, id) == Some(false))
            {
                return Err(codec::invalid().into());
            }
            if let Some(previous) = &self.terminal {
                if previous == &**frame {
                    return Ok(true);
                }
                return Err(
                    Failure::protocol("Claude reported contradictory terminal results.").into(),
                );
            }
            if frame["subtype"] == "success" && frame["is_error"] == false {
                self.resolve_answer(frame)?;
            }
            self.terminal = Some(Value::clone(frame));
        } else if frame["session_id"].as_str() == native
            && self
                .prompt
                .as_deref()
                .is_some_and(|id| codec::prompt_match(frame, id) != Some(false))
        {
            if let Some(failure) = assistant_error(&frame["error"]) {
                return Err(failure.into());
            }
            if frame["message"]["model"] != "<synthetic>"
                && !model
                    .zip(frame["message"]["model"].as_str())
                    .is_some_and(|(requested, reported)| model_matches(requested, reported))
            {
                return Err(model_mismatch(
                    model.unwrap_or("<missing>"),
                    frame["message"]["model"].as_str().unwrap_or("<invalid>"),
                )
                .into());
            }
            if frame["message"]["model"] != "<synthetic>" {
                if self.terminal.is_some() {
                    return Err(Failure::protocol(
                        "Claude sent an assistant message after the turn ended.",
                    )
                    .into());
                }
                self.observe_assistant(frame)?;
            }
        }
        Ok(false)
    }

    fn names_prompt(&self, frame: &Value) -> bool {
        self.prompt
            .as_deref()
            .is_some_and(|id| codec::prompt_match(frame, id) == Some(true))
    }

    fn observe_assistant(&mut self, frame: &Value) -> Result<()> {
        let content = frame["message"]["content"]
            .as_array()
            .ok_or_else(codec::invalid)?;
        if content
            .iter()
            .any(|block| block["type"] == "text" && !block["text"].is_string())
        {
            return Err(codec::invalid().into());
        }
        if super::events::provider_truncated(frame) {
            return Err(Failure::protocol("Claude reported a truncated assistant message.").into());
        }
        self.final_assistant = None;
        if let Some(text) = super::events::assistant_text(frame) {
            if frame["message"]["stop_reason"] != "tool_use"
                && !content.iter().any(|block| block["type"] == "tool_use")
            {
                self.final_assistant = Some(if text.truncated {
                    content
                        .iter()
                        .filter(|block| block["type"] == "text")
                        .filter_map(|block| block["text"].as_str())
                        .collect()
                } else {
                    text.text.clone()
                });
            }
            self.snapshot = Some(text.text);
        }
        Ok(())
    }

    fn resolve_answer(&mut self, frame: &Value) -> Result<()> {
        if super::events::provider_truncated(frame) {
            return Err(Failure::protocol("Claude reported a truncated terminal result.").into());
        }
        let previous = self.snapshot.as_deref().unwrap_or_default();
        let text = match frame.get("result") {
            Some(Value::String(text)) => text,
            None => self.final_assistant.as_deref().unwrap_or_default(),
            Some(_) => return Err(codec::invalid().into()),
        };
        if text != previous {
            self.answer_update = Some(text.to_owned());
        }
        Ok(())
    }
}

/// Check bounded shutdown output after stdin closes, before accepting the child exit.
pub(super) async fn drain(
    reader: &mut transport::Reader<BufReader<ChildOutput>, Value>,
    state: &mut Turn,
    native: Option<&str>,
    model: Option<&str>,
    usage: Option<UsageAuthority<'_>>,
    seen: &HashSet<String>,
    deadline: Instant,
) -> Result<()> {
    let mut bytes = 0;
    let mut frames = 0;
    let drained = timeout_at(deadline, async {
        while let Some(frame) = reader.next().await.map_err(read_failure)? {
            bytes += frame.to_string().len();
            frames += 1;
            if frames > CONTROL_QUEUE || bytes > 4 * 1024 * 1024 {
                return Err(codec::invalid().into());
            }
            let Some(frame) = Checked::of(frame, native, seen, false) else {
                continue;
            };
            if let Some(usage) = &usage {
                usage.observe(state, &frame).await?;
            }
            state.observe(&frame, native, model)?;
        }
        Ok(())
    })
    .await
    .unwrap_or_else(|_| Err(Failure::timeout().into()));
    if let Some(failure) = &state.failure {
        return Err(failure.clone().into());
    }
    drained
}
