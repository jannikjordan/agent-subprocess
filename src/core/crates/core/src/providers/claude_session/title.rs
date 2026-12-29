//! The title of a session and its rename.

use super::checked::Checked;
use super::*;

pub(super) struct Rename {
    pub(super) title: String,
    pub(super) prompt_id: String,
    pub(super) deadline: Instant,
    pub(super) notified: bool,
}

pub(super) fn unconfirmed_title() -> Failure {
    Failure::new("provider_error", "Claude did not confirm the title change.")
}

pub(super) fn valid_title(title: &str) -> bool {
    !title.is_empty()
        && title == title.trim()
        && title.len() <= super::session_events::TEXT
        && !title.chars().any(char::is_control)
}

pub(super) fn rename_unavailable() -> Failure {
    Failure::new(
        "unsupported_operation",
        "Claude did not advertise a local rename command.",
    )
}

pub(super) fn invalid_title() -> Failure {
    Failure::invalid_request("Choose a nonempty single-line Claude session title.")
}

impl<'a> Connection<'a> {
    pub(super) fn observe_commands(&mut self, frame: &Value) {
        let id = frame["session_id"].as_str().filter(|id| is_session_id(id));
        let builtins = codec::Builtins::of(&frame["commands"]);
        if self.attested {
            if id.is_some() && id == self.native_id.as_deref() {
                self.builtins = self.builtins.and(builtins);
            }
        } else {
            // Reconcile the latest list at attestation and retain any conflict.
            let builtins = match &self.pending_commands {
                Some((previous, kept)) if previous.as_deref() == id => builtins.and(*kept),
                Some(_) => Default::default(),
                None => builtins,
            };
            self.pending_commands = Some((id.map(str::to_owned), builtins));
        }
    }

    /// The commands the latest lists advertise. A list that waits for the
    /// attestation can already withdraw one, never add one.
    pub(super) fn advertised(&self) -> codec::Builtins {
        let listed = self.builtins.and(self.listed.allows());
        match &self.pending_commands {
            Some((_, pending)) => listed.and(*pending),
            None => listed,
        }
    }

    /// Tell the driver whether `compact` is available, when that changes.
    pub(super) async fn report_commands(&mut self) -> Result<()> {
        let compact = self.advertised().compact;
        if self.app.is_none() && self.compact_reported != Some(compact) {
            self.compact_reported = Some(compact);
            self.events.send(ProviderEvent::CompactCommand(compact)).await?;
        }
        Ok(())
    }

    pub(super) fn observe_title(&mut self, frame: &Value) {
        let Ok(id) = codec::id(&frame["uuid"]) else {
            return;
        };
        if self.rename_notice_ids.contains(id) {
            return;
        }
        let can_record = self.rename_notice_ids.len() < RENAME_NOTICE_IDS;
        if can_record {
            self.rename_notice_ids.insert(id.to_owned());
        }
        // A full history cannot vouch for a later notice.
        self.builtins.rename &= self.rename_notice_ids.len() < RENAME_NOTICE_IDS;
        if let Some(rename) = &mut self.rename
            && codec::prompt_match(frame, &rename.prompt_id) != Some(false)
        {
            rename.notified = can_record && frame["title"] == rename.title;
        }
    }

    pub(super) async fn rename(&mut self, title: String) -> Result<()> {
        let failure = if self.turn.is_some() || self.prompt.is_some() {
            Failure::new(
                "turn_active",
                "Wait for the Claude turn to finish before renaming.",
            )
        } else if !self.attested || self.verification.is_some() {
            Failure::new(
                "unsupported_operation",
                "Claude has not attested the session.",
            )
        } else if !self.advertised().rename {
            rename_unavailable()
        } else if !valid_title(&title) {
            invalid_title()
        } else {
            self.queue_input(
                Input::Rename(title),
                hook_label!("claude-rename-store"),
                hook_label!("claude-title"),
            );
            return Ok(());
        };
        self.events
            .send(ProviderEvent::TitleResult(Err(failure)))
            .await?;
        Ok(())
    }

    pub(super) async fn finish_rename(&mut self, frame: &Checked) -> Result<()> {
        if codec::id(&frame["uuid"]).is_err() {
            return Ok(());
        }
        if frame["session_id"].as_str() != self.native_id.as_deref()
            || frame
                .get("local_command")
                .is_some_and(|name| !matches!(name.as_str(), Some("rename" | "/rename")))
        {
            return Ok(());
        }
        let rename = self.rename.as_ref().expect("pending rename");
        let confirmed = rename.notified
            && frame["subtype"] == "success"
            && frame["is_error"] == false
            && frame["result"]
                .as_str()
                .and_then(|text| text.strip_prefix("Session renamed to: "))
                == Some(&rename.title);
        let local =
            frame["duration_api_ms"].as_u64() == Some(0) && frame["num_turns"].as_u64() == Some(0);
        match codec::prompt_match(frame, &rename.prompt_id) {
            Some(false) => return Ok(()),
            Some(true) if !local => return Err(codec::invalid().into()),
            Some(true) => {}
            // Older versions can confirm a title with both native signals.
            // A refusal without an input echo leaves the stream fenced.
            None if !(confirmed && local && frame["origin"].is_null()) => return Ok(()),
            None => {}
        }
        let rename = self.rename.take().expect("pending rename");
        self.consume(frame);
        let outcome = if confirmed {
            let data = json!({"title":rename.title,"title_source":"set"});
            self.title = Some(rename.title);
            Ok(data)
        } else {
            Err(unconfirmed_title())
        };
        self.events
            .send(ProviderEvent::TitleResult(outcome))
            .await?;
        Ok(())
    }
}
