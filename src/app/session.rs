// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::time::{Duration, Instant};

use super::{App, SESSION_SAVE_DEBOUNCE};

pub(super) enum SessionSaveJob {
    Clear,
    Save {
        snapshot: crate::persist::SessionSnapshot,
        history: Option<crate::persist::SessionHistorySnapshot>,
    },
}

pub(crate) struct SessionSaveCompletion {
    pub(super) checkpoint: bool,
    pub(super) saved: bool,
}

const SESSION_SAVE_RETRY: Duration = Duration::from_millis(250);
const SESSION_SAVE_RETRY_MAX: Duration = Duration::from_secs(30);

impl App {
    pub(super) fn schedule_session_save(&mut self) {
        if !self.no_session {
            self.pane_exit_checkpoint_pending = false;
            self.pane_exit_checkpoint_job = None;
            self.pane_exit_checkpoint_retry = None;
            self.session_save_deadline = Some(Instant::now() + SESSION_SAVE_DEBOUNCE);
        }
    }

    pub(super) fn schedule_session_bookkeeping_save(&mut self) {
        if self.pane_exit_checkpoint_pending && !self.state.session_dirty {
            return;
        }
        self.schedule_session_save();
    }

    pub(crate) fn sync_session_save_schedule(&mut self) {
        let bookkeeping = std::mem::take(&mut self.state.session_bookkeeping_dirty);
        if self.state.session_dirty {
            self.state.session_dirty = false;
            self.schedule_session_save();
        } else if bookkeeping {
            self.schedule_session_bookkeeping_save();
        }
    }

    fn reap_finished_session_save(&mut self) -> bool {
        if self
            .session_save_thread
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
        {
            self.join_session_save();
            true
        } else {
            false
        }
    }

    fn join_session_save(&mut self) {
        if let Some(thread) = self.session_save_thread.take() {
            match thread.join() {
                Ok(completion) => self.finish_session_save(completion),
                Err(_) => {
                    if self.pane_exit_checkpoint_retry.is_none() {
                        tracing::warn!("session save worker panicked");
                    }
                    if self.pane_exit_checkpoint_job.is_some() {
                        self.schedule_checkpoint_retry();
                    }
                }
            }
        }
    }

    fn finish_session_save(&mut self, completion: SessionSaveCompletion) {
        if completion.checkpoint && self.pane_exit_checkpoint_job.is_some() {
            if completion.saved {
                if self.pane_exit_checkpoint_retry.take().is_some() {
                    tracing::info!("session checkpoint save recovered");
                }
                self.pane_exit_checkpoint_job = None;
                self.session_save_deadline = None;
            } else {
                self.schedule_checkpoint_retry();
            }
        }
    }

    fn schedule_checkpoint_retry(&mut self) {
        let delay = self
            .pane_exit_checkpoint_retry
            .map_or(SESSION_SAVE_RETRY, |delay| {
                delay.saturating_mul(2).min(SESSION_SAVE_RETRY_MAX)
            });
        self.pane_exit_checkpoint_retry = Some(delay);
        self.session_save_deadline = Some(Instant::now() + delay);
    }

    fn next_session_save_job(&mut self) -> Option<(std::sync::Arc<SessionSaveJob>, bool)> {
        if self.pane_exit_checkpoint_pending && !self.state.session_dirty {
            return self.pane_exit_checkpoint_job.clone().map(|job| (job, true));
        }
        self.pane_exit_checkpoint_pending = false;
        self.pane_exit_checkpoint_job = None;
        self.pane_exit_checkpoint_retry = None;
        Some((std::sync::Arc::new(self.capture_session_save_job()), false))
    }

    fn capture_session_save_job(&self) -> SessionSaveJob {
        if self.state.workspaces.is_empty() {
            SessionSaveJob::Clear
        } else {
            let snapshot = crate::persist::capture(
                &self.state.workspaces,
                &self.state.terminals,
                &self.terminal_runtimes,
                self.state.active,
                self.state.selected,
                self.state.sidebar_width,
                self.state.sidebar_section_split,
                self.state.collapsed_space_keys.clone(),
            );
            let history = self.persist_pane_history.then(|| {
                crate::persist::capture_history(
                    &snapshot,
                    &self.state.workspaces,
                    &self.terminal_runtimes,
                )
            });
            SessionSaveJob::Save { snapshot, history }
        }
    }

    pub(crate) fn start_background_session_save(&mut self) {
        if self.no_session {
            self.session_save_deadline = None;
            return;
        }

        if self.reap_finished_session_save()
            && self.pane_exit_checkpoint_retry.is_some()
            && self.pane_exit_checkpoint_job.is_some()
        {
            return;
        }
        if self.session_save_thread.is_some() {
            self.session_save_deadline = Some(Instant::now() + SESSION_SAVE_RETRY);
            return;
        }

        let Some((job, checkpoint)) = self.next_session_save_job() else {
            self.session_save_deadline = None;
            return;
        };
        let fallback = job.clone();
        let report_failure = !checkpoint || self.pane_exit_checkpoint_retry.is_none();
        self.session_save_deadline = checkpoint.then(|| Instant::now() + SESSION_SAVE_RETRY);
        match std::thread::Builder::new()
            .name("zynk-session-save".into())
            .spawn(move || SessionSaveCompletion {
                checkpoint,
                saved: run_session_save_job(&job, report_failure),
            }) {
            Ok(thread) => self.session_save_thread = Some(thread),
            Err(err) => {
                tracing::warn!(err = %err, "failed to spawn session save thread; saving inline");
                self.finish_session_save(SessionSaveCompletion {
                    checkpoint,
                    saved: run_session_save_job(&fallback, report_failure),
                });
            }
        }
    }

    pub(crate) fn save_session_now(&mut self) {
        self.join_session_save();

        if self.no_session {
            self.session_save_deadline = None;
            return;
        }

        let Some((job, checkpoint)) = self.next_session_save_job() else {
            self.session_save_deadline = None;
            return;
        };
        self.session_save_deadline = None;
        let report_failure = !checkpoint || self.pane_exit_checkpoint_retry.is_none();
        self.finish_session_save(SessionSaveCompletion {
            checkpoint,
            saved: run_session_save_job(&job, report_failure),
        });
    }

    pub(crate) fn checkpoint_internal_pane_exit(
        &mut self,
        event: &crate::events::AppEvent,
    ) -> bool {
        let checkpointed = matches!(
            event,
            crate::events::AppEvent::PaneDied { pane_id, exit_reason }
                if exit_reason.requires_session_checkpoint()
                    && self.find_pane(*pane_id).is_some()
                    && !self.overlay_panes.contains_key(pane_id)
                    && !self.state.popup_pane.as_ref().is_some_and(|popup| popup.pane_id == *pane_id)
        );
        if checkpointed {
            self.checkpoint_session_before_pane_exit();
        }
        checkpointed
    }

    pub(crate) fn checkpoint_session_before_pane_exit(&mut self) {
        if self.no_session || (self.pane_exit_checkpoint_pending && !self.state.session_dirty) {
            return;
        }
        self.join_session_save();
        self.pane_exit_checkpoint_job = Some(std::sync::Arc::new(self.capture_session_save_job()));
        self.pane_exit_checkpoint_retry = None;
        self.pane_exit_checkpoint_pending = true;
        self.state.session_dirty = false;
        self.state.session_bookkeeping_dirty = false;
        self.save_session_now();
    }

    pub(crate) fn finish_checkpointed_pane_exit(&mut self) {
        if self.pane_exit_checkpoint_pending {
            self.state.session_dirty = false;
            self.state.session_bookkeeping_dirty = false;
            if self.pane_exit_checkpoint_job.is_some() {
                self.session_save_deadline.get_or_insert_with(|| {
                    Instant::now()
                        + self
                            .pane_exit_checkpoint_retry
                            .unwrap_or(SESSION_SAVE_RETRY)
                });
            } else {
                self.session_save_deadline = None;
            }
        }
    }
}

fn run_session_save_job(job: &SessionSaveJob, report_failure: bool) -> bool {
    match job {
        SessionSaveJob::Clear => {
            crate::persist::clear();
            true
        }
        SessionSaveJob::Save { snapshot, history } => {
            crate::persist::save(snapshot, history.as_ref(), report_failure).is_ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl App {
        pub(crate) fn a2_r5_checkpoint_state_for_test(&self) -> (bool, Option<Duration>) {
            (
                self.pane_exit_checkpoint_pending,
                self.pane_exit_checkpoint_retry,
            )
        }
    }

    struct SaveEnvironment {
        root: tempfile::TempDir,
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
        _registry: crate::persist::plugin_registry::TestRegistryDirGuard,
    }

    impl SaveEnvironment {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let previous = ["XDG_CONFIG_HOME", "ZYNK_CONFIG_PATH", "ZYNK_SESSION"]
                .map(|key| (key, std::env::var_os(key)))
                .into();
            unsafe {
                std::env::set_var("XDG_CONFIG_HOME", root.path());
                std::env::remove_var("ZYNK_CONFIG_PATH");
                std::env::remove_var("ZYNK_SESSION");
            }
            let registry = crate::persist::plugin_registry::set_test_registry_dir(
                root.path().join("registry"),
            );
            Self {
                root,
                previous,
                _registry: registry,
            }
        }

        fn app(&self, name: &str) -> App {
            let mut app = App::new(
                &crate::config::Config::default(),
                true,
                None,
                tokio::sync::mpsc::unbounded_channel().1,
                crate::api::EventHub::default(),
            );
            app.no_session = false;
            let mut workspace = crate::workspace::Workspace::test_new(name);
            workspace.identity_cwd = self.root.path().canonicalize().unwrap();
            app.state.workspaces = vec![workspace];
            app.state.active = Some(0);
            app.state.mode = crate::app::Mode::Navigate;
            app.state.default_shell = "/bin/sh".into();
            app.state.ensure_test_terminals();
            app
        }
    }

    impl Drop for SaveEnvironment {
        fn drop(&mut self) {
            for (key, value) in &self.previous {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn interrupted_session_checkpoint_survives_burst_and_automatic_replacement() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("confirmed");
        let first = app.state.workspaces[0].tabs[0].root_pane;
        let second = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        for pane_id in [first, second] {
            app.handle_internal_event(crate::events::AppEvent::PaneDied {
                pane_id,
                exit_reason: crate::platform::ChildExitReason::Interrupted,
            });
        }
        assert!(app.state.workspaces.is_empty());
        assert!(app.ensure_default_workspace());
        app.sync_session_save_schedule();
        app.start_background_session_save();
        app.save_session_now();
        let snapshot = crate::persist::load();
        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        let snapshot = snapshot.expect("checkpoint must survive automatic replacement and save");
        assert_eq!(
            snapshot.workspaces[0].custom_name.as_deref(),
            Some("confirmed")
        );
        assert_eq!(snapshot.workspaces[0].tabs[0].panes.len(), 2);
        assert!(app.pane_exit_checkpoint_pending);
        assert!(!app.state.session_dirty);
        assert!(app.session_save_deadline.is_none());
        assert!(app.session_save_thread.is_none());
    }

    #[test]
    fn a2_failed_exit_checkpoint_retries_the_pre_removal_snapshot() {
        assert_failed_checkpoint_recovers(false, false);
    }

    #[test]
    fn a2_failed_exit_checkpoint_retries_its_captured_history() {
        assert_failed_checkpoint_recovers(true, false);
    }

    #[test]
    fn a2_failed_exit_checkpoint_is_retried_at_shutdown() {
        assert_failed_checkpoint_recovers(false, true);
    }

    fn assert_failed_checkpoint_recovers(history_failure: bool, shutdown: bool) {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("pre-removal");
        app.persist_pane_history = true;
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let SessionSaveJob::Save { snapshot, history } = app.capture_session_save_job() else {
            panic!("expected a populated session");
        };
        let expected = serde_json::to_value(snapshot).unwrap();
        let expected_history = serde_json::to_value(history.unwrap()).unwrap();
        let directory = crate::session::data_dir();
        std::fs::create_dir_all(&directory).unwrap();
        let blocked = directory.join(if history_failure {
            "session-history.json"
        } else {
            "session.json"
        });
        std::fs::create_dir(&blocked).unwrap();
        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            pane_id,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        assert_eq!(app.state.workspaces[0].tabs[0].panes.len(), 1);
        std::fs::remove_dir(blocked).unwrap();
        if !shutdown {
            let retry = app
                .session_save_deadline
                .expect("failed checkpoint needs a bounded retry deadline");
            assert!(retry <= Instant::now() + Duration::from_millis(250));
            app.start_background_session_save();
        }
        app.save_session_now();
        assert_eq!(
            serde_json::to_value(crate::persist::load().expect("pre-removal checkpoint was lost"))
                .unwrap(),
            expected
        );
        let history: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.join("session-history.json")).unwrap())
                .unwrap();
        assert_eq!(
            history, expected_history,
            "retry recaptured history after pane removal"
        );
        assert!(app.session_save_deadline.is_none());
        assert!(app.session_save_thread.is_none());
    }

    #[test]
    fn a2_failed_exit_checkpoint_yields_only_to_a_newer_mutation() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("older");
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let directory = crate::session::data_dir();
        std::fs::create_dir_all(directory.join("session.json")).unwrap();
        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            pane_id,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        std::fs::remove_dir(directory.join("session.json")).unwrap();
        app.state.workspaces[0].custom_name = Some("newer".into());
        app.state.mark_session_dirty();
        app.sync_session_save_schedule();
        app.save_session_now();
        let saved = crate::persist::load().unwrap();
        assert_eq!(saved.workspaces[0].custom_name.as_deref(), Some("newer"));
        assert_eq!(saved.workspaces[0].tabs[0].panes.len(), 1);
    }

    #[test]
    fn a2_r5_app_timer_bookkeeping_preserves_saved_checkpoints() {
        assert_timer_bookkeeping_checkpoint(false, false);
    }

    #[test]
    fn a2_r5_app_timer_bookkeeping_preserves_failed_checkpoints() {
        assert_timer_bookkeeping_checkpoint(true, false);
    }

    #[test]
    fn a2_r5_app_timer_bookkeeping_still_yields_to_explicit_intent() {
        assert_timer_bookkeeping_checkpoint(true, true);
    }

    fn assert_timer_bookkeeping_checkpoint(failed: bool, newer_mutation: bool) {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        for observed in [false, true] {
            for shutdown in [false, true] {
                let env = SaveEnvironment::new();
                let mut app = env.app("before-runtime-bookkeeping");
                app.persist_pane_history = true;
                app.next_auto_update_check = None;
                app.next_agent_manifest_update_check = None;
                let first = app.state.workspaces[0].tabs[0].root_pane;
                let survivor =
                    app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
                app.state.ensure_test_terminals();
                let id = app.state.workspaces[0]
                    .terminal_id(survivor)
                    .unwrap()
                    .clone();
                let tick = Instant::now();
                let started = tick - Duration::from_secs(if observed { 3 } else { 30 });
                let terminal = app.state.terminals.get_mut(&id).unwrap();
                terminal.begin_managed_agent(
                    "settling-agent".into(),
                    crate::detect::Agent::Codex,
                    started,
                    Duration::from_secs(3),
                    Duration::from_secs(30),
                );
                if observed {
                    terminal.set_detected_state_with_screen_signals_at(
                        Some(crate::detect::Agent::Codex),
                        crate::detect::AgentState::Idle,
                        false,
                        false,
                        false,
                        false,
                        started + Duration::from_secs(1),
                    );
                }
                let SessionSaveJob::Save { snapshot, history } = app.capture_session_save_job()
                else {
                    panic!("expected a populated checkpoint");
                };
                let expected = serde_json::to_value(snapshot).unwrap();
                let expected_history = serde_json::to_value(history.unwrap()).unwrap();
                let path = crate::session::data_dir().join("session.json");
                if failed {
                    std::fs::create_dir_all(&path).unwrap();
                }
                app.handle_internal_event(crate::events::AppEvent::PaneDied {
                    pane_id: first,
                    exit_reason: crate::platform::ChildExitReason::Interrupted,
                });
                let retained = app.pane_exit_checkpoint_job.clone();
                let retry = (app.pane_exit_checkpoint_retry, app.session_save_deadline);
                assert!(app.handle_scheduled_tasks(tick, true));
                assert!(!app.state.terminals[&id].managed_agent_launch_pending());
                app.sync_session_save_schedule();
                if newer_mutation {
                    app.state.workspaces[0].custom_name = Some("explicit-newer-intent".into());
                    app.state.mark_session_dirty();
                    app.sync_session_save_schedule();
                } else {
                    assert!(
                        app.pane_exit_checkpoint_pending,
                        "timer settlement discarded the exit checkpoint"
                    );
                    assert!(
                        !app.state.session_dirty,
                        "bookkeeping masqueraded as newer intent"
                    );
                    assert_eq!(
                        (app.pane_exit_checkpoint_retry, app.session_save_deadline),
                        retry,
                        "timer settlement changed the retained retry/deadline"
                    );
                    if let Some(retained) = retained {
                        assert!(std::sync::Arc::ptr_eq(
                            &retained,
                            app.pane_exit_checkpoint_job.as_ref().unwrap()
                        ));
                    }
                }
                if failed {
                    std::fs::remove_dir(&path).unwrap();
                }
                if failed && !shutdown && !newer_mutation {
                    app.handle_scheduled_tasks(app.session_save_deadline.unwrap(), true);
                    wait_for_checkpoint_writer(&app);
                    app.handle_scheduled_tasks(app.session_save_deadline.unwrap(), true);
                } else {
                    app.save_session_now();
                }
                let saved = crate::persist::load().unwrap();
                if newer_mutation {
                    assert_eq!(
                        saved.workspaces[0].custom_name.as_deref(),
                        Some("explicit-newer-intent")
                    );
                    assert_eq!(saved.workspaces[0].tabs[0].panes.len(), 1);
                } else {
                    assert_eq!(
                        serde_json::to_value(saved).unwrap(),
                        expected,
                        "settlement or shutdown recaptured the reduced layout"
                    );
                    let history: serde_json::Value = serde_json::from_slice(
                        &std::fs::read(path.with_file_name("session-history.json")).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(history, expected_history);
                }
                assert!(app.session_save_thread.is_none());
            }
        }
    }

    #[test]
    fn a2_r5_timer_settlement_keeps_the_held_checkpoint_writer() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("held-pre-exit-intent");
        app.next_auto_update_check = None;
        app.next_agent_manifest_update_check = None;
        let dying = app.state.workspaces[0].tabs[0].root_pane;
        let survivor = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let id = app.state.workspaces[0]
            .terminal_id(survivor)
            .unwrap()
            .clone();
        let tick = Instant::now();
        app.state
            .terminals
            .get_mut(&id)
            .unwrap()
            .begin_managed_agent(
                "settling-agent".into(),
                crate::detect::Agent::Codex,
                tick - Duration::from_secs(30),
                Duration::from_secs(3),
                Duration::from_secs(30),
            );
        let SessionSaveJob::Save { snapshot, .. } = app.capture_session_save_job() else {
            panic!("session");
        };
        let expected = serde_json::to_value(snapshot).unwrap();
        let path = crate::session::data_dir().join("session.json");
        std::fs::create_dir_all(&path).unwrap();
        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            pane_id: dying,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        std::fs::remove_dir(path).unwrap();
        let job = app.pane_exit_checkpoint_job.clone().unwrap();
        let held_job = job.clone();
        let retry = (app.pane_exit_checkpoint_retry, app.session_save_deadline);
        let (release, held) = std::sync::mpsc::channel();
        app.session_save_thread = Some(std::thread::spawn(move || {
            held.recv().unwrap();
            SessionSaveCompletion {
                checkpoint: true,
                saved: run_session_save_job(&held_job, false),
            }
        }));
        app.handle_scheduled_tasks(tick, true);
        app.sync_session_save_schedule();
        let preserved = app.pane_exit_checkpoint_pending
            && app
                .pane_exit_checkpoint_job
                .as_ref()
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, &job));
        let after_retry = (app.pane_exit_checkpoint_retry, app.session_save_deadline);
        release.send(()).unwrap();
        app.save_session_now();
        let saved = serde_json::to_value(crate::persist::load().unwrap()).unwrap();
        assert!(
            preserved,
            "settlement discarded the owned in-flight checkpoint"
        );
        assert_eq!(after_retry, retry);
        assert_eq!(saved, expected, "shutdown superseded the held checkpoint");
        assert!(app.session_save_thread.is_none());
    }

    #[test]
    fn a2_r5_readiness_read_does_not_supersede_checkpoint() {
        assert_readiness_checkpoint(false);
    }

    #[test]
    fn a2_r5_deferred_resume_does_not_supersede_checkpoint() {
        assert_readiness_checkpoint(true);
    }

    fn assert_readiness_checkpoint(deferred_resume: bool) {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("retained-intent");
        let first = app.state.workspaces[0].tabs[0].root_pane;
        let survivor = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let id = app.state.workspaces[0]
            .terminal_id(survivor)
            .unwrap()
            .clone();
        let terminal = app.state.terminals.get_mut(&id).unwrap();
        terminal.begin_managed_agent(
            "readiness".into(),
            crate::detect::Agent::Codex,
            Instant::now() - Duration::from_secs(31),
            Duration::from_secs(3),
            Duration::from_secs(30),
        );
        if deferred_resume {
            terminal.cwd = env.root.path().join("unavailable-cwd");
            terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
                agent: "codex".into(),
                argv: vec!["codex".into(), "--no-daemon".into()],
                dedupe_key: "zynk:codex\0codex\0Id\0retained".into(),
            });
        }
        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            pane_id: first,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        let expected = serde_json::to_value(crate::persist::load().unwrap()).unwrap();
        if deferred_resume {
            assert!(app.start_pending_agent_resume_for_terminal(&id, 24, 80, true));
        } else {
            let target = app.public_pane_id(0, survivor).unwrap();
            let _ = app.agent_info_for_target(&target);
        }
        app.sync_session_save_schedule();
        app.save_session_now();
        assert_eq!(
            serde_json::to_value(crate::persist::load().unwrap()).unwrap(),
            expected,
            "automatic readiness/resume fulfillment replaced saved pre-exit intent"
        );
        assert_eq!(app.terminal_runtimes.len(), 0);
    }

    #[test]
    fn a2_checkpoint_background_retry_backs_off_and_recovers() {
        #[derive(Clone)]
        struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for LogBuffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let output = LogBuffer(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .without_time()
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let mut app = env.app("retry-original");
            app.persist_pane_history = true;
            app.next_auto_update_check = None;
            app.next_agent_manifest_update_check = None;
            let pane_id = app.state.workspaces[0].tabs[0].root_pane;
            app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
            app.state.ensure_test_terminals();
            let SessionSaveJob::Save { snapshot, history } = app.capture_session_save_job() else {
                panic!("expected a populated session");
            };
            let expected = serde_json::to_value(snapshot).unwrap();
            let expected_history = serde_json::to_value(history.unwrap()).unwrap();
            let directory = crate::session::data_dir();
            let blocked = directory.join("session.json");
            std::fs::create_dir_all(&blocked).unwrap();
            app.handle_internal_event(crate::events::AppEvent::PaneDied {
                pane_id,
                exit_reason: crate::platform::ChildExitReason::Interrupted,
            });
            let retained = app.pane_exit_checkpoint_job.clone().unwrap();
            for expected_ms in [500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
                let due = app.session_save_deadline.unwrap();
                app.handle_scheduled_tasks(due - Duration::from_nanos(1), false);
                assert!(
                    app.session_save_thread.is_none(),
                    "retry ran before its deadline"
                );
                app.handle_scheduled_tasks(due, false);
                assert!(app.session_save_thread.is_some());
                wait_for_checkpoint_writer(&app);
                let poll = app.session_save_deadline.unwrap();
                let before = Instant::now();
                app.handle_scheduled_tasks(poll, false);
                let restarted = app.session_save_thread.is_some();
                if restarted {
                    app.join_session_save();
                }
                assert!(
                    !restarted,
                    "a failed completion restarted I/O without its backoff"
                );
                let retry = app.session_save_deadline.unwrap();
                let expected_delay = Duration::from_millis(expected_ms);
                assert!(
                    retry >= before + expected_delay,
                    "backoff was shorter than {expected_ms} ms"
                );
                assert!(
                    retry <= Instant::now() + expected_delay,
                    "backoff exceeded {expected_ms} ms"
                );
                assert!(std::sync::Arc::ptr_eq(
                    app.pane_exit_checkpoint_job.as_ref().unwrap(),
                    &retained,
                ));
            }
            std::fs::remove_dir(blocked).unwrap();
            app.handle_scheduled_tasks(app.session_save_deadline.unwrap(), false);
            wait_for_checkpoint_writer(&app);
            app.handle_scheduled_tasks(app.session_save_deadline.unwrap(), false);
            assert!(app.session_save_thread.is_none());
            assert!(app.pane_exit_checkpoint_job.is_none());
            assert!(app.session_save_deadline.is_none());
            assert_eq!(
                serde_json::to_value(crate::persist::load().unwrap()).unwrap(),
                expected
            );
            let history: serde_json::Value = serde_json::from_slice(
                &std::fs::read(directory.join("session-history.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(history, expected_history);
        });
        let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("failed to save session").count(), 1, "{log}");
        assert_eq!(
            log.matches("session checkpoint save recovered").count(),
            1,
            "{log}"
        );
    }

    fn wait_for_checkpoint_writer(app: &App) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while app
            .session_save_thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "owned checkpoint writer did not complete"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a2_checkpoint_shutdown_bypasses_backoff() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("shutdown-original");
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.ensure_test_terminals();
        let directory = crate::session::data_dir();
        let blocked = directory.join("session.json");
        std::fs::create_dir_all(&blocked).unwrap();
        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            pane_id,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        app.session_save_deadline = Some(Instant::now() + Duration::from_secs(30));
        std::fs::remove_dir(blocked).unwrap();
        app.save_session_now();
        let snapshot = crate::persist::load().unwrap();
        assert_eq!(
            snapshot.workspaces[0].custom_name.as_deref(),
            Some("shutdown-original")
        );
        assert_eq!(snapshot.workspaces[0].tabs[0].panes.len(), 2);
        assert!(app.pane_exit_checkpoint_job.is_none());
        assert!(app.session_save_deadline.is_none());
    }

    #[test]
    fn a2_checkpoint_keeps_single_agent_resume_intent_before_exit_bookkeeping() {
        assert_agent_exit_checkpoint(false);
    }

    #[test]
    fn a2_checkpoint_keeps_shell_then_agent_burst_before_exit_bookkeeping() {
        assert_agent_exit_checkpoint(true);
    }

    fn assert_agent_exit_checkpoint(burst: bool) {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("confirmed-agent");
        let first = app.state.workspaces[0].tabs[0].root_pane;
        let agent_pane = if burst {
            app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal)
        } else {
            first
        };
        app.state.ensure_test_terminals();
        let terminal = &app.state.workspaces[0].tabs[0].panes[&agent_pane].attached_terminal_id;
        let terminal = app.state.terminals.get_mut(terminal).unwrap();
        terminal.restore_managed_agent("kept-agent".into(), crate::detect::Agent::Codex);
        terminal.seed_restored_agent_presentation(crate::detect::Agent::Codex);
        terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "zynk:codex".into(),
            agent: "codex".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id(
                "11111111-1111-4111-8111-111111111111",
            )
            .unwrap(),
        });
        if burst {
            app.handle_internal_event(crate::events::AppEvent::PaneDied {
                pane_id: first,
                exit_reason: crate::platform::ChildExitReason::Interrupted,
            });
        }
        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            pane_id: agent_pane,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        app.save_session_now();
        let snapshot = crate::persist::load().unwrap();
        let panes = &snapshot.workspaces[0].tabs[0].panes;
        assert_eq!(panes.len(), if burst { 2 } else { 1 });
        let agent = panes
            .values()
            .find(|pane| pane.agent_name.as_deref() == Some("kept-agent"))
            .expect("checkpoint must precede managed-name clearing");
        assert_eq!(agent.managed_agent_kind.as_deref(), Some("codex"));
        assert_eq!(
            agent.agent_session.as_ref().unwrap().value,
            "11111111-1111-4111-8111-111111111111"
        );
    }

    #[test]
    fn interrupted_session_checkpoint_yields_to_a_newer_explicit_mutation() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        for another_interruption in [false, true] {
            let mut app = env.app("older");
            let pane = app.state.workspaces[0].tabs[0].root_pane;
            app.handle_internal_event(crate::events::AppEvent::PaneDied {
                pane_id: pane,
                exit_reason: crate::platform::ChildExitReason::Interrupted,
            });
            let mut newer = crate::workspace::Workspace::test_new("newer");
            newer.identity_cwd = env.root.path().canonicalize().unwrap();
            let pane = newer.tabs[0].root_pane;
            app.state.workspaces = vec![newer];
            app.state.active = Some(0);
            app.state.ensure_test_terminals();
            app.state.mark_session_dirty();
            if another_interruption {
                app.handle_internal_event(crate::events::AppEvent::PaneDied {
                    pane_id: pane,
                    exit_reason: crate::platform::ChildExitReason::Interrupted,
                });
            }
            app.save_session_now();
            let snapshot = crate::persist::load().unwrap();
            assert_eq!(snapshot.workspaces[0].custom_name.as_deref(), Some("newer"));
        }
    }

    #[tokio::test]
    async fn a2_launch_respawn_keeps_single_checkpoint_through_focus_and_shutdown() {
        assert_launch_respawn_checkpoint(false);
    }

    #[tokio::test]
    async fn a2_failed_checkpoint_survives_an_automatic_default_workspace() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("failed-before-default");
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let path = crate::session::data_dir().join("session.json");
        std::fs::create_dir_all(&path).unwrap();
        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            pane_id,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        let retry = (app.pane_exit_checkpoint_retry, app.session_save_deadline);
        assert!(app.ensure_default_workspace());
        let retained_retry = (app.pane_exit_checkpoint_retry, app.session_save_deadline);
        std::fs::remove_dir(path).unwrap();
        app.save_session_now();
        let saved = crate::persist::load();
        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        assert!(retry.0.is_some() && retry.1.is_some());
        assert_eq!(
            retained_retry, retry,
            "automatic replacement reset the backoff"
        );
        assert_eq!(
            saved.unwrap().workspaces[0].custom_name.as_deref(),
            Some("failed-before-default")
        );
    }

    #[tokio::test]
    async fn a2_launch_respawn_keeps_first_checkpoint_through_a_then_b_and_delayed_save() {
        assert_launch_respawn_checkpoint(true);
    }

    fn assert_launch_respawn_checkpoint(burst: bool) {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("imported-launch");
        let first = app.state.workspaces[0].tabs[0].root_pane;
        let mut launch_panes = vec![first];
        if burst {
            launch_panes
                .push(app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal));
        }
        let mut other = crate::workspace::Workspace::test_new("focused-neighbor");
        other.identity_cwd = env.root.path().canonicalize().unwrap();
        app.state.workspaces.push(other);
        app.state.active = Some(1);
        app.state.ensure_test_terminals();
        for (index, pane) in launch_panes.iter().enumerate() {
            let id = app.state.workspaces[0].tabs[0].panes[pane]
                .attached_terminal_id
                .clone();
            let terminal = app.state.terminals.get_mut(&id).unwrap();
            terminal.restore_managed_agent(format!("launch-{index}"), crate::detect::Agent::Pi);
            terminal.seed_restored_agent_presentation(crate::detect::Agent::Pi);
            terminal.launch_argv = Some(vec![
                "pi".into(),
                "--session".into(),
                format!("launch-session-{index}"),
            ]);
            terminal.respawn_shell_on_exit = true;
            let session =
                crate::agent_resume::AgentSessionRef::id(format!("launch-session-{index}"))
                    .unwrap();
            terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "zynk:pi".into(),
                agent: "pi".into(),
                session_ref: session.clone(),
            });
            terminal.set_hook_authority_with_session_ref(
                "zynk:pi".into(),
                "pi".into(),
                crate::detect::AgentState::Idle,
                None,
                Some(session),
                Some(1),
            );
            assert!(terminal.hook_authority.is_some());
        }
        let SessionSaveJob::Save { snapshot, .. } = app.capture_session_save_job() else {
            panic!("expected session");
        };
        let expected = serde_json::to_value(snapshot).unwrap();
        for pane_id in &launch_panes {
            app.handle_internal_event(crate::events::AppEvent::PaneDied {
                pane_id: *pane_id,
                exit_reason: crate::platform::ChildExitReason::Interrupted,
            });
            assert!(
                app.find_pane(*pane_id).is_some(),
                "launch pane must respawn its shell"
            );
        }
        if burst {
            app.sync_session_save_schedule();
            app.start_background_session_save();
        }
        app.save_session_now();
        let actual = crate::persist::load().map(|snapshot| serde_json::to_value(snapshot).unwrap());
        let no_dead_authority = launch_panes.iter().all(|pane| {
            let id = &app.state.workspaces[0].tabs[0].panes[pane].attached_terminal_id;
            let terminal = &app.state.terminals[id];
            terminal.hook_authority.is_none()
                && terminal.hook_identity.is_none()
                && terminal.persisted_agent_session.is_none()
                && !terminal.respawn_shell_on_exit
        });
        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        assert!(
            no_dead_authority,
            "a shell respawn retained dead live identity"
        );
        assert_eq!(
            actual,
            Some(expected),
            "automatic focus or respawn superseded the checkpoint"
        );
    }

    #[test]
    fn newer_session_save_finishes_after_the_held_older_writer() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("older");
        let older = app.capture_session_save_job();
        app.state.workspaces[0].custom_name = Some("newer".into());
        app.state.mark_session_dirty();
        let (release, held) = std::sync::mpsc::channel();
        let (finished, complete) = std::sync::mpsc::channel();
        app.session_save_thread = Some(std::thread::spawn(move || {
            held.recv().unwrap();
            let saved = run_session_save_job(&older, true);
            finished.send(()).unwrap();
            SessionSaveCompletion {
                checkpoint: false,
                saved,
            }
        }));
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            release.send(()).unwrap();
        });
        app.save_session_now();
        releaser.join().unwrap();
        complete.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(app.session_save_thread.is_none());
        let snapshot = crate::persist::load().unwrap();
        assert_eq!(snapshot.workspaces[0].custom_name.as_deref(), Some("newer"));
    }

    #[tokio::test]
    async fn interrupted_session_checkpoint_yields_to_an_explicit_close() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let env = SaveEnvironment::new();
        let mut app = env.app("confirmed");
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            pane_id: pane,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        assert!(app.ensure_default_workspace());
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let public = app.public_pane_id(0, pane).unwrap();
        let response = app.handle_api_request(crate::api::schema::Request {
            id: "explicit-close".into(),
            method: crate::api::schema::Method::PaneClose(crate::api::schema::PaneTarget {
                pane_id: public,
            }),
        });
        app.save_session_now();
        let snapshot = crate::persist::load();
        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("error").is_none(), "{response}");
        assert!(
            snapshot.is_none(),
            "an explicit close must not resurrect the interrupted pane"
        );
    }
}
