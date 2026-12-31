//! The Codex text turn of "local calls only": an App Server thread without an
//! environment, whose prompt waits until Codex has reported its requirements,
//! configuration layers, settings, features and MCP servers. Everything a
//! report does not show as closed ends the run.

use super::held::{Call, HeldTurn, Rejected, Route};
use super::proof::{
    Servers, echoes, expected_config, pinned_features, same_settings, server_names,
    switch_off_servers,
};
use super::rpc::RemoteError;
use crate::base::failure::Failure;
use crate::providers::{Launch, codex_app_server_launch, codex_local_only_settings, recognized_error};
use crate::rules::local_only::refused;
use crate::run::run_usage::Totals;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const FUNCTION: &str = "This run";
/// One record of a text turn, or one page of a report.
const RECORD_LIMIT: usize = 8 * 1024 * 1024;
/// The pinned features the report must list, or the mode cannot tell that they
/// are off. Without `code_mode_host` the model's code tool answers every call
/// with a refusal and starts no process.
const REPORTED: [&str; 7] = [
    "apps", "code_mode_host", "daemon_auto_start", "hooks", "plugins", "remote_plugin", "shell_tool",
];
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
    /// The account folder, whose instruction files are the person's own.
    pub(crate) account_folder: PathBuf,
}

enum Step {
    Requirements,
    Features,
    Servers(Servers),
    Ready,
}

pub(crate) struct LocalText {
    pinned: BTreeMap<String, bool>,
    config: Vec<(String, Value)>,
    private: String,
    account_folder: PathBuf,
    chat: Chat,
    /// The request that opened the thread, which later settings have to match.
    asked: Value,
    servers: Vec<String>,
    step: Step,
    thread: String,
    /// The totals a resumed thread reports before its turn.
    restored: Option<Totals>,
}

/// The held turn of one run of the mode.
pub(crate) fn held_turn(
    plan: String,
    selection: (Option<&str>, Option<&str>),
    prompt: &str,
    run: Run<'_>,
) -> HeldTurn<LocalText> {
    let settings = codex_local_only_settings(run.private);
    HeldTurn::new(plan, selection, prompt, LocalText {
        pinned: pinned_features(&settings),
        config: expected_config(&settings),
        private: run.private.to_owned(),
        account_folder: run.account_folder,
        chat: run.chat,
        asked: Value::Null,
        servers: Vec::new(),
        step: Step::Requirements,
        thread: String::new(),
        restored: None,
    })
}

/// A report that does not show what the mode needs. The prompt stays back.
fn unproven() -> Failure {
    refused(FUNCTION, "Codex did not prove that everything is closed")
}

/// A report that contradicts the proof.
fn contradicted(rule: &str) -> Failure {
    refused(FUNCTION, rule).contradicting()
}

/// No requirement at all: any one could loosen or change what was proven.
fn no_requirements(reply: &Value) -> Result<(), Failure> {
    match reply.get("requirements") {
        Some(Value::Null) => Ok(()),
        Some(Value::Object(set)) if set.values().all(Value::is_null) => Ok(()),
        Some(Value::Object(_)) => {
            Err(contradicted("Codex reports managed requirements, which the mode does not accept"))
        }
        _ => Err(unproven()),
    }
}

/// Only the launch, the person's and the system's file, and a project layer
/// that Codex keeps off.
fn known_layers(reply: &Value) -> Result<(), Failure> {
    let layers = reply["layers"].as_array().filter(|layers| !layers.is_empty());
    let known = |layer: &Value| match layer["name"]["type"].as_str() {
        Some("sessionFlags" | "user" | "system") => true,
        Some("project") => layer["disabledReason"].is_string(),
        _ => false,
    };
    match layers {
        Some(layers) if layers.iter().all(known) => Ok(()),
        Some(_) => Err(contradicted("Codex reports a configuration layer the mode does not know")),
        None => Err(unproven()),
    }
}

/// Every pinned feature off, and every other one that is on also on by default.
fn closed_features(reply: &Value, pinned: &BTreeMap<String, bool>) -> Result<(), Failure> {
    let rows = reply["data"].as_array()
        .filter(|_| reply.get("nextCursor").is_none_or(Value::is_null))
        .ok_or_else(unproven)?;
    let mut listed = BTreeMap::new();
    for row in rows {
        let name = row["name"].as_str().ok_or_else(unproven)?;
        let enabled = row["enabled"].as_bool().ok_or_else(unproven)?;
        let allowed = match pinned.get(name) {
            Some(pin) => *pin == enabled,
            None => !enabled || row["defaultEnabled"].as_bool().ok_or_else(unproven)?,
        };
        if !allowed || listed.insert(name, enabled).is_some() {
            return Err(contradicted("a Codex feature is on that the mode does not allow"));
        }
    }
    if REPORTED.iter().all(|name| listed.contains_key(name)) { Ok(()) } else { Err(unproven()) }
}

/// Whether `source` is one of the person's instruction files of this account.
fn personal(source: &str, account_folder: &Path) -> bool {
    let Ok(source) = std::fs::canonicalize(source) else {
        return false;
    };
    PERSONAL_FILES.iter()
        .any(|name| std::fs::canonicalize(account_folder.join(name)).is_ok_and(|file| file == source))
}

impl LocalText {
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
        contradicted("Codex does not route to the subscription")
    }

    fn rejected(&self, request: Rejected, error: &RemoteError) -> Failure {
        if let Some(id) = self.resumed()
            && request == Rejected::Thread
            && let Some(failure) =
                crate::providers::missing_session_failure(crate::providers::Provider::Codex, &error.message, id)
        {
            return failure;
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
        known_layers(reply)?;
        let config = &reply["config"];
        if !echoes(config, &self.config) {
            return Err(contradicted("a Codex setting is not effective"));
        }
        if REPLACING.iter().any(|key| !config[*key].is_null()) {
            return Err(contradicted(
                "the Codex configuration replaces the instructions or the model list",
            ));
        }
        self.servers = server_names(config).ok_or_else(unproven)?;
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
    }

    fn kept_as_requested(&self, thread: &Value) -> bool {
        match &self.chat {
            Chat::Ephemeral => thread["ephemeral"] == true && thread["path"].is_null(),
            Chat::Persistent => thread["ephemeral"] == false && thread["path"].is_string(),
            Chat::Resume(id) => {
                thread["ephemeral"] == false && thread["path"].is_string() && thread["id"] == *id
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
        if opened["thread"].get("environments") != Some(&json!([])) {
            return Err(contradicted("Codex opened the thread with an environment"));
        }
        let sources = opened["instructionSources"].as_array().ok_or_else(unproven)?;
        let own = sources.iter().all(|source| {
            source.as_str().is_some_and(|source| personal(source, &self.account_folder))
        });
        if !own {
            return Err(contradicted(
                "Codex loads instructions from outside the personal files of its account folder",
            ));
        }
        let closed = matches!(opened.get("serviceTier"), None | Some(Value::Null))
            && matches!(opened["sandbox"].get("networkAccess"), None | Some(Value::Bool(false)))
            && opened["runtimeWorkspaceRoots"].as_array().is_none_or(Vec::is_empty);
        if closed { Ok(()) } else { Err(self.other_settings()) }
    }

    fn other_settings(&self) -> Failure {
        contradicted("Codex opened the thread with other settings")
    }

    fn first_step(&mut self, thread: &str) -> Call {
        self.thread = thread.to_owned();
        Call("configRequirements/read", Value::Null)
    }

    fn reply(&mut self, result: &Value) -> Result<Option<Call>, Failure> {
        match &mut self.step {
            Step::Requirements => {
                no_requirements(result)?;
                self.step = Step::Features;
                Ok(Some(Call("experimentalFeature/list", json!({"threadId":self.thread, "limit":1000}))))
            }
            Step::Features => {
                closed_features(result, &self.pinned)?;
                self.step = Step::Servers(Servers::default());
                Ok(Some(self.servers_call(None)))
            }
            Step::Servers(servers) => {
                let next = servers.page(result, &self.servers)
                    .ok_or_else(|| contradicted("an MCP server is not disabled"))?;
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
                Err(contradicted("an MCP server is not disabled"))
            }
            "remoteControl/status/changed" if params["status"] != "disabled" => {
                Err(contradicted("Codex reports remote control"))
            }
            "hook/started" => Err(contradicted("Codex started a hook")),
            "thread/settings/updated" if !same_settings(&params["threadSettings"], &self.asked) => {
                Err(contradicted("Codex changed the settings of the thread"))
            }
            "turn/started" if !released => {
                Err(contradicted("Codex started a turn before the checks"))
            }
            "thread/tokenUsage/updated" if !released && params["threadId"] == thread => {
                self.restored = Some(Totals::app_server(params));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Everything but the messages and the reasoning of the turn is looked at here.
    fn takes(&self, kind: Option<&str>) -> bool {
        !matches!(kind, Some("userMessage" | "reasoning" | "agentMessage"))
    }

    /// Codex shortens a long chat itself. A hook or a tool call was not proven.
    fn item(&mut self, _: &str, params: &Value, _: bool) -> Result<(), Failure> {
        match params["item"]["type"].as_str() {
            Some("contextCompaction") => Ok(()),
            Some("hookPrompt") => Err(contradicted("Codex ran a hook")),
            _ => Err(contradicted("Codex used a tool")),
        }
    }
}
