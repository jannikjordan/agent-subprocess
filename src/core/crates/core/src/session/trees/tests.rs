use super::*;
use crate::rules::sub_agents::Limits;
use tokio::sync::Semaphore;
use std::sync::Arc;

const LIMITS: Limits = Limits { max_active: 2, max_starts: 3, max_depth: 1 };

fn places() -> Room {
    let place = || Arc::new(Semaphore::new(1)).try_acquire_owned().ok();
    Room { open: false, deadline: None, execution: place(), tree: place() }
}

fn data(agent: &str, execution: u64, state: &str, parent: Option<&str>) -> Value {
    json!({"agent_id":agent, "execution":execution, "state":state, "parent_agent_id":parent})
}

fn start(trees: &mut Trees, turn: u64, agent: &str, open: bool) -> Option<String> {
    let room = Room { open, ..places() };
    trees.started(turn, data(agent, 1, "running", None), room)
}

fn end(trees: &mut Trees, agent: &str, follows: bool, now: Instant) -> Option<End> {
    trees.ended(data(agent, 1, "completed", None), follows, now)
}

fn finals(trees: &mut Trees) -> Vec<(u64, bool)> {
    trees.take_final(false).into_iter().map(|tree| (tree.turn, tree.complete)).collect()
}

fn ran(agent: &str) -> Option<(String, u64)> {
    Some((agent.to_owned(), 1))
}

#[test]
fn a_tree_is_final_once_its_turn_and_executions_ended() {
    let (mut trees, now) = (Trees::new(Some(LIMITS)), Instant::now());
    start(&mut trees, 1, "a", true);
    assert!(end(&mut trees, "a", false, now).is_some());
    assert!(end(&mut trees, "a", false, now).is_none(), "an execution ends once");
    assert!(finals(&mut trees).is_empty(), "the turn is open");
    trees.turn_ended(1, true);
    assert_eq!(finals(&mut trees), [(1, true)]);
    start(&mut trees, 1, "b", false);
    end(&mut trees, "b", false, now);
    assert!(finals(&mut trees).is_empty(), "reported once");
}

#[test]
fn an_expected_turn_of_the_cli_is_waited_for_30_idle_seconds() {
    let (mut trees, mut now) = (Trees::new(Some(LIMITS)), Instant::now());
    start(&mut trees, 1, "a", false);
    end(&mut trees, "a", true, now);
    let pass = |trees: &mut Trees, now: &mut Instant, seconds, idle| {
        *now += Duration::from_secs(seconds);
        trees.advance(*now, idle, false);
    };
    pass(&mut trees, &mut now, 0, true);
    assert!(finals(&mut trees).is_empty());
    pass(&mut trees, &mut now, 20, true);
    // Time in another turn does not count.
    trees.pause(now);
    pass(&mut trees, &mut now, 0, false);
    pass(&mut trees, &mut now, 100, false);
    pass(&mut trees, &mut now, 0, true);
    assert_eq!(trees.deadline(), Some(now + Duration::from_secs(10)));
    pass(&mut trees, &mut now, 9, true);
    assert!(finals(&mut trees).is_empty());
    pass(&mut trees, &mut now, 1, true);
    assert_eq!(finals(&mut trees), [(1, false)]);
}

#[test]
fn a_busy_chat_ends_the_wait_after_five_minutes() {
    let (mut trees, now) = (Trees::new(Some(LIMITS)), Instant::now());
    start(&mut trees, 1, "a", false);
    end(&mut trees, "a", true, now);
    trees.advance(now + Duration::from_secs(299), false, false);
    assert!(finals(&mut trees).is_empty());
    trees.advance(now + Duration::from_secs(300), false, false);
    assert_eq!(finals(&mut trees), [(1, false)]);
}

#[test]
fn a_turn_of_the_cli_settles_the_expectation_and_joins_its_agents() {
    let (mut trees, now) = (Trees::new(Some(LIMITS)), Instant::now());
    start(&mut trees, 1, "a", false);
    end(&mut trees, "a", true, now);
    start(&mut trees, 2, "b", true);
    trees.followed(2, Some(1), ran("a"));
    assert!(finals(&mut trees).is_empty(), "the joined agent runs");
    end(&mut trees, "b", false, now);
    assert_eq!(finals(&mut trees), [(1, true)]);
}

#[test]
fn the_turn_deadline_holds_until_the_tree_is_final() {
    let (mut trees, now) = (Trees::new(Some(LIMITS)), Instant::now());
    let room = Room { deadline: Some(now + Duration::from_secs(5)), ..places() };
    trees.started(1, data("a", 1, "running", None), room);
    assert_eq!(trees.deadline(), Some(now + Duration::from_secs(5)));
    assert!(!trees.advance(now, false, false));
    assert!(trees.advance(now + Duration::from_secs(5), false, false));
    assert!(!trees.advance(now + Duration::from_secs(6), false, false), "once");
}

#[test]
fn each_limit_names_itself() {
    let now = Instant::now();
    let mut trees = Trees::new(Some(LIMITS));
    assert!(start(&mut trees, 1, "a", true).is_none());
    assert!(start(&mut trees, 1, "b", true).is_none());
    assert!(start(&mut trees, 2, "c", true).unwrap().contains("max_active=2"));
    for agent in ["a", "b", "c"] {
        end(&mut trees, agent, false, now);
    }
    assert!(start(&mut trees, 1, "d", true).is_none(), "a third start of turn 1");
    end(&mut trees, "d", false, now);
    // A resumed agent counts again.
    let over = trees.started(1, data("d", 2, "running", None), places()).unwrap();
    assert!(over.contains("max_starts=3"), "{over}");
    let mut deep = Trees::new(Some(LIMITS));
    start(&mut deep, 1, "a", true);
    let over = deep.started(1, data("b", 1, "running", Some("a")), places()).unwrap();
    assert!(over.contains("max_depth=1"), "{over}");
    assert!(!deep.has_room(2, &Room { execution: None, ..places() }));
    assert!(!deep.has_room(2, &Room { tree: None, ..places() }));
    assert!(deep.has_room(1, &Room { tree: None, ..places() }), "its tree has a place");
}

#[test]
fn a_session_end_stops_what_runs_and_reports_the_tree_as_incomplete_only_if_waiting() {
    let (mut trees, now) = (Trees::new(Some(LIMITS)), Instant::now());
    start(&mut trees, 1, "a", false);
    start(&mut trees, 2, "b", false);
    end(&mut trees, "a", true, now);
    let ends = trees.end_all();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].data["state"], "stopped");
    let finals: Vec<_> = trees.take_final(true).iter().map(|tree| (tree.turn, tree.complete)).collect();
    assert_eq!(finals, [(1, false), (2, true)]);
}

#[test]
fn a_tree_stays_final_after_its_report_is_forgotten() {
    let (mut trees, now) = (Trees::new(Some(LIMITS)), Instant::now());
    let mut reported = 0;
    for turn in (1..=REPORTED as u64 + 1).chain([1]) {
        start(&mut trees, turn, "a", false);
        end(&mut trees, "a", false, now);
        reported += finals(&mut trees).len();
    }
    assert_eq!(reported, REPORTED + 1);
}

#[test]
fn a_running_turn_of_the_cli_holds_the_five_minute_bound_back() {
    let (mut trees, now) = (Trees::new(Some(LIMITS)), Instant::now());
    start(&mut trees, 1, "a", false);
    end(&mut trees, "a", true, now);
    trees.advance(now + Duration::from_secs(400), false, true);
    assert!(finals(&mut trees).is_empty());
    assert_eq!(trees.deadline(), None, "no wait that already passed");
    trees.advance(now + Duration::from_secs(401), false, false);
    assert_eq!(finals(&mut trees), [(1, false)]);
}

#[test]
fn a_later_join_keeps_the_limit_an_earlier_one_broke() {
    let mut trees = Trees::new(Some(LIMITS));
    for (turn, agent) in [(1, "a"), (1, "b"), (2, "c"), (2, "d"), (3, "e"), (4, "f")] {
        start(&mut trees, turn, agent, false);
    }
    trees.followed(2, Some(1), None);
    trees.followed(4, Some(3), None);
    assert!(trees.take_broken().is_some());
}

/// Later executions of no tree, enough to fill the map and drop one entry.
fn move_many(trees: &mut Trees) {
    for number in 0..HIDDEN {
        trees.reassign(&data(&format!("c{number:04}"), 1, "running", None), 3);
    }
}

#[test]
fn a_full_map_drops_the_oldest_ended_entry_and_keeps_a_running_one() {
    let mut trees = Trees::new(Some(LIMITS));
    // Both have the smallest keys; the running one is the older.
    let [running, ended] = ["b", "a"].map(|agent| data(agent, 1, "running", None));
    for moved in [&running, &ended] {
        trees.reassign(moved, 2);
    }
    start(&mut trees, 2, "b", true);
    move_many(&mut trees);
    assert_eq!(trees.reassigned_turn(&running), Some(2));
    assert_eq!(trees.reassigned_turn(&ended), None, "oldest of the ended ones");
    assert_eq!(trees.reassigned.len(), HIDDEN);
}

#[test]
fn a_late_event_of_an_unmoved_execution_is_kept_after_many_moves() {
    let mut trees = Trees::new(Some(LIMITS));
    move_many(&mut trees);
    move_many(&mut trees);
    trees.reassign(&data("d", 1, "running", None), 3);
    let unmoved = data("a", 1, "completed", None);
    assert!(!trees.is_hidden(&unmoved));
    assert_eq!(trees.turn_of(&unmoved), None, "its event keeps its own turn");
}

#[test]
fn updating_an_entry_of_a_full_map_drops_no_other() {
    let mut trees = Trees::new(Some(LIMITS));
    move_many(&mut trees);
    let [first, last] = ["c0000", "c1023"].map(|agent| data(agent, 1, "running", None));
    trees.reassign(&last, 4);
    assert_eq!(trees.reassigned.len(), HIDDEN);
    assert_eq!(trees.reassigned_turn(&first), Some(3));
    assert_eq!(trees.reassigned_turn(&last), Some(4));
}
