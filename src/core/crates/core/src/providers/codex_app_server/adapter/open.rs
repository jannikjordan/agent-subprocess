//! How a connection opens its thread and attests it.

use super::*;

impl<'a> Connection<'a> {
    pub(super) async fn open(
        stdin: ChildInput,
        stdout: ChildOutput,
        request: &mut NativeSession,
        server: &AppServer,
        events: &'a Arc<ProviderEvents>,
        startup: Instant,
    ) -> Result<Self> {
        let settings = if server.configured {
            ThreadSettings::configured(&request.cwd)?
        } else {
            let mode = PermissionMode::parse(&request.mode)?;
            ThreadSettings::new(&request.cwd, mode, request.resume.as_deref())?
        };
        let reader = rpc::Reader::new(BufReader::new(stdout));
        let writer = rpc::Writer::new(stdin);
        let mut unsupported = Vec::new();
        let mut chat_account = ChatAccount::default();
        let (reader, writer, initialize) =
            rpc::initialize(reader, writer, startup, true, |event| match event {
                Received::UnsupportedRequest { method } if unsupported.len() < CONTROL_QUEUE => {
                    unsupported.push(method);
                }
                Received::Message(message)
                    if !server.configured && chat_account.consistent(&message, "") == Some(false) =>
                {
                    events.account(crate::account::auth::Evidence::revoke);
                }
                _ => {}
            })
            .await
            .map_err(|error| {
                if matches!(error, ExchangeError::Timeout) && Instant::now() < startup {
                    control_timeout()
                } else {
                    exchange_failure("initialize", error)
                }
            })?;
        let mut connection = Self {
            reader,
            writer,
            home: initialize.codex_home.into(),
            thread: String::new(),
            settings,
            early_settings: HashMap::new(),
            model: Value::Null,
            title: Value::Null,
            title_set: false,
            events,
            generation: request.generation,
            pending: HashMap::new(),
            rename: None,
            command_scope_visible: false,
            expired_probe: None,
            configured: server.configured,
            file_scope: request
                .screen
                .clone()
                .and_then(|screen| file_scope::FileScope::retain(&request.cwd, screen)),
            answer_deltas: server.settings.answer_deltas,
            account_plan: None,
            chat_account,
            empty_baseline: Totals::default(),
            resume_usage: None,
            interactive_usage: InteractiveUsage::default(),
            agents: children::Children::default(),
        };
        for method in unsupported {
            connection.unsupported(&method, None).await?;
        }
        if server.configured {
            // Same-process proof: this connection, not the scratch probe, opens the thread.
            let account = connection
                .call(
                    "account/read",
                    json!({"refreshToken": false}),
                    startup,
                    None,
                )
                .await?;
            connection.account_plan = Some(crate::account::auth::codex_account_plan(
                account.as_object().ok_or_else(unexpected_response)?,
            )?);
        }
        Self::verify_store(
            &connection.home,
            &server.store,
            hook_label!("store-initialize"),
            startup,
        )
        .await?;
        let requirements = connection
            .call("configRequirements/read", Value::Null, startup, None)
            .await?;
        attest_requirements(&requirements).map_err(AttestationRefusal::failure)?;
        let command_requirements_allow = command_requirements_allow(&requirements);
        if server.configured && !command_requirements_allow {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex requirements enable approval scopes that configured runs cannot verify.",
            )
            .into());
        }
        let sqlite_home = connection.check_trust(request, server, startup).await?;
        let launch_home = server
            .store
            .bound_path()
            .expect("verified Codex home")
            .to_owned();
        let cwd = request.cwd.clone();
        let environment = server.environment.clone();
        bounded_fs(hook_label!("sqlite-home"), startup, move || {
            super::store::verify_sqlite_home(
                &requirements,
                &sqlite_home,
                &environment,
                &cwd,
                &launch_home,
            )
        })
        .await?;

        if let Some(family) = &request.family {
            let model = connection.resolve_family(&family.name, request.selection.effort.as_deref(), startup).await?;
            let _ = family.resolved.set(model.clone());
            request.selection.model = Some(model);
        }
        let (method, mut params) = connection.settings.request(
            request.selection.model.as_deref(),
            request.selection.effort.as_deref(),
        );
        let guarded_start = request.resume.is_none() && !request.trust_workspace;
        if guarded_start {
            // Codex uses the process directory when cwd is omitted. Its native
            // auto-trust branch requires an explicit request cwd.
            // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/request_processors/thread_processor.rs#L1440-L1477
            params.as_object_mut().expect("thread params").remove("cwd");
        }
        if request.ephemeral {
            params["ephemeral"] = json!(true);
        }
        Self::verify_store(
            &connection.home,
            &server.store,
            hook_label!("store-open"),
            startup,
        )
        .await?;
        if events.collect_usage && let Some(thread) = request.resume.as_deref() {
            connection.resume_usage = Some(ResumeUsage::new(thread));
        }
        let opened = connection
            .call(method, params, startup, request.resume.as_deref())
            .await?;
        connection
            .settings
            .attest(&opened)
            .map_err(AttestationRefusal::failure)?;
        connection.chat_account.openai_route = super::openai_route(&opened);
        connection.confirm_account();
        if request.ephemeral
            && (opened["thread"]["ephemeral"] != true
                || opened["thread"].get("path") != Some(&Value::Null))
        {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex did not attest an ephemeral thread.",
            )
            .with_reason("session_retention_mismatch")
            .into());
        }
        let thread = opened["thread"]["id"]
            .as_str()
            .filter(|id| {
                is_session_id(id) && request.resume.as_deref().is_none_or(|resume| id == &resume)
            })
            .ok_or_else(|| Failure::protocol("Codex returned an invalid session ID."))?;
        connection.thread = thread.to_owned();
        if let Some(baseline) = connection.resume_usage.as_mut() {
            baseline.confirm(&opened["thread"]);
        } else if !connection.configured && request.resume.is_some() {
            connection.interactive_usage.expect_replay();
        } else if (!connection.configured || events.collect_usage)
            && request.resume.is_none()
            && opened["thread"]["turns"].as_array().is_some_and(Vec::is_empty)
        {
            connection.empty_baseline = Totals::EMPTY_THREAD;
            connection.interactive_usage.seed(Totals::EMPTY_THREAD);
        }
        if let Some(error) = connection.early_settings.remove(thread) {
            return Err(error.failure().into());
        }
        connection.early_settings.clear();
        let environments = &opened["thread"]["environments"];
        if !environments.is_null() {
            connection
                .settings
                .attest_locality(environments)
                .map_err(AttestationRefusal::failure)?;
        }
        // The native decision can change while the provider opens the thread.
        connection.check_trust(request, server, startup).await?;
        process::check_deadline(startup)?;
        let effective = ModelSelection {
            model: opened["model"].as_str().map(str::to_owned),
            effort: opened["reasoningEffort"].as_str().map(str::to_owned),
        };
        if request.family.is_some() && (request.selection.model != effective.model
            || request.selection.effort.as_ref().is_some_and(|effort| Some(effort) != effective.effort.as_ref()))
        {
            return Err(Failure::new(crate::rules::model_catalog::MISMATCH, "Codex did not attest the resolved model and requested effort.").into());
        }
        if effective.model.as_deref().is_none_or(str::is_empty) {
            return Err(Failure::protocol("Codex returned an invalid effective model.").into());
        }
        if server.configured
            && request.selection.model.is_some()
            && request.selection.model != effective.model
        {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex reported a different effective model.",
            )
            .with_reason("model_mismatch")
            .into());
        }
        if request.ephemeral
            && request.selection.effort.is_some()
            && request.selection.effort != effective.effort
        {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex reported a different effective effort.",
            )
            .with_reason("effort_mismatch")
            .into());
        }
        if request.generation > 1 && request.selection != effective {
            return Err(Failure::new(
                "unsupported_setting",
                "Codex changed the model or effort during reopen.",
            )
            .into());
        }
        connection.model = json!(effective.model);
        request.selection = effective;
        connection.title = string_value(&opened["thread"]["name"]);
        let experimental = connection.probe_experimental_transport(startup).await?;
        connection.command_scope_visible = command_requirements_allow && experimental;
        if server.configured && !experimental {
            let [major, minor, patch] = crate::install::compat::CODEX_CONFIGURED_MINIMUM;
            return Err(Failure::new(
                "unsupported_setting",
                format!(
                    "Codex {CONFIGURED_FEATURE} requires experimentalApi on app-server. Use a compatible Codex CLI {major}.{minor}.{patch} or newer.",
                ),
            )
            .into());
        }
        if request.resume.is_some() || environments.is_null() {
            connection
                .attest_loaded_thread(&request.cwd, startup)
                .await?;
        }
        if let Some(title) = request.title.take() {
            let result = connection
                .call(
                    "thread/name/set",
                    connection.name_params(&title),
                    startup,
                    None,
                )
                .await?;
            name_ack(&result)?;
            connection.title = json!(title.trim());
            connection.title_set = true;
        }
        Ok(connection)
    }

    async fn attest_loaded_thread(&mut self, cwd: &Path, startup: Instant) -> Result<()> {
        // A cold resume can return stored metadata without an environment selection.
        // Read the loaded thread on this connection before accepting any prompt.
        let loaded = self
            .call(
                "thread/read",
                json!({"threadId": self.thread, "includeTurns": false}),
                startup,
                None,
            )
            .await?;
        let thread = &loaded["thread"];
        if thread["id"] != self.thread || !matches_cwd(&thread["cwd"], cwd) {
            return Err(AttestationRefusal::Locality.failure().into());
        }
        self.settings
            .attest_locality(&thread["environments"])
            .map_err(|error| error.failure().into())
    }

    pub(super) async fn verify_store(
        home: &Path,
        store: &Store,
        stage: &'static str,
        until: Instant,
    ) -> Result<()> {
        let home = home.to_owned();
        let store = store.clone();
        bounded_fs(stage, until, move || store.verify_reported(&home)).await
    }

    async fn check_trust(
        &mut self,
        request: &NativeSession,
        server: &AppServer,
        startup: Instant,
    ) -> Result<Value> {
        let (method, params) = trust::config_read(&request.cwd)?;
        let config = self.call(method, params, startup, None).await?;
        let sqlite_home = config["config"]["sqlite_home"].clone();
        let cwd = request.cwd.clone();
        let environment = server.environment.clone();
        let decision = bounded_fs(hook_label!("trust"), startup, move || {
            trust::resolve(&config, &cwd, &environment).map_err(|error| match error {
                trust::TrustReadError::InvalidConfig => {
                    Failure::protocol("Codex returned invalid workspace trust settings.")
                }
                trust::TrustReadError::InspectRoot(error)
                    if error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    Failure::new(
                        "permission_denied",
                        "The core could not inspect the Codex workspace.",
                    )
                }
                _ => Failure::new(
                    "core_error",
                    "The core could not determine Codex workspace trust.",
                ),
            })
        })
        .await?;
        decision.authorize(request.trust_workspace).map_err(|_| {
            let message = if self.configured {
                "Codex user configuration requires an already trusted workspace. Review workspace trust in Codex before requesting permissions=\"user_cli\"."
            } else {
                "Codex workspace trust is required."
            };
            Failure::new("unsupported_setting", message).with_reason("workspace_untrusted")
        })?;
        Ok(sqlite_home)
    }

    pub(super) fn report(&self, request: &NativeSession) -> Value {
        json!({
            "native_session_id": self.thread, "state": "attested",
            "approval_mode": request.mode, "model": self.model, "cwd": request.cwd,
            "title": self.title, "title_source": self.title_source(),
        })
    }

    pub(super) fn title_source(&self) -> &'static str {
        if self.title_set {
            "set"
        } else if self.title.is_null() {
            "unknown"
        } else {
            "provider"
        }
    }

    pub(super) fn name_params(&self, title: &str) -> Value {
        json!({"threadId":self.thread,"name":title})
    }

    async fn resolve_family(&mut self, family: &str, effort: Option<&str>, startup: Instant) -> Result<String> {
        self.reader.set_budget(Some(crate::rules::model_catalog::REPLY_BUDGET));
        let result = self.read_family_catalog(family, effort, startup).await;
        self.reader.set_budget(None);
        result
    }

    async fn read_family_catalog(&mut self, family: &str, effort: Option<&str>, startup: Instant) -> Result<String> {
        use crate::rules::model_catalog::{CodexCatalog, unavailable};
        let deadline = startup.min(Instant::now() + Duration::from_secs(5));
        let mut catalog = CodexCatalog::default();
        let mut cursor = None;
        loop {
            let page = self.call("model/list", CodexCatalog::params(cursor.as_deref(), false), deadline, None).await
                .map_err(|error| {
                    if matches!(error.code(), Some("cancelled" | "auth_required" | "subscription_required"))
                        || Instant::now() >= startup { error }
                    else { unavailable().into() }
                })?;
            cursor = catalog.page(&page)?;
            if cursor.is_none() {
                return Ok(catalog.resolve(family, effort)?);
            }
        }
    }

    async fn probe_experimental_transport(&mut self, startup: Instant) -> Result<bool> {
        // This read-only catalog RPC checks the initialized connection bit.
        // App Server copies that same bit into the outbound permission filter.
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server-protocol/src/protocol/common.rs#L1284-L1289
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/message_processor.rs#L1017-L1024
        // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/lib.rs#L1234-L1253
        let method = "collaborationMode/list";
        let id = self.request(method, json!({}))?;
        // Configured launches require this reply, so use their startup budget.
        // Chat can continue with scoped approvals disabled on older servers.
        let until = if self.configured {
            startup
        } else {
            startup.min(Instant::now() + Duration::from_secs(1))
        };
        match timeout_at(until, self.wait_for_response(method, &id)).await {
            Ok(result) => Ok(result?.is_ok_and(|value| value["data"].is_array())),
            Err(_) => {
                // Older servers can leave an unknown RPC unanswered.
                self.expired_probe = Some(id);
                process::check_deadline(startup)?;
                Ok(false)
            }
        }
    }
}

fn string_value(value: &Value) -> Value {
    value.as_str().map_or(Value::Null, |value| json!(value))
}

fn command_requirements_allow(result: &Value) -> bool {
    // Managed requirements can override either flag pinned by launch().
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/core/src/config/managed_features.rs#L193-L205
    // This RPC loads fresh config, so the request itself must also expose
    // its scope even when the requirements here appear safe.
    // https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/app-server/src/config_manager_service.rs#L203-L215
    let Some(requirements) = result.get("requirements") else {
        return false;
    };
    if requirements.is_null() {
        return true;
    }
    match requirements.get("featureRequirements") {
        Some(Value::Null) => true,
        Some(Value::Object(features)) => features.iter().all(|(feature, enabled)| {
            enabled.is_boolean()
                && !(matches!(
                    feature.as_str(),
                    "exec_permission_approvals" | "request_permissions_tool"
                ) && *enabled == true)
        }),
        _ => false,
    }
}
