//! App-only sessions: several turns behind the relay of a one-shot app run.
//!
//! The [`Guard`] checks every frame first. The ordinary Claude [`Connection`]
//! then handles prompts, turn events, interrupts and close.

use crate::system::policy::LocalOnly;
use crate::system::process::StartGate;
use std::sync::atomic::AtomicBool;
use crate::base::failure::Error;
use crate::base::time::at;
use crate::providers::session_events;
use crate::run::operation::isolated_claude_environment;
use crate::session::{
    Adapter, Control as Command, OpenSession, ProviderEvents, TitleControl, Transport,
};
use crate::system::platform::schema_file::profile_directory::ProfileDirectory;
use super::*;
use super::super::{Connection, Settings, compaction_records};

impl Events for mpsc::UnboundedSender<ToolEvent> {
    fn app_tool(&self, event: ToolEvent) {
        // The driver that reads these ends before the relay does.
        let _ = self.send(event);
    }
}

struct AppSession {
    config: Arc<Config>,
    prepared: Prepared,
    /// Keeps Claude's account profiles out of the session until it ends.
    profiles: ProfileDirectory,
    environment: Vec<(OsString, OsString)>,
    local_only: LocalOnly,
}

pub(crate) async fn prepare(
    request: &OpenSession,
    config: Arc<Config>,
    stop: &Stop,
    startup: Instant,
) -> std::result::Result<impl Adapter + use<>, Failure> {
    let profiles = ProfileDirectory::new()?;
    let folder = crate::account::folder::environment(Provider::Claude, stop, startup)
        .await
        .map_err(Error::into_failure)?;
    let environment = process::CHILD_ENVIRONMENT
        .sync_scope(folder.environment.clone(), || isolated_claude_environment(&profiles));
    crate::run::operation::check_executable(request.executable.as_deref())?;
    let prepared = process::CHILD_ENVIRONMENT
        .scope(
            environment.clone(),
            folder.keep(super::prepare(
                Provider::Claude,
                Route::Session,
                &request.selection,
                // The dispatcher refuses chats in "local calls only".
                (request.executable.as_deref(), request.local_only),
                &config,
                request.context_window,
                Path::new(&request.cwd),
                stop,
                startup,
            )),
        )
        .await
        .map_err(Error::into_failure)?;
    Ok(AppSession {
        config,
        prepared,
        profiles,
        environment,
        local_only: request.local_only,
    })
}

impl Adapter for AppSession {
    fn store(&self, _provider: Provider, _cwd: &Path) -> Store {
        self.prepared.store.clone()
    }

    fn start(
        self: Box<Self>,
        request: &OpenSession,
        events: ProviderEvents,
        startup: Instant,
    ) -> Transport {
        let settings = Settings {
            child_requests: crate::session::authority::ChildRequests::AsBefore,
            provider_turns: false,
            context_events: request.context_events,
            context_window: request.context_window,
            sub_agents: Default::default(),
            configured: None,
            cwd: request.cwd.clone(),
            selection: request.selection.clone(),
            environment: self.environment.clone(),
            mode: request.mode.clone(),
            resume: None,
            title: None,
            generation: 1,
            ephemeral: true,
        };
        #[cfg(test)]
        let (max_ignored, status_limit) = (max_ignored(), status_limit());
        transport::worker(
            events,
            TitleControl::Unsupported,
            move |controls, events, stop| {
                let run = async move {
                    let outcome = self.run(&settings, startup, controls, events, stop).await;
                    // Claude has exited, so nothing reads the prompt file again.
                    drop(self.prepared);
                    outcome.and(self.profiles.cleanup().map_err(Error::from))
                };
                // The worker is a task of its own.
                #[cfg(test)]
                let run = TEST_MAX_IGNORED.scope(max_ignored, run);
                #[cfg(test)]
                let run = TEST_STATUS_LIMIT.scope(status_limit, run);
                Box::pin(run)
            },
        )
    }
}

impl AppSession {
    async fn run(
        &self,
        settings: &Settings,
        startup: Instant,
        controls: &mut mpsc::Receiver<Command>,
        events: &Arc<ProviderEvents>,
        stop: &Stop,
    ) -> Result<()> {
        let (config, cwd) = (&*self.config, Path::new(&settings.cwd));
        let store = &self.prepared.store;
        let fence = Fence::for_session(stop.clone(), Arc::clone(events));
        let (activity, reported) = mpsc::unbounded_channel();
        // The session itself reports the caller's own startup limit.
        let ready_by = Instant::now() + startup_budget();
        let claude = |links| async {
            let (relay, replies) = tokio::select! {
                biased;
                command = controls.recv() => return events.closed_before_spawn(command, codec::invalid()).await,
                connected = connect(config, &fence, links, stop, ready_by) => connected?,
            };
            verify_store(store, ready_by).await?;
            let app = App {
                guard: Guard::new(
                    config,
                    &settings.selection,
                    cwd,
                    &activity,
                    relay,
                    ready_by,
                    None,
                ),
                fence: &fence,
                replies: Some(replies),
                activity: reported,
            };
            let spec = Spec {
                argv: self.prepared.command.clone(),
                cwd: cwd.to_owned(),
                env: settings.environment.clone(),
                label: hook_label!("session"),
            };
            process::with_session_child_diagnostics(
                (spec, StartGate::never_in_local_only(self.local_only, "A Claude chat")),
                stop,
                startup,
                |stdin, stdout| async {
                    let mut connection =
                        Connection::new(settings, events, store, false, stdin, stdout);
                    connection.output.omit_tool_calls();
                    connection.app = Some(app);
                    connection
                        .exchange(controls, startup, &AtomicBool::new(false))
                        .await
                },
                |_| events.graceful_close_deadline(),
                None,
                classify_policy_conflict,
            )
            .await?;
            events.close_input(|| {}).await?;
            Ok(())
        };
        // The connection reports a lost server itself, unless it is closing.
        beside_servers(config, cwd, &fence, &activity, ready_by, claude)
            .await
            .1
    }
}

/// The relay side of a [`Connection`].
pub(in crate::providers::claude_session) struct App<'a> {
    guard: Guard<'a>,
    fence: &'a Fence,
    /// Taken once the server is lost.
    replies: Option<server::Replies>,
    activity: mpsc::UnboundedReceiver<ToolEvent>,
}

pub(in crate::providers::claude_session) enum Input {
    Activity(ToolEvent),
    Reply((usize, server::Reply)),
    Lost,
    Due,
}

impl App<'_> {
    fn lost(&self) -> bool {
        self.replies.as_ref().is_none_or(server::Replies::is_closed)
    }

    /// Wait for the server or a deadline of the guard. Cancel safe.
    pub(in crate::providers::claude_session) async fn input(&mut self) -> Input {
        let wake = self.guard.wake();
        tokio::select! {
            biased;
            Some(event) = self.activity.recv() => Input::Activity(event),
            reply = async { self.replies.as_mut().unwrap().recv().await }, if self.replies.is_some() => {
                reply.map_or(Input::Lost, Input::Reply)
            }
            () = at(wake) => Input::Due,
        }
    }
}

impl Connection<'_> {
    /// Attest the inventory. Only then does the session accept a prompt.
    pub(in crate::providers::claude_session) async fn initialize_app(&mut self) -> Result<()> {
        let first = self.app.as_mut().expect("app session").guard.begin();
        self.send(first)?;
        loop {
            let app = self.app.as_mut().expect("app session");
            let frame = tokio::select! {
                biased;
                error = self.writer.failure() => return Err(error.into()),
                input = app.input() => {
                    self.app_input(input).await?;
                    continue;
                }
                frame = self.reader.next() => {
                    frame.map_err(read_failure)?.ok_or_else(|| server_error(false))?
                }
            };
            if let Step::Ready(_) = self.check_app_frame(&frame).await? {
                return Ok(());
            }
        }
    }

    pub(in crate::providers::claude_session) async fn app_input(
        &mut self,
        input: Input,
    ) -> Result<()> {
        let app = self.app.as_mut().expect("app session");
        let frame = match input {
            Input::Activity(event) => return self.publish_app_call(&event).await,
            Input::Reply(reply) => app.guard.reply(reply),
            Input::Due => {
                let lost = app.lost();
                app.guard.tick(lost)?
            }
            Input::Lost => {
                app.replies = None;
                if self.failed {
                    return Ok(());
                }
                return Err(server_error(true).into());
            }
        };
        self.send_all(frame)?;
        self.publish_app_calls().await
    }

    /// Check a frame. Return whether the connection has to handle it too.
    pub(in crate::providers::claude_session) async fn app_frame(
        &mut self,
        frame: &Value,
    ) -> Result<bool> {
        // The guard knows only its own requests. This one is the connection's,
        // and passes the guard's mode and replay checks before it is taken.
        if self.context.expects(frame) {
            // A failed session reports no reading any more.
            if !self.failed {
                super::check_mode(frame)?;
                super::check_mode(&frame["response"]["response"])?;
                // A replay changes nothing: the request stays out.
                if frame["isReplay"] != true {
                    self.context_reply(frame).await?;
                }
            }
            return Ok(false);
        }
        if self.failed {
            // The relay refuses every call by now. Only the account evidence
            // can still change.
            if contradicts_account(frame) {
                self.events.account(Evidence::revoke);
            }
            let mut replies = Vec::new();
            let app = self.app.as_mut().expect("app session");
            let relayed = app.guard.relay(frame, &mut replies).unwrap_or(true);
            self.send_all(replies)?;
            return Ok(!relayed);
        }
        let step = self.check_app_frame(frame).await?;
        // A compaction only informs, so the guard counts it as a notice.
        let compaction = self.settings.context_events
            && matches!(step, Step::Notice)
            && compaction_records::is_record(frame);
        Ok(compaction || matches!(step, Step::Opened(_) | Step::Record))
    }

    async fn check_app_frame(&mut self, frame: &Value) -> Result<Step> {
        let mut replies = Vec::new();
        let app = self.app.as_mut().expect("app session");
        let lost = app.lost();
        let step = app.guard.receive(frame, &mut replies, lost);
        self.events
            .account(|account| observe_account(account, frame, step.as_ref().ok()));
        self.send_all(replies)?;
        self.publish_app_calls().await?;
        step
    }

    /// The prompt of this turn was written.
    pub(in crate::providers::claude_session) fn app_prompted(
        &mut self,
        turn: u64,
        id: &str,
    ) -> Result<()> {
        if let Some(app) = &mut self.app {
            app.fence.begin_turn(turn);
            app.guard.prompted(id.to_owned())?;
        }
        Ok(())
    }

    /// Withdraw the turn's calls. Send the answers after the interrupt, so that
    /// Claude does not continue the turn with them.
    pub(in crate::providers::claude_session) fn app_interrupted(
        &mut self,
        request: &str,
    ) -> Vec<Value> {
        self.app
            .as_mut()
            .map(|app| app.guard.interrupt(request))
            .unwrap_or_default()
    }

    /// End every write to the app before the session fails or closes.
    pub(in crate::providers::claude_session) async fn close_app(&mut self) -> Result<()> {
        if let Some(app) = &mut self.app {
            let answers = app.guard.close();
            self.send_all(answers)?;
            self.publish_app_calls().await?;
        }
        Ok(())
    }

    pub(in crate::providers::claude_session) fn send_all(
        &self,
        frames: impl IntoIterator<Item = Value>,
    ) -> Result<()> {
        frames.into_iter().try_for_each(|frame| self.send(frame))
    }

    /// Publish what the relay decided before the connection reports more.
    async fn publish_app_calls(&mut self) -> Result<()> {
        while let Some(event) = self
            .app
            .as_mut()
            .and_then(|app| app.activity.try_recv().ok())
        {
            self.publish_app_call(&event).await?;
        }
        Ok(())
    }

    async fn publish_app_call(&mut self, event: &ToolEvent) -> Result<()> {
        if let Some(turn) = &self.turn
            && let Some(data) = event.session_data()
        {
            session_events::emit(self.events, turn.id, "tool_call", data).await?;
        }
        Ok(())
    }
}
