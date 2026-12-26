//! The usage a resumed thread had before this session.

use super::*;

/// Resume notifications can arrive before the open response. Keep only
/// normalized usage evidence and bind it to the last completed turn after
/// the response attests the requested thread.
pub(super) struct ResumeUsage {
    thread: String,
    early: Vec<(String, BaselineRecord)>,
    confirmed: bool,
    lost_prefix: bool,
    turn: Option<String>,
    pub(super) totals: CumulativeUsage,
}

enum BaselineRecord {
    Complete,
    Sample(Totals),
}

impl ResumeUsage {
    pub(super) fn new(thread: &str) -> Self {
        Self {
            thread: thread.to_owned(),
            early: Vec::new(),
            confirmed: false,
            lost_prefix: false,
            turn: None,
            totals: CumulativeUsage::default(),
        }
    }

    pub(super) fn observe(&mut self, method: &str, params: &Value) {
        if params["threadId"] != self.thread || self.lost_prefix {
            return;
        }
        let (id, record) = match method {
            "turn/completed"
                if params["turn"]["status"] == "completed" && params["turn"]["error"].is_null() =>
            {
                (params["turn"]["id"].as_str(), BaselineRecord::Complete)
            }
            "thread/tokenUsage/updated" => (
                params["turnId"].as_str(),
                BaselineRecord::Sample(Totals::app_server(params)),
            ),
            _ => return,
        };
        let Some(id) = id.filter(|id| crate::wire::protocol::is_wire_id(id)) else {
            return;
        };
        if self.confirmed {
            self.record(id, record);
        } else if self.early.len() < CONTROL_QUEUE {
            self.early.push((id.to_owned(), record));
        } else {
            // Evicting a prefix could hide the order that establishes authority.
            self.early.clear();
            self.lost_prefix = true;
        }
    }

    pub(super) fn confirm(&mut self, thread: &Value) {
        self.confirmed = true;
        if thread["id"] == self.thread
            && let Some(last) = thread["turns"].as_array().and_then(|turns| turns.last())
            && last["status"] == "completed"
        {
            self.turn = last["id"]
                .as_str()
                .filter(|id| crate::wire::protocol::is_wire_id(id))
                .map(str::to_owned);
        }
        for (id, record) in std::mem::take(&mut self.early) {
            self.record(&id, record);
        }
    }

    fn record(&mut self, id: &str, record: BaselineRecord) {
        if self.turn.as_deref() == Some(id) {
            match record {
                BaselineRecord::Complete => self.totals.complete(),
                BaselineRecord::Sample(total) => {
                    self.totals.observe(total);
                }
            }
        }
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn resumed_baseline_requires_ordered_evidence_before_or_after_confirmation() {
        let sample = |thread, turn, input| {
            json!({
                "threadId":thread, "turnId":turn, "tokenUsage":{"total":{"inputTokens":input}},
            })
        };
        let done = json!({"threadId":"thread","turn":{"id":"previous","status":"completed"}});
        let resumed = json!({"id":"thread","turns":[{"id":"previous","status":"completed"}]});
        let update = "thread/tokenUsage/updated";
        for early in [false, true] {
            let mut resume = ResumeUsage::new("thread");
            resume.observe(update, &sample("thread", "previous", 90));
            if !early {
                resume.confirm(&resumed);
            }
            resume.observe(update, &json!({
                "threadId":"thread","turnId":"previous",
                "tokenUsage":{"total":{"inputTokens":100,"outputTokens":2}},
            }));
            assert_eq!(resume.totals.final_totals(), Totals::default());
            resume.observe("turn/completed", &done);
            resume.observe(update, &sample("thread", "previous", 100));
            let regressing = json!({
                "threadId":"thread","turnId":"previous",
                "tokenUsage":{"total":{"inputTokens":100,"outputTokens":1}},
            });
            resume.observe(update, &regressing);
            resume.observe(update, &sample("wrong-thread", "previous", 999));
            resume.observe(update, &sample("thread", "wrong-turn", 999));
            assert_eq!(resume.totals.final_totals(), Totals::default());
            resume.observe(update, &sample("thread", "previous", 110));
            resume.observe(update, &json!({
                "threadId":"thread","turnId":"previous",
                "tokenUsage":{"total":{"inputTokens":111,"outputTokens":3}},
            }));
            let output_only = json!({
                "threadId":"thread","turnId":"previous",
                "tokenUsage":{"total":{"outputTokens":3}},
            });
            resume.observe(update, &output_only);
            for input in 112..=150 {
                resume.observe(update, &json!({
                    "threadId":"thread","turnId":"previous",
                    "tokenUsage":{"total":{"inputTokens":input,"outputTokens":3}},
                }));
            }
            resume.observe(update, &output_only);
            if !early {
                assert_eq!(resume.totals.final_totals(), Totals::app_server(&json!({
                    "tokenUsage":{"total":{"inputTokens":150,"outputTokens":3}},
                })));
            }
            resume.observe(update, &sample("thread", "previous", 151));
            resume.observe(update, &output_only);
            if early {
                resume.confirm(&resumed);
            }
            let baseline = resume.totals.final_totals();
            assert_eq!(
                baseline,
                Totals::app_server(&sample("thread", "previous", 151))
            );
            let current = ThreadUsage::new(baseline)
                .observe(Totals::app_server(&json!({
                    "tokenUsage":{"total":{"inputTokens":153,"outputTokens":4}},
                })))
                .unwrap();
            assert_eq!(current.current.input_tokens, Some(2));
            assert_eq!(current.current.output_tokens, None);
        }
    }
}
