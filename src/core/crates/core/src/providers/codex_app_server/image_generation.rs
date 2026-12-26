//! Image generation on a thread without environments. User tools are switched
//! off and Codex confirms that before the prompt goes out. The image bytes
//! arrive in the item and are staged for the caller. Template images go into
//! the thread first, the way image input sends its images.

use super::adapter::typed_turn_failure;
use super::held::{Call, HeldTurn, Rejected, Route};
use super::images::{IMAGE_PINS, Images};
use super::rpc::RemoteError;
use crate::run::artifacts::Staging;
use crate::base::failure::Failure;
use crate::run::image_input::Image;
use crate::run::image_input::validator::{Media, OUTPUT, base64};
use crate::providers::{Launch, codex_app_server_launch, codex_image_generation_settings};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};

pub(crate) const TOOL: &str = "image_generation";
/// One record carries the image as base64.
pub(crate) const RECORD_LIMIT: usize = 48 * 1024 * 1024;
const MAX_IMAGES: usize = 10;
const MAX_TOTAL_BYTES: usize = 128 * 1024 * 1024;
/// Template images need Codex's raw events, and one of them can repeat every
/// image the run made.
const RAW_RECORD_LIMIT: usize = MAX_TOTAL_BYTES.div_ceil(3) * 4 + 16 * 1024 * 1024;
const RAW_ITEM: &str = "rawResponseItem/completed";
const MAX_STATUS_PAGES: usize = 20;
const TOOL_ITEM: &str = "imageGeneration";
/// The limits Codex names for images.
const IMAGE_LIMITS: [&str; 2] = ["image_gen", "imagegen_premium"];
const INSTRUCTIONS: &str = "Create the image the user asks for with the image generation tool. \
Create only what was asked. Use no other tool and ask nothing back.";

const NOT_SENT: &str = "The prompt was not sent.";

/// The App Server launch in the private folder `cwd`. Template images also
/// need the values that keep image input intact.
pub(crate) fn launch(cwd: &str, templates: bool) -> Launch {
    codex_app_server_launch(&run_settings(cwd, templates))
}

/// What the launch sets and Codex then has to report back.
fn run_settings(cwd: &str, templates: bool) -> Vec<String> {
    let mut settings = codex_image_generation_settings(cwd);
    if templates {
        settings.extend(IMAGE_PINS.map(str::to_owned));
    }
    settings
}

/// The features that Codex has to report, taken from the launch itself, so
/// that both cannot drift apart. `config_tools` cannot be pinned with `-c`.
fn expected_features(settings: &[String]) -> BTreeMap<String, bool> {
    settings.iter()
        .filter_map(|setting| setting.strip_prefix("features.")?.split_once('='))
        .map(|(name, value)| (name.to_owned(), value == "true"))
        .chain([("config_tools".to_owned(), false)])
        .collect()
}

/// Settings that `config/read` has to echo, taken from the launch like the
/// features. It does not report `log_dir`, and `projects` only holds the trust
/// of the private folder.
fn expected_config(settings: &[String]) -> Vec<(String, Value)> {
    settings.iter()
        .filter_map(|setting| setting.split_once('='))
        .filter(|(key, _)| !key.starts_with("features.") && !matches!(*key, "log_dir" | "projects"))
        .map(|(key, value)| (key.to_owned(), toml_literal(value)))
        .collect()
}

/// A value as the launch writes it: a literal string, or JSON.
fn toml_literal(value: &str) -> Value {
    match value.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')) {
        Some(text) => json!(text),
        None => serde_json::from_str(value).unwrap_or_else(|_| json!(value)),
    }
}

/// A failure of this tool, with the step that resolves it.
fn tool_failure(
    code: &'static str,
    reason: &'static str,
    remedy: &'static str,
    message: impl Into<String>,
) -> Failure {
    Failure::new(code, message).with_native_tool(TOOL, reason, remedy)
}

fn not_isolated(message: &str) -> Failure {
    tool_failure("unsupported_setting", "tools_not_isolated",
        "Check the Codex and managed configuration, or omit native_tools.", message)
}

fn missing_capability(message: impl Into<String>) -> Failure {
    tool_failure("unsupported_setting", "capability_missing",
        "Update Codex or choose a model with image input.", message)
}

fn request_failed() -> Failure {
    tool_failure("image_generation_failed", "request_failed",
        "Change the prompt or try again later.",
        "Codex could not create the image and gave no typed reason.")
}

fn no_image() -> Failure {
    tool_failure("image_generation_failed", "no_image", "Ask for an image in the prompt.",
        "Codex answered without creating an image.")
}

pub(crate) fn invalid_image() -> Failure {
    tool_failure("image_generation_failed", "invalid_image", "Run the request again.",
        "Codex returned an image outside the supported limits.")
}

pub(crate) fn artifact_write() -> Failure {
    tool_failure("image_generation_failed", "artifact_write",
        "Choose a writable artifact_dir with enough space.",
        "The image could not be saved in artifact_dir.")
}

/// Codex typed the limit, so its reset time is taken only if it is plausible.
fn image_limit(failure: &Value) -> Option<Failure> {
    if failure["type"] != "usageLimitExceeded"
        || !failure["limitId"].as_str().is_some_and(|id| IMAGE_LIMITS.contains(&id))
    {
        return None;
    }
    let resets_at = failure["resetsAt"].as_i64()
        // 2020 to 2100.
        .filter(|seconds| (1_577_836_800..4_102_444_800).contains(seconds))
        .and_then(|seconds| crate::base::time::from_timestamp(&json!(seconds)));
    Some(tool_failure("quota_exceeded", "image_limit", "Wait for the image limit to reset.",
        "The image limit of the subscription is used up.").with_resets_at(resets_at))
}

/// What the run still has to confirm before the prompt.
enum Step {
    Features,
    /// The cursors seen so far and the servers listed.
    Servers { cursors: HashSet<String>, listed: HashSet<(String, Option<String>)> },
    /// The template images are on their way into the thread.
    Templates,
    Ready,
}

pub(crate) struct Generation {
    features: BTreeMap<String, bool>,
    config: Vec<(String, Value)>,
    /// The `thread/start` that was sent, which later settings have to match.
    asked: Value,
    /// The MCP servers of the configuration, which the thread switches off.
    servers: Vec<String>,
    step: Step,
    thread: String,
    templates: Option<Images>,
    destination: PathBuf,
    staging: Option<Staging>,
    total_bytes: usize,
    /// Every image call, and a hash of its completed item once it has one.
    calls: HashMap<String, Option<u64>>,
    hasher: RandomState,
    limit: Option<Failure>,
    failed_call: bool,
    /// A defect that fails the run whatever else it produced.
    broken: Option<Failure>,
}

/// The held turn of one image generation run, which stages into `destination`.
pub(crate) fn held_turn(
    plan: String,
    selection: (Option<&str>, Option<&str>),
    prompt: &str,
    private: &str,
    destination: &Path,
    templates: Option<(&[Image], &[Media])>,
) -> HeldTurn<Generation> {
    let settings = run_settings(private, templates.is_some());
    HeldTurn::new(plan, selection, prompt, Generation {
        features: expected_features(&settings),
        config: expected_config(&settings),
        asked: Value::Null,
        servers: Vec::new(),
        step: Step::Features,
        thread: String::new(),
        templates: templates.map(|(images, media)| Images::new(images, media)),
        destination: destination.to_owned(),
        staging: None,
        total_bytes: 0,
        calls: HashMap::new(),
        hasher: RandomState::new(),
        limit: None,
        failed_call: false,
        broken: None,
    })
}

impl Generation {
    /// Whether a finished turn has images to publish.
    pub(crate) fn outcome(&mut self, staged: bool) -> Result<(), Failure> {
        if let Some(failure) = self.broken.take() {
            return Err(failure);
        }
        if staged {
            return Ok(());
        }
        Err(self.limit.take().unwrap_or_else(|| {
            if self.failed_call { request_failed() } else { no_image() }
        }))
    }

    /// The staged images, to publish or to remove.
    pub(crate) fn take_staging(&mut self) -> Option<Staging> {
        self.staging.take()
    }

    /// A settings notice may only repeat what was asked for. Codex always
    /// sends the approval policy, sandbox and model. It may omit the
    /// experimental environments and the effort, and add other fields.
    fn same_settings(&self, settings: &Value) -> bool {
        let sandbox = &settings["sandboxPolicy"];
        let optional = [
            ("environments", json!([])),
            ("effort", self.asked["config"]["model_reasoning_effort"].clone()),
        ];
        settings["approvalPolicy"] == "never"
            && settings["model"] == self.asked["model"]
            && settings["modelProvider"] == "openai"
            && sandbox["type"] == "readOnly"
            && matches!(sandbox.get("networkAccess"), None | Some(Value::Bool(false)))
            && optional.iter().all(|(key, value)| settings[*key].is_null() || &settings[*key] == value)
    }

    /// Note a call, within the number of images a run may make.
    fn register(&mut self, id: &str) -> Result<(), Failure> {
        if id.len() > 128 {
            return Err(Failure::protocol("Codex sent an invalid image call ID."));
        }
        if !self.calls.contains_key(id) && self.calls.len() == MAX_IMAGES {
            return Err(invalid_image());
        }
        self.calls.entry(id.to_owned()).or_default();
        Ok(())
    }

    fn server_page(&self, cursor: Option<&str>) -> Call {
        Call("mcpServerStatus/list", json!({
            "threadId":self.thread, "detail":"toolsAndAuthOnly", "cursor":cursor,
        }))
    }

    /// Every feature once, with the pinned value, and nothing else.
    fn check_features(&self, result: &Value) -> Result<(), Failure> {
        let rows = result["data"].as_array()
            .filter(|_| result.get("nextCursor").is_none_or(Value::is_null));
        let reported: Option<BTreeMap<String, bool>> = rows.and_then(|rows| {
            rows.iter()
                .map(|row| Some((row["name"].as_str()?.to_owned(), row["enabled"].as_bool()?)))
                .collect()
        });
        if reported.as_ref() != Some(&self.features)
            || rows.map(Vec::len) != Some(self.features.len())
        {
            return Err(not_isolated(
                "A Codex feature is not set as requested. The prompt was not sent."));
        }
        Ok(())
    }

    /// Every listed server has to be disabled. Returns the next page to read.
    fn check_servers(&mut self, result: &Value) -> Result<Option<Call>, Failure> {
        let refused = || not_isolated("An MCP server is not disabled. The prompt was not sent.");
        let Step::Servers { cursors, listed } = &mut self.step else {
            return Err(refused());
        };
        for row in result["data"].as_array().ok_or_else(refused)? {
            let environment = match row.get("environmentId") {
                None | Some(Value::Null) => None,
                Some(id) => Some(id.as_str().ok_or_else(refused)?.to_owned()),
            };
            let name = row["name"].as_str().ok_or_else(refused)?.to_owned();
            if row["runtimeStatus"] != "disabled" || !listed.insert((name, environment)) {
                return Err(refused());
            }
        }
        let next = match result.get("nextCursor") {
            Some(Value::Null) => {
                // A configured server that no page names was not confirmed.
                if !self.servers.iter().all(|name| listed.iter().any(|(listed, _)| listed == name)) {
                    return Err(refused());
                }
                return Ok(None);
            }
            Some(Value::String(next)) => next.clone(),
            _ => return Err(refused()),
        };
        // Every page but the last one was counted when its cursor arrived.
        if cursors.len() + 1 >= MAX_STATUS_PAGES || !cursors.insert(next.clone()) {
            return Err(refused());
        }
        Ok(Some(self.server_page(Some(&next))))
    }

    /// One completed image call. A repeated completion has to be the same, and
    /// after the turn nothing else is accepted.
    fn completed_call(&mut self, id: &str, item: &Value, finished: bool) -> Result<(), Failure> {
        self.register(id)?;
        let seen = self.hasher.hash_one(item.to_string());
        match self.calls.insert(id.to_owned(), Some(seen)) {
            Some(Some(earlier)) if earlier == seen => return Ok(()),
            Some(Some(_)) => {
                return Err(Failure::protocol("Codex changed a completed image call."));
            }
            _ => {}
        }
        if finished {
            return Err(Failure::protocol("Codex sent an image after the turn ended."));
        }
        match item["status"].as_str() {
            Some("completed") => self.stage(item),
            Some("failed") => {
                self.failed_call = true;
                if self.limit.is_none() {
                    self.limit = image_limit(&item["failure"]);
                }
                Ok(())
            }
            _ => Err(Failure::protocol("Codex returned an unknown image status.")),
        }
    }

    /// Decode the image into the staging folder. A reported path is never used.
    fn stage(&mut self, item: &Value) -> Result<(), Failure> {
        let data = item["result"].as_str()
            .filter(|_| item["fileId"].is_null())
            .filter(|data| data.len() <= OUTPUT.max_bytes.div_ceil(3) * 4)
            .and_then(base64)
            .filter(|data| data.len() <= OUTPUT.max_bytes);
        let Some(data) = data else {
            self.broken.get_or_insert_with(invalid_image);
            return Ok(());
        };
        self.total_bytes += data.len();
        if self.total_bytes > MAX_TOTAL_BYTES {
            return Err(invalid_image());
        }
        let staging = match &mut self.staging {
            Some(staging) => staging,
            none => none.insert(Staging::create(&self.destination).map_err(|_| artifact_write())?),
        };
        staging.add_png(&data).map_err(|_| artifact_write())
    }
}

impl Route for Generation {
    const IMAGE_INPUT: bool = false;

    fn record_limit(&self) -> usize {
        if self.templates.is_some() { RAW_RECORD_LIMIT } else { RECORD_LIMIT }
    }

    fn refused(&self, message: String) -> Failure {
        missing_capability(format!("{message} {NOT_SENT}"))
    }

    fn too_late(&self) -> Failure {
        match &self.templates {
            Some(templates) => templates.too_late(),
            None => missing_capability("Codex was not ready in time. The prompt was not sent."),
        }
    }

    fn rejected(&self, request: Rejected, _: &RemoteError) -> Failure {
        match request {
            Rejected::Turn => Failure::new("provider_error", "Codex rejected the prompt."),
            _ => missing_capability("Codex rejected a startup request. The prompt was not sent."),
        }
    }

    fn config(&mut self, config: &Value) -> Result<(), Failure> {
        if !self.config.iter().all(|(key, value)| {
            key.split('.').try_fold(config, |table, part| table.get(part)) == Some(value)
        }) {
            return Err(not_isolated("A Codex setting is not effective. The prompt was not sent."));
        }
        self.servers = match &config["mcp_servers"] {
            Value::Null => Vec::new(),
            Value::Object(servers) => servers.keys().cloned().collect(),
            _ => return Err(missing_capability(
                "Codex returned an invalid configuration. The prompt was not sent.")),
        };
        Ok(())
    }

    fn unrouted(&self) -> Failure {
        not_isolated("Codex does not route to the subscription. The prompt was not sent.")
    }

    fn bad_catalog(&self) -> Failure {
        missing_capability("Codex returned an invalid model list. The prompt was not sent.")
    }

    fn thread_settings(&mut self, params: &mut Value) -> Cow<'static, str> {
        params["config"]["tools"] = json!({
            "image_generation":{"storage":"workspace"},
            "experimental_request_user_input":{"enabled":false},
        });
        // Nested objects, never dotted keys, and nothing that replaces a whole
        // table of the launch.
        if !self.servers.is_empty() {
            params["config"]["mcp_servers"] = Value::Object(self.servers.iter()
                .map(|name| (name.clone(), json!({"enabled":false})))
                .collect::<Map<_, _>>());
        }
        let Some(templates) = &self.templates else {
            self.asked = params.clone();
            return INSTRUCTIONS.into();
        };
        params["experimentalRawEvents"] = json!(true);
        self.asked = params.clone();
        let count = templates.count();
        format!("{INSTRUCTIONS} The conversation holds exactly {count} template images. \
            Pass num_last_images_to_include={count} to the image generation tool.").into()
    }

    fn attest(&self, opened: &Value) -> Result<(), Failure> {
        let thread = &opened["thread"];
        if thread["environments"] != json!([]) || thread.get("path") != Some(&Value::Null) {
            return Err(self.other_settings());
        }
        Ok(())
    }

    fn other_settings(&self) -> Failure {
        not_isolated("Codex opened the image session with other settings. The prompt was not sent.")
    }

    fn first_step(&mut self, thread: &str) -> Call {
        self.thread = thread.to_owned();
        let names: Vec<_> = self.features.keys().collect();
        Call("experimentalFeature/list", json!({"threadId":thread, "names":names, "limit":100}))
    }

    fn reply(&mut self, result: &Value) -> Result<Option<Call>, Failure> {
        if matches!(self.step, Step::Features) {
            self.check_features(result)?;
            self.step = Step::Servers { cursors: HashSet::new(), listed: HashSet::new() };
            return Ok(Some(self.server_page(None)));
        }
        if matches!(self.step, Step::Templates) {
            self.step = Step::Ready;
            return match &mut self.templates {
                Some(templates) => templates.reply(result),
                None => Ok(None),
            };
        }
        let next = self.check_servers(result)?;
        if next.is_some() {
            return Ok(next);
        }
        // The images go only into a thread that passed every check.
        match &mut self.templates {
            Some(templates) => {
                self.step = Step::Templates;
                Ok(Some(templates.first_step(&self.thread)))
            }
            None => {
                self.step = Step::Ready;
                Ok(None)
            }
        }
    }

    fn ready(&self) -> bool {
        matches!(self.step, Step::Ready) && self.templates.as_ref().is_none_or(Images::ready)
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
                Err(not_isolated(if released {
                    "An MCP server started during the image run."
                } else {
                    "An MCP server is not disabled. The prompt was not sent."
                }))
            }
            "thread/settings/updated" if !self.same_settings(&params["threadSettings"]) => {
                Err(not_isolated(if released {
                    "Codex changed the settings of the image run."
                } else {
                    "Codex changed the thread settings. The prompt was not sent."
                }))
            }
            "turn/started" if !released => Err(not_isolated(
                "Codex started a turn before the checks. The prompt was not sent.")),
            _ => match &mut self.templates {
                Some(templates) => templates.notification(thread, method, params, released),
                None => Ok(()),
            },
        }
    }

    /// Raw events repeat every tool result. They never carry an image of this
    /// run, so their content is skipped.
    fn unread(&self, record: &[u8]) -> bool {
        #[derive(Deserialize)]
        struct Head {
            method: Option<String>,
            id: Option<IgnoredAny>,
        }
        self.templates.is_some()
            && serde_json::from_slice::<Head>(record).is_ok_and(|head| {
                head.id.is_none() && head.method.as_deref() == Some(RAW_ITEM)
            })
    }

    fn takes(&self, kind: Option<&str>) -> bool {
        kind == Some(TOOL_ITEM)
    }

    fn item(&mut self, method: &str, params: &Value, finished: bool) -> Result<(), Failure> {
        let item = &params["item"];
        let id = item["id"].as_str().filter(|id| !id.is_empty())
            .ok_or_else(|| Failure::protocol("Codex sent an image call without an ID."))?;
        if method == "item/completed" {
            return self.completed_call(id, item, finished);
        }
        if finished || item["status"] != "in_progress" {
            return Err(Failure::protocol("Codex started an image call with another status."));
        }
        self.register(id)
    }

    /// A message sent while working is no part of the answer.
    fn side_message(&self, item: &Value) -> bool {
        item["type"] == "agentMessage" && item["delivery"] == "async"
    }

    fn turn_error(&self, error: &Value) -> Option<Failure> {
        typed_turn_failure(error)
    }

    fn completed(&mut self) -> Result<(), Failure> {
        if self.calls.values().any(Option::is_none) {
            return Err(Failure::protocol("Codex ended the turn with an open image call."));
        }
        Ok(())
    }
}

/// What the thread has to report, written by hand: a pin that drops out of the
/// launch fails the tests instead of dropping out of the check.
#[cfg(test)]
pub(crate) const MANDATORY_FEATURES: [(&str, bool); 28] = [
    ("api_key_model_discovery", false),
    ("apply_patch_freeform", false),
    ("apps", false),
    ("browser_use", false),
    ("code_mode", false),
    ("computer_use", false),
    ("config_tools", false),
    ("defer_image_generation", false),
    ("exec_permission_approvals", false),
    ("executor_capability_discovery_v2", false),
    ("fast_mode", false),
    ("goals", false),
    ("hooks", false),
    ("image_generation", true),
    ("image_generation_animation", false),
    ("memories", false),
    ("multi_agent", false),
    ("multi_agent_v2", false),
    ("omit_app_server_notification_media", false),
    ("plugins", false),
    ("remote_control", false),
    ("request_permissions_tool", false),
    ("shell_snapshot", false),
    ("shell_tool", false),
    ("skill_mcp_dependency_install", false),
    ("sleep_tool", false),
    ("ultrafast_mode", false),
    ("view_image", false),
];

/// What `config/read` has to echo, written by hand as `key=JSON`.
#[cfg(test)]
pub(crate) const MANDATORY_CONFIG: [(&str, &str); 18] = [
    ("approval_policy", r#""never""#),
    ("model_provider", r#""openai""#),
    ("chatgpt_base_url", r#""https://chatgpt.com/backend-api/""#),
    ("openai_base_url", r#""""#),
    ("cli_auth_credentials_store", r#""auto""#),
    ("check_for_update_on_startup", "false"),
    ("analytics.enabled", "false"),
    ("feedback.enabled", "false"),
    ("otel.exporter", r#""none""#),
    ("otel.trace_exporter", r#""none""#),
    ("otel.metrics_exporter", r#""none""#),
    ("web_search", r#""disabled""#),
    ("project_doc_max_bytes", "0"),
    ("project_root_markers", "[]"),
    ("agents.enabled", "false"),
    ("skills.include_instructions", "false"),
    ("cloud.skills.enabled", "false"),
    ("notify", "[]"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> Generation {
        let folder = std::path::Path::new("unused");
        held_turn("plus".into(), (None, None), "", "/private", folder, None).route
    }

    /// The configuration as Codex echoes it, built from the hand-written list.
    pub(crate) fn echoed() -> Value {
        let mut config = json!({});
        for (key, value) in MANDATORY_CONFIG.iter() {
            let mut entry = &mut config;
            for part in key.split('.') {
                entry = &mut entry[part];
            }
            *entry = serde_json::from_str(value).unwrap();
        }
        config
    }

    fn report(features: &[(&str, bool)]) -> Value {
        json!({"data":features.iter().map(|(name, enabled)| json!({"name":name, "enabled":enabled}))
            .collect::<Vec<_>>(), "nextCursor":null})
    }

    #[test]
    fn every_mandatory_pin_and_feature_is_checked() {
        let mut route = route();
        assert!(route.check_features(&report(&MANDATORY_FEATURES)).is_ok());
        for index in 0..MANDATORY_FEATURES.len() {
            let mut features = MANDATORY_FEATURES;
            features[index].1 = !features[index].1;
            assert!(route.check_features(&report(&features)).is_err(), "{}", features[index].0);
        }
        assert!(route.config(&echoed()).is_ok());
        for (key, _) in MANDATORY_CONFIG.iter() {
            let pointer = format!("/{}", key.replace('.', "/"));
            let mut config = echoed();
            *config.pointer_mut(&pointer).unwrap() = json!("other");
            assert!(route.config(&config).is_err(), "{key}");
            let (parent, name) = pointer.rsplit_once('/').unwrap();
            let mut config = echoed();
            config.pointer_mut(parent).unwrap().as_object_mut().unwrap().remove(name);
            assert!(route.config(&config).is_err(), "{key} missing");
        }
    }

    #[test]
    fn the_checks_cover_the_launch_and_nothing_else() {
        let settings = codex_image_generation_settings("/private");
        assert_eq!(expected_features(&settings), MANDATORY_FEATURES.iter()
            .map(|(name, value)| ((*name).to_owned(), *value)).collect());
        let mut checked: Vec<_> = expected_config(&settings).into_iter().map(|(key, _)| key).collect();
        let mut mandatory: Vec<_> = MANDATORY_CONFIG.iter().map(|(key, _)| (*key).to_owned()).collect();
        checked.sort();
        mandatory.sort();
        assert_eq!(checked, mandatory);
    }

    #[test]
    fn one_image_has_a_byte_limit() {
        let folder = crate::system::platform::TemporaryDirectory::for_test();
        for (bytes, accepted) in [(OUTPUT.max_bytes, true), (OUTPUT.max_bytes + 1, false)] {
            let mut route = held_turn("plus".into(), (None, None), "", "/private", folder.path(), None).route;
            // Zero bytes, encoded.
            let mut data = "A".repeat(bytes / 3 * 4);
            data.push_str(["", "AA==", "AAA="][bytes % 3]);
            assert!(route.stage(&json!({"result":data})).is_ok());
            assert_eq!(route.broken.is_none(), accepted, "{bytes}");
        }
    }

    #[test]
    fn the_images_of_a_run_share_one_byte_limit() {
        let folder = crate::system::platform::TemporaryDirectory::for_test();
        let mut route = held_turn("plus".into(), (None, None), "", "/private", folder.path(), None).route;
        route.total_bytes = MAX_TOTAL_BYTES - 3;
        let image = json!({"result":"AAAA"});
        assert!(route.stage(&image).is_ok());
        assert_eq!(route.stage(&image).unwrap_err().reason(), invalid_image().reason());
    }
}
