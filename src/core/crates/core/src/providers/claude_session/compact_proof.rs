//! Whether `compact` is the CLI's own command in the current session. Only the
//! `initialize` reply names a command's origin, once per CLI process; what a
//! session offers comes from its own inventories. `rename` is judged apart.

use super::*;

#[derive(Default)]
pub(super) struct CompactProof {
    /// The `initialize` reply marks the process's own `compact` as built in.
    builtin: bool,
    /// A list named another origin; that stands for the whole process.
    replaced: bool,
    /// The session's latest inventory: the session it named, and whether it
    /// offers the command. Unknown after a reset until one arrives.
    offered: Option<(Option<String>, bool)>,
}

impl CompactProof {
    pub(super) fn initialized(&mut self, commands: &Value) {
        self.builtin = codec::supports_builtin(commands, "compact");
        // An inventory that came first says what the session offers.
        self.offered.get_or_insert((None, self.builtin));
    }

    /// A list that names origins. Another origin takes the mark away for good.
    pub(super) fn listed(&mut self, session: Option<&str>, commands: &Value) {
        let named = codec::answers_to(commands, "compact").next().is_some();
        self.replaced |= named && !codec::supports_builtin(commands, "compact");
        self.offered = Some((session.map(str::to_owned), named));
    }

    /// The names of a `system/init`. A project command looks like the built-in
    /// here, so they only say whether the session offers the name.
    pub(super) fn observe_init(&mut self, init: &Value) {
        let Some(names) = init["slash_commands"].as_array() else {
            return;
        };
        let skill = init["skills"].as_array().is_some_and(|skills| skills.iter().any(|name| name == "compact"));
        let listed = names.iter().filter(|name| *name == "compact").count();
        let session = init["session_id"].as_str().map(str::to_owned);
        self.offered = Some((session, listed == 1 && !skill));
    }

    pub(super) fn session_reset(&mut self) {
        self.offered = None;
    }

    fn proven(&self, native: Option<&str>) -> bool {
        self.builtin
            && !self.replaced
            && self.offered.as_ref().is_some_and(|(session, offered)| {
                *offered && session.as_deref().zip(native).is_none_or(|(listed, own)| listed == own)
            })
    }
}

impl Connection<'_> {
    pub(super) fn can_compact(&self) -> bool {
        self.compact_proof.proven(self.native_id.as_deref())
    }

    /// Tell the driver whether `compact` is available, when that changes.
    pub(super) async fn report_commands(&mut self) -> Result<()> {
        let compact = self.can_compact();
        if self.app.is_none() && self.compact_reported != Some(compact) {
            self.compact_reported = Some(compact);
            self.events.send(ProviderEvent::CompactCommand(compact)).await?;
        }
        Ok(())
    }
}
