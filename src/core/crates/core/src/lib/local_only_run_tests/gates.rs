//! Every start takes the decision of its operation. These call what runs after
//! admission with the mode on, as if the table had let the operation through:
//! the start itself refuses, and nothing runs.

use super::routes::{launcher, scoped};
use super::*;
use crate::session::one_turn::Mode;
use crate::system::platform::TemporaryDirectory;
use crate::system::policy::LocalOnly;
use crate::system::process::{marker_program, start_test_spawner, stop_channel};
use std::path::Path;
use tokio::time::Instant;

const ON: LocalOnly = LocalOnly::On(Source::Client);

/// Whether the program of `start` ran with the mode on, and with it off.
async fn ran<T>(start: impl AsyncFn(&[std::ffi::OsString], &Path, LocalOnly) -> T) -> (T, bool, bool) {
    start_test_spawner();
    let root = TemporaryDirectory::new().unwrap();
    let (argv, mark) = marker_program(root.path());
    let refused = start(&argv, root.path(), ON).await;
    let ran_on = mark.exists();
    start(&argv, root.path(), LocalOnly::Off).await;
    (refused, ran_on, mark.exists())
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(8)
}

/// `operation` with an account folder of its own, so that none of the host counts.
async fn in_folder<T>(folder: &Path, operation: impl Future<Output = T>) -> T {
    let mut environment = crate::providers::child_environment();
    environment.push(("CODEX_HOME".into(), folder.into()));
    crate::system::process::CHILD_ENVIRONMENT.scope(environment, operation).await
}

/// A Codex start looks only at its account folder and the managed sources.
#[tokio::test]
async fn the_codex_account_and_model_reads_are_offered_in_the_mode() {
    let (_, on, off) = ran(async |argv, cwd, local_only| {
        let (_handle, stop) = stop_channel();
        let check = crate::account::auth::check_subscription(
            Provider::Codex, argv, cwd, &stop, soon(), false, local_only,
        );
        in_folder(cwd, check).await.is_err()
    })
    .await;
    assert_eq!((on, off), (true, true));

    let (refused, on, off) = ran(async |argv, cwd, local_only| {
        let (_handle, stop) = stop_channel();
        let bound = (&stop, soon(), local_only);
        let read = crate::account::auth::codex_family_id(argv, cwd, ("family", None), bound);
        in_folder(cwd, read).await.is_err()
    })
    .await;
    // The marker answers nothing, so the read fails, after it has started.
    assert_eq!((refused, on, off), (true, true, true));
}

#[tokio::test]
async fn the_image_checks_start_nothing_in_the_mode() {
    use crate::run::image_input::validator::{TEST_VALIDATOR_ARGV, validate_outputs};
    let (refused, on, off) = ran(async |argv, cwd, local_only| {
        let (_handle, stop) = stop_channel();
        let image = cwd.join("image");
        fs::write(&image, "not an image").unwrap();
        let check = validate_outputs(std::slice::from_ref(&image), cwd, local_only, &stop, soon());
        TEST_VALIDATOR_ARGV.scope(argv.to_vec(), check).await.is_err()
    })
    .await;
    // A check that cannot start reports the image as unusable.
    assert_eq!((refused, on, off), (true, false, true));
}

/// A chat opened past admission: the result and the session processes of the
/// fake, with the mode on or off.
async fn chat(local_only: LocalOnly) -> (Value, usize) {
    let (fake, _) = proven("max", |_| ());
    start_test_spawner();
    let frame = json!({"type":"open_session", "session_ref":"s", "provider":"claude",
        "cwd":fake.workspace, "permissions":"user_cli", "workspace_trusted":true,
        "approval_mode":"ask", "executable":[launcher(&fake)]});
    let Inbound::OpenSession(id, Some(frame)) =
        crate::wire::protocol::parse_frame(frame.to_string().as_bytes(), true)
    else {
        panic!("attributable request");
    };
    let writer = Writer::new();
    let (commands, frames) = mpsc::channel(1);
    let (close, closed) = tokio::sync::watch::channel(None);
    let (handle, stop) = stop_channel();
    let session = crate::session::run(
        id, Some(frame), &writer, frames, closed, &stop, Instant::now(), (Mode::Chat, local_only),
    );
    // The chat that starts is stopped once its process has come up.
    let end = async {
        for _ in 0..600 {
            if session_processes(&fake) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.request(crate::system::process::StopReason::Cancel);
    };
    scoped(&fake, async { tokio::join!(session, end) }).await;
    drop((commands, close));
    let result = writer.take_finished_for_test().expect("expected terminal frame");
    (result["session"].clone(), session_processes(&fake))
}

fn session_processes(fake: &Fake) -> usize {
    fake.observations().iter()
        .filter(|row| row["kind"] == "session" && row["argv"].is_array())
        .count()
}

#[tokio::test]
async fn a_chat_is_refused_at_its_own_start() {
    let (result, started) = chat(ON).await;
    assert_eq!(result["error"]["code"], "local_only_refused", "{result}");
    assert_eq!(started, 0);
    let (result, started) = chat(LocalOnly::Off).await;
    assert!(started > 0, "the control reaches the start: {result}");
}
