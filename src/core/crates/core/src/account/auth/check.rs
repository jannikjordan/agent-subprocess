//! Whether the signed-in account of a CLI may run: the subscription checks.

use super::*;
use crate::account::local_only::{admit_start, check_plan, codex_start};
use crate::providers::{close_sources, restrict_launch};
use crate::system::policy::LocalOnly;

/// Read the selected CLI's account status without sending a user prompt.
pub async fn check_subscription(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
    local_only: LocalOnly,
) -> Result<Subscription> {
    check_account(provider, argv, cwd, stop, deadline, include_usage, local_only, &mut None).await
}

/// Read subscription admission and retain the category even for a refused key.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn check_account(
    provider: Provider,
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
    local_only: LocalOnly,
    auth_source: &mut Option<AuthSource>,
) -> Result<Subscription> {
    let checked = match provider {
        Provider::Codex => check_codex(argv, cwd, stop, deadline, include_usage, local_only, auth_source).await,
        Provider::Claude => {
            check_claude(argv, cwd, stop, deadline, include_usage, local_only, auth_source).await
        }
    };
    if checked.is_ok() {
        *auth_source = Some(AuthSource::Subscription);
    }
    checked.map_err(|error| match error {
        Error::Fail(failure) if failure.code != "protocol_error" => Error::Fail(failure),
        _ => unverified().into(),
    })
}

/// Compare the home that App Server reports with the folder the app set.
pub(super) async fn verify_codex_home(
    reported: Option<&str>,
    stop: &Stop,
    deadline: Instant,
) -> Result<()> {
    let Some(store) = crate::account::folder::launched_store(Provider::Codex) else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(reported.ok_or_else(unverified)?);
    crate::system::process::before_stop(
        crate::system::process::bounded_fs(
            "codex-reported-store",
            deadline,
            "The Codex credential store could not be verified.",
            move || store.verify_reported(&path),
        ),
        stop,
        deadline,
    )
    .await??;
    Ok(())
}

async fn check_codex(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
    local_only: LocalOnly,
    auth_source: &mut Option<AuthSource>,
) -> Result<Subscription> {
    let mut account = CodexAccountRead {
        size: 0,
        initialized: false,
        include_usage,
        api_key: false,
        answered: false,
        plan: None,
        limits: Vec::new(),
        home: None,
    };
    let probe = command(argv, account_launch(Provider::Codex, cwd, local_only)?.argv());
    let code = run_control_probe(
        (&probe, codex_start(local_only)),
        cwd,
        &mut super::screen::screened(&mut account, local_only),
        hook_label!("account"),
        stop,
        deadline,
    )
    .await;
    // Before any account reading counts, signed out and API key included: the CLI
    // must have used the folder the app set.
    if account.answered {
        verify_codex_home(account.home.as_deref(), stop, deadline).await?;
    }
    let code = match code {
        Ok(code) => code,
        Err(error) => {
            if account.api_key && error.code() == Some("subscription_required") {
                *auth_source = Some(AuthSource::ApiKey);
            }
            if is_cancelled(&error) || !include_usage {
                return Err(error);
            }
            return match account.plan {
                Some(plan) => Ok(Subscription {
                    plan,
                    limits: Vec::new(),
                }),
                None => Err(error),
            };
        }
    };
    let Some(plan) = account.plan else {
        return Err(unverified().into());
    };
    if code != 0 && !include_usage {
        return Err(unverified().into());
    }
    let limits = if code == 0 {
        account.limits
    } else {
        Vec::new()
    };
    Ok(Subscription { plan, limits })
}

pub(crate) enum ClaudeAccount {
    Out,
    Eligible(String),
    Ineligible(Option<AuthSource>),
}

impl ClaudeAccount {
    pub(crate) fn auth_source(&self) -> Option<AuthSource> {
        match self {
            Self::Out => None,
            Self::Eligible(_) => Some(AuthSource::Subscription),
            Self::Ineligible(source) => *source,
        }
    }
}

#[cfg(test)]
// Set around the account check of a configured Claude policy, whose fake CLI takes no globals.
tokio::task_local! { pub(crate) static CONFIGURED_STATUS: (); }
/// Read bounded status using the same restricted argv for every Claude caller.
pub(crate) async fn claude_account(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    bound_store: Option<&crate::system::claims::Store>,
    local_only: LocalOnly,
) -> Result<ClaudeAccount> {
    claude_account_with(argv, cwd, stop, deadline, bound_store, local_only, None).await
}

pub(super) async fn claude_account_with(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    bound_store: Option<&crate::system::claims::Store>,
    local_only: LocalOnly,
    cleanup: Option<&crate::run::operation::RunCleanup<'_>>,
) -> Result<ClaudeAccount> {
    claude_status(argv, cwd, stop, deadline, bound_store, local_only, cleanup, Members::Lenient)
        .await
        .map(|(account, _)| account)
}

/// Whether a status may repeat a member.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Members {
    Lenient,
    /// A repeated member fails the check: it could hide what the first one said.
    Unique,
}

/// The verified account with the status it was read from. The members stay
/// inside the core: only `SignInDetails` takes values out of them.
pub(crate) async fn claude_status(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    bound_store: Option<&crate::system::claims::Store>,
    local_only: LocalOnly,
    cleanup: Option<&crate::run::operation::RunCleanup<'_>>,
    members: Members,
) -> Result<(ClaudeAccount, Map<String, Value>)> {
    let start = admit_start(local_only, "Claude account status", cwd, stop, deadline).await?;
    let usage_guard = cleanup.is_some();
    // The record handler and the cleanup observer run in sequence, but both
    // need access to the reply before the probe releases process ownership.
    let status = std::sync::Mutex::new(Vec::new());
    let mut collect = |record: &[u8]| {
        let mut status = status.lock().unwrap();
        if status.len() + record.len() > MAX_STATUS_BYTES {
            return Err(unverified());
        }
        status.extend_from_slice(record);
        Ok(Reply::Nothing)
    };
    #[cfg(test)]
    let status_launch = if CONFIGURED_STATUS.try_with(|()| ()).is_ok() {
        {
            let mut launch = claude_status_launch();
            launch.globals.clear();
            launch
        }
    } else {
        claude_status_launch()
    };
    #[cfg(not(test))]
    let status_launch = claude_status_launch();
    let mut status_launch = status_launch;
    restrict_launch(&mut status_launch, local_only);
    close_sources(&mut status_launch, local_only);
    let status_command = command(argv, status_launch.argv());
    let invocation = Invocation {
        argv: &status_command,
        cwd,
        input: Vec::new(),
        interactive: false,
        records: if usage_guard { crate::system::process::RecordMode::BoundedJson(MAX_STATUS_BYTES) } else { crate::system::process::RecordMode::Json },
        label: hook_label!("account"),
    };
    let exit_code = if let Some(cleanup) = cleanup {
        let diagnose = |exit: &crate::system::process::Exit| {
            let status = status.lock().unwrap();
            match decode_guarded_claude_status(&status, exit.code) {
                Ok((_, ClaudeAccount::Out)) => Some(signed_out(Provider::Claude)),
                Ok((_, ClaudeAccount::Ineligible(_))) => Some(subscription_required()),
                Ok((_, ClaudeAccount::Eligible(_))) => None,
                Err(failure) => Some(failure),
            }
        };
        guard::run_probe((invocation, start), &mut collect, stop, deadline, cleanup, diagnose)
            .await?
            .code
    } else {
        run_child((invocation, start), &mut collect, stop, deadline, None).await?.complete()?.code
    };
    let status = status.into_inner().unwrap();
    let data = if usage_guard {
        let (data, account) = decode_guarded_claude_status(&status, exit_code)?;
        if !matches!(account, ClaudeAccount::Eligible(_)) {
            return Ok((account, data));
        }
        data
    } else {
        status_object(&status, members)?
    };
    // A run must show that the CLI used the folder the app set, as sign-in does.
    let launched = crate::account::folder::launched_store(Provider::Claude);
    if let Some(store) = bound_store.or(launched.as_ref()) {
        let path = data
            .get("configDirectory")
            .and_then(Value::as_str)
            .ok_or_else(unverified)?;
        let store = store.clone();
        let path = std::path::PathBuf::from(path);
        crate::system::process::before_stop(
            crate::system::process::bounded_fs(
                "claude-auth-reported-store",
                deadline,
                "Claude Code's credential store could not be verified.",
                move || store.verify_claude_status_store(&path),
            ),
            stop,
            deadline,
        )
        .await??;
    }
    let account = decode_claude_account(&data, exit_code, bound_store.is_some())?;
    Ok((account, data))
}

fn status_object(status: &[u8], members: Members) -> Result<Map<String, Value>> {
    if members == Members::Lenient {
        return Ok(object(status, &CLAUDE_STATUS)?);
    }
    match guard::strict_record(status, MAX_STATUS_BYTES) {
        Ok(Value::Object(data)) => Ok(data),
        _ => Err(unverified().into()),
    }
}

fn decode_guarded_claude_status(
    status: &[u8],
    code: i32,
) -> std::result::Result<(Map<String, Value>, ClaudeAccount), Failure> {
    let Value::Object(data) = guard::strict_record(status, MAX_STATUS_BYTES)? else {
        return Err(guard::probe_failed());
    };
    let account = decode_claude_account(&data, code, true)?;
    Ok((data, account))
}

/// The account of a claude.ai sign-in with this plan.
pub(crate) fn claude_plan_account(plan: &str) -> ClaudeAccount {
    if plan_supported(plan, &CLAUDE_PLANS) {
        ClaudeAccount::Eligible(plan.to_lowercase())
    } else {
        ClaudeAccount::Ineligible(None)
    }
}

/// A signed-out status that nothing else contradicts: only exit code 1 reads
/// as signed out, and no member may name a plan or an active credential.
pub(crate) fn require_signed_out(status: &Map<String, Value>) -> std::result::Result<(), Failure> {
    decode_claude_account(status, 1, true)?;
    let inactive = |name| {
        status.get(name).is_none_or(|source| source.is_null() || source == "none")
    };
    match inactive("apiKeySource") && inactive("tokenSource") {
        true => Ok(()),
        false => Err(unverified()),
    }
}

pub(crate) fn decode_claude_account(
    data: &Map<String, Value>,
    code: i32,
    host_auth: bool,
) -> std::result::Result<ClaudeAccount, Failure> {
    if host_auth
        && ["authMethod", "apiProvider", "subscriptionType"]
            .into_iter()
            .any(|key| !matches!(data.get(key), None | Some(Value::Null | Value::String(_))))
    {
        return Err(unverified());
    }
    let method = data.get("authMethod").and_then(Value::as_str);
    let provider = data.get("apiProvider").and_then(Value::as_str);
    let plan = data.get("subscriptionType").and_then(Value::as_str);
    match (data.get("loggedIn"), code, method) {
        (Some(Value::Bool(false)), 1, None | Some("none")) => {
            if host_auth && (method.is_none() || plan.is_some_and(|plan| plan != "none")) {
                return Err(unverified());
            }
            Ok(ClaudeAccount::Out)
        }
        (Some(Value::Bool(true)), 0, Some("claude.ai")) if provider == Some("firstParty") => {
            let plan = plan.ok_or_else(unverified)?;
            Ok(claude_plan_account(plan))
        }
        (
            Some(Value::Bool(true)),
            0,
            Some("api_key" | "api_key_helper"),
        ) if matches!(data.get("apiProvider"), None | Some(Value::Null))
            || provider == Some("firstParty") => Ok(ClaudeAccount::Ineligible(Some(AuthSource::ApiKey))),
        (
            Some(Value::Bool(true)),
            0,
            Some("oauth_token" | "api_key" | "api_key_helper" | "third_party"),
        ) => Ok(ClaudeAccount::Ineligible(None)),
        (Some(Value::Bool(true)), 0, _) if !host_auth => Ok(ClaudeAccount::Ineligible(None)),
        _ => Err(unverified()),
    }
}

/// Ask the CLI, with the key in its environment, which way it would sign in.
/// Nothing is sent to the provider.
pub(crate) async fn check_api_key(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    key: &api_key::ApiKey,
) -> Result<()> {
    let status = claude_status(argv, cwd, stop, deadline, None, LocalOnly::Off, None, Members::Unique);
    match key.holding(status).await {
        Ok((_, status)) if api_key::status_names_the_key(&Value::Object(status.clone())) => Ok(()),
        // A status that cannot be read says nothing about the key either.
        Err(error) if error.code() != Some("auth_check_failed") => Err(error),
        _ => Err(api_key::mismatch().into()),
    }
}

pub(crate) async fn check_app_tools_subscription(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    store: &crate::system::claims::Store,
    local_only: LocalOnly,
) -> Result<()> {
    let account = claude_account(argv, cwd, stop, deadline, Some(store), local_only).await?;
    claude_subscription_plan(account, local_only).map(|_| ())
}

pub(crate) fn claude_subscription_plan(
    account: ClaudeAccount,
    local_only: LocalOnly,
) -> Result<String> {
    match account {
        ClaudeAccount::Out => Err(signed_out(Provider::Claude).into()),
        ClaudeAccount::Ineligible(_) => Err(subscription_required().into()),
        ClaudeAccount::Eligible(plan) => {
            check_plan(local_only, &plan)?;
            Ok(plan)
        }
    }
}

async fn check_claude(
    argv: &[OsString],
    cwd: &Path,
    stop: &Stop,
    deadline: Instant,
    include_usage: bool,
    local_only: LocalOnly,
    auth_source: &mut Option<AuthSource>,
) -> Result<Subscription> {
    let account = claude_account(argv, cwd, stop, deadline, None, local_only).await?;
    if account.auth_source() == Some(AuthSource::ApiKey) {
        *auth_source = Some(AuthSource::ApiKey);
    }
    let plan = claude_subscription_plan(account, local_only)?;
    let mut limits = Vec::new();
    if include_usage {
        let mut probe = ClaudeUsageRead {
            size: 0,
            initialized: false,
            limits: Vec::new(),
        };
        let mut launch = claude_usage_launch();
        restrict_launch(&mut launch, local_only);
        let usage = command(argv, launch.argv());
        let start = admit_start(local_only, "Claude usage", cwd, stop, deadline).await?;
        let read = run_control_probe((&usage, start), cwd, &mut probe, hook_label!("usage"), stop, deadline);
        match read.await {
            Ok(0) => limits = probe.limits,
            Ok(_) => {}
            Err(error) if is_cancelled(&error) => return Err(error),
            Err(_) => {}
        }
    }
    Ok(Subscription { plan, limits })
}
