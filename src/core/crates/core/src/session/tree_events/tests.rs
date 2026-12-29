use super::trees::Trees;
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
