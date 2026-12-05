// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use super::{App, GIT_REMOTE_STATUS_REFRESH_INTERVAL, GIT_REPO_DISCOVERY_REFRESH_INTERVAL};
use crate::events::AppEvent;
use crate::workspace::{GitStatusCacheEntry, GitStatusRefreshDemand, WorkspaceGitStatus};

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceGitRefreshItem {
    workspace_id: String,
    resolved_identity_cwd: PathBuf,
    cache_key_hint: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceGitRefreshTarget {
    workspace_id: String,
    resolved_identity_cwd: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceGitRefreshJob {
    cache_key: PathBuf,
    cached: Option<GitStatusCacheEntry>,
    targets: Vec<WorkspaceGitRefreshTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkspaceGitRefreshOutput {
    results: Vec<WorkspaceGitStatus>,
    cache_updates: Vec<(PathBuf, GitStatusCacheEntry)>,
}

impl App {
    pub(crate) fn start_git_status_refresh_if_due(&mut self, now: Instant) {
        let _ = self.start_git_status_refresh_with(
            now,
            refresh_workspace_git_statuses_with_cache_and_demand,
        );
    }

    fn start_git_status_refresh_with<F>(
        &mut self,
        now: Instant,
        refresh: F,
    ) -> Option<std::thread::JoinHandle<()>>
    where
        F: FnOnce(
                Vec<WorkspaceGitRefreshItem>,
                &HashMap<PathBuf, GitStatusCacheEntry>,
                GitStatusRefreshDemand,
            ) -> WorkspaceGitRefreshOutput
            + Send
            + std::panic::UnwindSafe
            + 'static,
    {
        let deadline = self.git_refresh_deadline()?;

        if now < deadline {
            return None;
        }

        let refresh_repo_discovery = self.git_identity_refresh_requested
            || now.saturating_duration_since(self.last_git_repo_discovery_refresh)
                >= GIT_REPO_DISCOVERY_REFRESH_INTERVAL;
        let workspaces = self.workspace_git_refresh_items(refresh_repo_discovery);

        if workspaces.is_empty() {
            self.last_git_remote_status_refresh = now;
            self.git_identity_refresh_requested = false;
            self.git_refresh_retry_pending = false;
            return None;
        }

        let event_tx = self.event_tx.clone();
        let cache = self.git_status_cache.clone();
        let identity_refresh_requested = self.git_identity_refresh_requested;
        let previous_repo_discovery_refresh = self.last_git_repo_discovery_refresh;
        let mut demand = self.git_refresh_demand();
        if self.git_identity_refresh_requested {
            demand.branch = true;
        }
        let spawned = crate::thread_spawn::spawn_named("zynk-git-refresh", move || {
            let completed = match std::panic::catch_unwind(|| refresh(workspaces, &cache, demand)) {
                Ok(output) => AppEvent::GitStatusRefreshed {
                    results: output.results,
                    cache_updates: output.cache_updates,
                },
                Err(_) => {
                    tracing::warn!(
                        "git refresh worker panicked; retrying after the normal interval"
                    );
                    AppEvent::GitStatusRefreshFailed {
                        previous_repo_discovery_refresh,
                        identity_refresh_requested,
                    }
                }
            };
            let _ = event_tx.blocking_send(completed);
        });
        match spawned {
            Ok(worker) => {
                self.git_refresh_in_flight = true;
                self.git_refresh_retry_pending = false;
                self.git_identity_refresh_requested = false;
                if refresh_repo_discovery {
                    self.last_git_repo_discovery_refresh = now;
                }
                Some(worker)
            }
            Err(err) => {
                tracing::warn!(%err, "failed to spawn git refresh worker; retrying after the normal interval");
                // The app owns this call: never send into its potentially full queue.
                self.handle_git_status_refresh_failed(
                    previous_repo_discovery_refresh,
                    identity_refresh_requested,
                    now,
                );
                None
            }
        }
    }

    pub(crate) fn request_git_identity_refresh(&mut self, now: Instant) {
        self.git_identity_refresh_requested = true;
        self.mark_git_status_refresh_due(now);
    }

    pub(crate) fn mark_git_status_refresh_due(&mut self, now: Instant) {
        self.git_status_cache
            .retain(|_, entry| entry.fingerprint.is_some());
        if self.git_refresh_in_flight {
            self.git_refresh_due_after_in_flight = true;
            return;
        }
        self.last_git_remote_status_refresh = now
            .checked_sub(GIT_REMOTE_STATUS_REFRESH_INTERVAL)
            .unwrap_or(now);
        self.git_refresh_due_after_in_flight = false;
    }

    pub(crate) fn git_refresh_deadline(&self) -> Option<Instant> {
        (!self.git_refresh_in_flight
            && !self.state.workspaces.is_empty()
            && (self.git_identity_refresh_requested
                || self.git_refresh_retry_pending
                || !self.git_refresh_demand().is_empty()))
        .then_some(self.last_git_remote_status_refresh + GIT_REMOTE_STATUS_REFRESH_INTERVAL)
    }

    fn git_refresh_demand(&self) -> GitStatusRefreshDemand {
        let mut demand = GitStatusRefreshDemand::default();
        for token in self.state.sidebar_spaces.rows.iter().flatten() {
            match token {
                crate::config::SpaceSidebarToken::Branch => demand.branch = true,
                crate::config::SpaceSidebarToken::GitStatus => {
                    demand.ahead_behind = true;
                    demand.dirty_paths = true;
                }
                _ => {}
            }
        }
        demand
    }

    fn workspace_git_refresh_items(
        &self,
        refresh_repo_discovery: bool,
    ) -> Vec<WorkspaceGitRefreshItem> {
        self.state
            .workspaces
            .iter()
            .filter_map(|ws| {
                let cwd =
                    ws.resolved_identity_cwd_from(&self.state.terminals, &self.terminal_runtimes)?;
                let cache_key_hint = (!refresh_repo_discovery && ws.cached_identity_cwd == cwd)
                    .then(|| ws.cached_git_status_key.clone());
                Some(WorkspaceGitRefreshItem {
                    workspace_id: ws.id.clone(),
                    resolved_identity_cwd: cwd,
                    cache_key_hint,
                })
            })
            .collect()
    }
}

fn deduplicate_git_refresh_items(
    items: Vec<WorkspaceGitRefreshItem>,
    cache: &HashMap<PathBuf, GitStatusCacheEntry>,
) -> Vec<WorkspaceGitRefreshJob> {
    let mut indexes = HashMap::<PathBuf, usize>::new();
    let mut jobs = Vec::<WorkspaceGitRefreshJob>::new();

    for item in items {
        let reconcile = item.cache_key_hint.is_none();
        let cache_key = item.cache_key_hint.unwrap_or_else(|| {
            crate::workspace::git_status_cache_key(&item.resolved_identity_cwd)
                .unwrap_or_else(|| item.resolved_identity_cwd.clone())
        });
        let target = WorkspaceGitRefreshTarget {
            workspace_id: item.workspace_id,
            resolved_identity_cwd: item.resolved_identity_cwd,
        };
        if let Some(&index) = indexes.get(&cache_key) {
            jobs[index].cached = jobs[index].cached.take().filter(|_| !reconcile);
            jobs[index].targets.push(target);
            continue;
        }

        let cached = cache.get(&cache_key).filter(|_| !reconcile).cloned();
        indexes.insert(cache_key.clone(), jobs.len());
        jobs.push(WorkspaceGitRefreshJob {
            cache_key,
            cached,
            targets: vec![target],
        });
    }

    jobs
}

fn refresh_workspace_git_statuses_with_cache_and_demand(
    items: Vec<WorkspaceGitRefreshItem>,
    cache: &HashMap<PathBuf, GitStatusCacheEntry>,
    demand: GitStatusRefreshDemand,
) -> WorkspaceGitRefreshOutput {
    let mut results = Vec::new();
    let mut cache_updates = Vec::new();

    for job in deduplicate_git_refresh_items(items, cache) {
        let (snapshot, cache_entry) = crate::workspace::git_status_snapshot_for_cwd_with_demand(
            &job.cache_key,
            job.cached.as_ref(),
            demand,
        );
        if let Some(cache_entry) = cache_entry {
            cache_updates.push((job.cache_key.clone(), cache_entry));
        }
        results.extend(job.targets.into_iter().map(move |target| {
            snapshot.clone().into_workspace_status(
                target.workspace_id,
                target.resolved_identity_cwd,
                job.cache_key.clone(),
                demand,
            )
        }));
    }

    WorkspaceGitRefreshOutput {
        results,
        cache_updates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Workspace;

    fn a2_retry_app() -> App {
        let mut config = crate::config::Config::default();
        config.ui.sidebar.spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Workspace]];
        let mut app = test_app(&config);
        let mut workspace = Workspace::test_new("worker-failure");
        workspace.tabs.clear();
        app.state.workspaces.push(workspace);
        (app.event_tx, app.event_rx) = tokio::sync::mpsc::channel(1);
        app
    }

    fn a2_empty_output() -> WorkspaceGitRefreshOutput {
        WorkspaceGitRefreshOutput {
            results: Vec::new(),
            cache_updates: Vec::new(),
        }
    }

    #[test]
    fn a2_git_spawn_failure_retains_startup_work_with_a_full_event_queue() {
        let mut app = a2_retry_app();
        let now = Instant::now();
        app.request_git_identity_refresh(now);
        let previous_discovery = app.last_git_repo_discovery_refresh;
        app.event_tx
            .try_send(AppEvent::TerminalBell {
                pane_id: crate::layout::PaneId::alloc(),
                count: 7,
            })
            .unwrap();
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_called = called.clone();
        crate::thread_spawn::test_hook::fail_next_spawns(1);
        let worker = app.start_git_status_refresh_with(now, move |_, _, _| {
            worker_called.store(true, std::sync::atomic::Ordering::SeqCst);
            a2_empty_output()
        });
        crate::thread_spawn::test_hook::fail_next_spawns(0);
        assert!(matches!(
            app.event_rx.try_recv(),
            Ok(AppEvent::TerminalBell { count: 7, .. })
        ));
        if let Some(worker) = worker {
            worker.join().unwrap();
        }
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!app.git_refresh_in_flight);
        assert!(app.git_identity_refresh_requested);
        assert_eq!(app.last_git_repo_discovery_refresh, previous_discovery);
        let retry_at = now + GIT_REMOTE_STATUS_REFRESH_INTERVAL;
        assert_eq!(app.git_refresh_deadline(), Some(retry_at));
        assert!(app
            .start_git_status_refresh_with(now, |_, _, _| panic!("early retry"))
            .is_none());
        assert!(app.event_rx.try_recv().is_err());

        let retry = app
            .start_git_status_refresh_with(retry_at, |items, _, demand| {
                assert_eq!(items.len(), 1);
                assert!(items[0].cache_key_hint.is_none());
                assert!(demand.branch);
                a2_empty_output()
            })
            .unwrap();
        retry.join().unwrap();
        let completed = app.event_rx.try_recv().unwrap();
        assert!(!app.handle_internal_event_with_render_impact(completed));
        assert!(!app.git_refresh_in_flight);
        assert!(!app.git_identity_refresh_requested);
        assert_eq!(app.git_refresh_deadline(), None);
    }

    #[test]
    fn a2_git_panic_completes_and_preserves_pending_work_with_a_full_event_queue() {
        let mut app = a2_retry_app();
        let now = Instant::now();
        app.request_git_identity_refresh(now);
        let previous_discovery = app.last_git_repo_discovery_refresh;
        app.event_tx
            .try_send(AppEvent::TerminalBell {
                pane_id: crate::layout::PaneId::alloc(),
                count: 9,
            })
            .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = app
            .start_git_status_refresh_with(now, move |_, _, _| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                panic!("injected Git worker panic");
            })
            .unwrap();
        entered_rx.recv().unwrap();
        assert!(app.git_refresh_in_flight);
        app.request_git_identity_refresh(now);
        assert!(app.git_refresh_due_after_in_flight);
        release_tx.send(()).unwrap();
        assert!(matches!(
            app.event_rx.try_recv(),
            Ok(AppEvent::TerminalBell { count: 9, .. })
        ));
        assert!(worker.join().is_ok(), "panic escaped without completion");
        let completed = app.event_rx.try_recv().expect("missing failure completion");
        let before_completion = Instant::now();
        assert!(!app.handle_internal_event_with_render_impact(completed));
        let after_completion = Instant::now();
        assert!(!app.git_refresh_in_flight);
        assert!(app.git_identity_refresh_requested);
        assert!(!app.git_refresh_due_after_in_flight);
        assert_eq!(app.last_git_repo_discovery_refresh, previous_discovery);
        let retry_at = app.git_refresh_deadline().expect("lost pending work");
        assert!(retry_at >= before_completion + GIT_REMOTE_STATUS_REFRESH_INTERVAL);
        assert!(retry_at <= after_completion + GIT_REMOTE_STATUS_REFRESH_INTERVAL);
        assert!(app
            .start_git_status_refresh_with(after_completion, |_, _, _| panic!("early retry"))
            .is_none());
    }

    #[test]
    fn a2_git_failed_periodic_refresh_retries_once_after_its_consumer_disappears() {
        let mut app = a2_retry_app();
        app.state.sidebar_spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Branch]];
        let now = Instant::now();
        app.mark_git_status_refresh_due(now);
        crate::thread_spawn::test_hook::fail_next_spawns(1);
        assert!(app
            .start_git_status_refresh_with(now, |_, _, _| panic!("failed spawn ran work"))
            .is_none());
        assert!(!app.git_identity_refresh_requested);
        app.state.sidebar_spaces.rows = vec![vec![crate::config::SpaceSidebarToken::Workspace]];
        let retry_at = now + GIT_REMOTE_STATUS_REFRESH_INTERVAL;
        assert_eq!(app.git_refresh_deadline(), Some(retry_at));
        let worker = app
            .start_git_status_refresh_with(retry_at, |_, _, demand| {
                assert!(demand.is_empty());
                a2_empty_output()
            })
            .unwrap();
        worker.join().unwrap();
        let completed = app.event_rx.try_recv().unwrap();
        app.handle_internal_event(completed);
        assert!(!app.git_refresh_in_flight);
        assert_eq!(app.git_refresh_deadline(), None);
    }

    #[test]
    fn m828d2_live_row_changes_recompute_git_demand_without_replacing_workers() {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        struct RestorePath {
            previous: Option<std::ffi::OsString>,
            root: PathBuf,
        }
        impl Drop for RestorePath {
            fn drop(&mut self) {
                if let Some(value) = self.previous.take() {
                    std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, value);
                } else {
                    std::env::remove_var(crate::config::CONFIG_PATH_ENV_VAR);
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }
        let root = std::env::var_os("ZYNK_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "d2-demand-reload-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.toml");
        let _restore = RestorePath {
            previous: std::env::var_os(crate::config::CONFIG_PATH_ENV_VAR),
            root,
        };
        std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, &path);
        assert_eq!(crate::config::config_path(), path);
        let startup = "onboarding = false\n[ui.sidebar.spaces]\nrows = [[\"branch\"]]\n";
        assert!(startup.parse::<toml::Value>().is_ok());
        let config: crate::config::Config = toml::from_str(startup).unwrap();
        let mut app = test_app(&config);
        app.state.workspaces = vec![Workspace::test_new("demand-reload")];
        assert_eq!(
            app.git_refresh_demand(),
            GitStatusRefreshDemand {
                branch: true,
                ahead_behind: false,
                dirty_paths: false,
                ..Default::default()
            }
        );
        let worker_state = (
            app.git_refresh_in_flight,
            app.git_refresh_due_after_in_flight,
            app.git_identity_refresh_requested,
            app.last_git_remote_status_refresh,
            app.last_git_repo_discovery_refresh,
            app.git_status_cache.len(),
        );
        for (rows, branch, ahead_behind, dirty_paths) in [
            ("[[\"branch\"]]", true, false, false),
            ("[[\"git_status\"]]", false, true, true),
            ("[[\"workspace\"]]", false, false, false),
            ("[[\"branch\"], [\"git_status\"]]", true, true, true),
            ("[]", false, false, false),
            ("[[\"$branch\", \"$git_status\"]]", false, false, false),
        ] {
            let text = format!("onboarding = false\n[keys]\nnew_workspace = \"prefix+n\"\n[ui.sidebar.spaces]\nrows = {rows}\n");
            assert!(text.parse::<toml::Value>().is_ok());
            std::fs::write(&path, &text).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            let report = app.reload_config();
            assert_eq!(report.status, crate::config::ConfigReloadStatus::Applied);
            assert!(report.diagnostics.is_empty());
            let expected = GitStatusRefreshDemand {
                branch,
                ahead_behind,
                dirty_paths,
                ..Default::default()
            };
            assert_eq!(app.git_refresh_demand(), expected, "{rows}");
            assert!(app.state.keybinds.new_workspace.matches_prefix(
                &crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('n'),
                    crossterm::event::KeyModifiers::empty()
                )
            ));
            let retained_rows = app.state.sidebar_spaces.clone();

            let invalid = "[keys]\nnew_workspace = \"prefix+m\"\n[ui.sidebar.spaces]\nrows = [[\"not_a_token\"]]\n";
            assert!(invalid.parse::<toml::Value>().is_ok());
            assert!(toml::from_str::<crate::config::Config>(invalid).is_err());
            std::fs::write(&path, invalid).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
            let report = app.reload_config();
            assert_eq!(report.status, crate::config::ConfigReloadStatus::Partial);
            assert!(report
                .diagnostics
                .iter()
                .any(|d| d.contains("invalid ui config")));
            assert_eq!(app.state.sidebar_spaces, retained_rows);
            assert_eq!(app.git_refresh_demand(), expected, "invalid after {rows}");
            assert!(app.state.keybinds.new_workspace.matches_prefix(
                &crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('m'),
                    crossterm::event::KeyModifiers::empty()
                )
            ));
            assert_eq!(
                (
                    app.git_refresh_in_flight,
                    app.git_refresh_due_after_in_flight,
                    app.git_identity_refresh_requested,
                    app.last_git_remote_status_refresh,
                    app.last_git_repo_discovery_refresh,
                    app.git_status_cache.len(),
                ),
                worker_state
            );
        }
    }

    fn m828d2_git_command(repo: &std::path::Path, args: &[&str]) {
        let mut command = std::process::Command::new("git");
        crate::workspace::scrub_git_env(&mut command);
        let output = command.arg("-C").arg(repo).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn m828d2_git_repository(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::var_os("ZYNK_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "d2-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        m828d2_git_command(&repo, &["init", "--quiet", "-b", "d2-main"]);
        assert!(repo.join(".git").is_dir());
        m828d2_git_command(
            &repo,
            &[
                "-c",
                "user.name=Zynk Test",
                "-c",
                "user.email=zynk@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        );
        assert_eq!(
            crate::workspace::git_branch(&repo).as_deref(),
            Some("d2-main")
        );
        (root, repo)
    }

    #[test]
    fn m828d2_git_demand_follows_plain_configured_tokens() {
        for (rows, branch, ahead_behind, dirty_paths) in [
            ("[[\"workspace\"]]", false, false, false),
            ("[[\"branch\"]]", true, false, false),
            ("[[\"git_status\"]]", false, true, true),
            ("[[\"branch\", \"git_status\"]]", true, true, true),
            ("[[\"$branch\", \"$git_status\"]]", false, false, false),
            ("[]", false, false, false),
        ] {
            let input = format!("[ui.sidebar.spaces]\nrow_gap = 2\nrows = {rows}\n");
            assert!(input.parse::<toml::Value>().is_ok());
            let config: crate::config::Config = toml::from_str(&input).unwrap();
            let mut app = test_app(&config);
            app.state.workspaces = vec![Workspace::test_new("demand")];
            assert_eq!(app.state.sidebar_spaces.row_gap, 2);
            assert_eq!(app.state.workspaces[0].display_name(), "demand");
            let now = Instant::now();
            app.last_git_remote_status_refresh = now - GIT_REMOTE_STATUS_REFRESH_INTERVAL;
            let expected = GitStatusRefreshDemand {
                branch,
                ahead_behind,
                dirty_paths,
                ..Default::default()
            };
            assert_eq!(app.git_refresh_demand(), expected, "rows {rows}");
            assert_eq!(
                app.git_refresh_deadline(),
                (branch || ahead_behind || dirty_paths).then_some(now)
            );
        }
    }

    #[test]
    fn m828d2_due_refresh_does_not_spawn_without_a_row_consumer() {
        let (root, repo) = m828d2_git_repository("no-consumer");
        let mut positive = test_app(&crate::config::Config::default());
        let mut ws = Workspace::test_new("positive");
        ws.tabs.clear();
        ws.identity_cwd = repo.clone();
        positive.state.workspaces.push(ws);
        let now = Instant::now();
        positive.mark_git_status_refresh_due(now);
        assert_eq!(positive.git_refresh_deadline(), Some(now));
        positive.start_git_status_refresh_if_due(now);
        assert!(positive.git_refresh_in_flight);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let event = loop {
            if let Ok(event) = positive.event_rx.try_recv() {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "positive worker did not complete"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        match &event {
            AppEvent::GitStatusRefreshed { results, .. } => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].branch.as_deref(), Some("d2-main"));
            }
            other => panic!("unexpected positive worker event: {other:?}"),
        }
        positive.handle_internal_event(event);
        assert!(!positive.git_refresh_in_flight);
        assert_eq!(
            positive.state.workspaces[0].cached_git_branch.as_deref(),
            Some("d2-main")
        );

        let input = "[ui.sidebar.spaces]\nrows = [[\"workspace\"]]\n";
        assert!(input.parse::<toml::Value>().is_ok());
        let config: crate::config::Config = toml::from_str(input).unwrap();
        let mut app = test_app(&config);
        let mut ws = Workspace::test_new("no-consumer");
        ws.tabs.clear();
        ws.identity_cwd = repo;
        app.state.workspaces.push(ws);
        app.mark_git_status_refresh_due(now);
        assert_eq!(
            app.last_git_remote_status_refresh + GIT_REMOTE_STATUS_REFRESH_INTERVAL,
            now
        );
        assert!(!app.git_refresh_in_flight);
        assert!(!app.git_identity_refresh_requested);
        app.start_git_status_refresh_if_due(now);
        assert!(
            !app.git_refresh_in_flight,
            "workspace-only rows must not spawn periodic work"
        );
        let until = Instant::now() + std::time::Duration::from_millis(20);
        while Instant::now() < until {
            assert!(matches!(
                app.event_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(app.git_refresh_deadline(), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn m828d2_identity_refresh_completes_once_without_periodic_row_demand() {
        let (root, repo) = m828d2_git_repository("identity-once");
        let input = "[ui.sidebar.spaces]\nrows = [[\"workspace\"]]\n";
        assert!(input.parse::<toml::Value>().is_ok());
        let config: crate::config::Config = toml::from_str(input).unwrap();
        let mut app = test_app(&config);
        let mut ws = Workspace::test_new("identity");
        ws.tabs.clear();
        ws.identity_cwd = repo.clone();
        ws.cached_git_branch = None;
        let workspace_id = ws.id.clone();
        app.state.workspaces.push(ws);
        let now = Instant::now();
        app.request_git_identity_refresh(now);
        assert!(app.git_identity_refresh_requested);
        assert_eq!(app.git_refresh_deadline(), Some(now));
        app.start_git_status_refresh_if_due(now);
        assert!(app.git_refresh_in_flight);
        assert!(!app.git_identity_refresh_requested);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let event = loop {
            if let Ok(event) = app.event_rx.try_recv() {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "identity worker did not complete"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        match &event {
            AppEvent::GitStatusRefreshed {
                results,
                cache_updates,
            } => {
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].workspace_id, workspace_id);
                assert_eq!(results[0].resolved_identity_cwd, repo);
                assert_eq!(results[0].branch.as_deref(), Some("d2-main"));
                assert!(!cache_updates.is_empty());
            }
            other => panic!("unexpected identity worker event: {other:?}"),
        }
        app.handle_internal_event(event);
        assert!(!app.git_refresh_in_flight);
        assert!(!app.git_identity_refresh_requested);
        assert_eq!(
            app.state.workspaces[0].cached_git_branch.as_deref(),
            Some("d2-main")
        );
        assert!(!app.git_status_cache.is_empty());
        assert_eq!(
            app.git_refresh_deadline(),
            None,
            "one-shot completion leaves no periodic consumer"
        );
        app.start_git_status_refresh_if_due(Instant::now() + GIT_REMOTE_STATUS_REFRESH_INTERVAL);
        assert!(!app.git_refresh_in_flight);
        assert!(matches!(
            app.event_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn m828d2_linked_worktree_names_do_not_create_periodic_git_demand() {
        for custom_name in [None, Some("named-checkout")] {
            let (root, repo) = m828d2_git_repository("linked-name");
            let checkout = root.join("topic");
            m828d2_git_command(
                &repo,
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    "topic",
                    checkout.to_str().unwrap(),
                ],
            );
            assert!(checkout.join(".git").is_file());
            let space = crate::workspace::git_space_metadata(&checkout).unwrap();
            assert!(space.is_linked_worktree);
            let make_workspace = || {
                let mut ws = Workspace::test_new("automatic");
                ws.tabs.clear();
                ws.identity_cwd = checkout.clone();
                ws.custom_name = custom_name.map(str::to_string);
                ws.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
                    key: repo.display().to_string(),
                    label: "repo".into(),
                    repo_root: repo.clone(),
                    checkout_path: checkout.clone(),
                    is_linked_worktree: true,
                });
                ws
            };
            let mut positive = test_app(&crate::config::Config::default());
            positive.state.workspaces.push(make_workspace());
            assert_eq!(
                positive.state.workspaces[0].custom_name.as_deref(),
                custom_name
            );
            assert!(
                positive.state.workspaces[0]
                    .worktree_space()
                    .unwrap()
                    .is_linked_worktree
            );
            assert_eq!(positive.git_refresh_demand(), GitStatusRefreshDemand::ALL);
            assert!(positive.git_refresh_deadline().is_some());

            let input = "[ui.sidebar.spaces]\nrows = [[\"workspace\"]]\n";
            assert!(input.parse::<toml::Value>().is_ok());
            let config: crate::config::Config = toml::from_str(input).unwrap();
            let mut app = test_app(&config);
            app.state.workspaces.push(make_workspace());
            assert_eq!(app.state.workspaces[0].identity_cwd, checkout);
            assert_eq!(app.state.workspaces[0].custom_name.as_deref(), custom_name);
            assert!(
                app.state.workspaces[0]
                    .worktree_space()
                    .unwrap()
                    .is_linked_worktree
            );
            assert_eq!(
                app.git_refresh_deadline(),
                None,
                "linked name {custom_name:?} is not token demand"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn git_refresh_deduplicates_workspaces_with_same_cache_key() {
        let repo =
            std::env::temp_dir().join(format!("zynk-git-refresh-dedupe-{}", std::process::id()));
        let nested = repo.join("nested");
        let other = repo.join("other");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        std::fs::create_dir_all(&other).expect("create other dir");
        let mut command = std::process::Command::new("git");
        crate::workspace::scrub_git_env(&mut command);
        let output = command
            .arg("-C")
            .arg(&repo)
            .arg("init")
            .output()
            .expect("run git init");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            repo.join(".git").is_dir(),
            "fixture init left no .git: {}",
            repo.display()
        );

        let output = refresh_workspace_git_statuses_with_cache_and_demand(
            vec![
                WorkspaceGitRefreshItem {
                    workspace_id: "one".into(),
                    resolved_identity_cwd: nested.clone(),
                    cache_key_hint: None,
                },
                WorkspaceGitRefreshItem {
                    workspace_id: "two".into(),
                    resolved_identity_cwd: other.clone(),
                    cache_key_hint: None,
                },
            ],
            &HashMap::new(),
            GitStatusRefreshDemand::ALL,
        );

        assert_eq!(output.cache_updates.len(), 1);
        assert_eq!(
            output.cache_updates[0].0,
            std::fs::canonicalize(&repo).expect("canonical repo path")
        );
        assert_eq!(output.results.len(), 2);
        assert_eq!(output.results[0].workspace_id, "one");
        assert_eq!(output.results[0].resolved_identity_cwd, nested);
        assert_eq!(output.results[1].workspace_id, "two");
        assert_eq!(output.results[1].resolved_identity_cwd, other);

        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn shared_root_repo_refresh_keeps_workspace_specific_fallback_labels() {
        let cache_key = PathBuf::from("/");
        let cached = GitStatusCacheEntry {
            fingerprint: None,
            retry_after: Some(Instant::now() + std::time::Duration::from_secs(30)),
            dirty_refresh_after: None,
            snapshot: crate::workspace::WorkspaceGitStatusSnapshot {
                auto_label: "/".into(),
                branch: Some("main".into()),
                ahead_behind: None,
                dirty_paths: None,
                space: Some(crate::workspace::GitSpaceMetadata {
                    key: "/.git".into(),
                    checkout_key: "/".into(),
                    repo_name: "repo".into(),
                    repo_root: cache_key.clone(),
                    is_linked_worktree: false,
                }),
            },
        };
        let items = ["alpha", "beta"]
            .into_iter()
            .map(|name| WorkspaceGitRefreshItem {
                workspace_id: name.into(),
                resolved_identity_cwd: cache_key.join(name),
                cache_key_hint: Some(cache_key.clone()),
            })
            .collect();

        let output = refresh_workspace_git_statuses_with_cache_and_demand(
            items,
            &HashMap::from([(cache_key, cached)]),
            GitStatusRefreshDemand::ALL,
        );

        assert_eq!(output.cache_updates.len(), 1);
        assert_eq!(output.results.len(), 2);
        assert_eq!(output.results[0].auto_label, "alpha");
        assert_eq!(output.results[1].auto_label, "beta");
        assert_eq!(output.results[0].branch.as_deref(), Some("main"));
        assert_eq!(output.results[1].branch.as_deref(), Some("main"));
    }

    #[test]
    fn git_refresh_item_collection_does_not_discover_uncached_cwd() {
        let mut app = test_app(&crate::config::Config::default());
        let cwd = std::env::temp_dir().join(format!("zynk-uncached-cwd-{}", std::process::id()));
        let mut ws = Workspace::test_new("test");
        ws.identity_cwd = cwd.clone();
        ws.tabs.clear();
        app.state.workspaces.push(ws);

        let items = app.workspace_git_refresh_items(false);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].resolved_identity_cwd, cwd);
        assert_eq!(items[0].cache_key_hint, None);
    }

    #[test]
    fn git_refresh_item_collection_reuses_matching_cached_key() {
        let mut app = test_app(&crate::config::Config::default());
        let cwd = PathBuf::from("/repo/deep/nested");
        let cache_key = PathBuf::from("/repo");
        let mut ws = Workspace::test_new("test");
        ws.identity_cwd = cwd.clone();
        ws.cached_identity_cwd = cwd;
        ws.cached_git_status_key = cache_key.clone();
        ws.tabs.clear();
        app.state.workspaces.push(ws);

        let items = app.workspace_git_refresh_items(false);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].cache_key_hint, Some(cache_key));
    }

    #[test]
    fn periodic_repo_discovery_ignores_cached_key_hints() {
        let mut app = test_app(&crate::config::Config::default());
        let cwd = PathBuf::from("/repo/deep/nested");
        let mut ws = Workspace::test_new("test");
        ws.identity_cwd = cwd.clone();
        ws.cached_identity_cwd = cwd;
        ws.cached_git_status_key = PathBuf::from("/repo");
        ws.tabs.clear();
        app.state.workspaces.push(ws);

        let items = app.workspace_git_refresh_items(true);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].cache_key_hint, None);
        let cache_key = items[0].resolved_identity_cwd.clone();
        let cached = GitStatusCacheEntry {
            fingerprint: None,
            retry_after: None,
            dirty_refresh_after: None,
            snapshot: crate::workspace::WorkspaceGitStatusSnapshot {
                auto_label: "stale".into(),
                branch: None,
                ahead_behind: None,
                dirty_paths: None,
                space: None,
            },
        };
        let jobs = deduplicate_git_refresh_items(items, &HashMap::from([(cache_key, cached)]));
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cached, None);
    }

    #[test]
    fn any_reconciliation_target_invalidates_the_shared_cached_job() {
        let root = std::env::var_os("ZYNK_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("zynk-reconcile-dedup-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let mut command = std::process::Command::new("git");
        crate::workspace::scrub_git_env(&mut command);
        let output = command.arg("-C").arg(&root).arg("init").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(root.join(".git").is_dir());
        let (_, cached) = crate::workspace::git_status_snapshot_for_cwd_with_demand(
            &root,
            None,
            GitStatusRefreshDemand::ALL,
        );
        let cached = cached.unwrap();
        for hints in [[true, false], [false, true], [true, true]] {
            let items = hints
                .into_iter()
                .enumerate()
                .map(|(idx, hinted)| WorkspaceGitRefreshItem {
                    workspace_id: format!("workspace-{idx}"),
                    resolved_identity_cwd: root.clone(),
                    cache_key_hint: hinted.then(|| root.clone()),
                })
                .collect();
            let jobs = deduplicate_git_refresh_items(
                items,
                &HashMap::from([(root.clone(), cached.clone())]),
            );
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].targets.len(), 2);
            assert_eq!(
                jobs[0].cached,
                hints.iter().all(|hint| *hint).then(|| cached.clone())
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn headless_deadline_can_suppress_git_refresh_timer() {
        let mut app = test_app(&crate::config::Config::default());
        app.state.workspaces.push(Workspace::test_new("test"));
        let now = Instant::now();
        app.last_git_remote_status_refresh = now - GIT_REMOTE_STATUS_REFRESH_INTERVAL;

        assert_eq!(
            app.next_headless_loop_deadline_with_git_refresh(now, false, false),
            None
        );
        assert_eq!(
            app.next_headless_loop_deadline_with_git_refresh(now, false, true),
            Some(now)
        );
    }

    #[test]
    fn explicit_git_refresh_invalidates_cached_non_git_results() {
        let mut app = test_app(&crate::config::Config::default());
        let cwd = std::env::temp_dir().join(format!("zynk-git-miss-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (_, entry) = crate::workspace::git_status_snapshot_for_cwd_with_demand(
            &cwd,
            None,
            GitStatusRefreshDemand::ALL,
        );
        app.git_status_cache
            .insert(cwd.clone(), entry.expect("non-Git cache entry"));

        app.mark_git_status_refresh_due(Instant::now());

        assert!(app.git_status_cache.is_empty());
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn git_refresh_due_request_survives_in_flight_refresh() {
        let mut app = test_app(&crate::config::Config::default());
        let now = Instant::now();
        app.git_refresh_in_flight = true;

        app.mark_git_status_refresh_due(now);
        assert!(app.git_refresh_due_after_in_flight);

        app.handle_internal_event(AppEvent::GitStatusRefreshed {
            results: Vec::new(),
            cache_updates: Vec::new(),
        });

        assert!(!app.git_refresh_in_flight);
        assert!(!app.git_refresh_due_after_in_flight);
        assert_eq!(app.git_refresh_deadline(), None);

        app.state.workspaces.push(Workspace::test_new("test"));
        let deadline = app
            .git_refresh_deadline()
            .expect("refresh should be due once a workspace exists");
        assert!(deadline <= Instant::now());
    }

    #[test]
    fn dirty_pipe_timeout_emits_completion_and_clears_global_in_flight() {
        let fixture = crate::workspace::DirtyPipeFixture::new("escaped");
        let mut app = test_app(&crate::config::Config::default());
        let mut workspace = Workspace::test_new("dirty-pipe-worker");
        workspace.tabs.clear();
        workspace.identity_cwd = fixture.repo.clone();
        app.state.workspaces.push(workspace);
        let now = Instant::now();
        app.mark_git_status_refresh_due(now);

        let started = Instant::now();
        app.start_git_status_refresh_if_due(now);
        assert!(app.git_refresh_in_flight);
        let outer_deadline = started + std::time::Duration::from_secs(3);
        let event = loop {
            assert!(
                Instant::now() < outer_deadline,
                "dirty pipe worker never emitted completion"
            );
            if let Ok(event) = app.event_rx.try_recv() {
                if matches!(event, AppEvent::GitStatusRefreshed { .. }) {
                    break event;
                }
                app.handle_internal_event(event);
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        let elapsed = started.elapsed();
        let escaped_descendant_alive = fixture.descendant_alive();
        app.handle_internal_event(event);

        assert!(
            elapsed <= std::time::Duration::from_millis(1_000),
            "global Git worker exceeded dirty deadline plus cleanup grace: {elapsed:?}"
        );
        assert!(
            escaped_descendant_alive,
            "escaped descendant was not alive after completion: direct={:?} escaped={:?} elapsed={elapsed:?} calls={:?}",
            fixture.direct_pid(), fixture.descendant_pid(), fixture.git_calls()
        );
        assert!(
            !app.git_refresh_in_flight,
            "GitStatusRefreshed handling must clear the global in-flight flag"
        );
        assert_eq!(app.state.workspaces[0].git_dirty_paths(), None);
    }

    #[test]
    fn git_refresh_items_use_cwd_cache_key_for_non_git_cwd() {
        let mut app = super::super::App::new(
            &crate::config::Config::default(),
            true,
            None,
            tokio::sync::mpsc::unbounded_channel().1,
            crate::api::EventHub::default(),
        );
        let cwd = std::env::temp_dir().join(format!("zynk-non-git-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).expect("create temp cwd");
        let mut ws = Workspace::test_new("test");
        ws.identity_cwd = cwd.clone();
        ws.tabs.clear();
        app.state.workspaces.push(ws);

        let items = app.workspace_git_refresh_items(false);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].resolved_identity_cwd, cwd);
        assert_eq!(items[0].cache_key_hint, None);
        let jobs = deduplicate_git_refresh_items(items, &HashMap::new());
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].cache_key, cwd);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[test]
    fn fixed_sidebar_refresh_keeps_branch_and_ahead_behind() {
        let mut app = test_app(&crate::config::Config::default());
        app.state.workspaces.push(Workspace::test_new("test"));

        assert_eq!(app.git_refresh_demand(), GitStatusRefreshDemand::ALL);
        assert!(app.git_refresh_deadline().is_some());
        app.request_git_identity_refresh(Instant::now());
        assert!(app.git_identity_refresh_requested);
    }

    fn test_app(config: &crate::config::Config) -> super::super::App {
        super::super::App::new(
            config,
            true,
            None,
            tokio::sync::mpsc::unbounded_channel().1,
            crate::api::EventHub::default(),
        )
    }
}
