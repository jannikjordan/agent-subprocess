//! Claude ordinary sources. Managed policy is deliberately never opened.

use super::*;
use crate::platform::Platform;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

// Order is part of the redacted refusal contract, independent of JSON key order.
pub(crate) const REFUSED: &str = "apiKeyHelper awsAuthRefresh awsCredentialExport gcpAuthRefresh modelOverrides
forceLoginMethod forceLoginOrgUUID fastMode env customHeadersHelper
otelHeadersHelper forceLoginGatewayUrl allowedAdminConsoleOrgUUIDs allowedProviders allowNestedModelAccessUnderForceLogin
enforceAnthropicSignIn gatewayInternalNetworks inferenceIdpOidc attributionProject attributionProjectPolicy
feedbackDrafts feedbackSurveyRate processWrapper";
pub(super) const REDIRECTIONS: &str = "config configDir configFile configPath configRoot
profile profiles include includes extends
settingsFile settingsSources policyHelper";
// Compatible top-level settings from the official reference, checked 2026-12-16.
// Nested routing and credential paths are screened separately below.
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
                "env" => value.as_object().is_some_and(Map::is_empty),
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
            .any(|known| known == key)
            && !REFUSED.split_ascii_whitespace().any(|known| known == key)
    }) {
        return Err(risky(Provider::Claude, source, "unverified_setting"));
    }
    Ok(())
}

/// Discover federation selectors for the OS, using the account known folder on Windows.
pub(crate) fn federation_root(
    platform: Platform,
    home: &Path,
    roaming: Option<&Path>,
) -> Result<PathBuf> {
    if platform == Platform::Win32 {
        roaming
            .filter(|p| p.is_absolute())
            .map(|p| p.join("Anthropic"))
            .ok_or_else(|| refusal(Provider::Claude, Refusal::Discovery))
    } else {
        Ok(home.join(".config/anthropic"))
    }
}

/// Bind Claude sources in discovery order. Inputs come from resolved account roots.
pub(crate) fn discover(
    cwd: &Path,
    home: &Path,
    roaming: Option<&Path>,
    platform: Platform,
    environment: Environment,
    deadline: Instant,
) -> Result<Screen> {
    let mut screen = Screen::new(Provider::Claude, environment.clone(), deadline);
    screen.directory(home)?;
    let federation = federation_root(platform, home, roaming)?;
    // Presence suffices: federation selectors can contain credentials and are never read.
    for path in [
        federation.join("active_config"),
        federation.join("configs/default.json"),
    ] {
        screen.parents(&path)?;
        screen.witness(&path, false)?;
        if screen
            .witnesses
            .iter()
            .find(|w| w.path == path)
            .unwrap()
            .handle
            .is_some()
        {
            return Err(screen.error(Refusal::Federation));
        }
    }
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
        }
    }
    screen.recheck(&environment)?;
    Ok(screen)
}
