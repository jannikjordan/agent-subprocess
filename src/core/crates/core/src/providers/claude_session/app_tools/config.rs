//! The app's configuration and what it refuses.

use super::*;

#[derive(Debug)]
pub(crate) struct Config {
    pub(super) servers: Vec<(String, ServerConfig)>,
    pub(super) native_tools: Vec<String>,
    pub(super) named: bool,
    pub(super) system_prompt: Option<SystemPrompt>,
}

/// App text that replaces Claude's default prompt. It reaches Claude in a
/// private file only.
pub(super) struct SystemPrompt(pub(super) String);

impl std::fmt::Debug for SystemPrompt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SystemPrompt")
    }
}

impl SystemPrompt {
    fn parse(value: &Value) -> std::result::Result<Self, Failure> {
        value
            .as_str()
            .filter(|text| {
                text.len() <= MAX_SYSTEM_PROMPT_BYTES
                    && !text.contains('\0')
                    && !text.chars().all(crate::run::operation::is_python_space)
            })
            .map(|text| Self(text.to_owned()))
            .ok_or_else(|| {
                Failure::new(
                    "invalid_request",
                    "Supply a nonempty system_prompt of at most 16 KiB of UTF-8 text without NUL characters.",
                )
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ServerConfig {
    pub(super) command: String,
    #[serde(default)]
    pub(super) args: Vec<String>,
    pub(super) allowed_tools: Vec<String>,
    #[serde(default)]
    pub(super) native_tools: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedConfig {
    servers: Vec<(String, ServerConfig)>,
    #[serde(default)]
    native_tools: Vec<String>,
}

impl ServerConfig {
    pub(super) fn allows(&self, name: &str) -> bool {
        self.allowed_tools.iter().any(|allowed| allowed == name)
    }

    fn valid(&self) -> bool {
        Path::new(&self.command).is_absolute()
            && self.args.len() <= 64
            && std::iter::once(&self.command)
                .chain(&self.args)
                .all(|s| !s.contains('\0') && !s.contains("${"))
            && (1..=32).contains(&self.allowed_tools.len())
            && self.allowed_tools.iter().all(|name| app_name(name))
            && distinct(&self.allowed_tools)
    }
}

impl Config {
    pub(super) fn single(mut server: ServerConfig) -> Self {
        Self {
            native_tools: std::mem::take(&mut server.native_tools),
            servers: vec![(SERVER.into(), server)],
            named: false,
            system_prompt: None,
        }
    }

    pub(super) fn needs(&self, route: Route) -> Needs {
        Needs {
            route,
            named: self.named,
            system_prompt: self.system_prompt.is_some(),
        }
    }

    pub(super) fn qualified(&self) -> impl Iterator<Item = String> + '_ {
        self.servers.iter().flat_map(|(server, config)| {
            config
                .allowed_tools
                .iter()
                .map(move |tool| qualified(server, tool))
        })
    }

    pub(super) fn resolve<'a>(&'a self, name: &'a str) -> Option<(Option<&'a str>, &'a str)> {
        let name = name.strip_prefix("mcp__")?;
        self.servers.iter().find_map(|(server, _)| {
            let tool = name.strip_prefix(server)?.strip_prefix("__")?;
            Some((self.named.then_some(server.as_str()), tool))
        })
    }
}

pub(super) fn qualified(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

fn server_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && !crate::rules::run_rules::table::APP_SERVER_RESERVED_NAMES.contains(&name)
        && name.split(['-', '_']).all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

pub(super) fn app_name(name: &str) -> bool {
    name.len() <= 64
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

pub(crate) fn config(frame: &Map<String, Value>) -> std::result::Result<Option<Config>, Failure> {
    if frame.get("permissions").and_then(Value::as_str) != Some("app_tools") {
        return outside_profile(frame);
    }
    if frame.contains_key(crate::rules::turn_limit::FEATURE) {
        return Err(crate::rules::turn_limit::unsupported(
            "Claude app_tools cannot be combined with max_turns.",
        ));
    }
    require_claude(
        (frame.get("provider").and_then(Value::as_str) == Some("claude"))
            .then_some(Provider::Claude),
    )?;
    let incompatible = [
        "resume_session_id",
        "artifact_dir",
        "workspace_trusted",
        "approval_policy",
        "approval_timeout_seconds",
        "approval_mode",
        "acknowledge_unrestricted",
        "env_passthrough",
        "trust_workspace",
        "output_schema",
        "reports",
    ];
    if incompatible.iter().any(|key| frame.contains_key(*key))
        || frame
            .get("session")
            .is_some_and(|session| session != "ephemeral")
        || frame
            .get("native_tools")
            .is_some_and(|tools| !tools.as_array().is_some_and(Vec::is_empty))
        || frame
            .get("answer_deltas")
            .is_some_and(|deltas| deltas != false)
    {
        return Err(unsupported(
            "Claude app_tools requires a fresh ephemeral run and its own tool allowlists.",
        ));
    }
    server_config(frame).map(Some)
}

/// Read the app config of a session, or `None` for the other profile.
pub(crate) fn session_config(
    provider: Provider,
    frame: &Map<String, Value>,
) -> std::result::Result<Option<Config>, Failure> {
    if frame.get("permissions").and_then(Value::as_str) != Some("app_tools") {
        return outside_profile(frame);
    }
    require_claude(Some(provider))?;
    let incompatible = [
        "resume_session_id",
        "title",
        "workspace_trusted",
        "trust_workspace",
        "approval_mode",
        "acknowledge_unrestricted",
        "approval_policy",
        "approval_timeout_seconds",
        "env_passthrough",
        "native_tools",
    ];
    if incompatible.iter().any(|key| frame.contains_key(*key))
        || frame.get("session").and_then(Value::as_str) != Some("ephemeral")
    {
        return Err(unsupported(
            "A Claude app_tools session has to be fresh and ephemeral, without trust, approval, environment or native tool settings.",
        ));
    }
    let config = server_config(frame)?;
    if !config.native_tools.is_empty() {
        return Err(unsupported(
            "A Claude app_tools session offers only app tools. Omit native_tools.",
        ));
    }
    Ok(Some(config))
}

/// Refuse settings of this profile under any other one.
fn outside_profile(frame: &Map<String, Value>) -> std::result::Result<Option<Config>, Failure> {
    if frame.contains_key("app_tools") {
        return Err(unsupported(
            "app_tools config requires permissions=\"app_tools\".",
        ));
    }
    if frame.contains_key("system_prompt") {
        return Err(unsupported(
            "system_prompt requires permissions=\"app_tools\".",
        ));
    }
    Ok(None)
}

pub(super) fn require_claude(provider: Option<Provider>) -> std::result::Result<(), Failure> {
    if provider != Some(Provider::Claude) {
        return Err(unsupported(
            "The app_tools permission profile is available only with Claude.",
        ));
    }
    Ok(())
}

fn server_config(frame: &Map<String, Value>) -> std::result::Result<Config, Failure> {
    let bad_config = || {
        Failure::new(
            "invalid_request",
            "Supply a valid app_tools config with an absolute command and distinct app tool names.",
        )
    };
    let raw = frame
        .get("app_tools")
        .and_then(Value::as_str)
        .ok_or_else(bad_config)?;
    if raw.len() > MAX_CONFIG_BYTES {
        return Err(bad_config());
    }
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Single(ServerConfig),
        Named(NamedConfig),
    }
    let mut config = match serde_json::from_str(raw).map_err(|_| bad_config())? {
        Input::Single(server) => Config::single(server),
        Input::Named(NamedConfig {
            servers,
            native_tools,
        }) => {
            let mut names = HashSet::new();
            if !(1..=8).contains(&servers.len())
                || servers.iter().any(|(name, server)| {
                    !server_name(name) || !names.insert(name) || !server.native_tools.is_empty()
                })
            {
                return Err(bad_config());
            }
            Config {
                servers,
                native_tools,
                named: true,
                system_prompt: None,
            }
        }
    };
    if !config.servers.iter().all(|(_, server)| server.valid()) {
        return Err(bad_config());
    }
    if !config
        .native_tools
        .iter()
        .all(|name| CLAUDE_READ_TOOLS.contains(&name.as_str()))
        || !distinct(&config.native_tools)
    {
        return Err(unsupported(
            "Claude app_tools native tools must be distinct names from Read, Grep and Glob.",
        ));
    }
    let launch_bytes = config
        .servers
        .iter()
        .map(|(name, server)| {
            let tool_bytes: usize = server.allowed_tools.iter().map(String::len).sum();
            let launch_bytes =
                server.command.len() + server.args.iter().map(String::len).sum::<usize>();
            launch_bytes
                + tool_bytes
                + if config.named {
                    name.len() * (1 + server.allowed_tools.len())
                } else {
                    0
                }
        })
        .sum::<usize>();
    if launch_bytes > MAX_LAUNCH_BYTES {
        return Err(bad_config());
    }
    config.system_prompt = frame
        .get("system_prompt")
        .map(SystemPrompt::parse)
        .transpose()?;
    Ok(config)
}

fn distinct(items: &[String]) -> bool {
    items.iter().collect::<HashSet<_>>().len() == items.len()
}

pub(super) fn same_names(actual: &[String], expected: &[String]) -> bool {
    actual.len() == expected.len()
        && actual.iter().all(|name| expected.contains(name))
        && distinct(actual)
}
