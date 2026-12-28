#[test]
fn hidden_and_overlapping_cli_turns_stay_until_their_own_result() {
    crate::session::tests::with_turn(|mut session, _controls, provider, _rx, _signal| {
        session.open_cli_turn(2, None);
        session.open_cli_turn(3, provider.cli_place());
        // Reports about a turn that is not open change nothing.
        session.turn_result(9, "completed", None, None);
        session.answer_unassigned(9);
        session.turn_result(3, "completed", None, None);
        session.finish_cli_turns();
        assert_eq!(session.cli.iter().map(|turn| turn.id).collect::<Vec<_>>(), [2]);
        session.turn_result(2, "completed", None, None);
        session.finish_cli_turns();
        assert!(session.cli.is_empty());
        assert!(session.turn.is_some(), "the app's turn is its own");
    });
}
