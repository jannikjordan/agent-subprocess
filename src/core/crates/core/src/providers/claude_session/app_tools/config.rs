//! The app's configuration and what it refuses.

use super::*;

#[derive(Debug)]
pub(crate) struct Config {
    pub(super) servers: Vec<(String, ServerConfig)>,
    pub(super) native_tools: Vec<String>,
    pub(super) named: bool,
    pub(super) system_prompt: Option<SystemPrompt>,
}

#[cfg(test)]
impl Config {
    /// The request named its servers.
    pub(crate) fn named(&self) -> bool {
        self.named
    }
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
            .filter(|text| system_prompt_valid(text))
            .map(|text| Self(text.to_owned()))
            .ok_or_else(|| {
                Failure::invalid_request(crate::rules::run_rules::table::CHECK_SYSTEM_PROMPT)
            })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServerConfig {
    pub(crate) command: String,
    #[serde(default)]
    pub(crate) args: Vec<String>,
    pub(crate) allowed_tools: Vec<String>,
    #[serde(default)]
    pub(crate) native_tools: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedConfig {
    servers: Vec<(String, ServerConfig)>,
    #[serde(default)]
    native_tools: Vec<String>,
}

pub(crate) const MAX_ARGS: usize = 64;
pub(crate) const MAX_ALLOWED_TOOLS: usize = 32;

pub(crate) fn system_prompt_valid(text: &str) -> bool {
    text.len() <= MAX_SYSTEM_PROMPT_BYTES
        && !text.contains('\0')
        && !text.chars().all(crate::run::operation::is_python_space)
}

pub(crate) fn server_count_ok(count: usize) -> bool {
    (1..=8).contains(&count)
}

/// A named server has its own name and no read tools of its own.
pub(crate) fn server_entry_ok<'a>(
    name: &'a str,
    reads_nothing: bool,
    taken: &mut HashSet<&'a str>,
) -> bool {
    server_name(name) && reads_nothing && taken.insert(name)
}

impl ServerConfig {
    pub(super) fn allows(&self, name: &str) -> bool {
        self.allowed_tools.iter().any(|allowed| allowed == name)
    }

    /// The command, arguments and tool names of one server are well formed.
    pub(crate) fn valid(&self) -> bool {
        Path::new(&self.command).is_absolute()
            && self.args.len() <= MAX_ARGS
            && std::iter::once(&self.command)
                .chain(&self.args)
                .all(|s| !s.contains('\0') && !s.contains("${"))
            && (1..=MAX_ALLOWED_TOOLS).contains(&self.allowed_tools.len())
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

pub(crate) fn server_name(name: &str) -> bool {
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
    // The profile's rules are those of `check`, which every run asks. A frame
    // can also name members that are no setting at all.
    let foreign = [
        "workspace_trusted",
        "approval_mode",
        "acknowledge_unrestricted",
        "env_passthrough",
        "trust_workspace",
    ];
    if foreign.iter().any(|key| frame.contains_key(*key)) {
        return Err(Failure::unsupported(crate::rules::run_rules::table::CHECK_APP_TOOLS_SHAPE));
    }
    server_config(frame).map(Some)
}

/// Ask the rules of a chat, those of `check`, and read its app config, or
/// `None` for the other profile. A frame can also name members that are no
/// setting at all.
pub(crate) fn session_config(
    provider: Provider,
    frame: &Map<String, Value>,
) -> std::result::Result<Option<Config>, Failure> {
    if let Some(refusal) = crate::rules::check::chat::check_open_session(provider, frame) {
        return Err(refusal.failure);
    }
    if frame.get("permissions").and_then(Value::as_str) != Some("app_tools") {
        return Ok(None);
    }
    let foreign = [
        "workspace_trusted",
        "approval_mode",
        "acknowledge_unrestricted",
        "native_tools",
    ];
    if foreign.iter().any(|key| frame.contains_key(*key)) {
        return Err(Failure::unsupported(crate::rules::run_rules::table::CHAT_APP_SHAPE));
    }
    read_config(frame).map(Some)
}

/// Refuse settings of this profile under any other one.
fn outside_profile(frame: &Map<String, Value>) -> std::result::Result<Option<Config>, Failure> {
    if frame.contains_key("app_tools") {
        return Err(Failure::unsupported(
            "app_tools config requires permissions=\"app_tools\".",
        ));
    }
    if frame.contains_key("system_prompt") {
        return Err(Failure::unsupported(
            "system_prompt requires permissions=\"app_tools\".",
        ));
    }
    Ok(None)
}

pub(super) fn require_claude(provider: Option<Provider>) -> std::result::Result<(), Failure> {
    if provider != Some(Provider::Claude) {
        return Err(Failure::unsupported(crate::rules::run_rules::table::CHECK_APP_TOOLS_PROVIDER));
    }
    Ok(())
}

/// The config of a run frame, held to the rules of the profile.
fn server_config(frame: &Map<String, Value>) -> std::result::Result<Config, Failure> {
    let bad_config = || {
        Failure::invalid_request(crate::rules::run_rules::table::CHECK_APP_CONFIG)
    };
    let config = read_config(frame)?;
    let mut names = HashSet::new();
    let entries_ok = !config.named
        || server_count_ok(config.servers.len())
            && config.servers.iter().all(|(name, server)| {
                server_entry_ok(name, server.native_tools.is_empty(), &mut names)
            });
    if !entries_ok {
        return Err(bad_config());
    }
    if !config.servers.iter().all(|(_, server)| server.valid()) {
        return Err(bad_config());
    }
    if !native_names_ok(&config.native_tools) {
        return Err(Failure::unsupported(crate::rules::run_rules::table::CHECK_APP_NATIVE_TOOLS));
    }
    let launch_bytes = config
        .servers
        .iter()
        .map(|(name, server)| launch_bytes(config.named.then_some(name), server))
        .sum::<usize>();
    if launch_bytes > MAX_LAUNCH_BYTES {
        return Err(bad_config());
    }
    Ok(config)
}

/// The config a frame carries: its shape only. The rules of a chat's config
/// are those the check has asked.
fn read_config(frame: &Map<String, Value>) -> std::result::Result<Config, Failure> {
    let bad_config = || {
        Failure::invalid_request(crate::rules::run_rules::table::CHECK_APP_CONFIG)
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
        }) => Config {
            servers,
            native_tools,
            named: true,
            system_prompt: None,
        },
    };
    config.system_prompt = frame
        .get("system_prompt")
        .map(SystemPrompt::parse)
        .transpose()?;
    Ok(config)
}

/// The run-wide read allowlist holds distinct names Claude offers.
pub(crate) fn native_names_ok(names: &[String]) -> bool {
    names.iter().all(|name| CLAUDE_READ_TOOLS.contains(&name.as_str())) && distinct(names)
}

/// What one server adds to the command line; a named one repeats its name.
pub(crate) fn launch_bytes(name: Option<&String>, server: &ServerConfig) -> usize {
    let text: usize = std::iter::once(&server.command)
        .chain(&server.args)
        .chain(&server.allowed_tools)
        .map(String::len)
        .sum();
    text + name.map_or(0, |name| name.len() * (1 + server.allowed_tools.len()))
}

fn distinct(items: &[String]) -> bool {
    items.iter().collect::<HashSet<_>>().len() == items.len()
}

pub(super) fn same_names(actual: &[String], expected: &[String]) -> bool {
    actual.len() == expected.len()
        && actual.iter().all(|name| expected.contains(name))
        && distinct(actual)
}
