//! What is known about whose turn a frame of the main agent is, once the CLI
//! may answer by itself after background work ended. No I/O.

use super::checked::{Checked, Kind};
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
    pub(super) frames: Vec<Checked>,
    bytes: usize,
    by: Instant,
}


/// A turn of the CLI's own.
#[derive(Default)]
pub(super) struct Cli {
    pub(super) turn: u64,
    /// False when the SDK did not ask for such turns or has no place for one.
    pub(super) shown: bool,
    pub(super) answered: bool,
    /// The app asked to stop while it ran.
    pub(super) interrupted: bool,
    pub(super) compaction: crate::providers::compaction::Compaction,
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
    /// The frames since the last `init` are known to be the user turn's.
    pub(super) named: bool,
    /// An `init` came after the last result.
    pub(super) fresh: bool,
    /// The user turn behind each background record.
    causes: BTreeMap<String, Option<u64>>,
    /// The ID of each user turn's message.
    prompts: BTreeMap<u64, String>,
    /// Requests decided at once while their part was unclear: if it becomes a
    /// turn of the CLI's own, their grants are withdrawn.
    pub(super) bound: Vec<u64>,
    /// Until when the user turn's own `init` may still follow.
    pub(super) init_by: Option<Instant>,
    /// The app's stop was written while that wait ran.
    pub(super) stopped_waiting: bool,
    /// The interrupt before an unassigned user turn fails.
    pub(super) failing: Option<Failing>,
    /// The runs of background work that ended in the running turn.
    inside: Vec<Inside>,
    /// How many such ends were noted so far.
    ends: u64,
    /// The ID of the main agent's last model request.
    requested: Option<String>,
}

struct Inside {
    run: String,
    /// The count of ends with this one.
    end: u64,
    /// The turn that got a result of a main tool which arrived since.
    result_in: Option<u64>,
}

pub(super) struct Failing {
    pub(super) request: String,
    pub(super) by: Instant,
    pub(super) turn: u64,
    /// The CLI accepted the interrupt.
    pub(super) answered: bool,
    /// The result that names the turn's message arrived.
    pub(super) ended: bool,
}

impl Attribution {
    /// Whether a frame without a sign can belong to either turn: background
    /// work ran or ended since the last result, or the user turn still waits
    /// for its own `init` after a result that nobody could place.
    pub(super) fn unclear(&self) -> bool {
        self.ended || !self.background.is_empty() || self.init_by.is_some()
    }

    pub(super) fn cli_turn(&self) -> Option<u64> {
        match &self.lane {
            Lane::Cli(cli) => Some(cli.turn),
            _ => None,
        }
    }

    /// The message of a user turn was written.
    pub(super) fn sent(&mut self, turn: u64, prompt: &str) {
        if self.prompts.len() >= CAUSES {
            self.prompts.pop_first();
        }
        self.prompts.insert(turn, prompt.to_owned());
    }

    pub(super) fn prompt(&self, turn: u64) -> Option<&str> {
        self.prompts.get(&turn).map(String::as_str)
    }

    pub(super) fn init(&mut self) {
        self.named = false;
        self.fresh = true;
        self.init_by = None;
    }

    /// A result whose turn is known.
    pub(super) fn result(&mut self) {
        self.inside.clear();
        self.ended = false;
        self.fresh = false;
    }

    /// Background work ended while a turn runs.
    pub(super) fn ended_inside(&mut self, run: &str) {
        if self.inside.len() < CAUSES {
            self.ends += 1;
            self.inside.push(Inside {
                run: run.to_owned(),
                end: self.ends,
                result_in: None,
            });
        }
    }

    pub(super) fn ends(&self) -> u64 {
        self.ends
    }

    /// The runs whose end this turn took in: a later model request than the
    /// main tool result that followed the end shows it. Called once the frame
    /// is that turn's, which a held one is only later: what counts as followed
    /// is still the order of arrival.
    pub(super) fn answered_by(&mut self, frame: &Checked, turn: u64) -> Vec<String> {
        if frame.kind() != Kind::Reply {
            return Vec::new();
        }
        let message = &frame["message"];
        let blocks = message["content"].as_array();
        if frame["type"] == "user" {
            let mut blocks = blocks.into_iter().flatten();
            if blocks.any(|block| block["type"] == "tool_result") {
                let before = frame.ends_before();
                self.inside
                    .iter_mut()
                    .filter(|inside| inside.end <= before)
                    .for_each(|inside| inside.result_in = Some(turn));
            }
            return Vec::new();
        }
        let id = message["id"].as_str().filter(|_| frame["type"] == "assistant");
        let synthetic = message["model"] == "<synthetic>";
        let Some(id) = id.filter(|id| !synthetic && self.requested.as_deref() != Some(*id)) else {
            return Vec::new();
        };
        self.requested = Some(id.to_owned());
        let (answered, open) = std::mem::take(&mut self.inside)
            .into_iter()
            .partition::<Vec<_>, _>(|inside| inside.result_in == Some(turn));
        self.inside = open;
        answered.into_iter().map(|inside| inside.run).collect()
    }

    /// Note a task record; `turn` is the open user turn.
    pub(super) fn task(&mut self, frame: &Checked, turn: Option<u64>) {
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
                    if cli.runs.len() < CAUSES {
                        cli.runs.push(id.to_owned());
                    }
                    None
                }
                (_, None) => turn,
            };
            self.remember(id.to_owned(), turn);
        }
    }

    fn remember(&mut self, id: String, turn: Option<u64>) {
        if self.causes.len() >= CAUSES && !self.causes.contains_key(&id) {
            self.causes.pop_first();
        }
        self.causes.insert(id, turn);
    }

    /// The user turn behind the run a result names.
    pub(super) fn cause(&self, run: &Value) -> Option<u64> {
        self.causes.get(run.as_str()?).copied().flatten()
    }

    /// The records a CLI turn started belong to its cause.
    pub(super) fn inherit(&mut self, cli: Cli, cause: Option<u64>) {
        for run in cli.runs {
            self.remember(run, cause);
        }
    }

    /// Hold a frame. One that would pass a bound is handed back instead.
    pub(super) fn hold(&mut self, frame: Checked) -> Option<Checked> {
        let size = frame.to_string().len();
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
        if held.frames.len() >= HOLD_FRAMES || held.bytes + size > HOLD_BYTES {
            return Some(frame);
        }
        held.bytes += size;
        held.frames.push(frame);
        None
    }

    pub(super) fn held_due(&self, now: Instant) -> bool {
        matches!(&self.lane, Lane::Held(held) if held.by <= now)
    }

    pub(super) fn await_init(&mut self) {
        self.stopped_waiting &= self.init_by.is_some();
        // A further result of that kind buys no more time.
        self.init_by
            .get_or_insert_with(|| wait(hook_label!("claude-own-init"), INIT_WAIT));
    }

    /// The next time at which a wait here runs out.
    pub(super) fn deadline(&self) -> Option<Instant> {
        let held = match &self.lane {
            Lane::Held(held) => Some(held.by),
            _ => None,
        };
        let failing = self.failing.as_ref().map(|failing| failing.by);
        [held, self.init_by, failing].into_iter().flatten().min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn checked(frame: Value) -> Checked {
        Checked::of(frame, None, &Default::default(), false).expect("a frame that counts")
    }

    #[test]
    fn nothing_past_a_bound_is_held() {
        let mut counted = Attribution::default();
        for _ in 0..HOLD_FRAMES {
            assert!(counted.hold(checked(json!({"type":"assistant"}))).is_none());
        }
        assert!(counted.hold(checked(json!({"type":"assistant"}))).is_some());
        assert!(matches!(&counted.lane, Lane::Held(held) if held.frames.len() == HOLD_FRAMES));
        let mut large = Attribution::default();
        assert!(large.hold(checked(json!({"type":"user", "text":"x".repeat(HOLD_BYTES)}))).is_some());
        assert!(matches!(&large.lane, Lane::Held(held) if held.frames.is_empty()));
    }

    #[test]
    fn causes_stay_bounded_when_a_cli_turn_hands_them_on() {
        let mut turns = Attribution::default();
        let runs = (0..CAUSES + 8).map(|number| format!("r{number:05}")).collect();
        turns.inherit(Cli { runs, ..Cli::default() }, Some(1));
        assert_eq!(turns.causes.len(), CAUSES);
    }

    #[test]
    fn background_work_leaves_a_frame_unclear_until_the_next_result() {
        let mut turns = Attribution::default();
        turns.task(&checked(json!({"subtype":"task_started", "task_id":"shell", "run_id":"r0",
            "is_backgrounded":false})), Some(1));
        assert!(!turns.unclear());
        turns.task(&checked(json!({"subtype":"task_started", "task_id":"agent", "run_id":"r1"})), Some(1));
        turns.result();
        assert!(turns.unclear());
        turns.task(&checked(json!({"subtype":"background_tasks_changed", "tasks":[]})), None);
        assert!(turns.unclear());
        turns.result();
        assert!(!turns.unclear());
        assert_eq!(turns.cause(&json!("r1")), Some(1));
        assert_eq!(turns.cause(&json!("unknown")), None);
    }
}
