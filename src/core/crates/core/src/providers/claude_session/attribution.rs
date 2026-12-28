//! What is known about whose turn a frame of the main agent is, once the CLI
//! may answer by itself after background work ended. No I/O.

use super::codec;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::time::Instant;

/// How long frames without a clear sign are held.
const HOLD_WAIT: Duration = Duration::from_secs(5);
const HOLD_FRAMES: usize = 64;
const HOLD_BYTES: usize = 1024 * 1024;
/// How long a user turn waits for its own `init` after a result without a sign.
const INIT_WAIT: Duration = Duration::from_secs(10);
/// Background records whose user turn is kept.
const CAUSES: usize = 1024;

/// A wait of this module, which the test hook may shorten.
fn wait(stage: &str, default: Duration) -> Instant {
    Instant::now() + crate::base::hooks::session_control_timeout(stage).unwrap_or(default)
}

/// Where the next frame of the main agent goes.
#[derive(Default)]
pub(super) enum Lane {
    /// To the user turn, as the CLI sends it.
    #[default]
    Direct,
    Held(Held),
    Cli(Cli),
}

pub(super) struct Held {
    pub(super) frames: Vec<Value>,
    bytes: usize,
    by: Instant,
}

impl Held {
    fn full(&self) -> bool {
        self.frames.len() >= HOLD_FRAMES || self.bytes >= HOLD_BYTES
    }

    /// Whether a model answered or asked here, so these frames may be an
    /// answer of the CLI's own. What the CLI says about the input is not.
    pub(super) fn answers(&self) -> bool {
        self.frames.iter().any(|frame| match frame["type"].as_str() {
            Some("assistant") => frame["message"]["model"] != "<synthetic>",
            Some("stream_event" | "control_request") => true,
            _ => false,
        })
    }
}

/// A turn of the CLI's own.
#[derive(Default)]
pub(super) struct Cli {
    /// None for an SDK without provider turns: nothing of it is shown.
    pub(super) turn: Option<u64>,
    pub(super) answered: bool,
    /// Background records started in it, which take its cause.
    pub(super) runs: Vec<String>,
}

#[derive(Default)]
pub(super) struct Attribution {
    pub(super) lane: Lane,
    /// The background tasks that run.
    background: BTreeSet<String>,
    /// One of them ended since the last result.
    ended: bool,
    /// The user turn's message was named since the last `init`.
    pub(super) named: bool,
    /// An `init` came after the last result.
    pub(super) fresh: bool,
    /// The user turn behind each background record.
    causes: BTreeMap<String, Option<u64>>,
    /// Until when the user turn's own `init` may still follow.
    pub(super) init_by: Option<Instant>,
    /// The interrupt before an unassigned user turn fails, and its limit.
    pub(super) failing: Option<(String, Instant)>,
}

impl Attribution {
    /// Whether background work ran or ended since the last result, so that a
    /// frame without a sign can belong to either turn.
    pub(super) fn unclear(&self) -> bool {
        self.ended || !self.background.is_empty()
    }

    pub(super) fn cli_turn(&self) -> Option<u64> {
        match &self.lane {
            Lane::Cli(cli) => cli.turn,
            _ => None,
        }
    }

    pub(super) fn init(&mut self) {
        self.named = false;
        self.fresh = true;
        self.init_by = None;
    }

    pub(super) fn result(&mut self) {
        self.ended = false;
        self.fresh = false;
    }

    /// Note a task record; `turn` is the open user turn.
    pub(super) fn task(&mut self, frame: &Value, turn: Option<u64>) {
        if let Some(tasks) = frame["tasks"].as_array() {
            let now: BTreeSet<String> = tasks
                .iter()
                .filter_map(|task| codec::id(&task["task_id"]).ok().map(str::to_owned))
                .collect();
            self.ended |= !self.background.is_subset(&now);
            self.background = now;
            return;
        }
        let Ok(task) = codec::id(&frame["task_id"]) else {
            return;
        };
        match frame["subtype"].as_str() {
            Some("task_started") => {
                if frame["is_backgrounded"] != false {
                    self.background.insert(task.to_owned());
                }
                if let Ok(run) = codec::id(&frame["run_id"]) {
                    self.started([run, task], frame["parent_task_id"].as_str(), turn);
                }
            }
            Some("task_notification") => self.ended |= self.background.remove(task),
            Some("task_updated")
                if matches!(
                    frame["patch"]["status"].as_str(),
                    Some("completed" | "failed" | "killed")
                ) =>
            {
                self.ended |= self.background.remove(task);
            }
            _ => {}
        }
    }

    /// Keep the cause under the run, which a result names, and the task, which
    /// a record of a sub-agent's own shell names.
    fn started(&mut self, ids: [&str; 2], parent: Option<&str>, turn: Option<u64>) {
        let inherited = parent.and_then(|parent| self.causes.get(parent).copied().flatten());
        for id in ids {
            let turn = match (&mut self.lane, inherited) {
                (_, Some(turn)) => Some(turn),
                (Lane::Cli(cli), None) => {
                    cli.runs.push(id.to_owned());
                    None
                }
                (_, None) => turn,
            };
            if self.causes.len() >= CAUSES {
                self.causes.pop_first();
            }
            self.causes.insert(id.to_owned(), turn);
        }
    }

    /// The user turn behind the run a result names.
    pub(super) fn cause(&self, run: &Value) -> Option<u64> {
        self.causes.get(run.as_str()?).copied().flatten()
    }

    /// The records a CLI turn started belong to its cause.
    pub(super) fn inherit(&mut self, cli: Cli, cause: Option<u64>) {
        for run in cli.runs {
            self.causes.insert(run, cause);
        }
    }

    /// Hold a frame; true once a bound is reached.
    pub(super) fn hold(&mut self, frame: Value) -> bool {
        if !matches!(self.lane, Lane::Held(_)) {
            self.lane = Lane::Held(Held {
                frames: Vec::new(),
                bytes: 0,
                by: wait(hook_label!("claude-hold"), HOLD_WAIT),
            });
        }
        let Lane::Held(held) = &mut self.lane else {
            unreachable!("set above");
        };
        held.bytes += frame.to_string().len();
        held.frames.push(frame);
        held.full()
    }

    pub(super) fn held_due(&self, now: Instant) -> bool {
        matches!(&self.lane, Lane::Held(held) if held.by <= now)
    }

    pub(super) fn await_init(&mut self) {
        self.init_by = Some(wait(hook_label!("claude-own-init"), INIT_WAIT));
    }

    /// The next time at which a wait here runs out.
    pub(super) fn deadline(&self) -> Option<Instant> {
        let held = match &self.lane {
            Lane::Held(held) => Some(held.by),
            _ => None,
        };
        let failing = self.failing.as_ref().map(|(_, by)| *by);
        [held, self.init_by, failing].into_iter().flatten().min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frames_are_held_until_a_bound_is_reached() {
        let mut counted = Attribution::default();
        for _ in 1..HOLD_FRAMES {
            assert!(!counted.hold(json!({"type":"assistant"})));
        }
        assert!(counted.hold(json!({"type":"assistant"})));
        let mut large = Attribution::default();
        assert!(large.hold(json!({"type":"user", "text":"x".repeat(HOLD_BYTES)})));
    }

    #[test]
    fn background_work_leaves_a_frame_unclear_until_the_next_result() {
        let mut turns = Attribution::default();
        turns.task(&json!({"subtype":"task_started", "task_id":"shell", "run_id":"r0",
            "is_backgrounded":false}), Some(1));
        assert!(!turns.unclear());
        turns.task(&json!({"subtype":"task_started", "task_id":"agent", "run_id":"r1"}), Some(1));
        turns.result();
        assert!(turns.unclear());
        turns.task(&json!({"subtype":"background_tasks_changed", "tasks":[]}), None);
        assert!(turns.unclear());
        turns.result();
        assert!(!turns.unclear());
        assert_eq!(turns.cause(&json!("r1")), Some(1));
        assert_eq!(turns.cause(&json!("unknown")), None);
    }

    #[test]
    fn only_a_models_reply_or_question_makes_held_frames_an_answer() {
        let mut turns = Attribution::default();
        turns.hold(json!({"type":"assistant", "message":{"model":"<synthetic>"}}));
        let answers = |turns: &Attribution| matches!(&turns.lane, Lane::Held(held) if held.answers());
        assert!(!answers(&turns));
        turns.hold(json!({"type":"assistant", "message":{"model":"claude-haiku"}}));
        assert!(answers(&turns));
    }
}
