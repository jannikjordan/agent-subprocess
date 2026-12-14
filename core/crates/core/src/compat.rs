//! Decide whether an installed CLI accepts the invocations an operation
//! launches.
//!
//! The binary's help must declare the options of every launch. Ephemeral
//! interactive sessions also require a version with verified retention.

use crate::failure::{Error, Failure, Result};
use crate::process::{Exit, Invocation, Reply, Stop, command, run_child};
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
    let mut options = BTreeSet::new();
    let mut inside = false;
    for line in text.split('\n').map(str::trim_end) {
        if line.is_empty() {
            continue;
        }
        if !line.starts_with(' ') {
            inside = line == "Options:";
            continue;
        }
        let Some(column) = declaration(provider, line).filter(|_| inside) else {
            continue;
        };
        let column = column.split("  ").next().unwrap_or_default();
        options.extend(
            column
                .split(", ")
                .take_while(|alias| alias.starts_with('-'))
                .filter_map(|alias| alias.split_whitespace().next())
                .map(str::to_owned),
        );
    }
    options
}

/// What a help text declares.
struct Help {
    options: BTreeSet<String>,
    /// The words of the first `Usage:` line after the program name.
    usage: Vec<String>,
}

impl Help {
    fn parse(provider: Provider, text: &str) -> Self {
        let usage = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("Usage:"))
            .map(|rest| rest.split_whitespace().skip(1).map(str::to_owned).collect())
            .unwrap_or_default();
        Self {
            options: declared_options(provider, text),
            usage,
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

/// Match `[0-9]{1,9}(\.[0-9]{1,9}){2}([-+][A-Za-z0-9][A-Za-z0-9.+-]{0,40})?`.
fn is_semver(text: &str) -> bool {
    let (core, suffix) = match text.find(['-', '+']) {
        Some(index) => (&text[..index], Some(&text[index + 1..])),
        None => (text, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let numbers = parts.len() == 3
        && parts
            .iter()
            .all(|part| (1..=9).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()));
    numbers
        && suffix.is_none_or(|suffix| {
            let bytes = suffix.as_bytes();
            bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                && bytes.len() <= 41
                && bytes[1..]
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(byte))
        })
}

fn version_output_matches(provider: Provider, line: &str) -> bool {
    match provider {
        Provider::Codex => line.strip_prefix("codex-cli ").is_some_and(is_semver),
        Provider::Claude => line.strip_suffix(" (Claude Code)").is_some_and(is_semver),
    }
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

/// Scoped to one operation. Searches reuse successful help probes by argv and scope.
#[derive(Clone, Default)]
pub(crate) struct HelpCache(Arc<Mutex<HashMap<HelpKey, HelpProbe>>>);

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
            absent.extend(
                required
                    .options
                    .into_iter()
                    .filter(|&option| !help.options.contains(option)),
            );
        }
        Ok((!absent.is_empty()).then(|| {
            let names: Vec<&str> = absent.into_iter().collect();
            format!("The CLI lacks required options: {}.", names.join(", "))
        }))
    }

    /// The version metadata, or None when the probe does not deliver it.
    pub async fn read_version(&self) -> Result<Option<String>> {
        let args = ["--version".to_owned()];
        let deadline = self.deadline.min(Instant::now() + VERSION_TIME);
        let probe = self.capture(&args, MAX_VERSION_BYTES, deadline).await;
        let output = metadata(probe, self.stop.is_set())?.unwrap_or_default();
        Ok(std::str::from_utf8(output.trim_ascii())
            .ok()
            .filter(|line| version_output_matches(self.provider, line))
            .map(str::to_owned))
    }

    /// Require the CLI release whose interactive retention behavior was checked.
    pub(crate) async fn require_ephemeral_session_version(&self) -> Result<()> {
        let verified = match self.provider {
            Provider::Claude => "2.1.346 (Claude Code)",
            Provider::Codex => "codex-cli 0.177.4",
        };
        if self.read_version().await?.as_deref() != Some(verified) {
            return Err(Failure::new(
                "unsupported_setting",
                "Ephemeral interactive sessions require a CLI version with verified retention.",
            )
            .into());
        }
        Ok(())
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
            blank_records: true,
            label: hook_label!(if args == ["--version"] {
                "version"
            } else {
                "help"
            }),
        };
        let exit = run_child(invocation, &mut collect, self.stop, deadline, None).await;
        match exit.and_then(Exit::complete) {
            Ok(Exit { code: 0, .. }) => Ok(Some(output)),
            Ok(_) => Ok(None),
            // Oversized or unreadable output rejects the candidate only.
            Err(Error::Fail(failure))
                if matches!(failure.code, "unsupported_setting" | "protocol_error") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn any_well_formed_version_is_accepted() {
        assert!(version_output_matches(Provider::Codex, "codex-cli 0.1.0"));
        assert!(version_output_matches(
            Provider::Codex,
            "codex-cli 9.9.9-rc.1"
        ));
        assert!(!version_output_matches(Provider::Codex, "codex-cli 0.171"));
        assert!(version_output_matches(
            Provider::Claude,
            "7.0.0 (Claude Code)"
        ));
        assert!(!version_output_matches(Provider::Claude, "2.1.330"));
        assert!(!version_output_matches(Provider::Claude, "2.1.330 (Other)"));
    }
}
