//! A prompt or rename from its checks to the write.

use super::*;
use crate::providers::turn_active;
use crate::providers::compaction;

pub(super) enum Input {
    Turn(u64, String),
    /// The turn of `compact()`; the command's text is the core's own.
    Compact(u64),
    Rename(String),
}

impl Input {
    /// The turn the input starts.
    pub(super) fn turn(&self) -> Option<u64> {
        match self {
            Self::Turn(turn, _) | Self::Compact(turn) => Some(*turn),
            Self::Rename(_) => None,
        }
    }

    /// Whether the CLI no longer advertises the command this one sends.
    fn withdrawn(&self, compact: bool, rename: bool) -> bool {
        match self {
            Self::Turn(..) => false,
            Self::Compact(_) => !compact,
            Self::Rename(_) => !rename,
        }
    }
}

pub(super) struct Prompt {
    pub(super) input: Input,
    pub(super) deadline: Instant,
    pub(super) store_check: Option<StoreCheck>,
    pub(super) policy_check: Option<StoreCheck>,
    pub(super) write: Option<PromptWrite>,
    /// The app's text starts with "/".
    pub(super) slash: bool,
}

pub(super) struct PromptWrite {
    pub(super) receipt: transport::PromptReceipt,
    id: String,
}

pub(super) fn check_prompt_policy(policy: Option<&configured::Policy>) -> Option<StoreCheck> {
    let policy = policy?.clone();
    Some(Box::pin(async move { policy.check_prompt().await }))
}

pub(super) fn verify_child_store(store: &Store, pinned: bool) -> std::result::Result<(), Failure> {
    if pinned {
        store.verify()
    } else {
        store.verify_launch_path()
    }
}

impl<'a> Connection<'a> {
    pub(super) fn queue_input(&mut self, input: Input, stage: &'static str, timer: &str) {
        let deadline = control_deadline(timer);
        let store = self.store.clone();
        let pinned = self.pinned;
        let store_check = Box::pin(process::bounded_fs(
            stage,
            deadline,
            STORE_FAILURE,
            move || verify_child_store(&store, pinned),
        ));
        let slash = matches!(&input, Input::Turn(_, text) if text.starts_with('/'));
        self.prompt = Some(Prompt {
            slash,
            input,
            deadline,
            store_check: Some(store_check),
            policy_check: check_prompt_policy(self.settings.configured.as_ref()),
            write: None,
        });
    }

    pub(super) async fn dispatch_prompt(&mut self) -> Result<()> {
        let (compact, rename) = (self.can_compact(), self.rename_builtin);
        let overtaken = self.overtaken();
        let prompt = self.prompt.as_mut().expect("checked prompt");
        if overtaken || prompt.input.withdrawn(compact, rename) {
            // A commands-changed report can withdraw a command while it is queued,
            // and a turn of the CLI's own can start meanwhile.
            let started = prompt
                .write
                .as_mut()
                .is_some_and(|write| write.receipt.cancel());
            return self.input_written(started).await;
        }
        if prompt.write.is_none() {
            let id = self.prompt_ids.next();
            let turn = prompt.input.turn();
            let text = match &mut prompt.input {
                Input::Turn(_, text) => std::mem::take(text),
                Input::Compact(_) => "/compact".to_owned(),
                Input::Rename(title) => format!("/rename {title}"),
            };
            let frame = codec::user(text, self.native_id.as_deref(), &id);
            let receipt = self
                .writer
                .guarded_prompt(
                    frame,
                    Arc::clone(&self.prompt_gate),
                    Arc::clone(self.events),
                    turn,
                )
                .map_err(|_| connection_closed())?;
            prompt.write = Some(PromptWrite { receipt, id });
        }
        self.prompt_gate.set_deadline(prompt.deadline);
        Ok(())
    }

    /// The queued input is a compaction, and the CLI runs a turn of its own now.
    fn overtaken(&self) -> bool {
        matches!(self.prompt.as_ref().map(|prompt| &prompt.input), Some(Input::Compact(_)))
            && self.turns.cli_turn().is_some()
    }

    /// The command of a queued input is gone: its caller learns why.
    async fn withdrawn(&mut self, input: &Input) -> Result<()> {
        match input.turn() {
            Some(turn) => {
                let failure = Failure::new("unsupported_operation", compaction::UNADVERTISED);
                self.fail_compaction_request(turn, failure).await
            }
            None => {
                self.events.send(ProviderEvent::TitleResult(Err(rename_unavailable()))).await?;
                Ok(())
            }
        }
    }

    /// End a compaction the CLI never received.
    pub(super) async fn fail_compaction_request(&mut self, turn: u64, failure: Failure) -> Result<()> {
        self.events.send(ProviderEvent::TurnFailure(turn, failure)).await?;
        self.events.send(ProviderEvent::Finished(turn, "failed")).await?;
        Ok(())
    }

    pub(super) async fn observe_prompt_start(&mut self) -> Result<()> {
        if let Some(write) = self
            .prompt
            .as_mut()
            .and_then(|prompt| prompt.write.as_mut())
            && let Some(started) = write.receipt.try_started()
        {
            self.input_written(started).await?;
        }
        Ok(())
    }

    pub(super) async fn input_written(&mut self, written: bool) -> Result<()> {
        let overtaken = self.overtaken();
        let Prompt {
            input,
            deadline,
            write,
            slash,
            ..
        } = self.prompt.take().expect("ready prompt");
        if !written {
            if let Input::Compact(turn) = input
                && overtaken
            {
                self.fail_compaction_request(turn, turn_active()).await?;
            } else if input.withdrawn(self.can_compact(), self.rename_builtin) {
                self.withdrawn(&input).await?;
            }
            return Ok(());
        }
        let prompt_id = write.expect("written prompt").id;
        let requested = matches!(input, Input::Compact(_)).then(Default::default);
        if let Input::Compact(turn) = input {
            self.records.sent(turn);
        }
        let id = match input {
            Input::Turn(id, _) | Input::Compact(id) => id,
            Input::Rename(title) => {
                self.rename = Some(Rename {
                    title,
                    prompt_id,
                    deadline,
                    notified: false,
                });
                return Ok(());
            }
        };
        if self.settings.configured.is_some() {
            self.configured_turn.prompt = Some(prompt_id.clone());
            if !self.attested && self.verification.is_none() {
                self.attest_by = Some(deadline);
            }
        }
        self.app_prompted(id, &prompt_id)?;
        // A turn of the CLI's own keeps its open calls.
        if self.turns.cli_turn().is_none() {
            self.output.start_turn();
        }
        self.turns.sent(id, &prompt_id);
        self.turns.named = false;
        self.turns.init_by = None;
        self.turn = Some(Turn {
            id,
            prompt_id,
            interrupt: None,
            interrupt_ack: false,
            outcome: None,
            pending_usage: None,
            initialized: false,
            refused: false,
            answered: false,
            slash,
            compaction: Default::default(),
            requested,
        });
        Ok(())
    }
}
