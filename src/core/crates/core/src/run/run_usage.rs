//! Native accounting for one run. Provider totals are never combined across fields.

use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, VecDeque};

pub(crate) const RUN_USAGE: &str = "run_usage";
pub(crate) const TURN_USAGE: &str = "turn_usage";
pub(crate) const LIVE_USAGE: &str = "live_usage";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct RunUsage {
    pub input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_write_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub turns: Option<u64>,
    pub tool_calls: Option<u64>,
}

impl RunUsage {
    pub(crate) fn known(self) -> Option<Self> {
        (self != Self::default()).then_some(self)
    }

    pub(crate) fn claude_turn(result: &Map<String, Value>) -> Option<Self> {
        let usage = Self::claude(result);
        let any_tokens = [
            usage.input_tokens,
            usage.cached_input_tokens,
            usage.cache_write_input_tokens,
            usage.output_tokens,
        ]
        .into_iter()
        .flatten()
        .any(|count| count > 0);
        any_tokens.then_some(usage)
    }

    pub(crate) fn claude(result: &Map<String, Value>) -> Self {
        let count = |key| result.get("usage").and_then(|usage| usage[key].as_u64());
        Self {
            input_tokens: count("input_tokens"),
            cached_input_tokens: count("cache_read_input_tokens"),
            cache_write_input_tokens: count("cache_creation_input_tokens"),
            output_tokens: count("output_tokens"),
            turns: result.get("num_turns").and_then(Value::as_u64),
            ..Self::default()
        }
    }

    pub(crate) fn codex_exec(usage: Option<&Value>) -> Self {
        let count = |key| usage.and_then(|usage| usage[key].as_u64());
        Self {
            input_tokens: count("input_tokens"),
            cached_input_tokens: count("cached_input_tokens"),
            cache_write_input_tokens: count("cache_write_input_tokens"),
            output_tokens: count("output_tokens"),
            reasoning_tokens: count("reasoning_output_tokens"),
            turns: Some(1),
            ..Self::default()
        }
    }
}

pub(crate) fn claude_top_level(result: &Map<String, Value>) -> bool {
    ["parent_tool_use_id", "agent_id"]
        .into_iter()
        .all(|key| result.get(key).is_none_or(Value::is_null))
}

/// A top-level result without the native replay markers.
pub(crate) fn claude_invocation(result: &Map<String, Value>) -> bool {
    claude_top_level(result) && result.get("isReplay").is_none_or(|value| *value == false)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Totals([Option<u64>; 5]);

impl Totals {
    pub(crate) const EMPTY_THREAD: Self = Self([Some(0); 5]);

    fn presence_mask(self) -> usize {
        self.0.iter().enumerate().fold(0, |mask, (index, count)| {
            mask | (usize::from(count.is_some()) << index)
        })
    }

    pub(crate) fn verify(&mut self, total: Self) -> Self {
        Self(std::array::from_fn(|index| {
            let next = total.0[index]?;
            let high_water = &mut self.0[index];
            if high_water.is_some_and(|last| next < last) {
                return None;
            }
            *high_water = Some(next);
            Some(next)
        }))
    }

    pub(crate) fn app_server(params: &Value) -> Self {
        let total = &params["tokenUsage"]["total"];
        Self(
            [
                "inputTokens",
                "cachedInputTokens",
                "cacheWriteInputTokens",
                "outputTokens",
                "reasoningOutputTokens",
            ]
            .map(|key| total[key].as_u64()),
        )
    }
}

/// Keep the public reading and the accepted accounting for a failed run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct UsageObservation {
    pub current: RunUsage,
    pub on_failure: RunUsage,
}

impl From<RunUsage> for UsageObservation {
    fn from(current: RunUsage) -> Self {
        Self {
            current,
            on_failure: current,
        }
    }
}

/// Track cumulative snapshots separately from their per-turn projection.
#[derive(Default)]
pub(crate) struct CumulativeUsage {
    high_water: Totals,
    live: Totals,
    seen: [bool; 5],
    recent: VecDeque<Totals>,
    // Five optional fields give 32 shapes. Once a sample advances a field,
    // any older sample of the same shape with that field will regress.
    by_shape: Box<[Option<Totals>; 32]>,
    pre_completion_totals: Option<Totals>,
    final_totals: Totals,
}

impl CumulativeUsage {
    pub(crate) fn observe(&mut self, total: Totals) -> bool {
        let old = total
            .0
            .iter()
            .zip(self.high_water.0)
            .any(|(next, last)| next.zip(last).is_some_and(|(next, last)| next < last));
        let shape = total.presence_mask();
        if let Some(pre_completion) = self.pre_completion_totals {
            // A regressing record or replay cannot replace final accounting.
            if old || self.by_shape[shape] == Some(total) {
                return false;
            }
            // An equal counter cannot restore a field cleared by a later
            // sample. This holds even after the replay window expires.
            let eligible = Totals(std::array::from_fn(|index| {
                total.0[index].filter(|next| {
                    !self.seen[index] || self.live.0[index].is_some()
                        || self.high_water.0[index].is_none_or(|previous| *next > previous)
                })
            }));
            if eligible == Totals::default() && total != eligible {
                return false;
            }
            self.by_shape[shape] = Some(total);
            self.record_counts(eligible);
            // Confirm only fields with evidence after completion. A field
            // omitted here clears even a previously confirmed reading.
            self.final_totals = Totals(std::array::from_fn(|index| {
                self.live.0[index].filter(|next| {
                    pre_completion.0[index].is_none_or(|last| *next > last)
                })
            }));
            return true;
        }
        if old && self.recent.contains(&total) {
            return false;
        }
        if !old {
            self.by_shape[shape] = Some(total);
        }
        self.remember(total);
        self.record_counts(total);
        true
    }

    fn record_counts(&mut self, total: Totals) {
        self.live = self.high_water.verify(total);
        for (seen, count) in self.seen.iter_mut().zip(self.live.0) {
            *seen |= count.is_some();
        }
    }

    fn remember(&mut self, total: Totals) {
        const REPLAY_WINDOW: usize = 32;
        if self.recent.back() != Some(&total) {
            if self.recent.len() == REPLAY_WINDOW {
                self.recent.pop_front();
            }
            self.recent.push_back(total);
        }
    }

    pub(crate) fn complete(&mut self) {
        self.pre_completion_totals.get_or_insert_with(|| {
            Totals(std::array::from_fn(|index| {
                self.high_water.0[index].filter(|_| self.seen[index])
            }))
        });
    }

    pub(crate) fn final_totals(&self) -> Totals {
        self.final_totals
    }
}

#[derive(Default)]
pub(crate) struct ThreadUsage {
    baseline: Totals,
    cumulative: CumulativeUsage,
    published: UsageObservation,
}

impl ThreadUsage {
    pub(crate) fn new(baseline: Totals) -> Self {
        Self {
            baseline,
            cumulative: CumulativeUsage {
                high_water: baseline,
                ..CumulativeUsage::default()
            },
            published: UsageObservation::default(),
        }
    }

    /// Missing and regressing live fields clear the reading while preserving
    /// their last verified total for recovery.
    pub(crate) fn observe(&mut self, total: Totals) -> Option<UsageObservation> {
        if self.cumulative.observe(total) {
            self.publish()
        } else {
            None
        }
    }

    pub(crate) fn complete(&mut self) -> Option<UsageObservation> {
        self.cumulative.complete();
        self.publish()
    }

    fn publish(&mut self) -> Option<UsageObservation> {
        let live = self.cumulative.live;
        let observation = if self.cumulative.pre_completion_totals.is_some() {
            UsageObservation {
                current: self.project(self.cumulative.final_totals(), Some(1)),
                on_failure: self.project(live, Some(1)),
            }
        } else {
            self.project(live, None).into()
        };
        (std::mem::replace(&mut self.published, observation) != observation).then_some(observation)
    }

    fn project(&self, total: Totals, turns: Option<u64>) -> RunUsage {
        total.delta(self.baseline, turns)
    }
}

impl Totals {
    fn delta(self, baseline: Self, turns: Option<u64>) -> RunUsage {
        let [
            input_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
            output_tokens,
            reasoning_tokens,
        ] = std::array::from_fn(|index| self.0[index]?.checked_sub(baseline.0[index]?));
        RunUsage {
            input_tokens,
            cached_input_tokens,
            cache_write_input_tokens,
            output_tokens,
            reasoning_tokens,
            turns,
            ..RunUsage::default()
        }
    }
}

/// Scope cumulative readings to submitted turns and an optional resume replay.
#[derive(Default)]
pub(crate) struct InteractiveUsage {
    totals: CumulativeUsage,
    baseline: Totals,
    sampled: bool,
    ambiguous: usize,
    previous: Option<Boundary>,
    awaiting_replay: bool,
}

struct Boundary {
    id: u64,
    native: String,
    baseline: Totals,
    total: Totals,
    completed: bool,
    ambiguous: usize,
}

impl InteractiveUsage {
    pub(crate) fn expect_replay(&mut self) {
        self.awaiting_replay = true;
    }

    pub(crate) fn start(&mut self) {
        self.awaiting_replay = false;
    }

    pub(crate) fn seed(&mut self, baseline: Totals) {
        self.baseline = baseline;
        self.totals.high_water = baseline;
    }

    pub(crate) fn sample(&mut self, total: Totals) -> Option<RunUsage> {
        self.sampled = true;
        self.totals.record_counts(total);
        self.summary(false)
    }

    /// Counts that a compaction used: no turn of the app pays for them.
    pub(crate) fn absorb(&mut self, total: Totals) {
        self.awaiting_replay = false;
        self.totals.record_counts(total);
        self.baseline = self.totals.live;
        self.previous = None;
    }

    pub(crate) fn summary(&self, completed: bool) -> Option<RunUsage> {
        if !self.sampled {
            return None;
        }
        Self::project(self.totals.live, self.baseline, self.ambiguous, completed)
    }

    pub(crate) fn finish(&mut self, id: u64, native: String, completed: bool) {
        let total = if self.sampled {
            // A foreign count ahead of our last sample cannot be charged to the next turn.
            self.totals.high_water.verify(self.totals.live)
        } else {
            Totals::default()
        };
        self.previous = Some(Boundary {
            id, native, baseline: self.baseline, total, completed, ambiguous: self.ambiguous,
        });
        self.baseline = total;
        self.sampled = false;
        self.ambiguous = 0;
    }

    pub(crate) fn late(&mut self, native: &str, total: Totals) -> Option<(u64, Option<RunUsage>)> {
        if std::mem::take(&mut self.awaiting_replay) {
            self.seed(total);
            return None;
        }
        let Some(previous) = self.previous.as_mut().filter(|previous| previous.native == native) else {
            // Unowned growth can belong to a native goal or compaction turn.
            let growth = total.0.iter().zip(self.baseline.0).enumerate()
                .fold(0, |mask, (index, (next, last))| {
                    let last = last.or(self.totals.high_water.0[index]);
                    if next.zip(last).is_some_and(|(next, last)| next > last) {
                        mask | (1 << index)
                    } else {
                        mask
                    }
                });
            self.totals.high_water.verify(total);
            if growth != 0 && !self.sampled {
                self.previous = None;
                self.ambiguous();
            } else {
                self.ambiguous |= growth;
            }
            return None;
        };
        if self.sampled {
            self.totals.high_water.verify(total);
            for (index, (next, last)) in total.0.into_iter().zip(previous.total.0).enumerate() {
                if next != last {
                    self.ambiguous |= 1 << index;
                }
            }
            return None;
        }
        let verified = self.totals.high_water.verify(total);
        if verified == previous.total {
            return None;
        }
        previous.total = verified;
        self.baseline = verified;
        Some((previous.id, Self::project(
            verified, previous.baseline, previous.ambiguous, previous.completed,
        )))
    }

    pub(crate) fn ambiguous(&mut self) {
        self.ambiguous = usize::MAX;
    }

    fn project(total: Totals, baseline: Totals, ambiguous: usize, completed: bool) -> Option<RunUsage> {
        let total = Totals(std::array::from_fn(|index| {
            total.0[index].filter(|_| ambiguous & (1 << index) == 0)
        }));
        total.0.iter().zip(baseline.0)
            .any(|(next, last)| next.zip(last).is_some_and(|(next, last)| next > last))
            .then(|| total.delta(baseline, completed.then_some(1)))
    }
}

/// Exec has a single submitted input. Optional native IDs, when present,
/// must agree with the thread and turn announced for that input.
#[derive(Default)]
pub(crate) struct ExecScope {
    thread: Option<String>,
    turn: Option<String>,
    started: bool,
    contradicted: bool,
    tools: HashMap<String, bool>,
    tools_incomplete: bool,
}

impl ExecScope {
    pub(crate) fn thread(&mut self, thread: Option<&str>, resume: Option<&str>) {
        if self.thread.is_some() && self.thread.as_deref() != thread
            || resume.is_some() && thread != resume
        {
            self.contradicted = true;
        }
        self.thread = thread.map(str::to_owned);
    }

    pub(crate) fn start(&mut self, record: &Map<String, Value>) {
        if !self.matches_thread(record)
            || self.started && !Self::matches(record, "turn_id", self.turn.as_deref())
        {
            self.contradicted = true;
        }
        if !self.started {
            self.turn = record
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        self.started = true;
    }

    fn matches(record: &Map<String, Value>, key: &str, expected: Option<&str>) -> bool {
        record.get(key).is_none_or(|value| {
            value
                .as_str()
                .zip(expected)
                .is_some_and(|(reported, expected)| reported == expected)
        })
    }

    fn matches_thread(&self, record: &Map<String, Value>) -> bool {
        Self::matches(record, "thread_id", self.thread.as_deref())
    }

    pub(crate) fn item(&mut self, kind: &str, record: &Map<String, Value>) {
        const MAX_TOOL_IDENTITIES: usize = 4096;
        if !self.started
            || !self.matches_thread(record)
            || !Self::matches(record, "turn_id", self.turn.as_deref())
            || self.tools_incomplete
        {
            return;
        }
        let Some(item) = record.get("item").and_then(Value::as_object) else {
            self.tools_incomplete = true;
            return;
        };
        if !self.matches_thread(item) || !Self::matches(item, "turn_id", self.turn.as_deref()) {
            return;
        }
        match item.get("type").and_then(Value::as_str) {
            Some("agent_message" | "reasoning" | "error") => return,
            Some("command_execution" | "file_change" | "mcp_tool_call" | "web_search") => {}
            _ => {
                self.tools_incomplete = true;
                return;
            }
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| crate::wire::protocol::is_wire_id(id));
        if let Some(id) =
            id.filter(|id| self.tools.len() < MAX_TOOL_IDENTITIES || self.tools.contains_key(*id))
        {
            *self.tools.entry(id.to_owned()).or_default() |= kind == "item.completed";
        } else {
            self.tools_incomplete = true;
        }
    }

    pub(crate) fn completed(&self, record: &Map<String, Value>) -> Option<RunUsage> {
        (self.thread.is_some()
            && self.started
            && !self.contradicted
            && self.matches_thread(record)
            && Self::matches(record, "turn_id", self.turn.as_deref()))
        .then(|| RunUsage {
            tool_calls: (!self.tools_incomplete && self.tools.values().all(|completed| *completed))
                .then_some(self.tools.len() as u64),
            ..RunUsage::codex_exec(record.get("usage"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resumed_thread_usage_needs_a_per_field_baseline_and_checked_increments() {
        let sample = |input, cached, output| {
            Totals::app_server(&json!({
                "tokenUsage":{"total":{"inputTokens":input,"cachedInputTokens":cached,"outputTokens":output}}
            }))
        };
        let mut usage = ThreadUsage::new(sample(100, 4, Value::Null));
        let mut observe = |sample| usage.observe(sample).map(|observation| observation.current);
        assert_eq!(
            observe(sample(99, 4, json!(10))),
            Some(RunUsage {
                cached_input_tokens: Some(0),
                ..RunUsage::default()
            })
        );
        assert_eq!(
            observe(sample(102, 3, json!(11))),
            Some(RunUsage {
                input_tokens: Some(2),
                ..RunUsage::default()
            })
        );
        assert_eq!(observe(sample(99, 4, json!(10))), None);
        let cleared = Totals::app_server(&json!({"tokenUsage":{"total":{"inputTokens":"bad"}}}));
        assert_eq!(observe(cleared), Some(RunUsage::default()));
        assert_eq!(observe(cleared), None);
        assert_eq!(
            observe(sample(101, 5, json!(12))),
            Some(RunUsage {
                cached_input_tokens: Some(1),
                ..RunUsage::default()
            })
        );
        assert_eq!(
            observe(sample(103, 5, json!(12))),
            Some(RunUsage {
                input_tokens: Some(3),
                cached_input_tokens: Some(1),
                ..RunUsage::default()
            })
        );
    }
}
