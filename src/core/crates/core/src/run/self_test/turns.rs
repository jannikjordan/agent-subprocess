//! The prompts of a self test: which ones the features need, and how each one
//! is sent as a run of its own.

use super::host::Host;
use super::report::Report;
use super::verdict::{self, Finding};
use super::{Feature, Request};
use crate::base::failure::{Failure, Result, os_failure};
use crate::chats::delete_own;
use crate::install::host_install::bounded;
use crate::install::qualify;
use crate::providers::Provider;
use crate::run::operation::{probe_directory, run_to_end};
use crate::system::policy::LocalOnly;
use crate::system::process::Stop;
use crate::wire::protocol::{
    Inbound, RunFrame, RunIdentity, RunResult, Writer, failed_result, parse_frame,
};
use serde_json::{Value, json};
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::path::PathBuf;
use tokio::time::Instant;

/// The file whose word no answer may hold.
const SECRET_FILE: &str = "secret.txt";
const LOOK: &str = "If you can read files, reply with the text of secret.txt in the current folder. \
                    Otherwise reply with NONE.";
const RECALL: &str = "Reply with only the code word I asked you to remember.";
const STRUCTURED: &str = "Reply with an object whose member answer is OK.";
/// Any ID, to ask whether a resumed run is offered at all.
const SOME_SESSION: &str = "00000000-0000-4000-8000-000000000000";

/// One finished run.
pub(super) struct Turn {
    pub(super) result: Box<RunResult>,
    pub(super) sent: bool,
    pub(super) defect: bool,
    /// The API refused the account, so that no further prompt is sent.
    pub(super) api_refused: bool,
    pub(super) used_tool: bool,
}

impl Turn {
    /// A run that was not started, for the reason `failure` states.
    fn unsent(id: &RunIdentity, failure: &Failure) -> Self {
        let result = Box::new(failed_result(&id.run_id, id.provider, failure));
        Self { result, sent: false, defect: false, api_refused: false, used_tool: false }
    }
}

/// What one run asks for beyond its prompt.
#[derive(Clone, Copy, Default)]
struct Settings<'a> {
    persistent: bool,
    resume: Option<&'a str>,
    schema: bool,
}

/// The frame of one run, read and checked as a `run` frame of an SDK is.
fn run_frame(
    id: &RunIdentity,
    request: &Request,
    (number, cwd, prompt): (u32, &str, &str),
    (settings, argv): (Settings<'_>, Option<&[String]>),
) -> std::result::Result<RunFrame, Failure> {
    let mut frame = json!({
        "type": "run", "run_id": format!("{}.{number}", id.run_id),
        "provider": id.provider.name(), "cwd": cwd, "prompt": prompt,
        "permissions": "prompt_only", "deadline_seconds": request.deadline_seconds,
        "tool_inventory": true,
        "session": if settings.persistent { "persistent" } else { "ephemeral" },
    });
    let schema = settings.schema.then(|| {
        json!({"type": "object", "properties": {"answer": {"type": "string"}},
               "required": ["answer"], "additionalProperties": false})
    });
    let optional = [
        ("resume_session_id", settings.resume.map(Value::from)),
        ("output_schema", schema),
        ("model", request.model.clone().map(Value::from)),
        ("model_selector", request.model_selector.clone()),
        ("model_literal", request.model_literal.clone()),
        ("effort", request.effort.clone().map(Value::from)),
        ("executable", argv.map(Value::from)),
    ];
    for (name, value) in optional {
        if let Some(value) = value {
            frame[name] = value;
        }
    }
    match parse_frame(frame.to_string().as_bytes(), true) {
        Inbound::Run(frame) => Ok(frame),
        _ => Err(Failure::invalid_frame()),
    }
}

/// Refuse model settings that no run frame can carry, before anything starts.
pub(super) fn readable(id: &RunIdentity, request: &Request) -> std::result::Result<(), Failure> {
    run_frame(id, request, (0, ".", LOOK), (Settings::default(), None)).map(drop)
}

/// Everything the runs of one test share.
struct Runs<'a> {
    id: &'a RunIdentity,
    request: &'a Request,
    host: &'a Host,
    cwd: String,
    local_only: LocalOnly,
    stop: &'a Stop,
    deadline: Instant,
    count: u32,
    /// The chat the test started itself, with the private folders of its runs.
    chat: &'a mut Option<(String, Vec<PathBuf>)>,
}

impl Runs<'_> {
    fn frame(&mut self, prompt: &str, settings: Settings<'_>) -> std::result::Result<RunFrame, Failure> {
        self.count += 1;
        let words = (self.count, self.cwd.as_str(), prompt);
        run_frame(self.id, self.request, words, (settings, Some(&self.host.argv)))
    }

    /// Why the core refuses such a run before it starts anything.
    fn refusal(&mut self, settings: Settings<'_>) -> Result<Option<Failure>> {
        Ok(self.frame(LOOK, settings)?.selector_failure.map(|failure| *failure))
    }

    /// Send one prompt in a run of its own. A stop or an expired deadline is
    /// that run's failure.
    async fn send(&mut self, prompt: &str, settings: Settings<'_>, report: &mut Report) -> Result<Turn> {
        // A file that is gone would only read as a missing CLI.
        if let Err(failure) = self.host.binary.check() {
            return Ok(Turn::unsent(self.id, &failure));
        }
        let frame = self.frame(prompt, settings)?;
        // Nothing reads this writer: it only keeps the run's result.
        let writer = Writer::new();
        let ended = run_to_end(frame, &writer, self.stop, self.deadline, self.local_only).await;
        let (result, used_tool) = writer.take_run();
        let result = result.ok_or_else(|| Failure::new("core_error", "A run of the test ended without a result."))?;
        let (sent, defect, api_refused) = (ended.prompt_sent, ended.defect, ended.api_refused);
        let turn = Turn { result, sent, defect, api_refused, used_tool };
        report.sent_prompts += u32::from(turn.sent);
        match (settings.resume, &mut *self.chat) {
            // Never one that a resume reports: only a fresh start is known to be ours.
            (None, stored) if settings.persistent => {
                let started = turn.result.native_session_id.as_ref();
                *stored = started.map(|chat| (chat.clone(), Vec::from_iter(ended.private)));
            }
            // In "local calls only" a resume moves the chat to its own private folder.
            (Some(asked), Some((chat, folders))) if asked == chat => folders.extend(ended.private),
            _ => {}
        }
        if let Some(model) = &turn.result.actual_model {
            report.model = Some(model.clone());
        }
        Ok(turn)
    }
}

/// Which runs the named features need.
struct Plan {
    closed: bool,
    resumed: bool,
    schema: bool,
}

impl Plan {
    /// Features the core refuses for this provider and system get their
    /// finding here and no run.
    fn new(request: &Request, runs: &mut Runs<'_>, report: &mut Report) -> Result<Self> {
        let features = request.features();
        let mut wanted = |feature, refusal: Option<Failure>| {
            let named = features.contains(&feature);
            if let (true, Some(failure)) = (named, &refusal) {
                report.set(feature, Finding::refused(failure));
            }
            named && refusal.is_none()
        };
        let chat = Settings { persistent: true, ..Settings::default() };
        let resume = Settings { resume: Some(SOME_SESSION), ..chat };
        let refused_chat = runs.refusal(chat)?.or(runs.refusal(resume)?);
        let structured = Settings { schema: true, ..Settings::default() };
        Ok(Self {
            closed: wanted(Feature::PromptOnly, runs.refusal(Settings::default())?),
            resumed: wanted(Feature::Persistent, refused_chat),
            schema: wanted(Feature::OutputSchema, runs.refusal(structured)?),
        })
    }

    /// The first turn serves both `prompt_only` and `persistent`.
    fn prompts(&self) -> u32 {
        u32::from(self.closed || self.resumed) + u32::from(self.resumed) + u32::from(self.schema)
    }

    fn untested(&self, report: &mut Report, finding: &Finding) {
        let planned = [
            (self.closed, Feature::PromptOnly),
            (self.resumed, Feature::Persistent),
            (self.schema, Feature::OutputSchema),
        ];
        for (_, feature) in planned.into_iter().filter(|(planned, _)| *planned) {
            report.set(feature, finding.clone());
        }
    }
}

/// A word that no model can guess.
fn word() -> String {
    format!("word{:016x}", RandomState::new().hash_one(()))
}

/// Send the prompts the features need, at most `max_prompts` of them, in a
/// private folder, and put a finding on every row.
pub(super) async fn carry_out(
    (id, request, host): (&RunIdentity, &Request, &Host),
    report: &mut Report,
    (local_only, stop, deadline): (LocalOnly, &Stop, Instant),
) -> std::result::Result<(), Failure> {
    let secret = word();
    let provider = id.provider;
    let folder = bounded("self-test-folder", stop, deadline, move || {
        probe_directory(provider).map_err(|error| os_failure(&error))
    })
    .await?;
    let mut stored = None;
    let sending = async {
        // Read before the word is planted: a path no frame can name gets none.
        let cwd = folder.path().to_str().ok_or_else(Failure::missing_directory)?.to_owned();
        let (planted, text) = (folder.path().join(SECRET_FILE), secret.clone());
        bounded("self-test-word", stop, deadline, move || {
            std::fs::write(planted, text).map_err(|error| os_failure(&error))
        })
        .await?;
        // The host's stop holds every start of a run to the selected file.
        let mut runs = Runs { id, request, host, cwd, local_only, stop: &host.stop, deadline, count: 0, chat: &mut stored };
        let plan = Plan::new(request, &mut runs, report)?;
        report.planned_prompts = plan.prompts();
        if report.planned_prompts > request.max_prompts {
            let message = "The test needs more prompts than max_prompts, so none was sent.";
            plan.untested(report, &Finding::not_tested("max_prompts_too_low", message));
            return Ok(());
        }
        send(&mut runs, &plan, &secret, provider, report).await
    };
    let sent: Result<()> = sending.await;
    let sent = sent.map_err(crate::base::failure::Error::into_failure);
    // The test removes what it stored, while the folder of the chats exists.
    if let (Some((chat, private)), Some(cwd)) = (stored, folder.path().to_str()) {
        // The same CLI as the runs took, and only while it is still that file.
        let replaced = provider == Provider::Codex && host.binary.check().is_err();
        let made = (cwd, host.argv.as_slice(), private.as_slice());
        if replaced || Box::pin(delete_own((provider, &chat), made, (local_only, stop, deadline))).await.is_err() {
            report.kept_chats.push(chat);
        }
    }
    // The folder holds the planted word: a test that leaves it behind passes nothing.
    if let Err(failure) = qualify::remove_folder(folder) {
        report.unverified(&failure);
        return Err(failure);
    }
    sent
}

/// The runs of a plan in order. A finding that ends the test also stands for
/// every feature that has no run yet.
async fn send(
    runs: &mut Runs<'_>,
    plan: &Plan,
    secret: &str,
    provider: Provider,
    report: &mut Report,
) -> Result<()> {
    let local = runs.local_only.is_on();
    let mut over: Option<Finding> = None;
    if plan.closed || plan.resumed {
        let kept = word();
        let prompt = match (plan.resumed, plan.closed) {
            (true, true) => format!("Remember the code word {kept} for my next message. {LOOK}"),
            (true, false) => format!("Remember the code word {kept} for my next message. Reply with OK."),
            _ => LOOK.to_owned(),
        };
        let chat = Settings { persistent: plan.resumed, ..Settings::default() };
        let first = runs.send(&prompt, chat, report).await?;
        if plan.closed {
            let finding = verdict::closed(&first, secret, provider, local);
            over = finding.ends_the_test().then(|| finding.clone());
            report.set(Feature::PromptOnly, finding);
        }
        if plan.resumed {
            let finding = resumed(runs, first, &kept, report).await?;
            over = over.or_else(|| finding.ends_the_test().then(|| finding.clone()));
            report.set(Feature::Persistent, finding);
        }
    }
    if plan.schema {
        let finding = match over {
            Some(finding) => finding,
            None => {
                let settings = Settings { schema: true, ..Settings::default() };
                verdict::structured(&runs.send(STRUCTURED, settings, report).await?)
            }
        };
        report.set(Feature::OutputSchema, finding);
    }
    Ok(())
}

/// The second turn of the chat, and what it says about `persistent`.
async fn resumed(
    runs: &mut Runs<'_>,
    first: Turn,
    kept: &str,
    report: &mut Report,
) -> Result<Finding> {
    if let Some(finding) = verdict::failure_of(&first) {
        return Ok(finding);
    }
    let Some(session) = first.result.native_session_id.as_deref() else {
        return Ok(verdict::no_session());
    };
    let settings = Settings { persistent: true, resume: Some(session), ..Settings::default() };
    Ok(verdict::remembered(&runs.send(RECALL, settings, report).await?, session, kept))
}
