//! Proof that a test which starts its own binary again really ran its child:
//! `--exact` with a path that no longer exists runs nothing and still succeeds.

/// The child run succeeded and its report counts exactly one passed test.
pub fn assert_ran_one_test(output: &std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report = format!("{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{report}");
    assert!(
        stdout.contains("test result: ok. 1 passed; 0 failed;"),
        "the child ran no test: {report}"
    );
}
