//! What the order test does not cover: the limits and the questions the driver
//! asks.

use super::*;
use crate::rules::sub_agents::Limits;

const DEFAULT_LIMITS: Limits = Limits { max_active: 3, max_starts: 12, max_depth: 1 };

fn claude(children: ChildRequests, policy: bool) -> Ledger {
    let mut ledger = Ledger::new(Provider::Claude, children, policy);
    ledger.verified();
    ledger.turn_opened(1);
    ledger
}

fn person() -> Ledger {
    claude(ChildRequests::Detached, false)
}

fn policy() -> Ledger {
    claude(ChildRequests::Named, true)
}

fn codex(children: ChildRequests) -> Ledger {
    let mut ledger = Ledger::new(Provider::Codex, children, false);
    ledger.turn_opened(1);
    ledger
}

fn ask(ledger: &mut Ledger, id: &str, agent: &str, now: Instant) -> Vec<Action> {
    let asker = Asker {
        agent,
        execution: None,
    };
    ledger.asked(id, Some(asker), false, now).expect("accepted");
    ledger.sweep(now, false)
}

fn ask_run(ledger: &mut Ledger, id: &str, agent: &str, run: &str, now: Instant) -> Vec<Action> {
    let asker = Asker {
        agent,
        execution: Some(run),
    };
    ledger.asked(id, Some(asker), false, now).expect("accepted");
    ledger.sweep(now, false)
}

/// A main call that starts a run of an agent in the latest turn.
fn start(ledger: &mut Ledger, agent: &str, run: &str, call: &str, now: Instant) {
    ledger.call(call, None, None);
    ledger.started(agent, run, Origin::Call(Some(call)), now);
}

fn shown(actions: &[Action], id: &str) -> bool {
    actions
        .iter()
        .any(|action| matches!(action, Action::Show { request, .. } if request == id))
}

/// The refusals of requests that were never shown.
fn refusals(actions: &[Action]) -> Vec<(&str, bool)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Refuse {
                request,
                shown: false,
                notice,
                ..
            } => Some((request.as_str(), *notice)),
            _ => None,
        })
        .collect()
}

fn ticket(actions: &[Action]) -> u64 {
    match actions {
        [Action::Show { ticket, .. }] => *ticket,
        other => panic!("one card, not {other:?}"),
    }
}

fn interrupt(agent: &str, run: &str) -> Action {
    Action::Interrupt {
        agent: agent.into(),
        run: run.into(),
    }
}

/// A policy refuses every child request once evidence was lost; a person still
/// decides.
fn assert_lost(ledger: &mut Ledger, now: Instant) {
    assert!(ledger.lost);
    start(ledger, "fresh", "r", "fresh-call", now);
    ledger.sweep(now, false);
    let actions = ask(ledger, "after-loss", "fresh", now);
    assert_eq!(shown(&actions, "after-loss"), ledger.person());
}

/// Turn label, public agent ID and whether the only card is detached.
fn card_of(actions: &[Action]) -> (u64, Option<String>, bool) {
    match actions {
        [
            Action::Show {
                turn,
                agent_id,
                detached,
                ..
            },
        ] => (*turn, agent_id.clone(), *detached),
        other => panic!("one card, not {other:?}"),
    }
}

#[test]
fn the_oldest_of_too_many_waiting_requests_is_decided_at_once() {
    let now = Instant::now();
    let mut ledger = person();
    for number in 0..WAITING {
        let id = format!("q{number}");
        assert!(ask(&mut ledger, &id, &format!("a{number}"), now).is_empty());
    }
    let actions = ask(&mut ledger, "over", "over-agent", now);
    assert!(shown(&actions, "q0"));
    assert_eq!(actions.len(), 1);
}

#[test]
fn too_many_requests_held_by_a_verification_fail_the_protocol() {
    let now = Instant::now();
    let mut ledger = person();
    ledger.verifying();
    for number in 0..CONTROL_QUEUE {
        let asked = ledger.asked(&format!("m{number}"), None, false, now);
        assert!(asked.is_ok(), "request {number}");
    }
    assert!(ledger.asked("over", None, false, now).is_err());
}

#[test]
fn a_call_that_left_takes_the_evidence_of_a_stopped_agent_with_it() {
    let now = Instant::now();
    for mut ledger in [person(), policy()] {
        ledger.call("c1", None, None);
        for number in 0..CALLS {
            ledger.call(&format!("x{number}"), None, None);
        }
        assert!(!ledger.calls.contains_key("c1"));
        assert_eq!(ledger.calls.len(), CALLS);
        ledger.started("A", "r1", Origin::Call(Some("c1")), now);
        assert_lost(&mut ledger, now);
    }
}

#[test]
fn a_run_that_left_can_open_again_only_after_lost_evidence() {
    let now = Instant::now();
    let mut ledger = policy();
    for number in 0..=ENDED_RUNS {
        ledger.ended("A", &format!("r{number}"));
    }
    assert_eq!(ledger.ended.len(), ENDED_RUNS);
    assert!(!ledger.agents["A"].runs.contains_key("r0"));
    start(&mut ledger, "A", "r0", "c0", now);
    ledger.sweep(now, false);
    assert_eq!(ledger.agents["A"].open.as_deref(), Some("r0"));
    assert_eq!(refusals(&ask(&mut ledger, "q", "A", now)), [("q", false)]);
}

#[test]
fn open_runs_never_leave() {
    let now = Instant::now();
    let mut ledger = person();
    start(&mut ledger, "open", "r", "c", now);
    for number in 0..=IDLE_AGENTS {
        ledger.ended(&format!("a{number}"), "r");
    }
    assert!(ledger.agents.contains_key("open"));
    assert_eq!(ledger.agents.len(), IDLE_AGENTS + 1);
    assert!(!ledger.agents.contains_key("a0"));
    assert_lost(&mut ledger, now);
}

#[test]
fn a_naming_record_over_the_limit_is_not_kept() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    for number in 0..NAMES {
        ledger.named("A", Sender::Turn(number as u64 + 1), false, now);
    }
    ledger.named("B", Sender::Turn(1), false, now);
    assert!(ledger.agents["B"].names.is_empty());
    ledger.started("B", "b", Origin::Root(Some(1)), now);
    assert!(ledger.sweep(now, false).is_empty());
    assert!(ask_run(&mut ledger, "q", "B", "b", now).is_empty());
    assert_eq!(
        refusals(&ledger.sweep(now + PLACE_WAIT, false)),
        [("q", true)]
    );
}

#[test]
fn the_oldest_unnamed_thread_leaves_with_its_notice() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    for number in 0..UNNAMED {
        ledger.started(&format!("t{number}"), "r", Origin::Root(None), now);
    }
    assert!(ledger.sweep(now, false).is_empty());
    ledger.started("over", "r", Origin::Root(None), now);
    assert_eq!(ledger.sweep(now, false), [Action::StartNotice]);
    assert!(!ledger.agents.contains_key("t0"));
    assert!(ask_run(&mut ledger, "q", "t0", "r", now).is_empty());
    assert_eq!(
        refusals(&ledger.sweep(now + PLACE_WAIT, false)),
        [("q", true)]
    );
}

#[test]
fn two_different_roots_of_one_run_conflict() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    ledger.turn_opened(2);
    ledger.named("A", Sender::Turn(2), true, now);
    ledger.started("A", "r", Origin::Root(Some(2)), now);
    ledger.started("A", "r", Origin::Root(Some(1)), now);
    assert_eq!(
        refusals(&ask_run(&mut ledger, "q", "A", "r", now)),
        [("q", false)]
    );
    // A stop of any turn of the range covers it.
    let mut ledger = codex(ChildRequests::Detached);
    ledger.stop();
    ledger.turn_opened(2);
    ledger.started("A", "r", Origin::Root(Some(2)), now);
    assert!(ledger.sweep(now, false).is_empty());
    ledger.started("A", "r", Origin::Root(Some(1)), now);
    assert_eq!(ledger.sweep(now, false), [interrupt("A", "r")]);
}

#[test]
fn requests_of_an_agent_share_one_deadline() {
    let now = Instant::now();
    let mut ledger = person();
    let later = now + PLACE_WAIT - Duration::from_secs(1);
    assert!(ask(&mut ledger, "q", "W", now).is_empty());
    assert!(ask(&mut ledger, "p", "W", later).is_empty());
    assert_eq!(ledger.deadline(), Some(now + PLACE_WAIT));
    let due = ledger.sweep(now + PLACE_WAIT, false);
    assert!(shown(&due, "q") && shown(&due, "p"));
    // A never recorded agent waits only once.
    assert!(shown(&ask(&mut ledger, "o", "W", now + PLACE_WAIT), "o"));
}

#[test]
fn the_supervision_counts_from_the_sent_interrupt() {
    let now = Instant::now();
    let mut ledger = person();
    start(&mut ledger, "A", "r1", "c1", now);
    assert!(!ledger.stopping() && !ledger.holds_new_turn());
    ledger.stop();
    ledger.turn_closed(1);
    ledger.turn_opened(2);
    // The healthy turn 2 defers the interrupt, however long it takes.
    assert!(ledger.sweep(now, false).is_empty());
    assert!(ledger.stopping() && ledger.holds_new_turn());
    assert_eq!(ledger.interrupted_since(), None);
    ledger.turn_closed(2);
    let later = now + Duration::from_secs(600);
    assert_eq!(ledger.sweep(later, false), [interrupt("A", "r1")]);
    assert_eq!(ledger.interrupted_since(), None);
    ledger.interrupt_sent(Some(("A", "r1")), later);
    assert_eq!(ledger.interrupted_since(), Some(later));
    ledger.ended("A", "r1");
    assert_eq!(ledger.interrupted_since(), None);
    assert!(!ledger.holds_new_turn());
}

#[test]
fn an_interrupt_of_the_turn_covers_the_stopped_runs() {
    let now = Instant::now();
    let mut ledger = person();
    start(&mut ledger, "A", "r1", "c1", now);
    ledger.stop();
    ledger.interrupt_sent(None, now);
    ledger.turn_closed(1);
    assert!(ledger.sweep(now, false).is_empty());
    assert_eq!(ledger.interrupted_since(), Some(now));
}

#[test]
fn a_codex_run_never_holds_back_a_new_turn() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    ledger.started("A", "r", Origin::Root(Some(1)), now);
    ledger.stop();
    assert!(ledger.stopping() && !ledger.holds_new_turn());
}

#[test]
fn a_cancelled_codex_run_grants_nothing_and_is_not_interrupted() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    for agent in ["A", "B"] {
        ledger.named(agent, Sender::Turn(1), true, now);
        ledger.started(agent, "r", Origin::Root(Some(1)), now);
    }
    let card = ticket(&ask_run(&mut ledger, "card", "A", "r", now));
    ledger.answered(card, true);
    assert!(ledger.sweep(now, false).is_empty());
    assert_eq!(
        refusals(&ask_run(&mut ledger, "q", "A", "r", now)),
        [("q", false)]
    );
    assert!(shown(&ask_run(&mut ledger, "p", "B", "r", now), "p"));
}

#[test]
fn an_old_sdk_request_of_a_child_lives_like_a_main_request() {
    let now = Instant::now();
    let mut ledger = claude(ChildRequests::AsBefore, false);
    let actions = ask(&mut ledger, "q", "W", now);
    let card = ticket(&actions);
    assert_eq!(card_of(&actions), (1, None, false));
    assert!(ledger.verdict(card, now));
    ledger.turn_closed(1);
    assert!(!ledger.verdict(card, now));
}

#[test]
fn an_old_sdk_with_a_policy_is_judged_as_a_policy_without_an_agent_id() {
    let now = Instant::now();
    let mut ledger = claude(ChildRequests::AsBefore, true);
    start(&mut ledger, "A", "r1", "c1", now);
    let actions = ask(&mut ledger, "q", "A", now);
    assert_eq!(card_of(&actions), (1, None, false));
    ledger.ended("A", "r1");
    assert!(matches!(
        ledger.sweep(now, false)[..],
        [Action::Withdraw { shown: true, .. }]
    ));
}

#[test]
fn a_codex_child_without_a_person_is_refused_at_once() {
    let now = Instant::now();
    for children in [ChildRequests::AsBefore, ChildRequests::Named] {
        let mut ledger = codex(children);
        // Nobody saw a card, so the app is told.
        assert_eq!(
            refusals(&ask_run(&mut ledger, "q", "A", "r", now)),
            [("q", true)]
        );
        ledger.asked("m", None, false, now).expect("accepted");
        assert!(shown(&ledger.sweep(now, false), "m"));
    }
}

#[test]
fn an_answered_request_and_a_delivered_id_end_the_request() {
    let now = Instant::now();
    let mut ledger = person();
    ledger.asked("m", None, false, now).expect("accepted");
    let card = ticket(&ledger.sweep(now, false));
    ledger.answered(card, false);
    assert!(!ledger.verdict(card, now));
    ledger.asked("m", None, true, now).expect("accepted");
    assert_eq!(refusals(&ledger.sweep(now, false)), [("m", false)]);
}

#[test]
fn a_child_keeps_its_public_id_and_its_turn_label() {
    let now = Instant::now();
    let mut ledger = person();
    start(&mut ledger, "A", "r1", "c1", now);
    ledger.turn_closed(1);
    let first = ask(&mut ledger, "q", "A", now);
    ledger.turn_opened(2);
    let second = ask(&mut ledger, "p", "A", now);
    let label = |actions: &[Action]| {
        let (turn, agent_id, detached) = card_of(actions);
        assert!(detached);
        (turn, agent_id.expect("a child"))
    };
    let (turn, agent_id) = label(&first);
    assert_eq!((turn, label(&second)), (1, (1, agent_id.clone())));
    assert!(agent_id.starts_with('g') && agent_id.ends_with("-1"));
}

#[test]
fn a_codex_start_without_proof_is_reported_once_and_stays() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    ledger.started("A", "r", Origin::Root(None), now);
    assert!(ledger.sweep(now, false).is_empty());
    assert_eq!(ledger.deadline(), Some(now + PLACE_WAIT));
    assert_eq!(ledger.sweep(now + PLACE_WAIT, false), [Action::StartNotice]);
    assert!(ledger.sweep(now + PLACE_WAIT, false).is_empty());
    ledger.stop();
    assert_eq!(ledger.sweep(now + PLACE_WAIT, false), [interrupt("A", "r")]);
}

#[test]
fn a_codex_thread_counts_as_running_while_something_can_still_happen() {
    let now = Instant::now();
    let after = now + PLACE_WAIT;
    let mut ledger = codex(ChildRequests::Detached);
    // Named, its start still missing.
    ledger.named("A", Sender::Turn(1), true, now);
    assert!(ledger.running(now) && !ledger.running(after));
    // Nobody named it: 5 seconds, or until its end if the root is our turn.
    ledger.started("B", "b", Origin::Root(None), now);
    assert!(ledger.running(now) && !ledger.running(after));
    ledger.started("C", "c", Origin::Root(Some(1)), now);
    assert!(ledger.running(after));
    ledger.ended("C", "c");
    assert!(!ledger.running(after));
    // A completed item after the end announces no new start.
    ledger.named("C", Sender::Turn(1), false, after);
    assert!(!ledger.running(after));
}

#[test]
fn an_ended_run_survives_the_limit_of_unnamed_threads() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    ledger.started("A", "r", Origin::Root(Some(1)), now);
    ledger.ended("A", "r");
    for number in 0..=UNNAMED {
        ledger.started(&format!("t{number}"), "r", Origin::Root(None), now);
    }
    ledger.sweep(now, false);
    ledger.named("A", Sender::Turn(1), true, now);
    ledger.started("A", "r", Origin::Root(Some(1)), now);
    assert_eq!(
        refusals(&ask_run(&mut ledger, "q", "A", "r", now)),
        [("q", false)]
    );
}

#[test]
fn a_stop_before_the_first_turn_refuses_the_open_child_requests() {
    let now = Instant::now();
    let mut ledger = Ledger::new(Provider::Claude, ChildRequests::Detached, false);
    ledger.verified();
    assert!(ask(&mut ledger, "q", "A", now).is_empty());
    ledger.stop();
    assert_eq!(refusals(&ledger.sweep(now, false)), [("q", false)]);
}

#[test]
fn requests_not_shown_yet_count_together() {
    let now = Instant::now();
    let mut ledger = person();
    ledger.verifying();
    for number in 0..CONTROL_QUEUE {
        let asked = ledger.asked(&format!("m{number}"), None, false, now);
        assert!(asked.is_ok(), "request {number}");
    }
    let asker = Asker {
        agent: "A",
        execution: None,
    };
    assert!(ledger.asked("child", Some(asker), false, now).is_err());
}

#[test]
fn an_unrecorded_agent_has_no_agent_id_and_ends_with_its_turn() {
    let now = Instant::now();
    let mut ledger = person();
    assert!(ask(&mut ledger, "q", "W", now).is_empty());
    let (turn, agent_id, detached) = card_of(&ledger.sweep(now + PLACE_WAIT, false));
    assert_eq!((turn, agent_id, detached), (1, None, false));
}

#[test]
fn a_ninth_parent_of_a_call_is_a_conflict() {
    let now = Instant::now();
    let mut ledger = policy();
    for number in 0..9 {
        ledger.call(&format!("p{number}"), None, None);
        ledger.call("c", Some(&format!("p{number}")), None);
    }
    ledger.started("A", "r1", Origin::Call(Some("c")), now);
    assert_eq!(refusals(&ask(&mut ledger, "q", "A", now)), [("q", false)]);
    ledger.stop();
    assert_eq!(ledger.sweep(now, false), [interrupt("A", "r1")]);
}

#[test]
fn a_ninth_call_of_a_run_is_a_conflict() {
    let now = Instant::now();
    let mut ledger = policy();
    for number in 0..9 {
        start(&mut ledger, "A", "r1", &format!("c{number}"), now);
    }
    assert_eq!(ledger.agents["A"].runs["r1"].calls.len(), 8);
    assert_eq!(refusals(&ask(&mut ledger, "q", "A", now)), [("q", false)]);
}

#[test]
fn the_withdrawal_of_a_replaced_request_outlives_a_refused_replacement() {
    let now = Instant::now();
    let mut ledger = person();
    ledger.asked("old", None, false, now).expect("accepted");
    ledger.sweep(now, false);
    ledger.verifying();
    for number in 0..CONTROL_QUEUE {
        ledger
            .asked(&format!("m{number}"), None, false, now)
            .expect("accepted");
    }
    assert!(ledger.asked("old", None, false, now).is_err());
    assert!(ledger.sweep(now, false).contains(&Action::Withdraw {
        request: "old".into(),
        ticket: 1,
        shown: true,
    }));
}

#[test]
fn one_claude_interrupt_stops_the_tree_and_is_supervised_once_sent() {
    let now = Instant::now();
    let mut ledger = person();
    start(&mut ledger, "A", "r1", "c1", now);
    start(&mut ledger, "B", "r2", "c2", now);
    ledger.stop();
    ledger.turn_closed(1);
    // The running turn's own interrupt covers the tree and comes first.
    assert!(ledger.sweep(now, true).is_empty());
    assert_eq!(ledger.sweep(now, false), [interrupt("A", "r1")]);
    assert_eq!(ledger.interrupted_since(), None);
    assert!(ledger.sweep(now, false).is_empty());
    ledger.interrupt_sent(None, now);
    assert_eq!(ledger.interrupted_since(), Some(now));
}

#[test]
fn each_codex_run_gets_its_own_interrupt_and_supervision() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    ledger.started("A", "r", Origin::Root(Some(1)), now);
    ledger.started("B", "r", Origin::Root(Some(1)), now);
    ledger.stop();
    assert_eq!(
        ledger.sweep(now, false),
        [interrupt("A", "r"), interrupt("B", "r")]
    );
    ledger.interrupt_sent(Some(("B", "r")), now);
    ledger.ended("B", "r");
    assert_eq!(ledger.interrupted_since(), None);
}

#[test]
fn a_follow_up_named_during_a_run_keeps_it_running_after_the_end() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    ledger.named("A", Sender::Turn(1), true, now);
    ledger.started("A", "r1", Origin::Root(Some(1)), now);
    ledger.named("A", Sender::Turn(1), true, now);
    ledger.ended("A", "r1");
    assert!(ledger.running(now) && !ledger.running(now + PLACE_WAIT));
}

#[test]
fn an_end_without_a_start_gives_no_start_notice() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    for number in 0..=UNNAMED {
        ledger.ended(&format!("t{number}"), "r");
    }
    assert!(ledger.sweep(now + PLACE_WAIT, false).is_empty());
}

#[test]
fn a_forced_placement_at_the_turn_end_has_the_notice() {
    let now = Instant::now();
    let mut ledger = policy();
    start(&mut ledger, "A", "r1", "c1", now);
    ledger.ended("A", "r1");
    assert!(ask(&mut ledger, "q", "A", now).is_empty());
    ledger.turn_ending(1, now);
    assert_eq!(refusals(&ledger.sweep(now, false)), [("q", true)]);
}

#[test]
fn a_request_over_the_limit_is_left_to_its_caller() {
    let now = Instant::now();
    let mut ledger = person();
    ledger.verifying();
    for id in 0..CONTROL_QUEUE {
        ledger
            .asked(&id.to_string(), None, false, now)
            .expect("fits");
    }
    assert!(ledger.asked("over", None, false, now).is_err());
    ledger.close();
    let actions = ledger.sweep(now, false);
    let refused = refusals(&actions);
    assert_eq!(refused.len(), CONTROL_QUEUE);
    assert!(refused.iter().all(|(id, _)| *id != "over"));
}

#[test]
fn a_reused_id_leaves_no_shown_request_behind() {
    let now = Instant::now();
    let mut ledger = person();
    start(&mut ledger, "A", "r1", "c1", now);
    ask(&mut ledger, "q", "A", now);
    let ticket = ledger.requests[0].ticket;
    assert!(ledger.verdict(ticket, now));
    ledger.dropped("q");
    assert!(!ledger.verdict(ticket, now));
}

#[test]
fn calls_of_a_run_over_the_edge_limit_are_a_conflict() {
    let now = Instant::now();
    for (calls, granted) in [(EDGES, true), (EDGES + 1, false)] {
        let mut ledger = policy();
        for number in 0..calls {
            start(&mut ledger, "A", "r", &format!("c{number}"), now);
        }
        ledger.sweep(now, false);
        let actions = ask(&mut ledger, "q", "A", now);
        assert_eq!(shown(&actions, "q"), granted, "{calls} calls");
    }
}

#[test]
fn a_turn_of_the_cli_grants_only_what_the_app_answers() {
    let now = Instant::now();
    let decided = |mut ledger: Ledger| {
        ledger.turn_closed(1);
        let turn = ledger.cli_turn_opened();
        ledger.asked("main", None, false, now).expect("accepted");
        (turn, ledger.sweep(now, true))
    };
    let (turn, actions) = decided(person());
    assert!(matches!(actions[..], [Action::Show { turn: shown, .. }] if shown == turn));
    let (_, actions) = decided(policy());
    assert_eq!(refusals(&actions), [("main", false)]);
}

#[test]
fn a_cli_turn_takes_no_eligibility_from_the_open_user_turn() {
    let now = Instant::now();
    let mut ledger = policy();
    let turn = ledger.cli_turn_opened();
    ledger.turn_closed(turn);
    ledger.asked("main", None, false, now).expect("accepted");
    assert!(shown(&ledger.sweep(now, true), "main"));
}

#[test]
fn a_cli_request_ends_with_its_turn_and_needs_the_user_turn_under_a_policy() {
    let now = Instant::now();
    for closed in [1, 2] {
        let mut ledger = policy();
        assert_eq!(ledger.cli_turn_opened(), 2);
        let ticket = ledger.asked("main", None, false, now).expect("accepted");
        assert!(matches!(ledger.sweep(now, true)[..], [Action::Show { turn: 2, .. }]));
        assert!(ledger.verdict(ticket, now));
        ledger.turn_closed(closed);
        assert!(!ledger.verdict(ticket, now), "turn {closed}");
    }
}

#[test]
fn a_spawn_of_a_cli_turn_never_takes_the_user_turns_proof() {
    let now = Instant::now();
    let mut ledger = policy();
    ledger.cli_turn_opened();
    start(&mut ledger, "agent", "run", "call", now);
    assert!(!shown(&ask(&mut ledger, "child", "agent", now), "child"));
}

#[test]
fn nothing_of_an_earlier_session_proves_a_later_record() {
    let mut ledger = Ledger::new(Provider::Claude, ChildRequests::Detached, false);
    ledger.call("spawn", None, None);
    ledger.started("agent", "first", Origin::Call(Some("spawn")), Instant::now());
    ledger.ended("agent", "first");
    let asker = Asker { agent: "agent", execution: None };
    ledger.asked("held", Some(asker), false, Instant::now()).unwrap();
    let (turns, tickets, agents) = (ledger.turns, ledger.tickets, ledger.agent_count);
    ledger.new_generation(Instant::now());
    assert!(ledger.requests.is_empty() && ledger.agents.is_empty() && ledger.calls.is_empty());
    ledger.started("agent", "second", Origin::Call(Some("spawn")), Instant::now());
    assert!(ledger.agents["agent"].runs["second"].proof.is_none());
    assert_eq!((ledger.turns, ledger.tickets), (turns, tickets));
    assert!(ledger.agents["agent"].number > agents);
}

#[test]
fn a_run_left_open_by_a_reset_is_stopped_and_awaited_until_confirmed() {
    let now = Instant::now();
    let mut ledger = person();
    start(&mut ledger, "agent", "run", "call", now);
    assert_eq!(ledger.new_generation(now), ["agent"]);
    assert_eq!(ledger.interrupted_since(), Some(now));
    assert!(ledger.holds_new_turn(), "a new turn waits for the stop");
    assert!(refusals(&ask(&mut ledger, "late", "agent", now)) == [("late", false)]);
    ledger.stop_confirmed("agent");
    assert!(!ledger.holds_new_turn());
    assert!(!ledger.running(now));
}

#[test]
fn a_start_that_arrives_in_a_later_turn_belongs_to_the_turn_of_its_call() {
    let now = Instant::now();
    let mut ledger = person();
    ledger.sub_agents = crate::rules::sub_agents::SubAgents::On(DEFAULT_LIMITS);
    ledger.call("call-1", None, None);
    ledger.turn_closed(1);
    ledger.turn_opened(2);
    ledger.started("a", "r1", Origin::Call(Some("call-1")), now);
    assert_eq!(ledger.speaker("a", None).map(|speaker| speaker.turn), Some(1));
}

#[test]
fn eviction_keeps_a_reported_open_execution_and_its_parents() {
    let now = Instant::now();
    let mut ledger = person();
    ledger.sub_agents = crate::rules::sub_agents::SubAgents::On(DEFAULT_LIMITS);
    start(&mut ledger, "parent", "r-parent", "call-parent", now);
    ledger.describe("child", reports::Card { parent: Some("parent".into()), ..Default::default() });
    start(&mut ledger, "child", "r-child", "call-child", now);
    ledger.ended("parent", "r-parent");
    for number in 0..=IDLE_AGENTS {
        let agent = format!("done-{number}");
        start(&mut ledger, &agent, "r", &format!("call-{number}"), now);
        ledger.ended(&agent, "r");
    }
    assert!(ledger.speaker("child", None).is_some());
    assert!(ledger.speaker("parent", None).is_some(), "the parent of a running execution");
}

#[test]
fn an_unnamed_codex_thread_with_a_reported_execution_stays() {
    let now = Instant::now();
    let mut ledger = codex(ChildRequests::Detached);
    ledger.sub_agents = crate::rules::sub_agents::SubAgents::On(DEFAULT_LIMITS);
    for number in 0..=UNNAMED {
        ledger.started(&format!("thread-{number}"), "r", Origin::Root(Some(1)), now);
    }
    assert!(ledger.speaker("thread-0", None).is_some());
}
