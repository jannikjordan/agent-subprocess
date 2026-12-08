//! Decide whether an installed CLI accepts the invocations an operation
//! launches.
//!
//! CLI versions are never compared. The required options are read from the
//! argv that will be launched and looked up in the binary's own help.

use crate::failure::{Error, Failure, Result};
use crate::process::{Invocation, Reply, Stop, command, run_child};
use crate::providers::Provider;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::Path;
use tokio::time::Instant;

const MAX_VERSION_BYTES: usize = 1024;
const MAX_HELP_BYTES: usize = 262_144;

/// Arguments of one launch and the subcommand whose help declares them.
pub struct Requirement {
    pub command: Vec<String>,
    pub args: Vec<String>,
}

impl Requirement {
    pub fn new(command: &[&str], args: Vec<String>) -> Self {
        Self {
            command: command.iter().map(|&word| word.to_owned()).collect(),
            args,
        }
    }

    fn options(&self) -> impl Iterator<Item = &str> {
        self.args
            .iter()
            .map(String::as_str)
            .filter(|arg| arg.starts_with('-') && *arg != "-")
            .map(|arg| if arg == "-c" { "--config" } else { arg })
    }
}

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

/// A candidate CLI. Each help text is read at most once per instance.
pub struct Installation<'a> {
    pub argv: Vec<OsString>,
    pub version: Option<String>,
    /// Why the candidate is unsupported, None when it is compatible.
    pub problem: Option<String>,
    provider: Provider,
    cwd: &'a Path,
    stop: &'a Stop,
    deadline: Instant,
    help: HashMap<Vec<String>, Option<BTreeSet<String>>>,
}

impl<'a> Installation<'a> {
    pub fn new(
        provider: Provider,
        argv: Vec<OsString>,
        cwd: &'a Path,
        stop: &'a Stop,
        deadline: Instant,
    ) -> Self {
        Self {
            argv,
            version: None,
            problem: Some("The CLI did not report a usable version.".to_owned()),
            provider,
            cwd,
            stop,
            deadline,
            help: HashMap::new(),
        }
    }

    pub fn compatible(&self) -> bool {
        self.problem.is_none()
    }

    /// Read the version, then verify the options of every requirement.
    pub async fn check(&mut self, requirements: &[Requirement]) -> Result<()> {
        self.version = self.read_version().await?;
        if self.version.is_some() {
            self.problem = self.missing(requirements).await?;
        }
        Ok(())
    }

    /// Describe why a launch is unsupported, or return None.
    pub async fn missing(&mut self, requirements: &[Requirement]) -> Result<Option<String>> {
        let mut absent = BTreeSet::new();
        for requirement in requirements {
            if !self.help.contains_key(&requirement.command) {
                let declared = self.read_help(&requirement.command).await?;
                self.help.insert(requirement.command.clone(), declared);
            }
            let Some(declared) = &self.help[&requirement.command] else {
                return Ok(Some("The CLI did not report readable help.".to_owned()));
            };
            absent.extend(
                requirement
                    .options()
                    .filter(|&option| !declared.contains(option)),
            );
        }
        Ok((!absent.is_empty()).then(|| {
            let names: Vec<&str> = absent.into_iter().collect();
            format!("The CLI lacks required options: {}.", names.join(", "))
        }))
    }

    async fn read_version(&self) -> Result<Option<String>> {
        let args = ["--version".to_owned()];
        let output = self.capture(&args, MAX_VERSION_BYTES).await?;
        let output = output.unwrap_or_default();
        Ok(std::str::from_utf8(output.trim_ascii())
            .ok()
            .filter(|line| version_output_matches(self.provider, line))
            .map(str::to_owned))
    }

    async fn read_help(&self, subcommand: &[String]) -> Result<Option<BTreeSet<String>>> {
        let mut args = subcommand.to_vec();
        args.push("--help".to_owned());
        let output = self.capture(&args, MAX_HELP_BYTES).await?;
        let text = String::from_utf8(output.unwrap_or_default()).unwrap_or_default();
        let declared = declared_options(self.provider, &text);
        Ok((!declared.is_empty()).then_some(declared))
    }

    /// The stdout of a successful probe within the limit, else None.
    async fn capture(&self, args: &[String], limit: usize) -> Result<Option<Vec<u8>>> {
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
            label: if args == ["--version"] {
                "version"
            } else {
                "help"
            },
        };
        match run_child(invocation, &mut collect, self.stop, self.deadline, None).await {
            Ok((0, _)) => Ok(Some(output)),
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
