//! Claude ordinary sources. Managed policy is deliberately never opened.

use super::*;
use crate::providers::split_variant;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

// Order is part of the redacted refusal contract, independent of JSON key order.
pub(crate) const REFUSED: &str = "apiKeyHelper awsAuthRefresh awsCredentialExport gcpAuthRefresh modelOverrides
forceLoginMethod forceLoginOrgUUID fastMode env customHeadersHelper
otelHeadersHelper forceLoginGatewayUrl allowedAdminConsoleOrgUUIDs allowedProviders allowNestedModelAccessUnderForceLogin
enforceAnthropicSignIn gatewayInternalNetworks inferenceIdpOidc attributionProject attributionProjectPolicy
feedbackDrafts feedbackSurveyRate processWrapper";
pub(super) const REDIRECTIONS: &str = "config configDir configFile configPath configRoot
profile profiles include includes extends
settingsFile settingsSources policyHelper";
// Compatible native preferences retain their original nested freedom.
pub(super) const COMPATIBLE: &str = "$schema advisorModel agent agentPushNotifEnabled allowAllClaudeAiMcps allowClaudeInChromeWithManagedMcp
allowedChannelPlugins allowedHttpHookUrls allowedMcpServers allowManagedHooksOnly allowManagedMcpServersOnly
allowManagedPermissionRulesOnly alwaysThinkingEnabled askUserQuestionTimeout appendPlugins attribution
autoCompactEnabled autoCompactWindow autoConnectIde autoContinueAtUsageLimit autoInstallIdeExtension
autoMemoryDirectory autoMemoryEnabled autoMode autoScrollEnabled autoUpdatesChannel availableModels
availableModelsMatch awaySummaryEnabled axScreenReader bashEditDiffEnabled bashOutputMaxChars blockedMarketplaces
browserExternalPageTools channelsEnabled claudeInChromeDefaultEnabled claudeMd claudeMdExcludes cleanupPeriodDays
companyAnnouncements copyFullResponse copyOnSelect crossSessionInbound defaultShell defaultToAgentsView
deniedMcpServers deniedModels desktopMcpServersListScope desktopSessionCleanupPeriodDays dialogExpiry diffTool
disableAgentView disableAllHooks disableArtifact disableAutoMode disableBrowserExternalNavigation disableBundledSkills
disableClaudeAiConnectors disableCommandPluginSources disableDeepLinkRegistration disableDesktopLocalSessions
disableDirectMcpSkills disabledMcpjsonServers disableMobileSimulatorTools disableRemoteControl disableRemotePreviewScripts
disableSideloadFlags disableSkillShellExecution disableWindowsBashCommandSplit disableWorkflows editorMode effortLevel
emojiCompletionEnabled enableAllProjectMcpServers enableArtifact enabledMcpjsonServers enabledPlugins enableWorkflows
enforceAvailableModels externalEditorContext extraKnownMarketplaces fallbackModel fastModePerSessionOptIn
fileCheckpointingEnabled fileSuggestion footerLinksRegexes forceRemoteSettingsRefresh hooks httpHookAllowedEnvVars
idleCompaction includeCoAuthoredBy includeGitInstructions inputNeededNotifEnabled isolatePeerMachines keybindingFlavor
language leftArrowOpensAgents managedMcpServers managedSourcesBehavior maxEffortLevel maxProseWidth minimumVersion
model modelPicker modelPricing modelSettings outputStyle parentSettingsBehavior permissionExplainerEnabled permissions
plansDirectory pluginConfigs pluginSuggestionMarketplaces pluginTrustMessage precomputeCompactionEnabled
preferredNotifChannel prefersReducedMotion prependPlugins promptCacheTtl promptSuggestionEnabled
prStatusFooterEnabled prUrlTemplate remote remoteControlAtStartup requiredMaximumVersion requiredMinimumVersion
respectGitignore respondToBashCommands sandbox showClearContextOnPlanAccept showThinkingSummaries showTurnDuration
skillListingBudgetFraction skillListingMaxDescChars skillOverrides skipAutoPermissionPrompt skipDangerousModePermissionPrompt
skipWebFetchPreflight spellcheck spinnerTipsEnabled spinnerTipsOverride spinnerVerbs sshConfigs sshHostAllowlist
sshHostCommands statusLine strictKnownMarketplaces strictPluginOnlyCustomization subagentPromptCacheTtl switchModelsOnFlag
syncClaudeAiPlugins syncClaudeAiSkills syntaxHighlightingDisabled taskOutputMaxChars teammateDefaultModel teammateMode
terminalProgressBarEnabled terminalTitleFromRename theme timeFormat timeZone tui ultracode useAutoModeDuringPlan
verbose viewMode vimInsertModeRemaps voice voiceEnabled wheelScrollAccelerationEnabled workflowKeywordTriggerEnabled
workflowSizeGuideline worktree wslInheritsWindowsSettings mcpServers gitInstructions additionalMarketplaces allowedMarketplaces";

// Slash paths: * matches one map key/array element; ** matches any depth; | joins alternatives.
const NESTED: &str = "sandbox/credentials sandbox.credentials
sandbox/network/httpProxyPort|socksProxyPort|tlsTerminate sandbox.network.routing
pluginConfigs/*/options/* pluginConfigs.*.options.*
pluginConfigs/*/mcpServers/* pluginConfigs.*.mcpServers.*
extraKnownMarketplaces|additionalMarketplaces|strictKnownMarketplaces|allowedMarketplaces/*/**/headers|headersHelper|command|args|env marketplace.auth
mcpServers|managedMcpServers/*/url|headers|headersHelper|env|oauth mcpServers.*.auth
sshConfigs|sshHostCommands/*/sshIdentityFile|sshHost|command ssh.*.routing";
fn path_present(value: &Value, path: &[&str]) -> bool {
    let Some((head, tail)) = path.split_first() else {
        return true;
    };
    let children: Vec<_> = match value {
        Value::Object(map) => map.values().collect(),
        Value::Array(array) => array.iter().collect(),
        _ => vec![],
    };
    match *head {
        "**" => path_present(value, tail) || children.iter().any(|v| path_present(v, path)),
        "*" => children.iter().any(|v| path_present(v, tail)),
        keys => keys
            .split('|')
            .any(|key| value.get(key).is_some_and(|v| path_present(v, tail))),
    }
}

struct Node<'a> {
    depth: usize,
    entries: &'a mut usize,
}
impl<'de> DeserializeSeed<'de> for Node<'_> {
    type Value = Value;
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Value, D::Error> {
        if self.depth > 32 || *self.entries >= 16_384 {
            return Err(de::Error::custom("limit"));
        }
        *self.entries += 1;
        deserializer.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Node<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("bounded JSON")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Value, A::Error> {
        let mut result = Map::new();
        loop {
            if *self.entries >= 16_384 {
                return Err(de::Error::custom("limit"));
            }
            let Some(key) = map.next_key::<String>()? else {
                break;
            };
            if result.contains_key(&key) {
                return Err(de::Error::custom("duplicate"));
            }
            *self.entries += 1;
            let value = map.next_value_seed(Node {
                depth: self.depth + 1,
                entries: self.entries,
            })?;
            result.insert(key, value);
        }
        Ok(Value::Object(result))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Value, A::Error> {
        let mut result = vec![];
        while let Some(value) = seq.next_element_seed(Node {
            depth: self.depth + 1,
            entries: self.entries,
        })? {
            result.push(value);
        }
        Ok(Value::Array(result))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Value, E> {
        Ok(Value::String(value.into()))
    }
    fn visit_string<E: de::Error>(self, value: String) -> std::result::Result<Value, E> {
        Ok(Value::String(value))
    }
    fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Value, E> {
        Ok(Value::Bool(value))
    }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Value, E> {
        Ok(value.into())
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Value, E> {
        Ok(value.into())
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Value, E> {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("number"))
    }
}

/// Parse bounded JSON with duplicate decoded keys rejected at every depth.
pub(crate) fn parse(bytes: &[u8]) -> Result<Map<String, Value>> {
    let bad = || refusal(Provider::Claude, Refusal::Unsafe);
    if bytes.len() > MAX_FILE {
        return Err(bad());
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = Node {
        depth: 0,
        entries: &mut 0,
    }
    .deserialize(&mut deserializer)
    .map_err(|_| bad())?;
    deserializer.end().map_err(|_| bad())?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(bad()),
    }
}

/// Refuse the first ordinary source/key; never merge it with managed policy.
pub(crate) fn settings(bytes: &[u8], source: Source) -> Result<()> {
    let object = parse(bytes)?;
    if REDIRECTIONS
        .split_ascii_whitespace()
        .any(|key| object.contains_key(key))
    {
        return Err(refusal(Provider::Claude, Refusal::Federation));
    }
    for key in REFUSED.split_ascii_whitespace() {
        if let Some(value) = object.get(key) {
            let allowed = match key {
                "fastMode" => value == &Value::Bool(false),
                "env" => true,
                _ => false,
            };
            if !allowed {
                return Err(risky(Provider::Claude, source, key));
            }
        }
    }
    let value = Value::Object(object.clone());
    for row in NESTED.lines() {
        let (pattern, label) = row.split_once(' ').expect("constant path and label");
        if path_present(&value, &pattern.split('/').collect::<Vec<_>>()) {
            return Err(risky(Provider::Claude, source, label));
        }
    }
    if object.keys().any(|key| {
        !COMPATIBLE
            .split_ascii_whitespace()
            .chain(REFUSED.split_ascii_whitespace())
            .any(|known| known == key)
    }) {
        return Err(risky(Provider::Claude, source, "unverified_setting"));
    }
    validate_guarantees(&object, source)?;
    if let Some(env) = object.get("env").and_then(Value::as_object) {
        for (key, value) in env {
            let text = value.as_str().unwrap_or("");
            let boolean = matches!(
                text.to_ascii_lowercase().as_str(),
                "0" | "1" | "true" | "false" | "yes" | "no" | "on" | "off"
            );
            let allowed = match key.as_str() {
                "CLAUDE_CODE_DISABLE_TERMINAL_TITLE" | "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS" => {
                    boolean
                }
                "DO_NOT_TRACK" => matches!(
                    text.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                ),
                "DISABLE_TELEMETRY"
                | "DISABLE_ERROR_REPORTING"
                | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" => !text.is_empty(),
                _ => false,
            };
            if !allowed {
                let label: String = key
                    .chars()
                    .take(128)
                    .flat_map(char::escape_default)
                    .collect();
                return Err(risky(Provider::Claude, source, &format!("env.{label}")));
            }
        }
    }
    Ok(())
}

/// Validate only fields used to enforce or attest the configured-run contract.
fn validate_guarantees(object: &Map<String, Value>, source: Source) -> Result<()> {
    let bad = |key| risky(Provider::Claude, source, key);
    for (key, value) in object {
        let valid = match key.as_str() {
            "env" => value
                .as_object()
                .is_some_and(|env| env.values().all(Value::is_string)),
            "model" => value.as_str().is_some_and(|v| !v.is_empty()),
            "effortLevel" => effort_rank(value, false).is_some(),
            "maxEffortLevel" => effort_rank(value, true).is_some(),
            "switchModelsOnFlag" => value.is_boolean(),
            "permissions" => value.as_object().is_some_and(|v| {
                v.get("defaultMode").is_none_or(|v| {
                    v.as_str().is_some_and(|v| {
                        matches!(
                            v,
                            "default"
                                | "manual"
                                | "acceptEdits"
                                | "plan"
                                | "auto"
                                | "dontAsk"
                                | "bypassPermissions"
                        )
                    })
                })
            }),
            "modelSettings" => value.as_object().is_some_and(|models| {
                models.values().all(|v| {
                    v.as_object().is_some_and(|v| {
                        v.get("maxEffortLevel")
                            .is_none_or(|v| effort_rank(v, true).is_some())
                            && v.get("effortLevel")
                                .is_none_or(|v| effort_rank(v, false).is_some())
                    })
                })
            }),
            _ => true,
        };
        if !valid {
            return Err(bad(key));
        }
    }
    Ok(())
}

fn effort_rank(value: &Value, cap: bool) -> Option<usize> {
    match value.as_str()? {
        "low" => Some(0),
        "medium" => Some(1),
        "high" => Some(2),
        "xhigh" => Some(3),
        "max" if cap => Some(4),
        _ => None,
    }
}

// Native model settings match canonical IDs, aliases, context suffixes and dated
// snapshots. Distinct versions cannot impose caps on each other.
fn model_key(model: &str) -> &str {
    let (base, _) = split_variant(model);
    if let Some((base, date)) = base
        .rsplit_once('-')
        .filter(|_| base.starts_with("claude-"))
    {
        if date.len() == 8 && date.bytes().all(|c| c.is_ascii_digit()) {
            return base;
        }
    }
    base
}

/// What the CLI's model list says about short names. No name is known here.
#[derive(Default)]
pub(crate) struct ShortNames {
    /// Selector to ID, once the list was read.
    listed: Option<HashMap<String, String>>,
    /// A refusal depends on a short name that the list could explain.
    wanted: AtomicBool,
}

impl ShortNames {
    pub(crate) fn listed(listed: HashMap<String, String>) -> Self {
        Self { listed: Some(listed), ..Default::default() }
    }

    pub(crate) fn wanted(&self) -> bool {
        self.wanted.load(Ordering::Relaxed)
    }

    /// The full ID a name stands for, if it is one or the list explains it.
    fn id<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        let full = |id: &&str| id.starts_with("claude-");
        if full(&name) {
            return Some(name);
        }
        let listed = self.listed.as_ref()?;
        listed
            .get(name)
            .or_else(|| listed.get(split_variant(name).0))
            .map(String::as_str)
            .filter(full)
    }

    /// Ask for the list if it was not read and `name` is a short name.
    fn want(&self, name: &str) {
        if self.listed.is_none() && !name.starts_with("claude-") {
            self.wanted.store(true, Ordering::Relaxed);
        }
    }
}

/// Refuse possible explicit-effort downgrades before any native process starts.
pub(crate) fn effort_caps(
    object: &Map<String, Value>,
    model: Option<&str>,
    effort: Option<&str>,
    source: Source,
    names: &ShortNames,
) -> Result<()> {
    let Some(wanted) = effort.and_then(|v| effort_rank(&Value::String(v.into()), true)) else {
        return Ok(());
    };
    let too_low = |v: &Value| effort_rank(v, true).is_none_or(|cap| cap < wanted);
    let global = object.get("maxEffortLevel");
    let models = object.get("modelSettings").and_then(Value::as_object);
    let mut exact = Vec::new();
    let mut ambiguous = Vec::new();
    for (key, row) in models.into_iter().flatten() {
        if model.is_some_and(|model| {
            model.starts_with("claude-")
                && key.starts_with("claude-")
                && model_key(model) == model_key(key)
        }) {
            exact.push(row);
        } else {
            let unrelated = model.is_some_and(|model| {
                matches!(
                    (names.id(model), names.id(key)),
                    (Some(a), Some(b)) if model_key(a) != model_key(b)
                )
            });
            if !unrelated {
                ambiguous.push((key, row));
            }
        }
    }
    // A resolved row replaces this source's global cap. Distinct sources are
    // still checked independently, so an exemption cannot mask another source.
    if !exact.is_empty() {
        for row in exact {
            let cap = row.get("maxEffortLevel").or(global);
            if cap.is_some_and(too_low) {
                return Err(risky(
                    Provider::Claude,
                    source,
                    if row.get("maxEffortLevel").is_some() {
                        "modelSettings.maxEffortLevel"
                    } else {
                        "maxEffortLevel"
                    },
                ));
            }
        }
    } else if global.is_some_and(too_low) {
        return Err(risky(Provider::Claude, source, "maxEffortLevel"));
    }
    let mut limited = ambiguous
        .iter()
        .filter(|(_, row)| row.get("maxEffortLevel").is_some_and(too_low))
        .peekable();
    if limited.peek().is_some() {
        if let Some(model) = model {
            names.want(model);
            limited.for_each(|(key, _)| names.want(key));
        }
        return Err(risky(
            Provider::Claude,
            source,
            "modelSettings.maxEffortLevel",
        ));
    }
    Ok(())
}

/// Bind Claude sources in discovery order. Inputs come from resolved account roots.
pub(crate) fn discover(
    cwd: &Path,
    home: &Path,
    environment: Environment,
    model: Option<&str>,
    effort: Option<&str>,
    names: &ShortNames,
    deadline: Instant,
) -> Result<Screen> {
    let mut screen = Screen::new(Provider::Claude, environment.clone(), deadline);
    screen.directory(home)?;
    let (root, main) = screen.roots(cwd)?;
    let user = environment
        .get(OsStr::new("CLAUDE_CONFIG_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    for (path, source) in [
        (user.join("settings.json"), Source::User),
        (cwd.join(".claude/settings.json"), Source::Project),
        (cwd.join(".claude/settings.local.json"), Source::Local),
        (root.join(".claude/settings.local.json"), Source::Local),
        (main.join(".claude/settings.local.json"), Source::Local),
    ] {
        if let Some(bytes) = screen.read(&path)? {
            settings(&bytes, source)?;
            effort_caps(&parse(&bytes)?, model, effort, source, names)?;
        }
    }
    screen.recheck(&environment)?;
    Ok(screen)
}
