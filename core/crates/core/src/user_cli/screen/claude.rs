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
    validate_shapes(&value, source)?;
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

/// Validate only supported shapes, since print mode can skip invalid settings.
fn validate_shapes(value: &Value, source: Source) -> Result<()> {
    static SHAPES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let schema = SHAPES.get_or_init(|| {
        serde_json::from_str(include_str!("claude_shapes.json")).expect("static shapes")
    });
    for (key, value) in value.as_object().unwrap() {
        let Some(shape) = schema["properties"].get(key) else {
            return Err(risky(Provider::Claude, source, "unverified_setting"));
        };
        if !matches_shape(value, shape) {
            return Err(risky(Provider::Claude, source, key));
        }
    }
    Ok(())
}

fn matches_shape(v: &Value, s: &Value) -> bool {
    if let Some(alternatives) = s["anyOf"].as_array() {
        return alternatives.iter().any(|s| matches_shape(v, s));
    }
    if s["minimum"]
        .as_u64()
        .is_some_and(|minimum| v.as_u64().is_none_or(|n| n < minimum))
    {
        return false;
    }
    if let Some(e) = s["enum"].as_array() {
        return e.contains(v);
    }
    let typed = |t: &str| match t {
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "integer" => v.as_u64().is_some(),
        "object" => v.is_object(),
        "array" => v.is_array(),
        _ => false,
    };
    if let Some(t) = s["type"].as_str() {
        if !typed(t) {
            return false;
        }
    }
    if let Some(types) = s["type"].as_array() {
        if !types.iter().any(|t| typed(t.as_str().unwrap())) {
            return false;
        }
    }
    if let Some(items) = v.as_array() {
        return items.iter().all(|v| matches_shape(v, &s["items"]));
    }
    if let Some(map) = v.as_object() {
        if s["properties"].get("type").is_some() {
            let required = match v["type"].as_str() {
                Some("command") => Some("command"),
                Some("http") => Some("url"),
                Some("prompt" | "agent") => Some("prompt"),
                _ => None,
            };
            if required.is_some_and(|key| !map.contains_key(key)) {
                return false;
            }
        }
        if s["required"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|k| !map.contains_key(k.as_str().unwrap())))
        {
            return false;
        }
        return map.iter().all(|(k, v)| {
            s["properties"]
                .get(k)
                .or_else(|| s.get("additionalProperties").filter(|a| a.is_object()))
                .is_some_and(|shape| matches_shape(v, shape))
        });
    }
    true
}

/// Refuse possible explicit-effort downgrades before any native process starts.
pub(crate) fn effort_caps(
    object: &Map<String, Value>,
    effort: Option<&str>,
    source: Source,
) -> Result<()> {
    let rank = |s: &str| {
        ["low", "medium", "high", "xhigh", "max"]
            .iter()
            .position(|v| *v == s)
    };
    let Some(wanted) = effort.and_then(rank) else {
        return Ok(());
    };
    let too_low = |v: &Value| v.as_str().and_then(rank).is_none_or(|cap| cap < wanted);
    if object.get("maxEffortLevel").is_some_and(too_low) {
        return Err(risky(Provider::Claude, source, "maxEffortLevel"));
    }
    // Native alias matching is broader than literal IDs. Conservatively check all
    // per-model caps rather than guessing which alias the CLI will resolve.
    if object
        .get("modelSettings")
        .and_then(Value::as_object)
        .is_some_and(|models| {
            models
                .values()
                .any(|v| v.get("maxEffortLevel").is_some_and(too_low))
        })
    {
        return Err(risky(
            Provider::Claude,
            source,
            "modelSettings.maxEffortLevel",
        ));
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
    effort: Option<&str>,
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
            effort_caps(&parse(&bytes)?, effort, source)?;
        }
    }
    screen.recheck(&environment)?;
    Ok(screen)
}
