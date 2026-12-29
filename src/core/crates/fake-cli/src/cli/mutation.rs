//! `claude auth login` and `logout`, and what the fake checks of its handles.

use super::argv::check_argv;
use super::steps::run_before;
use super::{Context, Outcome, exit_code, section};
use fake_cli::scenario;
use serde_json::{Value, json};
use std::fs;
use std::io;

pub(crate) fn claude_mutation(
    context: &Context,
    scenario: &Value,
    args: &[String],
    action: &str,
) -> Outcome {
    use std::io::IsTerminal;

    let spec = section(scenario, action).ok_or("no mutation configured")?;
    check_argv(spec.get("expect_argv"), args)?;
    if action == "login" {
        context.record(json!({"direct_stdio": [
            io::stdin().is_terminal(), io::stdout().is_terminal(), io::stderr().is_terminal()
        ]}))?;
    }
    if spec.get("require_null_stdio") == Some(&Value::Bool(true)) && !null_stdio() {
        return Err("mutation did not receive null standard handles".to_owned());
    }
    if spec.get("require_no_terminal") == Some(&Value::Bool(true)) && has_controlling_terminal() {
        return Err("mutation inherited a terminal".to_owned());
    }
    if let Some(code) = run_before(context, spec)? {
        return Ok(code);
    }
    if spec.get("create_config_dir") == Some(&Value::Bool(true)) {
        let config =
            std::env::var_os("CLAUDE_CONFIG_DIR").ok_or("missing configuration override")?;
        fs::create_dir(config).map_err(|error| error.to_string())?;
    }
    if let Some(account) = spec.get("next_account") {
        let path = scenario::sidecar().ok_or("next_account needs a scenario sidecar")?;
        let mut next = scenario.clone();
        next["account"] = account.clone();
        fs::write(path, next.to_string()).map_err(|error| error.to_string())?;
    }
    exit_code(spec, 0)
}

#[cfg(unix)]
fn has_controlling_terminal() -> bool {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_ok()
}

#[cfg(windows)]
fn has_controlling_terminal() -> bool {
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    // SAFETY: the process list output has room for one process ID.
    unsafe { GetConsoleProcessList(&mut 0, 1) != 0 || !GetConsoleWindow().is_null() }
}

#[cfg(unix)]
// The cast is needed where `st_rdev` is not already `u64`, as on macOS.
#[allow(clippy::unnecessary_cast)]
fn null_stdio() -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(null) = fs::metadata("/dev/null") else {
        return false;
    };
    (0..3).all(|fd| {
        let mut data = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat initializes the output on success.
        unsafe {
            libc::fstat(fd, data.as_mut_ptr()) == 0
                && data.assume_init().st_rdev as u64 == null.rdev()
        }
    })
}

#[cfg(windows)]
fn null_stdio() -> bool {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType};
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
        .into_iter()
        .all(|kind| {
            // SAFETY: the standard handle is borrowed and the mode output is writable.
            unsafe {
                let handle = GetStdHandle(kind);
                GetFileType(handle) == FILE_TYPE_CHAR && GetConsoleMode(handle, &mut 0) == 0
            }
        })
}
