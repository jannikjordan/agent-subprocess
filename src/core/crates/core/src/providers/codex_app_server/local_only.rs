//! The Codex text turn of "local calls only": an App Server thread without an
//! environment, whose prompt waits until Codex has reported its requirements,
//! configuration layers, settings, features and MCP servers. Everything a
//! report does not show as closed ends the run.

use super::held::{Call, HeldTurn, Rejected, Route};
use super::proof::{
    Servers, echoes, expected_config, no_requirements, pinned_features, reported, same_settings,
    server_names, switch_off_servers,
};
use super::rpc::{Message, RemoteError};
use super::store::verify_sqlite_home;
use crate::base::failure::Failure;
use crate::providers::Provider;
use crate::providers::{
    Launch, codex_app_server_launch, codex_local_only_settings, codex_required_features,
    codex_thread_features, recognized_error,
};
use crate::rules::local_only::refused;
use crate::run::run_usage::Totals;
use crate::system::claims::Store;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::canonicalize;
use std::path::{Component, Path, PathBuf};

const FUNCTION: &str = "This run";
/// One record of a text turn, or one page of a report.
const RECORD_LIMIT: usize = 8 * 1024 * 1024;
/// The settings that replace Codex's instructions or model list. Codex's
/// configuration file may hold them, and no flag takes them back.
const REPLACING: [&str; 6] = [
    "instructions",
    "developer_instructions",
    "compact_prompt",
    "experimental_compact_prompt_file",
    "model_instructions_file",
    "model_catalog_json",
];
/// The instruction files that Codex loads from its account folder.
const PERSONAL_FILES: [&str; 2] = ["AGENTS.md", "AGENTS.override.md"];

/// The App Server launch of the mode in the private folder `cwd`.
pub(crate) fn launch(cwd: &str) -> Launch {
    codex_app_server_launch(&codex_local_only_settings(cwd))
}

/// The chat of one run: thrown away, kept, or an earlier one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Chat {
    Ephemeral,
    Persistent,
    Resume(String),
}

/// What the route has to know of its run.
pub(crate) struct Run<'a> {
    pub(crate) chat: Chat,
    /// The private folder the thread works in.
    pub(crate) private: &'a str,
    /// The account folder of this call: its sessions and the person's own
    /// instruction files.
    pub(crate) account_folder: PathBuf,
    /// The environment the App Server starts with.
    pub(crate) environment: Vec<(OsString, OsString)>,
    /// The schema the answer has to match.
    pub(crate) output_schema: Option<Value>,
}

enum Step {
    Features,
    Servers(Servers),
    Ready,
}

pub(crate) struct LocalText {
    pinned: BTreeMap<String, bool>,
    config: Vec<(String, Value)>,
    private: String,
    account_folder: PathBuf,
    store: Store,
    environment: Vec<(OsString, OsString)>,
    output_schema: Option<Value>,
    /// The `sqlite_home` of the effective configuration.
    sqlite_home: Value,
    chat: Chat,
    /// The request that opened the thread, which later settings have to match.
    asked: Value,
    servers: Vec<String>,
    step: Step,
    thread: String,
    /// The totals a resumed thread reports before its turn.
    restored: Option<Totals>,
    /// The proof of an installed version, which gets no prompt.
    qualifies: bool,
}

/// The held turn of one run of the mode.
pub(crate) fn held_turn(
    plan: String,
    selection: (Option<&str>, Option<&str>),
    prompt: &str,
    run: Run<'_>,
) -> HeldTurn<LocalText> {
    HeldTurn::new(plan, selection, prompt, LocalText::new(run, false))
}

/// The proof of a version: the checks of a run's thread and no prompt. An
/// account that is signed out passes, and what the computer or the account set
/// up says nothing about the version.
pub(crate) fn qualification(private: &str, account_folder: PathBuf, environment: Vec<(OsString, OsString)>) -> HeldTurn<LocalText> {
    let chat = Chat::Ephemeral;
    let run = Run { chat, private, account_folder, environment, output_schema: None };
    HeldTurn::promptless(LocalText::new(run, true))
}

impl LocalText {
    fn new(run: Run<'_>, qualifies: bool) -> Self {
        let settings = codex_local_only_settings(run.private);
        Self {
            pinned: expected_features(&settings),
            config: expected_config(&settings),
            private: run.private.to_owned(),
            store: Store::new(Provider::Codex, Some(run.account_folder.clone())),
            account_folder: run.account_folder,
            environment: run.environment,
            output_schema: run.output_schema,
            sqlite_home: Value::Null,
            chat: run.chat,
            asked: Value::Null,
            servers: Vec::new(),
            step: Step::Features,
            thread: String::new(),
            restored: None,
            qualifies,
        }
    }
}

/// A report that does not show what the mode needs. The prompt stays back.
fn unproven() -> Failure {
    refused(FUNCTION, "Codex did not prove that everything is closed")
}

/// A report that contradicts the proof.
fn contradicted(rule: &str) -> Failure {
    refused(FUNCTION, rule).contradicting()
}

/// The pins of the launch and those only the thread carries: the report has
/// to agree with each of them that it lists.
fn expected_features(settings: &[String]) -> BTreeMap<String, bool> {
    let mut pinned = pinned_features(settings);
    let thread = codex_thread_features().filter_map(|key| Some(key.strip_prefix("features.")?.to_owned()));
    pinned.extend(thread.map(|name| (name, false)));
    pinned
}

/// Only the launch, the person's and the system's file, and a project layer
/// that Codex keeps off.
fn known_layers(reply: &Value) -> Result<(), Failure> {
    let layers = reply["layers"].as_array().filter(|layers| !layers.is_empty());
    let known = |layer: &Value| match layer["name"]["type"].as_str() {
        Some("sessionFlags" | "user" | "system") => true,
        Some("project") => layer["disabledReason"].as_str().is_some_and(|reason| !reason.is_empty()),
        _ => false,
    };
    match layers {
        Some(layers) if layers.iter().all(known) => Ok(()),
        Some(_) => Err(contradicted("Codex reports a configuration layer the mode does not know")),
        None => Err(unproven()),
    }
}

/// Whether `source` names one of the person's own instruction files: the file
/// directly in the account folder, or the file that such a link points to.
fn personal(source: &Path, account_folder: &Path) -> bool {
    let Ok(home) = canonicalize(account_folder) else {
        return false;
    };
    source.is_absolute() && PERSONAL_FILES.iter().any(|name| {
        let file = home.join(name);
        let direct = source.file_name() == Some(name.as_ref())
            && source.parent().is_some_and(|parent| canonicalize(parent).is_ok_and(|parent| parent == home));
        let linked = std::fs::symlink_metadata(&file).is_ok_and(|file| file.is_symlink())
            && canonicalize(&file).is_ok_and(|target| target == source);
        direct && std::fs::symlink_metadata(&file).is_ok() || linked
    })
}

/// Every instruction source is a personal file, and none is named twice.
fn own_instructions(opened: &Value, account_folder: &Path) -> Result<(), Failure> {
    let sources = opened["instructionSources"].as_array().ok_or_else(unproven)?;
    // By the file they mean, so that a link beside its target counts twice.
    let mut seen = HashSet::new();
    let own = sources.iter().all(|source| {
        source.as_str().is_some_and(|source| {
            personal(Path::new(source), account_folder)
                && canonicalize(source).is_ok_and(|file| seen.insert(file))
        })
    });
    let outside = "Codex loads instructions from outside the personal files of its account folder";
    if own { Ok(()) } else { Err(contradicted(outside)) }
}

/// Whether the file of a kept thread lies among the sessions of the account
/// folder. Codex may write it only later, so the deepest part that exists is
/// resolved.
fn among_sessions(path: &Value, account_folder: &Path) -> bool {
    let Some(path) = path.as_str().map(Path::new) else {
        return false;
    };
    let plain = path.is_absolute()
        && !path.components().any(|part| matches!(part, Component::ParentDir | Component::CurDir));
    let Ok(home) = canonicalize(account_folder) else {
        return false;
    };
    let sessions = home.join("sessions");
    let sessions = canonicalize(&sessions).unwrap_or(sessions);
    let resolved = path.ancestors().find_map(|existing| {
        let rest = path.strip_prefix(existing).ok()?;
        canonicalize(existing).ok().map(|existing| existing.join(rest))
    });
    plain && resolved.is_some_and(|path| path.starts_with(sessions))
}

/// What the model or a hook did, in any message about it.
fn activity(message: &Message) -> Option<Failure> {
    const TOOL: &str = "Codex used a tool";
    match message {
        Message::Request { method, .. } => {
            (method.starts_with("item/") || method.starts_with("mcpServer/")).then(|| contradicted(TOOL))
        }
        Message::Notification { method, params } => match method.as_str() {
            "hook/started" => Some(contradicted("Codex ran a hook")),
            "item/started" | "item/completed" => {
                match params.as_ref().and_then(|params| params["item"]["type"].as_str()) {
                    Some("userMessage" | "reasoning" | "agentMessage" | "contextCompaction") => None,
                    Some("hookPrompt") => Some(contradicted("Codex ran a hook")),
                    _ => Some(contradicted(TOOL)),
                }
            }
            method => {
                let answer = method.starts_with("item/agentMessage/") || method.starts_with("item/reasoning/");
                (method.starts_with("item/") && !answer).then(|| contradicted(TOOL))
            }
        },
        _ => None,
    }
}

impl LocalText {
    /// `contradiction` where the report shows something, else it only lacks
    /// the evidence. A run refuses both as a contradiction.
    fn failed(&self, contradiction: bool, rule: &str) -> Failure {
        if contradiction || !self.qualifies { contradicted(rule) } else { unproven() }
    }

    /// A refusal for what the computer or the account set up.
    fn of_the_computer(&self, failure: Failure) -> Failure {
        if self.qualifies { failure.not_contradicting() } else { failure }
    }

    /// Every pinned feature off, every other one that is on also on by
    /// default, and each switch the mode relies on listed.
    fn closed_features(&self, reply: &Value) -> Result<(), Failure> {
        const ON: &str = "a Codex feature is on that the mode does not allow";
        let rows = reply["data"].as_array()
            .filter(|_| reply.get("nextCursor").is_none_or(Value::is_null))
            .ok_or_else(unproven)?;
        let mut listed = BTreeMap::new();
        for row in rows {
            let name = row["name"].as_str().ok_or_else(unproven)?;
            let enabled = row["enabled"].as_bool().ok_or_else(unproven)?;
            match self.pinned.get(name) {
                Some(pin) if *pin != enabled => return Err(contradicted(ON)),
                None if enabled && !row["defaultEnabled"].as_bool().ok_or_else(unproven)? => {
                    return Err(self.of_the_computer(contradicted(ON)));
                }
                _ => {}
            }
            if listed.insert(name, enabled).is_some() {
                return Err(self.failed(false, ON));
            }
        }
        match codex_required_features().find(|name| !listed.contains_key(name)) {
            Some(name) => {
                let missing = refused(FUNCTION, &format!("Codex does not report the switch features.{name}"));
                // A complete list without the switch is a version that lacks it.
                Err(if self.qualifies { missing.contradicting() } else { missing })
            }
            None => Ok(()),
        }
    }

    /// Whether the thread reports everything its isolation is judged by.
    fn reports_the_thread(opened: &Value) -> bool {
        let thread = &opened["thread"];
        thread["id"].is_string()
            && thread["ephemeral"].is_boolean()
            && thread["environments"].is_array()
            && opened["modelProvider"].is_string()
            && opened["approvalPolicy"].is_string()
            && opened["sandbox"]["type"].is_string()
            && opened["instructionSources"].is_array()
    }

    fn servers_call(&self, cursor: Option<&str>) -> Call {
        Servers::call(&self.thread, cursor)
    }

    fn resumed(&self) -> Option<&str> {
        match &self.chat {
            Chat::Resume(id) => Some(id),
            _ => None,
        }
    }
}

impl Route for LocalText {
    const IMAGE_INPUT: bool = false;
    const NEEDS_IMAGES: bool = false;
    const CONFIRMS_DELIVERY: bool = true;

    fn promptless(&self) -> bool {
        self.qualifies
    }

    fn initialized(&mut self, reply: &Value) -> Result<(), Failure> {
        let home = reply["codexHome"].as_str().ok_or_else(unproven)?;
        self.store.verify_reported(Path::new(home))
    }

    fn screen(&self) -> Option<Call> {
        Some(Call("configRequirements/read", Value::Null))
    }

    fn screened(&mut self, reply: &Value) -> Result<(), Failure> {
        no_requirements(reply, FUNCTION).map_err(|failure| self.of_the_computer(failure))?;
        let home = canonicalize(&self.account_folder).map_err(|_| unproven())?;
        verify_sqlite_home(reply, &self.sqlite_home, &self.environment, Path::new(&self.private), &home)
    }

    fn premature(&self) -> Failure {
        contradicted("Codex answered before it had the prompt")
    }

    fn forbidden(&self, message: &Message) -> Option<Failure> {
        activity(message)
    }

    fn record_limit(&self) -> usize {
        RECORD_LIMIT
    }

    fn refused(&self, message: String) -> Failure {
        Failure::unsupported(format!("{message} The prompt was not sent."))
    }

    fn too_late(&self) -> Failure {
        unproven()
    }

    fn unrouted(&self) -> Failure {
        self.of_the_computer(contradicted("Codex does not route to the subscription"))
    }

    fn rejected(&self, request: Rejected, error: &RemoteError) -> Failure {
        if let Some(id) = self.resumed()
            && request == Rejected::Thread
            && let Some(failure) =
                crate::providers::missing_session_failure(crate::providers::Provider::Codex, &error.message, id)
        {
            return failure;
        }
        if self.qualifies && error.is_unknown_method() {
            return contradicted("Codex does not know a request that the proof needs");
        }
        recognized_error(&error.message)
            .filter(|failure| matches!(failure.code, "auth_required" | "quota_exceeded"))
            .unwrap_or_else(|| match request {
                Rejected::Turn => Failure::new("provider_error", "Codex rejected the prompt."),
                _ => unproven(),
            })
    }

    fn config_params(&self) -> Value {
        json!({"includeLayers":true, "cwd":self.private})
    }

    fn config(&mut self, reply: &Value) -> Result<(), Failure> {
        known_layers(reply).map_err(|failure| self.of_the_computer(failure))?;
        let config = &reply["config"];
        if !echoes(config, &self.config) {
            let differs = reported(config, &self.config);
            return Err(self.failed(differs, "a Codex setting is not effective"));
        }
        if REPLACING.iter().any(|key| !config[*key].is_null()) {
            return Err(self.of_the_computer(contradicted(
                "the Codex configuration replaces the instructions or the model list",
            )));
        }
        self.servers = server_names(config).ok_or_else(unproven)?;
        self.sqlite_home = config["sqlite_home"].clone();
        Ok(())
    }

    fn open_method(&self) -> &'static str {
        match self.chat {
            Chat::Resume(_) => "thread/resume",
            _ => "thread/start",
        }
    }

    fn thread_settings(&mut self, params: &mut Value) -> Option<Cow<'static, str>> {
        params["cwd"] = json!(self.private);
        params["serviceTier"] = Value::Null;
        params["config"]["tools"] =
            json!({"experimental_request_user_input":{"enabled":false}});
        for key in codex_thread_features() {
            params["config"][key] = json!(false);
        }
        switch_off_servers(params, &self.servers);
        if self.chat != Chat::Ephemeral {
            params["ephemeral"] = json!(false);
        }
        if let Chat::Resume(id) = &self.chat
            && let Some(params) = params.as_object_mut()
        {
            // A resume takes no environments and keeps its history to itself.
            params.remove("environments");
            params.remove("ephemeral");
            params.insert("threadId".to_owned(), json!(id));
            params.insert("excludeTurns".to_owned(), json!(true));
        }
        self.asked = params.clone();
        None
    }

    fn turn_settings(&self, params: &mut Value) {
        params["environments"] = json!([]);
        if let Some(schema) = &self.output_schema {
            params["outputSchema"] = schema.clone();
        }
    }

    fn kept_as_requested(&self, thread: &Value) -> bool {
        match &self.chat {
            Chat::Ephemeral => thread["ephemeral"] == true && thread["path"].is_null(),
            Chat::Persistent => {
                thread["ephemeral"] == false && among_sessions(&thread["path"], &self.account_folder)
            }
            Chat::Resume(id) => {
                thread["ephemeral"] == false
                    && among_sessions(&thread["path"], &self.account_folder)
                    && thread["id"] == *id
            }
        }
    }

    fn usage_baseline(&self) -> Option<Totals> {
        match self.chat {
            Chat::Resume(_) => self.restored,
            _ => Some(Totals::EMPTY_THREAD),
        }
    }

    fn attest(&self, opened: &Value) -> Result<(), Failure> {
        if self.qualifies && !Self::reports_the_thread(opened) {
            return Err(unproven());
        }
        if opened["thread"].get("environments") != Some(&json!([])) {
            return Err(contradicted("Codex opened the thread with an environment"));
        }
        own_instructions(opened, &self.account_folder)
            .map_err(|failure| self.of_the_computer(failure))?;
        let no_roots = opened.get("runtimeWorkspaceRoots")
            .is_none_or(|roots| roots.as_array().is_some_and(Vec::is_empty));
        // Asked for no tier, Codex may name the standard one.
        let standard_tier = opened.get("serviceTier").is_none_or(|tier| tier.is_null() || tier == "default");
        let closed = standard_tier
            && matches!(opened["sandbox"].get("networkAccess"), None | Some(Value::Bool(false)))
            && no_roots;
        if closed { Ok(()) } else { Err(self.other_settings()) }
    }

    fn other_settings(&self) -> Failure {
        contradicted("Codex opened the thread with other settings")
    }

    fn first_step(&mut self, thread: &str) -> Call {
        self.thread = thread.to_owned();
        Call("experimentalFeature/list", json!({"threadId":self.thread, "limit":1000}))
    }

    fn reply(&mut self, result: &Value) -> Result<Option<Call>, Failure> {
        match self.step {
            Step::Features => {
                self.closed_features(result)?;
                self.step = Step::Servers(Servers::default());
                Ok(Some(self.servers_call(None)))
            }
            Step::Servers(ref mut servers) => {
                let Some(next) = servers.page(result, &self.servers) else {
                    let on = result["data"].as_array().is_some_and(|rows| {
                        rows.iter().any(|row| row["runtimeStatus"].as_str().is_some_and(|status| status != "disabled"))
                    });
                    return Err(self.failed(on, "an MCP server is not disabled"));
                };
                match next {
                    Some(cursor) => Ok(Some(self.servers_call(Some(&cursor)))),
                    None => {
                        self.step = Step::Ready;
                        Ok(None)
                    }
                }
            }
            Step::Ready => Ok(None),
        }
    }

    fn ready(&self) -> bool {
        matches!(self.step, Step::Ready)
    }

    fn notification(
        &mut self,
        thread: &str,
        method: &str,
        params: &Value,
        released: bool,
    ) -> Result<(), Failure> {
        match method {
            "mcpServer/startupStatus/updated" if params["status"] != "disabled" => {
                Err(self.failed(params["status"].is_string(), "an MCP server is not disabled"))
            }
            "remoteControl/status/changed" if params["status"] != "disabled" => {
                Err(self.failed(params["status"].is_string(), "Codex reports remote control"))
            }
            "thread/settings/updated" if !same_settings(&params["threadSettings"], &self.asked) => {
                Err(contradicted("Codex changed the settings of the thread"))
            }
            // A resumed thread reports its usage before the turn, and nothing else of one.
            _ if !released && (method.starts_with("turn/") || method.starts_with("item/")) => {
                Err(contradicted("Codex started a turn before the checks"))
            }
            "thread/tokenUsage/updated" if !released && params["threadId"] == thread => {
                self.restored = Some(Totals::app_server(params));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Codex shortens a long chat itself. Every other kind of item but the
    /// messages and the reasoning was forbidden when it arrived.
    fn takes(&self, kind: Option<&str>) -> bool {
        kind == Some("contextCompaction")
    }
}
