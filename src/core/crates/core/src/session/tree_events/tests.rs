use super::trees::{Room, Trees};
use super::*;
use crate::rules::sub_agents::Limits;

/// Two executions, of the app's turn and of a turn of the CLI's own that
/// follows it: joined, they are one start too many.
fn break_a_limit_by_joining(session: &mut Session<'_>, place: Option<OwnedSemaphorePermit>) {
    let limits = Limits { max_active: 3, max_starts: 1, max_depth: 1 };
    session.trees = Trees::new(Some(limits));
    let running = |agent: &str| json!({"agent_id":agent, "execution":1, "state":"running"});
    session.agent_event(1, running("a"), false).unwrap();
    session.open_cli_turn(2, place);
    session.agent_event(2, running("b"), false).unwrap();
}

fn join(session: &mut Session<'_>) {
    session.turn_result(2, "completed", Some(1), None);
    session.finish_cli_turns();
    session.settle_trees().unwrap();
}

fn frames(session: &mut Session<'_>) -> Vec<Value> {
    std::iter::from_fn(|| session.writer.take_session_event()).collect()
}

#[test]
fn a_limit_broken_by_a_join_during_a_stop_is_said_and_marks_the_tree() {
    for closing in [false, true] {
        crate::session::tests::with_turn(|mut session, _controls, provider, _events, _| {
            break_a_limit_by_joining(&mut session, provider.cli_place());
            if closing {
                session.closing = true;
            } else {
                let command = json!({"type":"interrupt"}).as_object().unwrap().clone();
                let result = session.writer.reserve_command_slot();
                session.command("interrupt".into(), command, result).unwrap();
            }
            frames(&mut session);
            join(&mut session);
            let said = frames(&mut session);
            let notices = said.iter().filter(|frame| frame["data"]["reason"] == "agent_limit");
            assert_eq!(notices.count(), 1, "closing={closing}: {said:?}");
            let turn = session.turn.as_ref().unwrap();
            assert!(turn.provider_failure.is_none(), "the stop ends the turn as before");
            session.trees.turn_ended(1, true);
            session.end_agents();
            let ended = frames(&mut session);
            let tree = ended.last().unwrap();
            assert_eq!(tree["data"], json!({"complete":false}), "closing={closing}");
        });
    }
}

#[test]
fn two_joins_in_one_stop_say_the_limit_once() {
    // The second join ends a stop in the last case: no user turn runs beside it.
    for (closing, user_turn) in [(false, true), (true, true), (false, false)] {
        crate::session::tests::with_turn(|mut session, _controls, provider, _events, _| {
            break_a_limit_by_joining(&mut session, provider.cli_place());
            session.open_cli_turn(3, provider.cli_place());
            let third = json!({"agent_id":"c", "execution":1, "state":"running"});
            session.agent_event(3, third, false).unwrap();
            if !user_turn {
                session.turn = None;
                session.trees.turn_ended(1, true);
            }
            if closing {
                session.closing = true;
            } else {
                let command = json!({"type":"interrupt"}).as_object().unwrap().clone();
                let result = session.writer.reserve_command_slot();
                session.command("interrupt".into(), command, result).unwrap();
            }
            frames(&mut session);
            join(&mut session);
            session.turn_result(3, "completed", Some(1), None);
            session.finish_cli_turns();
            session.settle_trees().unwrap();
            let said = frames(&mut session);
            let notices = said.iter().filter(|frame| frame["data"]["reason"] == "agent_limit");
            assert_eq!(notices.count(), 1, "closing={closing} user_turn={user_turn}: {said:?}");
        });
    }
}

#[test]
fn an_approval_ends_in_the_turn_its_card_named() {
    crate::session::tests::with_turn(|mut session, _controls, provider, mut events, _| {
        crate::session::tests::runtime().block_on(async {
            let (_, close) = tokio::sync::watch::channel(None);
            session.trees = Trees::new(Some(Limits { max_active: 3, max_starts: 3, max_depth: 1 }));
            let moved = json!({"agent_id":"a", "execution":1});
            session.trees.reassign(&moved, 2);
            let mut native = crate::session::tests::request("native");
            native.key.owner = Some(approval::Owner {
                agent_id: "a".into(),
                execution: Some(1),
                detached: true,
            });
            provider.send(ProviderEvent::Approval(native)).await.unwrap();
            session.pump(&mut events, &close, false).unwrap();
            let card = session.writer.take_session_event().unwrap();
            // Later moves push the entry of the ended execution out.
            for number in 0..1024 {
                session.trees.reassign(&json!({"agent_id":format!("c{number}"), "execution":1}), 3);
            }
            assert_eq!(session.trees.reassigned_turn(&moved), None);
            session.resolve_approval(0, approval::Outcome::Gone);
            let resolved = session.writer.take_session_event().unwrap();
            assert_eq!(resolved["turn_id"], card["turn_id"], "{resolved}");
            assert_eq!(card["turn_id"], "t2");
        });
    });
}

#[test]
fn a_stop_after_an_ended_one_says_its_own_limit() {
    let limit_notices = |session: &mut Session<'_>| {
        let said = frames(session);
        said.iter().filter(|frame| frame["data"]["reason"] == "agent_limit").count()
    };
    let interrupt = |session: &mut Session<'_>, id: &str| {
        let command = json!({"type":"interrupt"}).as_object().unwrap().clone();
        let result = session.writer.reserve_command_slot();
        session.command(id.into(), command, result).unwrap();
    };
    for closing in [false, true] {
        crate::session::tests::with_turn(|mut session, _controls, provider, mut events, _| {
            let (_, close) = tokio::sync::watch::channel(None);
            break_a_limit_by_joining(&mut session, provider.cli_place());
            session.turn = None;
            session.trees.turn_ended(1, true);
            // Only agents hold the first stop, which ends after the trees settled.
            interrupt(&mut session, "first");
            session.agents_running = true;
            join(&mut session);
            assert!(session.interrupt.is_some());
            assert_eq!(limit_notices(&mut session), 1);
            // The pump reads from the ledger that no agent runs any more.
            session.pump(&mut events, &close, false).unwrap();
            assert!(session.interrupt.is_none());
            session.open_cli_turn(3, provider.cli_place());
            let third = json!({"agent_id":"c", "execution":1, "state":"running"});
            session.trees.started(3, third, Room {
                open: true,
                deadline: None,
                execution: session.writer.agent_place(),
                tree: session.writer.tree_place(),
            });
            if closing {
                session.closing = true;
            } else {
                interrupt(&mut session, "second");
            }
            session.turn_result(3, "completed", Some(1), None);
            session.finish_cli_turns();
            session.settle_trees().unwrap();
            assert_eq!(limit_notices(&mut session), 1, "closing={closing}");
        });
    }
}
