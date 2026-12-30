//! What one CLI invocation passes, and which of it the CLI's help must show.

use super::{Permission, Provider};
use crate::rules::evidence::RunOptIn;
use serde_json::Value;
use std::ffi::{OsStr, OsString};

pub(super) mod claude;
pub(super) mod codex;
pub(super) mod local_only;
pub(super) mod select;

/// One CLI invocation. It drives both the argv and the options to verify.
pub struct Launch {
    pub globals: Vec<String>,
    pub scope: Vec<String>,
    pub args: Vec<String>,
    pub nested: Option<Nested>,
    pub(crate) run_feature: Option<RunOptIn>,
}

/// A subcommand after a launch's `args`. Each side of it is checked against
/// its own help, so the options before it stay with the parent subcommand.
pub struct Nested {
    /// The full scope, parent words included.
    pub scope: Vec<String>,
    pub args: Vec<String>,
    /// The positional arguments the nested help's usage line must name. A
    /// CLI that answers an unknown subcommand with its parent's help fails.
    pub positionals: &'static [&'static str],
}

/// What one subcommand's help has to show.
pub struct Requirement<'a> {
    pub scope: &'a [String],
    pub options: Vec<&'a str>,
    pub positionals: Option<&'static [&'static str]>,
}

/// The option names among launch arguments. A help declares an option without
/// the value that an argument can carry after `=`.
fn options(args: &[String]) -> Vec<&str> {
    args.iter()
        .filter(|arg| arg.starts_with('-') && *arg != "-")
        .map(|arg| arg.split_once('=').map_or(arg.as_str(), |(name, _)| name))
        .collect()
}

impl Launch {
    pub(super) fn new(scope: &[&str], args: Vec<String>) -> Self {
        Self {
            globals: Vec::new(),
            scope: scope.iter().map(|&word| word.to_owned()).collect(),
            args,
            nested: None,
            run_feature: None,
        }
    }

    pub fn argv(&self) -> impl Iterator<Item = &String> {
        let nested = self.nested.iter().flat_map(|nested| {
            let words = nested.scope.get(self.scope.len()..).unwrap_or_default();
            words.iter().chain(&nested.args)
        });
        self.globals
            .iter()
            .chain(&self.scope)
            .chain(&self.args)
            .chain(nested)
    }

    /// Update the restricted allowlist and let the existing help probe check both switches.
    pub(crate) fn enable_claude_web_search(&mut self, permissions: Permission) {
        let baseline: &[&str] = match permissions {
            Permission::WorkspaceRead => &CLAUDE_READ_TOOLS,
            Permission::PromptOnly => &[],
        };
        let tools = baseline
            .iter()
            .copied()
            .chain([CLAUDE_WEB_SEARCH])
            .collect::<Vec<_>>()
            .join(",");
        for flag in ["--tools", "--allowedTools"] {
            if let Some(position) = self.args.iter().position(|argument| argument == flag) {
                self.args[position + 1] = tools.clone();
            } else {
                self.args.extend([flag.to_owned(), tools.clone()]);
            }
        }
    }

    /// What each subcommand's help has to show.
    pub fn required(&self) -> impl Iterator<Item = Requirement<'_>> {
        let plain = |scope, args| Requirement {
            scope,
            options: options(args),
            positionals: None,
        };
        let globals = (!self.globals.is_empty()).then(|| plain(&[][..], &self.globals));
        let nested = self.nested.iter().map(move |nested| Requirement {
            positionals: Some(nested.positionals),
            ..plain(&nested.scope, &nested.args)
        });
        globals
            .into_iter()
            .chain([plain(&self.scope, &self.args)])
            .chain(nested)
    }
}

/// Claude lists this option only in prose. Its declared counterpart is `--system-prompt`.
pub(crate) const SYSTEM_PROMPT_FILE_FLAG: &str = "--system-prompt-file";

pub(crate) struct FileOperand(usize);

impl Launch {
    /// Include the flag in the same scoped requirements as the other options.
    /// Fill the operand at launch so a Codex schema path stays native.
    ///
    /// Process listings can expose inline Claude schemas and both providers'
    /// report instructions. Keep secrets out of those values. Prompts stay on stdin.
    pub(crate) fn add_output_schema(&mut self, provider: Provider) -> FileOperand {
        self.run_feature = Some(RunOptIn::OutputSchema);
        self.add_run_option(RunOptIn::OutputSchema.flag(provider), String::new())
    }

    /// Add the option a run opt-in needs, for a help check without a payload.
    pub(crate) fn add_opt_in_option(&mut self, provider: Provider, opt_in: RunOptIn) {
        self.run_feature = Some(opt_in);
        // Claude's partial-message switch is already present on every clean launch.
        if opt_in != RunOptIn::AnswerDeltas {
            self.add_run_option(opt_in.flag(provider), String::new());
        }
    }

    /// The model of `codex exec`, filled once the catalog resolved a short name.
    pub(crate) fn add_model_operand(&mut self) -> FileOperand {
        self.add_run_option("--model", String::new())
    }

    /// Replace the default prompt. The text stays in a file, out of process listings.
    pub(crate) fn add_system_prompt_file(&mut self) -> FileOperand {
        self.add_run_option(SYSTEM_PROMPT_FILE_FLAG, String::new())
    }

    fn add_run_option(&mut self, flag: &str, value: String) -> FileOperand {
        // Codex exec options stay before the prompt positional or nested resume.
        let insertion =
            self.args.len() - usize::from(self.args.last().is_some_and(|arg| arg == "-"));
        self.args
            .splice(insertion..insertion, [flag.to_owned(), value]);
        FileOperand(self.globals.len() + self.scope.len() + insertion + 1)
    }

    /// Add the instruction to the already restricted launch without changing its tools.
    pub(crate) fn add_reports(&mut self, provider: Provider, spec: &crate::run::reports::ReportSpec) {
        self.run_feature = Some(RunOptIn::Reports);
        let value = match provider {
            Provider::Claude => spec.claude_instruction(),
            Provider::Codex => format!("developer_instructions={}", json_string(&spec.instruction())),
        };
        self.add_run_option(RunOptIn::Reports.flag(provider), value);
    }
}

impl RunOptIn {
    /// The CLI option that carries this opt-in, named when help lacks it.
    pub(crate) fn flag(self, provider: Provider) -> &'static str {
        match (self, provider) {
            (Self::OutputSchema, Provider::Claude) => "--json-schema",
            (Self::OutputSchema, Provider::Codex) => "--output-schema",
            (Self::Reports, Provider::Claude) => "--append-system-prompt",
            (Self::Reports, Provider::Codex) => "--config",
            (Self::AnswerDeltas, Provider::Claude) => "--include-partial-messages",
            (Self::AnswerDeltas, Provider::Codex) => {
                unreachable!("clean Codex D is excluded before launch selection")
            }
        }
    }
}

impl FileOperand {
    pub(crate) fn bind(self, launch_args: &mut [OsString], value: &OsStr) {
        launch_args[self.0] = value.to_owned();
    }
}

pub(crate) const CLAUDE_READ_TOOLS: [&str; 3] = ["Read", "Glob", "Grep"];

pub(super) const CLAUDE_WEB_SEARCH: &str = "WebSearch";

/// JSON string syntax, which TOML accepts for basic strings.
fn json_string(value: &str) -> String {
    Value::String(value.to_owned()).to_string()
}
