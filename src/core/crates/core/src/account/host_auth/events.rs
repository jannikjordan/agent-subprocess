//! What a sign-in or sign-out tells while it runs.

use super::*;

/// Sensitive progress has one encoder and no debug or generic serialization.
pub(crate) enum Progress {
    Started,
    Browser(String),
    Device(String, String),
    Terminal,
    Gui,
    Code(String),
    /// What became of a submitted code: the sentence of a refusal, if any.
    CodeAnswer(Option<&'static str>),
}

pub(crate) struct Event<'a> {
    pub(super) identity: &'a Identity,
    pub(super) writer: &'a Writer,
    pub(super) stop: &'a Stop,
    pub(super) method: Option<Method>,
    /// The SDK takes the sign-in details; an older one refuses unknown members.
    pub(super) takes_details: bool,
    /// The app has been told that the CLI started its GUI sign-in.
    pub(super) gui_started: std::sync::atomic::AtomicBool,
    pub(super) finished: std::sync::atomic::AtomicBool,
}

impl Event<'_> {
    pub(super) fn finish(&self, snapshot: Snapshot, cancellation: Option<&str>, error: Option<Failure>) {
        if self
            .finished
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let mut result = self.identity.envelope();
        result["status"] = json!(snapshot.status.name());
        result["plan"] = json!(snapshot.plan);
        result["cancellation"] = json!(cancellation);
        // Only a status that succeeded tells more than the plan.
        if self.takes_details && error.is_none() {
            let details = snapshot.details;
            if let Some(ends_at) = details.ends_at {
                result["sign_in_ends_at"] = json!(ends_at);
            }
            if let Some(email) = details.email {
                result["account_email"] = json!(email);
            }
        }
        let route = public::Route {
            provider: self.identity.provider,
            action: self.identity.action,
            method: self.method,
            gui_started: self.gui_started.load(std::sync::atomic::Ordering::Relaxed),
        };
        let error = error.map(|error| public::failure(&route, &snapshot.status, error));
        set_outcome(&mut result, error);
        self.writer.finish_auth(result);
    }

    pub(super) fn emit(&self, progress: Progress, deadline: Instant) -> Result<()> {
        let gui = matches!(progress, Progress::Gui);
        if self.writer.auth_event(
            self.identity.envelope(),
            progress,
            self.stop.clone(),
            deadline,
        ) {
            if gui {
                self.gui_started
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            return Ok(());
        }
        crate::system::process::check_deadline(deadline)?;
        if self.stop.is_set() {
            return Err(interruption(self.stop).into());
        }
        Err(Failure::new(
            "auth_flow_failed",
            "The sign-in challenge could not be delivered.",
        )
        .into())
    }
}

impl Progress {
    pub(crate) fn encode(self, mut envelope: Value, sequence: u64) -> Value {
        let (kind, data) = match self {
            Self::Terminal => ("terminal_started", json!({})),
            Self::Gui => ("gui_started", json!({})),
            Self::Started => ("started", json!({})),
            Self::Browser(url) => ("browser_challenge", json!({"url":url})),
            Self::Device(url, code) => ("device_challenge", json!({"url":url, "code":code})),
            Self::Code(url) => ("code_challenge", json!({"url":url})),
            Self::CodeAnswer(refusal) => (
                "code_answer",
                json!({"error_code":refusal.map(|_| "invalid_request"), "message":refusal}),
            ),
        };
        envelope["type"] = json!("auth_event");
        envelope["kind"] = json!(kind);
        envelope["data"] = data;
        envelope["sequence"] = json!(sequence);
        envelope
    }

    pub(crate) fn timeout_failure(&self) -> Failure {
        public::timeout(matches!(self, Self::Device(..)))
    }

    pub(crate) fn is_challenge(&self) -> bool {
        !matches!(self, Self::Started | Self::Gui | Self::CodeAnswer(_))
    }
}
