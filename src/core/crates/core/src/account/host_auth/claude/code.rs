//! Sign-in with a link and a code: `claude auth login` on pipes. The app shows
//! the link and hands the code back; the CLI exchanges and stores it.

use crate::system::process::StartGate;
use super::super::codes::Submission;
use super::super::{Codes, Event, Progress, address, interruption, table};
use crate::base::failure::{Failure, Result};
use crate::system::process::{self, ChildOutput, Spec};
use crate::wire::protocol::SignInCode;
use std::cell::Cell;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{Duration, Instant};

/// The most one output may hold before the link is out, and is kept after it.
const OUTPUT_LIMIT: usize = 16 * 1024;
const LINK_WAIT: Duration = Duration::from_secs(30);

/// Where the one attempt stands. A code is written only while it is awaited.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Link,
    Code,
    Used,
}

struct Attempt<'a> {
    events: &'a Event<'a>,
    deadline: Instant,
    step: Cell<Step>,
    rejected: Cell<bool>,
}

fn unreadable() -> Failure {
    Failure::unsupported("Claude Code did not show a sign-in link the library can use.")
}

fn failed() -> Failure {
    Failure::new("auth_flow_failed", table::AUTH_MESSAGE_AUTH_FLOW_FAILED)
}

/// Run the CLI's sign-in until it exits.
pub(super) async fn login(
    (mut spec, gate): (Spec, StartGate),
    events: &Event<'_>,
    deadline: Instant,
    codes: &Codes,
) -> Result<()> {
    spec.label = "claude-auth-code";
    spec.env.retain(|(name, _)| !name.eq_ignore_ascii_case("BROWSER"));
    // A launcher that does not exist: nothing opens on this host, and no
    // process gets the link as an argument.
    spec.env.push(("BROWSER".into(), spec.cwd.join("no-browser").into()));
    let attempt = Attempt {
        events,
        deadline,
        step: Cell::new(Step::Link),
        rejected: Cell::new(false),
    };
    let (exit, settled) =
        process::with_login_child((spec, gate), events.stop, deadline, |input, output, errors| {
            attempt.talk(input, output, errors, codes)
        })
        .await;
    if !settled {
        return Err(Failure::new("auth_cleanup_unsafe", process::AUTH_VERIFICATION_UNSAFE).into());
    }
    match exit? {
        _ if attempt.rejected.get() => Err(Failure::new(
            "auth_code_rejected",
            table::AUTH_MESSAGE_AUTH_CODE_REJECTED,
        )
        .into()),
        0 if attempt.step.get() == Step::Used => Ok(()),
        0 if attempt.step.get() == Step::Link => Err(unreadable().into()),
        _ => Err(failed().into()),
    }
}

impl Attempt<'_> {
    /// Read both outputs until they end, and answer each submitted code.
    async fn talk(
        &self,
        mut input: impl AsyncWrite + Unpin,
        mut output: ChildOutput,
        errors: Option<ChildOutput>,
        codes: &Codes,
    ) -> Result<()> {
        let mut errors: ChildOutput = errors.unwrap_or_else(|| Box::new(tokio::io::empty()));
        let (mut shown, mut warned) = (Vec::new(), Vec::new());
        let (mut shown_open, mut warned_open) = (true, true);
        let (mut first, mut second) = ([0; 1024], [0; 1024]);
        let link_until = Instant::now() + LINK_WAIT;
        #[cfg(debug_assertions)]
        let link_until = crate::base::hooks::spawn_delay("claude-auth-link-wait")
            .map_or(link_until, |wait| Instant::now() + wait);
        while shown_open || warned_open {
            tokio::select! {
                biased;
                // First, so that a code sent before the link is refused.
                code = codes.recv(), if self.step.get() != Step::Code => {
                    self.answer(code, &mut input).await?;
                }
                () = tokio::time::sleep_until(link_until), if self.step.get() == Step::Link => {
                    return Err(unreadable().into());
                }
                // Before the other output: a warning printed ahead of the prompt
                // is read ahead of it too.
                read = errors.read(&mut second), if warned_open => {
                    warned_open = self.keep(&mut warned, &second[..read.unwrap_or(0)])?;
                }
                read = output.read(&mut first), if shown_open => {
                    shown_open = self.keep(&mut shown, &first[..read.unwrap_or(0)])?;
                }
                // Last while a code is awaited: output that is already there
                // ends the attempt before the code can answer it.
                code = codes.recv(), if self.step.get() == Step::Code => {
                    if self.answer(code, &mut input).await? {
                        // What the CLI says about the code comes after it.
                        shown.clear();
                        warned.clear();
                    }
                }
            }
            match self.step.get() {
                Step::Link => {
                    if let Some(url) = link(&shown)? {
                        self.events.emit(Progress::Code(url), self.deadline)?;
                        self.step.set(Step::Code);
                    }
                }
                Step::Used => {
                    let rejection = table::AUTH_CODE_REJECTED_OUTPUT;
                    if [&shown, &warned].iter().any(|text| find(text, rejection).is_some()) {
                        self.rejected.set(true);
                    }
                }
                Step::Code => {}
            }
        }
        Ok(())
    }

    /// Add what one output printed; false at its end.
    fn keep(&self, buffer: &mut Vec<u8>, read: &[u8]) -> Result<bool> {
        // Anything after the prompt may be a question the code would answer.
        if self.step.get() == Step::Code && !blank(read) {
            return Err(unreadable().into());
        }
        buffer.extend_from_slice(read);
        if let Some(excess) = buffer.len().checked_sub(OUTPUT_LIMIT) {
            if self.step.get() == Step::Link {
                return Err(unreadable().into());
            }
            buffer.drain(..excess);
        }
        Ok(!read.is_empty())
    }

    /// Write an awaited, well-formed code once and tell the app what became of
    /// it. No code is one the reader refused. True when it was written.
    async fn answer(
        &self,
        code: Submission,
        input: &mut (impl AsyncWrite + Unpin),
    ) -> Result<bool> {
        let code = code.as_ref().map(SignInCode::expose).map_err(|refusal| *refusal);
        let (refusal, written) = match code {
            _ if self.step.get() != Step::Code => (Some(table::AUTH_MESSAGE_CODE_NOT_AWAITED), false),
            Ok(code) if well_formed(code) => {
                if self.events.stop.is_set() {
                    return Err(interruption(self.events.stop).into());
                }
                process::check_deadline(self.deadline)?;
                // Used before the write: an unclear write is never tried again.
                self.step.set(Step::Used);
                let line = format!("{code}\n");
                input.write_all(line.as_bytes()).await.map_err(|_| failed())?;
                input.flush().await.map_err(|_| failed())?;
                (None, true)
            }
            Ok(_) => (Some(table::AUTH_MESSAGE_CODE_FORMAT), false),
            Err(refusal) => (Some(refusal), false),
        };
        self.events
            .emit(Progress::CodeAnswer(refusal), self.deadline)?;
        Ok(written)
    }
}

fn well_formed(code: &str) -> bool {
    let (min, max) = table::AUTH_CODE_LENGTH;
    (min..=max).contains(&code.len())
        && code.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || table::AUTH_CODE_PUNCTUATION.as_bytes().contains(&byte)
        })
}

fn blank(text: &[u8]) -> bool {
    text.iter().all(u8::is_ascii_whitespace)
}

fn find(text: &[u8], part: &str) -> Option<usize> {
    text.windows(part.len())
        .position(|window| window == part.as_bytes())
}

/// The one link printed ahead of the code prompt, which starts a line and ends
/// the output; none while the prompt is not out.
fn link(shown: &[u8]) -> Result<Option<String>> {
    let Some(prompt) = find(shown, table::AUTH_CODE_PROMPT) else {
        return Ok(None);
    };
    let starts_line = shown[..prompt].last().is_none_or(|byte| *byte == b'\n');
    if !starts_line || !blank(&shown[prompt + table::AUTH_CODE_PROMPT.len()..]) {
        return Err(unreadable().into());
    }
    let text = std::str::from_utf8(&shown[..prompt]).map_err(|_| unreadable())?;
    let mut links = text.split_ascii_whitespace().filter(|word| word.contains("://"));
    match (links.next(), links.next()) {
        (Some(url), None) if address::code_url(url) => Ok(Some(url.into())),
        _ => Err(unreadable().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::process::stop_channel;
    use crate::wire::protocol::Writer;

    #[test]
    fn the_prompt_counts_only_at_the_start_of_a_line() {
        let shown = |before: &str| link(format!("{before}{}", table::AUTH_CODE_PROMPT).as_bytes());
        let url = "https://claude.ai/oauth/authorize?z-synthetic";
        assert_eq!(shown(&format!("{url}\n")).unwrap().as_deref(), Some(url));
        assert!(shown(&format!("{url}\nDelete everything? ")).is_err());
    }

    #[tokio::test]
    async fn output_that_is_there_is_read_before_a_code_is_written() {
        let identity = super::super::super::Identity::parse(
            serde_json::from_str(r#"{"auth_id":"a","provider":"claude","action":"sign_in"}"#)
                .unwrap(),
        )
        .unwrap();
        let (writer, (_handle, stop)) = (Writer::new(), stop_channel());
        let events = Event {
            identity: &identity,
            writer: &writer,
            stop: &stop,
            method: None,
            takes_details: false,
            gui_started: Default::default(),
            finished: Default::default(),
        };
        let attempt = Attempt {
            events: &events,
            deadline: Instant::now() + LINK_WAIT,
            step: Cell::new(Step::Code),
            rejected: Cell::new(false),
        };
        let codes = Codes::default();
        codes.push(SignInCode::read("synthetic-code#synthetic-state"));
        let mut input = Vec::new();
        let output: ChildOutput = Box::new(&b"\nDelete everything? "[..]);
        let ended = attempt.talk(&mut input, output, None, &codes).await;
        assert!(ended.is_err());
        assert!(input.is_empty());
    }
}
