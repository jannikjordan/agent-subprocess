use super::*;

fn id(agents: &mut Agents, native: &str) -> String {
    agents.owner(native, true).expect("running agent").agent_id
}

fn run(agents: &mut Agents, native: &str, parent: Parent<'_>, execution: &str, turn: u64) {
    assert!(agents.enter(native, parent, turn));
    assert!(agents.start(native, execution, turn).is_some());
}

#[test]
fn a_start_record_needs_a_known_parent_which_a_follow_up_never_changes() {
    let mut agents = Agents::default();
    assert!(!agents.enter("child", Parent::Agent("foreign".into()), 1));
    assert_eq!(agents.start("child", "one", 1), None);
    assert!(agents.owner("child", true).is_none() && !agents.busy());
    assert!(agents.enter("parent", Parent::Main, 1));
    assert!(agents.enter("child", Parent::Agent("parent".into()), 1));
    assert!(agents.enter("sibling", Parent::Agent("parent".into()), 1));
    assert!(agents.enter("child", Parent::Agent("sibling".into()), 2));
    assert_eq!(agents.table["child"].parent, Parent::Agent("parent".into()));
}

#[test]
fn an_ended_execution_never_starts_again() {
    let mut agents = Agents::default();
    run(&mut agents, "child", Parent::Main, "a", 1);
    let first = id(&mut agents, "child");
    let serial = agents.end("child", "a").expect("ended");
    run(&mut agents, "child", Parent::Main, "b", 2);
    agents.end("child", "b");
    run(&mut agents, "child", Parent::Main, "c", 3);
    // A, B, A again: the repeated start opens nothing.
    assert_eq!(agents.start("child", "a", 1), None);
    assert_eq!(agents.execution("child"), Some(("c", 3)));
    assert!(!agents.authorizes(serial));
    assert_eq!(id(&mut agents, "child"), first);
    // A completion before its start, and one of an earlier execution.
    assert_eq!(agents.end("child", "d"), None);
    assert_eq!(agents.start("child", "d", 3), None);
    assert_eq!(agents.end("child", "a"), None);
    assert!(agents.busy());
    // A new execution over a running one hands back the one to settle.
    let replaced = agents.start("child", "e", 3).expect("new execution");
    assert!(replaced.is_some_and(|serial| !agents.authorizes(serial)));
}

#[test]
fn an_execution_serves_any_turn_that_named_its_agent() {
    let mut agents = Agents::default();
    run(&mut agents, "child", Parent::Main, "a", 1);
    assert!(agents.enter("child", Parent::Main, 2));
    agents.end("child", "a");
    assert!(agents.expects("child", 1) && agents.expects("child", 2));
    assert!(!agents.expects("child", 3));
}

#[test]
fn many_agents_keep_memory_bounded_and_running_chains() {
    let mut agents = Agents::default();
    run(&mut agents, "parent", Parent::Main, "p", 1);
    run(&mut agents, "child", Parent::Agent("parent".into()), "c", 1);
    agents.end("parent", "p");
    let mut ids = Vec::new();
    for number in 0..1100 {
        let native = format!("agent-{number}");
        run(&mut agents, &native, Parent::Main, "run", 1);
        ids.push(id(&mut agents, &native));
        assert!(agents.end(&native, "run").is_some());
    }
    assert_eq!(agents.table.len(), IDLE);
    assert!(agents.knows("parent") && agents.execution("child").is_some());
    // A retained agent keeps its ID, an evicted one gets a new ID.
    run(&mut agents, "agent-1099", Parent::Main, "again", 2);
    assert_eq!(id(&mut agents, "agent-1099"), ids[1099]);
    run(&mut agents, "agent-0", Parent::Main, "again", 2);
    assert!(!ids.contains(&id(&mut agents, "agent-0")));
}

#[test]
fn trimming_never_evicts_an_ancestor_of_a_kept_agent() {
    let mut agents = Agents::default();
    run(&mut agents, "parent", Parent::Main, "p", 1);
    run(&mut agents, "child", Parent::Agent("parent".into()), "c", 1);
    agents.end("parent", "p");
    agents.end("child", "c");
    let idle = |agents: &mut Agents, native: &str| {
        run(agents, native, Parent::Main, "run", 1);
        agents.end(native, "run");
    };
    for number in 0..IDLE - 2 {
        idle(&mut agents, &format!("agent-{number}"));
    }
    // Now the parent is the longest unused agent and its child a recent one.
    assert!(agents.enter("child", Parent::Main, 2));
    idle(&mut agents, "over");
    assert!(agents.knows("child") && agents.knows("parent"));
    // Resuming the child walks up to its ancestor.
    run(&mut agents, "child", Parent::Main, "again", 2);
    idle(&mut agents, "over-again");
    assert!(agents.knows("parent"));
}

#[test]
fn a_stop_revokes_and_covers_late_executions_of_stopped_turns_once() {
    let mut agents = Agents::default();
    run(&mut agents, "one", Parent::Main, "a", 1);
    let serial = agents.owner("one", true).expect("running").serial;
    assert!(agents.authorizes(serial));
    agents.stop(1);
    assert!(!agents.authorizes(serial) && agents.stopping());
    assert_eq!(agents.take_stops(), [("one".to_owned(), "a".to_owned())]);
    assert!(agents.take_stops().is_empty());
    run(&mut agents, "late", Parent::Main, "b", 1);
    assert_eq!(agents.take_stops(), [("late".to_owned(), "b".to_owned())]);
    run(&mut agents, "next", Parent::Main, "c", 2);
    assert!(agents.take_stops().is_empty());
}

#[tokio::test(start_paused = true)]
async fn early_records_share_one_budget_and_keep_their_deadline() {
    let mut early = Early::default();
    for number in 0..EARLY_RECORDS {
        assert!(early.hold("a", number).is_none());
    }
    assert_eq!(early.hold("b", 99), Some(99));
    tokio::time::advance(EARLY_WAIT - Duration::from_secs(1)).await;
    for (by, record) in early.take("a") {
        early.replaying(Some(by));
        assert!(early.hold("a", record).is_none());
    }
    early.replaying(None);
    assert!(early.expired().is_empty());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(early.expired().len(), EARLY_RECORDS);
    assert!(early.is_empty() && early.deadline().is_none());
}
