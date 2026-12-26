//! Decide whether an installed CLI accepts the invocations an operation
//! launches.
//!
//! The binary's help must declare the options of every launch, except for
//! hidden options with separate qualification.

use crate::base::failure::{Error, Failure, Result};
use crate::system::process::{Exit, Invocation, Reply, Stop, command, run_child};
use crate::providers::{Launch, Provider};
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::time::Instant;

const MAX_VERSION_BYTES: usize = 1024;
const MAX_HELP_BYTES: usize = 262_144;
/// The version is metadata, so a stalled probe may not hold up the inventory.
const VERSION_TIME: Duration = Duration::from_secs(5);

/// The part of a help line that declares options, or None for other lines.
/// Deeper lines are descriptions.
fn declaration(provider: Provider, line: &str) -> Option<&str> {
    let column = match provider {
        Provider::Codex => line
            .strip_prefix("      ")
            .filter(|rest| rest.starts_with("--"))
            .or_else(|| {
                line.strip_prefix("  ")
                    .filter(|rest| !rest.starts_with("--"))
            }),
        Provider::Claude => line.strip_prefix("  "),
    };
    column.filter(|rest| rest.starts_with('-'))
}

/// The option names declared in the `Options:` block of a help text.
pub fn declared_options(provider: Provider, text: &str) -> BTreeSet<String> {
    declared_columns(provider, text)
        .filter_map(|declaration| declaration.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

fn declared_columns(provider: Provider, text: &str) -> impl Iterator<Item = &str> {
    let mut inside = false;
    text.split('\n').map(str::trim_end).filter_map(move |line| {
        if line.is_empty() {
            return None;
        }
        if !line.starts_with(' ') {
            inside = line == "Options:";
            return None;
        }
        declaration(provider, line).filter(|_| inside)
            .and_then(|column| column.split("  ").next())
    }).flat_map(|column| column.split(", ").take_while(|alias| alias.starts_with('-')))
}

/// What a help text declares.
struct Help {
    options: BTreeSet<String>,
    has_usage: bool,
    /// The words of the first `Usage:` line after the program name.
    usage: Vec<String>,
}

impl Help {
    fn parse(provider: Provider, text: &str) -> Self {
        let usage = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("Usage:"))
            .filter(|rest| !rest.trim().is_empty());
        Self {
            options: declared_options(provider, text),
            has_usage: usage.is_some(),
            usage: usage.into_iter().flat_map(|rest| {
                rest.split_whitespace().skip(1).map(str::to_owned)
            }).collect(),
        }
    }

    /// Whether the usage line belongs to `scope` and names every one of
    /// `positionals`, so the help is not a parent's help given for an
    /// unknown subcommand.
    fn names(&self, scope: &[String], positionals: &[&str]) -> bool {
        let words: Vec<&str> = match self.usage.strip_prefix(scope) {
            Some(rest) => rest
                .iter()
                .map(|word| word.trim_matches(['[', ']', '<', '>', '.']))
                .collect(),
            None => return false,
        };
        positionals
            .iter()
            .all(|positional| words.contains(positional))
    }
}

struct CliVersion {
    numbers: [u32; 3],
    max_component_digits: usize,
    has_leading_zero: bool,
    suffix: Option<char>,
}

/// Exactly `X.Y.Z`, with the widest component and whether one is zero-padded.
fn release_numbers(core: &str) -> Option<([u32; 3], usize, bool)> {
    let mut parts = core.split('.');
    let mut numbers = [0; 3];
    let mut max_component_digits = 0;
    let mut has_leading_zero = false;
    for number in &mut numbers {
        let part = parts.next()?;
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
        max_component_digits = max_component_digits.max(part.len());
        has_leading_zero |= part.len() > 1 && part.starts_with('0');
    }
    parts
        .next()
        .is_none()
        .then_some((numbers, max_component_digits, has_leading_zero))
}

const MAX_RELEASE: usize = 32;

/// Whether `text` is exactly `X.Y.Z`.
pub(crate) fn is_release(text: &str) -> bool {
    // Zero padding would otherwise make a version of any length.
    text.len() <= MAX_RELEASE && release_numbers(text).is_some()
}

/// Whether `available` is a newer release than the installed banner names, or
/// None when either is not a version. A prerelease is older than its release,
/// and build data does not count.
pub(crate) fn is_newer_release(provider: Provider, available: &str, banner: &str) -> Option<bool> {
    let (available, ..) = release_numbers(available)?;
    let installed = parse_cli_version(provider, banner)?;
    Some(
        available > installed.numbers
            || available == installed.numbers && installed.suffix == Some('-'),
    )
}

/// Parse the provider banner and retain the details checked by each caller.
fn parse_cli_version(provider: Provider, line: &str) -> Option<CliVersion> {
    let version = match provider {
        Provider::Codex => line.strip_prefix("codex-cli "),
        Provider::Claude => line.strip_suffix(" (Claude Code)"),
    }?;
    let (core, suffix) = version.split_at(version.find(['-', '+']).unwrap_or(version.len()));
    let (numbers, max_component_digits, has_leading_zero) = release_numbers(core)?;
    if let Some(metadata) = suffix.get(1..)
        && metadata.len() > 41
    {
        return None;
    }
    let (release_suffix, build) = suffix
        .split_once('+')
        .map_or((suffix, None), |(release, build)| (release, Some(build)));
    if let Some(build) = build
        && !build.split('.').all(|identifier| {
            !identifier.is_empty()
                && identifier
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return None;
    }
    if let Some(prerelease) = release_suffix.strip_prefix('-') {
        let bytes = prerelease.as_bytes();
        if !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            || !bytes[1..]
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(byte))
        {
            return None;
        }
    }
    Some(CliVersion {
        numbers,
        max_component_digits,
        has_leading_zero,
        suffix: suffix.chars().next(),
    })
}

fn inventory_version(provider: Provider, output: &[u8]) -> Option<&str> {
    let line = std::str::from_utf8(output.trim_ascii()).ok()?;
    // Keep the legacy inventory grammar when the ephemeral check accepts a wider number.
    parse_cli_version(provider, line)
        .filter(|version| version.max_component_digits <= 9)
        .map(|_| line)
}

pub(crate) fn meets_ephemeral_minimum(
    provider: Provider,
    output: &[u8],
    minimum: [u32; 3],
) -> bool {
    meets_minimum(provider, output, minimum, BuildMetadata::Reject)
}

#[derive(Clone, Copy)]
enum BuildMetadata {
    Reject,
    Allow,
}

fn release_version(
    provider: Provider,
    line: &[u8],
    build_metadata: BuildMetadata,
) -> Option<[u32; 3]> {
    let version = parse_cli_version(provider, std::str::from_utf8(line).ok()?)?;
    let eligible_suffix = match build_metadata {
        BuildMetadata::Reject => version.suffix.is_none(),
        BuildMetadata::Allow => version.suffix != Some('-'),
    };
    (eligible_suffix && !version.has_leading_zero).then_some(version.numbers)
}

fn meets_minimum(
    provider: Provider,
    output: &[u8],
    minimum: [u32; 3],
    build_metadata: BuildMetadata,
) -> bool {
    let line = output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(output);
    release_version(provider, line, build_metadata).is_some_and(|version| version >= minimum)
}

/// The first CLI release verified to support ephemeral interactive sessions.
fn minimum_ephemeral_version(provider: Provider) -> [u32; 3] {
    match provider {
        Provider::Claude => [2, 1, 346],
        Provider::Codex => [0, 177, 4],
    }
}

/// The minimum advertised by operation-aware inventory.
pub(crate) fn ephemeral_minimum(provider: Provider) -> String {
    let [a, b, c] = minimum_ephemeral_version(provider);
    format!("{a}.{b}.{c}")
}

/// Report only parsed stable versions; other banners stay private.
fn ephemeral_version_failure(provider: Provider, output: &[u8]) -> Option<Failure> {
    version_failure(
        provider,
        output,
        minimum_ephemeral_version(provider),
        "ephemeral interactive session",
        BuildMetadata::Reject,
    )
}

/// The first Codex release whose configured App Server launch was qualified.
pub(crate) const CLAUDE_CONFIGURED_MINIMUM: [u32; 3] = [2, 1, 348];
pub(crate) const CODEX_CONFIGURED_MINIMUM: [u32; 3] = [0, 178, 0];

fn version_failure(
    provider: Provider,
    output: &[u8],
    minimum: [u32; 3],
    feature: &str,
    build_metadata: BuildMetadata,
) -> Option<Failure> {
    if !meets_minimum(provider, output, minimum, build_metadata) {
        let detected = release_version(provider, output.trim_ascii(), build_metadata);
        return Some(minimum_failure(
            "unsupported_setting",
            provider,
            minimum,
            feature,
            detected,
        ));
    }
    None
}

fn minimum_failure(
    code: &'static str,
    provider: Provider,
    [major, minor, patch]: [u32; 3],
    feature: &str,
    detected: Option<[u32; 3]>,
) -> Failure {
    let label = match provider {
        Provider::Claude => "Claude",
        Provider::Codex => "Codex",
    };
    let version_status = detected
        .map(|[a, b, c]| format!("Detected {a}.{b}.{c}."))
        .unwrap_or_else(|| "The installed version could not be verified.".to_owned());
    Failure::new(
        code,
        format!(
            "{label} {feature} requires {label} CLI {major}.{minor}.{patch} or newer. {version_status} Upgrade the CLI or select a compatible installation with Client(executables=...)."
        ),
    )
}

/// Metadata never fails an operation; only a requested stop is passed on.
fn metadata<T>(probe: Result<Option<T>>, stopped: bool) -> Result<Option<T>> {
    match probe {
        Err(error) if stopped => Err(error),
        probe => Ok(probe.unwrap_or_default()),
    }
}

type HelpKey = (Vec<OsString>, Vec<String>);
type HelpProbe = Arc<OnceCell<Option<Help>>>;
type VersionProbe = Arc<tokio::sync::Mutex<VersionReply>>;

/// What one operation already learned from `--version`.
#[derive(Default)]
enum VersionReply {
    #[default]
    Unread,
    Failed,
    Read(Vec<u8>),
}

/// Operation-scoped help and version probes keyed by CLI argv and, for help, scope.
#[derive(Clone, Default)]
pub(crate) struct HelpCache(
    Arc<Mutex<HashMap<HelpKey, HelpProbe>>>,
    Arc<Mutex<HashMap<Vec<OsString>, VersionProbe>>>,
);

impl HelpCache {
    fn probe(&self, argv: &[OsString], scope: &[String]) -> HelpProbe {
        Arc::clone(
            self.0
                .lock()
                .unwrap()
                .entry((argv.to_vec(), scope.to_vec()))
                .or_default(),
        )
    }
}

/// Optional inventory facts, retained even when the version probe failed.
pub(crate) struct VersionFacts {
    provider: Provider,
    pub(crate) output: Vec<u8>,
}

impl VersionFacts {
    pub(crate) fn version(&self) -> Option<String> {
        inventory_version(self.provider, &self.output).map(str::to_owned)
    }

    pub(crate) fn configured_failure(&self) -> Option<Failure> {
        version_failure(
            self.provider,
            &self.output,
            configured_minimum(self.provider),
            CONFIGURED_FEATURE,
            BuildMetadata::Reject,
        )
    }
}

pub(crate) const CONFIGURED_FEATURE: &str = "user configuration (permissions=\"user_cli\")";

pub(crate) fn configured_minimum(provider: Provider) -> [u32; 3] {
    match provider {
        Provider::Claude => CLAUDE_CONFIGURED_MINIMUM,
        Provider::Codex => CODEX_CONFIGURED_MINIMUM,
    }
}

#[derive(Clone, Copy)]
enum VersionPolicy {
    Optional,
    /// Optional, but a probe that already failed in this operation stays failed.
    Remembered,
    Required,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static VERSION_CAPTURE: Box<dyn Fn(Instant) -> Result<Option<Vec<u8>>>>;
}

/// A candidate CLI and its help-based capability checks.
pub struct Installation<'a> {
    pub argv: Vec<OsString>,
    /// Why the candidate is unsupported, None when it is compatible.
    pub problem: Option<String>,
    provider: Provider,
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
    help: HelpCache,
}

impl<'a> Installation<'a> {
    pub fn new(
        provider: Provider,
        argv: Vec<OsString>,
        cwd: &'a Path,
        stop: &'a Stop,
        deadline: Instant,
        help: HelpCache,
    ) -> Self {
        Self {
            argv,
            // Incompatible until checked.
            problem: Some("The CLI was not checked.".to_owned()),
            provider,
            cwd,
            stop,
            deadline,
            help,
        }
    }

    pub fn compatible(&self) -> bool {
        self.problem.is_none()
    }

    /// Verify the options of every launch.
    pub async fn check(&mut self, launches: &[&Launch]) -> Result<()> {
        self.problem = self.missing(launches).await?;
        Ok(())
    }

    /// Describe why a launch is unsupported, or return None.
    pub async fn missing(&mut self, launches: &[&Launch]) -> Result<Option<String>> {
        let mut absent = BTreeSet::new();
        let mut native_turn_limit = false;
        let feature = launches
            .iter()
            .find_map(|launch| launch.run_feature)
            .map(|feature| crate::rules::run_rules::feature_label(feature.name()))
            .unwrap_or("requested operation");
        for required in launches.iter().flat_map(|launch| launch.required()) {
            let scope = required.scope;
            let probe = self.help.probe(&self.argv, scope);
            let Some(help) = probe.get_or_try_init(|| self.read_help(scope)).await? else {
                return Ok(Some("The CLI did not report readable help.".to_owned()));
            };
            if required
                .positionals
                .is_some_and(|positionals| !help.names(scope, positionals))
            {
                return Ok(Some("The CLI lacks a required subcommand.".to_owned()));
            }
            let hidden_turn_limit = self.provider == Provider::Claude
                && required.options.contains(&crate::rules::turn_limit::FLAG);
            if hidden_turn_limit
                && !(help.has_usage && help.options.contains("--print") && help.names(scope, &[]))
            {
                return Ok(Some("The Claude CLI did not report scoped print help.".to_owned()));
            }
            native_turn_limit |= hidden_turn_limit;
            absent.extend(
                required
                    .options
                    .into_iter()
                    .filter(|&option| {
                        !(help.options.contains(option)
                            || hidden_turn_limit && option == crate::rules::turn_limit::FLAG
                            // The help names the file form in prose only. A CLI
                            // without it exits with an unknown option error.
                            || option == crate::providers::SYSTEM_PROMPT_FILE_FLAG
                                && help.options.contains("--system-prompt"))
                    })
                    .map(|option| (option.to_owned(), scope.join(" "), feature)),
            );
        }
        if absent.is_empty() && native_turn_limit {
            // Claude accepts this option even when print help omits it.
            let version = self.probe_version(VersionPolicy::Remembered).await?;
            return Ok(version_failure(
                self.provider,
                &version,
                crate::rules::turn_limit::MINIMUM,
                crate::rules::turn_limit::FEATURE,
                BuildMetadata::Allow,
            )
            .map(|failure| failure.message));
        }
        Ok((!absent.is_empty()).then(|| {
            let provider = match self.provider { Provider::Claude => "Claude", Provider::Codex => "Codex" };
            absent.into_iter().map(|(option, scope, feature)| {
                let command = format!("{}{}", self.provider.name(), if scope.is_empty() { String::new() } else { format!(" {scope}") });
                format!("{provider} {feature} requires {option} on {command}. This CLI does not declare it. Upgrade the CLI or select a compatible installation with Client(executables=...).")
            }).collect::<Vec<_>>().join(" ")
        }))
    }

    /// Reserve both cleanup grace periods plus one grace period for the reply.
    pub(crate) fn limit_discovery_budget(&mut self) {
        let reserve = crate::system::process::GRACE * 3;
        self.deadline = self.deadline.checked_sub(reserve).unwrap_or(self.deadline);
    }

    /// Read optional metadata once for every inventory floor check.
    pub(crate) async fn version_facts(&self) -> Result<VersionFacts> {
        Ok(VersionFacts {
            provider: self.provider,
            output: self.probe_version(VersionPolicy::Optional).await?,
        })
    }

    /// Keep auth metadata and qualification tied to one required version probe.
    pub(crate) async fn auth_version(
        &self,
        minimum: [u32; 3],
    ) -> Result<(Option<String>, Option<Failure>)> {
        let output = self.probe_version(VersionPolicy::Required).await?;
        let parsed = std::str::from_utf8(output.trim_ascii())
            .ok()
            .and_then(|line| Some((line, parse_cli_version(self.provider, line)?)));
        let detected = parsed
            .as_ref()
            .filter(|(_, version)| version.suffix != Some('-') && !version.has_leading_zero)
            .map(|(_, version)| version.numbers);
        let failure = match detected {
            Some(version) if version >= minimum => None,
            _ => Some(minimum_failure(
                if detected.is_some() {
                    "cli_too_old"
                } else {
                    "auth_check_failed"
                },
                self.provider,
                minimum,
                "host authentication",
                detected,
            )),
        };
        let banner = parsed
            .filter(|(_, version)| version.max_component_digits <= 9)
            .map(|(line, _)| line.to_owned());
        Ok((banner, failure))
    }

    /// Bind inventory metadata and the session floor to the same version reply.
    pub(crate) async fn session_version_facts(&self) -> Result<(Option<String>, Option<Failure>)> {
        let output = self.probe_version(VersionPolicy::Optional).await?;
        Ok((
            inventory_version(self.provider, &output).map(str::to_owned),
            ephemeral_version_failure(self.provider, &output),
        ))
    }

    async fn probe_version(&self, policy: VersionPolicy) -> Result<Vec<u8>> {
        let probe = Arc::clone(
            self.help
                .1
                .lock()
                .unwrap()
                .entry(self.argv.clone())
                .or_default(),
        );
        let mut cached = probe.lock().await;
        match (&*cached, policy) {
            (VersionReply::Read(output), _) => return Ok(output.clone()),
            (VersionReply::Failed, VersionPolicy::Remembered) => return Ok(Vec::new()),
            _ => {}
        }
        let deadline = match policy {
            VersionPolicy::Optional | VersionPolicy::Remembered => {
                self.deadline.min(Instant::now() + VERSION_TIME)
            }
            VersionPolicy::Required => self.deadline,
        };
        let capture = self
            .capture(&["--version".to_owned()], MAX_VERSION_BYTES, deadline)
            .await;
        let output = match policy {
            VersionPolicy::Optional | VersionPolicy::Remembered => {
                metadata(capture, self.stop.is_set())?
            }
            VersionPolicy::Required => capture?,
        };
        // A failed optional probe must not poison a later required qualification.
        if let Some(output) = output {
            *cached = VersionReply::Read(output.clone());
            Ok(output)
        } else {
            *cached = VersionReply::Failed;
            Ok(Vec::new())
        }
    }

    /// Require a stable CLI release at or above the verified minimum.
    pub(crate) async fn require_ephemeral_session_version(&self) -> Result<()> {
        let output = self.probe_version(VersionPolicy::Required).await?;
        if let Some(failure) = ephemeral_version_failure(self.provider, &output) {
            return Err(failure.into());
        }
        Ok(())
    }

    /// Require a stable installed version at or above a qualified floor.
    pub(crate) async fn require_version(&self, minimum: [u32; 3], feature: &str) -> Result<()> {
        self.check_version(minimum, feature, VersionPolicy::Required)
            .await
    }

    /// Check a route floor without retrying a failed inventory version probe.
    pub(crate) async fn inventory_version_floor(
        &self,
        minimum: [u32; 3],
        feature: &str,
    ) -> Result<()> {
        self.check_version(minimum, feature, VersionPolicy::Remembered)
            .await
    }

    async fn check_version(
        &self,
        minimum: [u32; 3],
        feature: &str,
        policy: VersionPolicy,
    ) -> Result<()> {
        let output = self.probe_version(policy).await?;
        if let Some(failure) = version_failure(
            self.provider, &output, minimum, feature, BuildMetadata::Reject,
        ) {
            return Err(failure.into());
        }
        Ok(())
    }

    /// Enforce the selected image route's floor without leaking an ordinary
    /// compatibility error in place of its input refusal.
    pub(crate) async fn require_image_version(&self, minimum: [u32; 3]) -> Result<()> {
        self.require_version(minimum, crate::run::image_input::FEATURE).await.map_err(|error| {
            if matches!(error.code(), Some("timeout" | "cancelled")) {
                error
            } else {
                crate::run::image_input::unsupported().into()
            }
        })
    }

    /// Read commands declared in the named parent's Commands section.
    pub(crate) async fn declared_commands(&self, parent: &str) -> Result<BTreeSet<String>> {
        let args = [parent.to_owned(), "--help".to_owned()];
        let output = self.capture(&args, MAX_HELP_BYTES, self.deadline).await?;
        let text = String::from_utf8(output.unwrap_or_default()).unwrap_or_default();
        if !Help::parse(self.provider, &text).names(&[parent.to_owned()], &[]) {
            return Ok(BTreeSet::new());
        }
        Ok(text
            .lines()
            .skip_while(|line| line.trim() != "Commands:")
            .skip(1)
            .take_while(|line| line.is_empty() || line.starts_with(char::is_whitespace))
            .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
            .collect())
    }

    async fn read_help(&self, scope: &[String]) -> Result<Option<Help>> {
        let mut args = scope.to_vec();
        args.push("--help".to_owned());
        let output = self.capture(&args, MAX_HELP_BYTES, self.deadline).await?;
        let text = String::from_utf8(output.unwrap_or_default()).unwrap_or_default();
        let help = Help::parse(self.provider, &text);
        Ok((!help.options.is_empty()).then_some(help))
    }

    /// The stdout of a successful probe within the limit, else None.
    async fn capture(
        &self,
        args: &[String],
        limit: usize,
        deadline: Instant,
    ) -> Result<Option<Vec<u8>>> {
        #[cfg(test)]
        if args == ["--version"] {
            if let Ok(result) = VERSION_CAPTURE.try_with(|capture| capture(deadline)) {
                return result;
            }
        }
        match self.capture_probe(args, limit, deadline).await {
            Ok((Exit { code: 0, .. }, output)) => Ok(Some(output)),
            Ok(_) => Ok(None),
            // Oversized or unreadable output rejects the candidate only.
            Err(Error::Fail(failure))
                if matches!(failure.code, "unsupported_setting" | "protocol_error")
                    && failure.reason().is_none() =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn capture_probe(
        &self,
        args: &[String],
        limit: usize,
        deadline: Instant,
    ) -> Result<(Exit, Vec<u8>)> {
        let mut output = Vec::new();
        let mut collect = |record: &[u8]| {
            if output.len() + record.len() > limit {
                return Err(Failure::new(
                    "unsupported_setting",
                    "The CLI sent too much output.",
                ));
            }
            output.extend_from_slice(record);
            Ok(Reply::Nothing)
        };
        let probe = command(&self.argv, args);
        let invocation = Invocation {
            argv: &probe,
            cwd: self.cwd,
            input: Vec::new(),
            interactive: false,
            records: crate::system::process::RecordMode::Text,
            label: hook_label!(if args == ["--version"] {
                "version"
            } else {
                "help"
            }),
        };
        let exit = run_child(invocation, &mut collect, self.stop, deadline, None)
            .await?
            .complete()?;
        Ok((exit, output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn version_probe_policy_and_failed_cache() {
        let root = crate::system::platform::TemporaryDirectory::for_test();
        let (_handle, stop) = crate::system::process::stop_channel();
        let now = Instant::now();
        let optional_deadline = now + VERSION_TIME;
        let deadline = now + Duration::from_secs(12);
        let installation = Installation::new(
            Provider::Codex,
            vec!["fake".into()],
            root.path(),
            &stop,
            deadline,
            HelpCache::default(),
        );
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = calls.clone();
        VERSION_CAPTURE
            .scope(
                Box::new(move |at| {
                    let count = seen.get();
                    seen.set(count + 1);
                    if count == 0 {
                        assert_eq!(at, optional_deadline, "optional metadata stays bounded");
                        Err(Failure::timeout().into())
                    } else {
                        assert_eq!(
                            at, deadline,
                            "required qualification uses the operation deadline"
                        );
                        Ok(Some(b"codex-cli 0.178.0\n".to_vec()))
                    }
                }),
                async {
                    let facts = installation.version_facts().await.unwrap();
                    assert!(facts.version().is_none());
                    assert!(facts.configured_failure().is_some());
                    installation
                        .require_version(CODEX_CONFIGURED_MINIMUM, CONFIGURED_FEATURE)
                        .await
                        .unwrap();
                    assert_eq!(
                        installation
                            .version_facts()
                            .await
                            .unwrap()
                            .version()
                            .as_deref(),
                        Some("codex-cli 0.178.0")
                    );
                    installation
                        .require_ephemeral_session_version()
                        .await
                        .unwrap();
                    assert_eq!(
                        calls.get(),
                        2,
                        "failure is not cached; successful bytes are shared"
                    );
                },
            )
            .await;
    }

    #[tokio::test]
    async fn version_probe_required_errors_remain_typed() {
        let root = crate::system::platform::TemporaryDirectory::for_test();
        let (_handle, stop) = crate::system::process::stop_channel();
        for code in ["timeout", "cancelled", "cli_missing", "permission_denied"] {
            let installation = Installation::new(
                Provider::Codex,
                vec!["fake".into()],
                root.path(),
                &stop,
                Instant::now() + Duration::from_secs(12),
                HelpCache::default(),
            );
            VERSION_CAPTURE
                .scope(
                    Box::new(move |_| Err(Failure::new(code, "Synthetic failure.").into())),
                    async {
                        let error = installation
                            .require_version(CODEX_CONFIGURED_MINIMUM, CONFIGURED_FEATURE)
                            .await
                            .unwrap_err();
                        assert!(matches!(error, Error::Fail(failure) if failure.code == code));
                    },
                )
                .await;
        }
    }

    #[tokio::test]
    async fn version_probe_unusable_output_refuses_without_a_prompt() {
        crate::system::process::start_test_spawner();
        let root = crate::system::platform::TemporaryDirectory::for_test();
        let (_handle, stop) = crate::system::process::stop_channel();
        for banner in [
            serde_json::Value::Null,
            serde_json::json!("unknown"),
            serde_json::json!("x".repeat(MAX_VERSION_BYTES + 1)),
        ] {
            let scenario = root.path().join("version.json");
            std::fs::write(
                &scenario,
                serde_json::json!({"version":banner,"observe":"seen.jsonl"}).to_string(),
            )
            .unwrap();
            let observed = root.path().join("seen.jsonl");
            let _ = std::fs::remove_file(&observed);
            let installation = Installation::new(
                Provider::Codex,
                vec![
                    crate::rules::evidence::schema_fake_cli().into(),
                    scenario.into_os_string(),
                ],
                root.path(),
                &stop,
                Instant::now() + Duration::from_secs(15),
                HelpCache::default(),
            );
            let error = installation
                .require_version(CODEX_CONFIGURED_MINIMUM, CONFIGURED_FEATURE)
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Fail(failure) if failure.code == "unsupported_setting"));
            let records = std::fs::read_to_string(observed).unwrap();
            assert_eq!(records.lines().count(), 1);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&records).unwrap()["kind"],
                "version"
            );
        }
    }

    const CODEX_HELP: &str = "Run Codex\n\nUsage: codex exec\n\nCommands:\n  --not-a-command\n\n\
        Options:\n  -c, --config <key=value>\n          Pass `--in-description`\n\n          \
        --also-description\n\n      --json\r\n          Print events\n  -i, --image <FILE>...\n";
    const CLAUDE_HELP: &str = "Usage: claude\n\nOptions:\n  --allowedTools, --allowed-tools <t...>\n\
        \x20     --wrapped-at-six is a description\n  -p, --print   Print --other and exit\n\
        \x20                                       --wrapped-at-forty\n\nCommands:\n  --later\n";

    fn declared(provider: Provider, text: &str) -> Vec<String> {
        declared_options(provider, text).into_iter().collect()
    }

    #[test]
    fn only_declaration_columns_of_the_options_block_count() {
        assert_eq!(
            declared(Provider::Codex, CODEX_HELP),
            ["--config", "--image", "--json", "-c", "-i"]
        );
        assert_eq!(
            declared(Provider::Claude, CLAUDE_HELP),
            ["--allowed-tools", "--allowedTools", "--print", "-p"]
        );
        assert!(declared(Provider::Claude, "Optionen:\n  --print\n").is_empty());
    }

    #[test]
    fn a_nested_help_must_name_its_subcommand_and_positional() {
        let scope = ["exec".to_owned(), "resume".to_owned()];
        let help = |usage: &str| Help::parse(Provider::Codex, &format!("Usage: {usage}\n"));
        let both = ["SESSION_ID", "PROMPT"];
        let own = help("codex exec resume [OPTIONS] [SESSION_ID] [PROMPT]");
        assert!(own.names(&scope, &both));
        // A CLI that ignores the unknown word answers with the parent's help.
        assert!(!help("codex exec [OPTIONS] [PROMPT]").names(&scope, &both));
        // The trailing `-` of the launch is the prompt, so both must be named.
        assert!(!help("codex exec resume [OPTIONS] [PROMPT]").names(&scope, &both));
        assert!(!help("codex exec resume [OPTIONS] [SESSION_ID]").names(&scope, &both));
        assert!(!help("codex review [SESSION_ID] [PROMPT]").names(&scope, &both));
        assert!(!Help::parse(Provider::Codex, "no usage\n").names(&scope, &both));
    }

    #[test]
    fn a_failed_metadata_probe_is_only_reported_when_stopped() {
        let failed = || -> Result<Option<()>> {
            Err(Failure::new("provider_error", "Containment failed.").into())
        };
        assert!(matches!(metadata(failed(), false), Ok(None)));
        assert!(metadata(failed(), true).is_err());
    }

    #[test]
    fn inventory_keeps_its_legacy_version_grammar() {
        assert!(inventory_version(Provider::Codex, b"codex-cli 0.1.0").is_some());
        assert!(inventory_version(Provider::Codex, b"codex-cli 9.9.9-rc.1").is_some());
        assert_eq!(
            inventory_version(Provider::Codex, b" \n codex-cli 0.177.4+build.1 \n"),
            Some("codex-cli 0.177.4+build.1")
        );
        assert!(inventory_version(Provider::Codex, b"codex-cli 0.171").is_none());
        assert!(inventory_version(Provider::Codex, b"codex-cli 0.178.1000000000").is_none());
        assert!(inventory_version(Provider::Claude, b"02.1.346 (Claude Code)").is_some());
        assert!(inventory_version(Provider::Claude, b"2.1.330").is_none());
        assert!(inventory_version(Provider::Claude, b"2.1.330 (Other)").is_none());
    }

    #[test]
    fn version_failures_name_the_feature_minimum_and_safe_remedy() {
        let expected = "Codex ephemeral interactive session requires Codex CLI 0.177.4 or newer. Detected 0.177.3. Upgrade the CLI or select a compatible installation with Client(executables=...).";
        assert_eq!(
            ephemeral_version_failure(Provider::Codex, b"codex-cli 0.177.3")
                .unwrap()
                .message,
            expected
        );
        let unknown = "Claude ephemeral interactive session requires Claude CLI 2.1.346 or newer. The installed version could not be verified. Upgrade the CLI or select a compatible installation with Client(executables=...).";
        for banner in [
            "private-value/private-path",
            "3.0.0-rc.1 (Claude Code)",
            "02.1.346 (Claude Code)",
        ] {
            let failure = ephemeral_version_failure(Provider::Claude, banner.as_bytes()).unwrap();
            assert_eq!(failure.code, "unsupported_setting");
            assert_eq!(failure.message, unknown);
        }
        for banner in ["codex-cli 0.177.4", "codex-cli 1.0.0"] {
            assert!(ephemeral_version_failure(Provider::Codex, banner.as_bytes()).is_none());
        }
    }

    #[test]
    fn max_turns_compares_release_versions_with_build_metadata() {
        for (banner, allowed) in [
            ("2.1.352+build.9 (Claude Code)", false),
            ("2.1.353+build.1 (Claude Code)", true),
            ("2.2.0+build.1 (Claude Code)", true),
            ("2.2.0-rc.1+build.1 (Claude Code)", false),
            ("2.2.0+build..1 (Claude Code)", false),
        ] {
            assert_eq!(
                meets_minimum(
                    Provider::Claude,
                    banner.as_bytes(),
                    crate::rules::turn_limit::MINIMUM,
                    BuildMetadata::Allow,
                ),
                allowed,
                "{banner}",
            );
        }
    }

    #[test]
    fn ephemeral_sessions_require_a_stable_minimum_version() {
        for (provider, line, allowed) in [
            (Provider::Claude, "2.1.346 (Claude Code)", true),
            (Provider::Claude, "2.1.347 (Claude Code)", true),
            (Provider::Claude, "2.1.1000 (Claude Code)", true),
            (Provider::Claude, "2.10.0 (Claude Code)", true),
            (Provider::Claude, "3.0.0 (Claude Code)", true),
            (Provider::Claude, "2.1.345 (Claude Code)", false),
            (Provider::Claude, "3.0.0-rc.1 (Claude Code)", false),
            (Provider::Claude, "3.0.0.1 (Claude Code)", false),
            (Provider::Codex, "codex-cli 0.177.4", true),
            (Provider::Codex, "codex-cli 0.177.10", true),
            (Provider::Codex, "codex-cli 0.178.0", true),
            (Provider::Codex, "codex-cli 1.0.0", true),
            (Provider::Codex, "codex-cli 0.177.4+build.1", false),
            (Provider::Codex, "codex-cli 0.177.3", false),
            (Provider::Codex, "codex-cli 0.178.0-rc.1+build.1", false),
            (Provider::Codex, "codex-cli 0.178.0+", false),
            (Provider::Codex, "codex-cli 0.178.1000000000", true),
            (Provider::Codex, "codex-cli 0.178.4294967295", true),
            (Provider::Codex, "codex-cli 0.178.4294967296", false),
            (Provider::Codex, "codex-cli 0.178.0\r", false),
        ] {
            let minimum = minimum_ephemeral_version(provider);
            assert_eq!(
                meets_ephemeral_minimum(provider, line.as_bytes(), minimum),
                allowed,
                "{line}"
            );
        }
    }
}
