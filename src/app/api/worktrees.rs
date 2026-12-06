// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::path::{Path, PathBuf};

use crate::api::schema::{EventData, EventEnvelope, EventKind, WorktreeInfo, WorktreeSourceInfo};
#[cfg(test)]
use crate::api::schema::{ResponseResult, WorktreeListParams, WorktreeOpenParams};
use crate::app::App;

mod deferred;
mod reads;
pub(crate) use reads::WorktreeReadResult;

#[derive(Debug)]
struct ApiFailure {
    code: &'static str,
    message: String,
}

impl ApiFailure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn absolute_user_path(path: &str) -> Result<PathBuf, ApiFailure> {
    let path = crate::worktree::expand_tilde_path(path);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(ApiFailure::new(
            "invalid_request",
            "worktree path must be absolute",
        ))
    }
}

#[derive(Debug)]
struct WorktreeSource {
    workspace_idx: Option<usize>,
    source_checkout_path: PathBuf,
    source_repo_root: PathBuf,
    repo_key: String,
    repo_name: String,
}

impl App {
    #[cfg(test)]
    pub(super) fn handle_worktree_list(
        &mut self,
        id: String,
        params: WorktreeListParams,
    ) -> String {
        self.run_worktree_read_for_test(id, crate::api::schema::Method::WorktreeList(params))
    }

    #[cfg(test)]
    pub(super) fn handle_worktree_open(
        &mut self,
        id: String,
        params: WorktreeOpenParams,
    ) -> String {
        self.run_worktree_read_for_test(id, crate::api::schema::Method::WorktreeOpen(params))
    }

    #[cfg(test)]
    fn run_worktree_read_for_test(
        &mut self,
        id: String,
        method: crate::api::schema::Method,
    ) -> String {
        let (respond_to, response) = std::sync::mpsc::channel();
        self.start_api_worktree_read(crate::api::schema::Request { id, method }, respond_to);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Ok(response) = response.try_recv() {
                return response;
            }
            if let Ok(event) = self.event_rx.try_recv() {
                self.handle_internal_event(event);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worktree read did not complete"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn resolve_worktree_source(
        &mut self,
        workspace_id: Option<String>,
        cwd: Option<String>,
    ) -> Result<WorktreeSource, ApiFailure> {
        if workspace_id.is_some() && cwd.is_some() {
            return Err(ApiFailure::new(
                "invalid_request",
                "only one of workspace_id or cwd may be supplied",
            ));
        }

        if let Some(workspace_id) = workspace_id {
            let Some(ws_idx) = self.parse_workspace_id(&workspace_id) else {
                return Err(ApiFailure::new(
                    "workspace_not_found",
                    format!("workspace {workspace_id} not found"),
                ));
            };
            return self.worktree_source_from_workspace(ws_idx);
        }

        if let Some(cwd) = cwd {
            let path = absolute_user_path(&cwd)?;
            let space = crate::workspace::git_space_metadata(&path).ok_or_else(|| {
                ApiFailure::new(
                    "not_git_worktree",
                    "Zynk worktree actions require a path inside a Git work tree",
                )
            })?;
            if space.is_linked_worktree {
                return Err(ApiFailure::new(
                    "linked_worktree_source",
                    "New and open worktree actions start from the repo parent workspace.",
                ));
            }
            let source = WorktreeSource {
                workspace_idx: self.find_parent_workspace_for_space(&space),
                source_checkout_path: space.repo_root.clone(),
                source_repo_root: space.repo_root,
                repo_key: space.key,
                repo_name: space.repo_name,
            };
            return Ok(source);
        }

        let Some(ws_idx) = self.state.active.or_else(|| {
            self.state
                .workspaces
                .get(self.state.selected)
                .map(|_| self.state.selected)
        }) else {
            return Err(ApiFailure::new(
                "invalid_request",
                "workspace_id or cwd is required when no workspace is active",
            ));
        };
        self.worktree_source_from_workspace(ws_idx)
    }

    fn worktree_source_from_workspace(&self, ws_idx: usize) -> Result<WorktreeSource, ApiFailure> {
        let Some(ws) = self.state.workspaces.get(ws_idx) else {
            return Err(ApiFailure::new(
                "workspace_not_found",
                "workspace not found",
            ));
        };
        if let Some(membership) = ws.worktree_space() {
            if membership.is_linked_worktree {
                return Err(ApiFailure::new(
                    "linked_worktree_source",
                    "New and open worktree actions start from the repo parent workspace.",
                ));
            }
            return Ok(WorktreeSource {
                workspace_idx: Some(ws_idx),
                source_checkout_path: membership.checkout_path.clone(),
                source_repo_root: membership.repo_root.clone(),
                repo_key: membership.key.clone(),
                repo_name: membership.label.clone(),
            });
        }

        let git_space = ws.git_space().cloned().or_else(|| {
            ws.resolved_identity_cwd_from(&self.state.terminals, &self.terminal_runtimes)
                .as_deref()
                .and_then(crate::workspace::git_space_metadata)
        });
        let Some(space) = git_space else {
            return Err(ApiFailure::new(
                "not_git_worktree",
                "Zynk worktree actions require a workspace inside a Git work tree",
            ));
        };
        if space.is_linked_worktree {
            return Err(ApiFailure::new(
                "linked_worktree_source",
                "New and open worktree actions start from the repo parent workspace.",
            ));
        }
        Ok(WorktreeSource {
            workspace_idx: Some(ws_idx),
            source_checkout_path: space.repo_root.clone(),
            source_repo_root: space.repo_root,
            repo_key: space.key,
            repo_name: space.repo_name,
        })
    }

    fn ensure_source_parent_membership(
        &mut self,
        source: &mut WorktreeSource,
        emit_created_event: bool,
    ) -> Result<bool, ApiFailure> {
        self.ensure_source_parent_membership_with_identity(source, emit_created_event, None)
    }

    fn ensure_source_parent_membership_with_identity(
        &mut self,
        source: &mut WorktreeSource,
        emit_created_event: bool,
        identity: Option<crate::workspace::WorkspaceGitIdentity>,
    ) -> Result<bool, ApiFailure> {
        if source.workspace_idx.is_none() {
            source.workspace_idx = self.find_parent_workspace_by_key(&source.repo_key);
        }
        let mut created_parent = false;
        if source.workspace_idx.is_none() {
            let ws_idx = self
                .create_workspace_with_git_identity(
                    source.source_checkout_path.clone(),
                    false,
                    identity,
                )
                .map_err(|err| ApiFailure::new("worktree_open_failed", err.to_string()))?;
            source.workspace_idx = Some(ws_idx);
            created_parent = true;
        }
        if let Some(ws_idx) = source.workspace_idx {
            let membership =
                worktree_membership(source, source.source_checkout_path.clone(), false);
            self.set_worktree_membership(ws_idx, membership, !created_parent);
            if created_parent && emit_created_event {
                self.emit_workspace_open_events(ws_idx);
            }
        }
        Ok(created_parent)
    }

    fn find_parent_workspace_for_space(
        &self,
        space: &crate::workspace::GitSpaceMetadata,
    ) -> Option<usize> {
        self.find_parent_workspace_by_key(&space.key)
            .or_else(|| self.open_workspace_idx_for_checkout(&space.repo_root))
    }

    fn find_parent_workspace_by_key(&self, repo_key: &str) -> Option<usize> {
        self.state.workspaces.iter().position(|ws| {
            ws.worktree_space()
                .is_some_and(|space| space.key == repo_key && !space.is_linked_worktree)
                || ws
                    .git_space()
                    .is_some_and(|space| space.key == repo_key && !space.is_linked_worktree)
        })
    }

    fn mark_worktree_membership(
        &mut self,
        source: &WorktreeSource,
        target_ws_idx: usize,
        target_path: PathBuf,
        target_is_linked_worktree: bool,
        emit_update: bool,
    ) {
        let membership = worktree_membership(source, target_path, target_is_linked_worktree);
        self.set_worktree_membership(target_ws_idx, membership, emit_update);
    }

    fn set_worktree_membership(
        &mut self,
        ws_idx: usize,
        membership: crate::workspace::WorktreeSpaceMembership,
        emit_update: bool,
    ) {
        let changed = if let Some(workspace) = self.state.workspaces.get_mut(ws_idx) {
            if workspace.worktree_space.as_ref() == Some(&membership) {
                false
            } else {
                workspace.worktree_space = Some(membership);
                true
            }
        } else {
            false
        };
        if changed {
            self.state.mark_session_dirty();
            if emit_update {
                self.emit_workspace_updated(ws_idx);
            }
        }
    }

    fn worktree_source_info(&self, source: &WorktreeSource) -> WorktreeSourceInfo {
        WorktreeSourceInfo {
            repo_key: source.repo_key.clone(),
            repo_name: source.repo_name.clone(),
            repo_root: source.source_repo_root.display().to_string(),
            source_checkout_path: source.source_checkout_path.display().to_string(),
            source_workspace_id: source
                .workspace_idx
                .map(|idx| self.public_workspace_id(idx)),
        }
    }

    fn worktree_info_for_checkout(
        &self,
        source: &WorktreeSource,
        ws_idx: usize,
    ) -> Option<WorktreeInfo> {
        let membership = self.state.workspaces.get(ws_idx)?.worktree_space()?;
        let branch = crate::workspace::git_branch(&membership.checkout_path);
        let is_detached = branch.is_none();
        Some(WorktreeInfo {
            path: membership.checkout_path.display().to_string(),
            branch,
            is_bare: false,
            is_detached,
            is_prunable: false,
            is_linked_worktree: membership.is_linked_worktree,
            open_workspace_id: Some(self.public_workspace_id(ws_idx)),
            label: source.repo_name.clone(),
        })
    }

    fn open_workspace_idx_for_checkout(&self, checkout_path: &Path) -> Option<usize> {
        let canonical_checkout = crate::worktree::canonical_or_original(checkout_path);
        let checkout_key = canonical_checkout.display().to_string();
        self.state.workspaces.iter().position(|ws| {
            if ws.worktree_space().is_some_and(|space| {
                crate::worktree::canonical_or_original(&space.checkout_path) == canonical_checkout
            }) {
                return true;
            }

            let git_space = ws.git_space().cloned().or_else(|| {
                ws.resolved_identity_cwd_from(&self.state.terminals, &self.terminal_runtimes)
                    .as_deref()
                    .and_then(crate::workspace::git_space_metadata)
            });
            if git_space
                .as_ref()
                .is_some_and(|metadata| metadata.checkout_key == checkout_key)
            {
                return true;
            }

            ws.resolved_identity_cwd_from(&self.state.terminals, &self.terminal_runtimes)
                .as_deref()
                .is_some_and(|cwd| {
                    crate::worktree::canonical_or_original(cwd) == canonical_checkout
                })
        })
    }

    pub(crate) fn emit_workspace_open_events(&mut self, ws_idx: usize) {
        let workspace_info = self.workspace_info(ws_idx);
        let Some(tab) = self.tab_info(ws_idx, 0) else {
            return;
        };
        let Some(root_pane) = self.root_pane_info(ws_idx, 0) else {
            return;
        };
        self.emit_event(EventEnvelope {
            event: EventKind::WorkspaceCreated,
            data: EventData::WorkspaceCreated {
                workspace: workspace_info,
            },
        });
        self.emit_event(EventEnvelope {
            event: EventKind::TabCreated,
            data: EventData::TabCreated { tab },
        });
        self.emit_event(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane: root_pane },
        });
        self.emit_layout_updated_event(ws_idx, 0);
    }

    /// Emit `TabCreated` + `PaneCreated` and a layout update for a tab added to an
    /// existing workspace (no `WorkspaceCreated`, unlike `emit_workspace_open_events`).
    pub(crate) fn emit_tab_created_events(&mut self, ws_idx: usize, tab_idx: usize) {
        let Some(tab) = self.tab_info(ws_idx, tab_idx) else {
            return;
        };
        let Some(root_pane) = self.root_pane_info(ws_idx, tab_idx) else {
            return;
        };
        self.emit_event(EventEnvelope {
            event: EventKind::TabCreated,
            data: EventData::TabCreated { tab },
        });
        self.emit_event(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane: root_pane },
        });
        self.emit_layout_updated_event(ws_idx, tab_idx);
    }

    fn emit_workspace_updated(&mut self, ws_idx: usize) {
        self.emit_event(EventEnvelope {
            event: EventKind::WorkspaceUpdated,
            data: EventData::WorkspaceUpdated {
                workspace: self.workspace_info(ws_idx),
            },
        });
    }
}

fn find_worktree_entry(
    entries: Vec<crate::worktree::ExistingWorktree>,
    path: Option<String>,
    branch: Option<String>,
) -> Result<crate::worktree::ExistingWorktree, ApiFailure> {
    if let Some(path) = path {
        let expected = crate::worktree::canonical_or_original(&absolute_user_path(&path)?);
        entries
            .into_iter()
            .find(|entry| crate::worktree::canonical_or_original(&entry.path) == expected)
            .ok_or_else(|| ApiFailure::new("worktree_not_found", "worktree path not found"))
    } else if let Some(branch) = branch {
        let mut matches = entries.into_iter().filter(|entry| {
            !entry.is_bare
                && !entry.is_prunable
                && !entry.is_detached
                && entry.branch.as_deref() == Some(branch.as_str())
        });
        let first = matches
            .next()
            .ok_or_else(|| ApiFailure::new("worktree_not_found", "worktree branch not found"))?;
        if matches.next().is_some() {
            Err(ApiFailure::new(
                "ambiguous_worktree_branch",
                "multiple worktrees matched branch",
            ))
        } else {
            Ok(first)
        }
    } else {
        Err(ApiFailure::new(
            "invalid_request",
            "exactly one of path or branch is required",
        ))
    }
}

fn worktree_source_from_space(
    space: crate::workspace::GitSpaceMetadata,
    workspace_idx: Option<usize>,
    allow_linked: bool,
) -> WorktreeSource {
    let source_checkout_path = if allow_linked {
        parent_checkout_path_for_space(&space)
    } else {
        space.repo_root.clone()
    };
    WorktreeSource {
        workspace_idx,
        source_checkout_path: source_checkout_path.clone(),
        source_repo_root: source_checkout_path,
        repo_key: space.key,
        repo_name: space.repo_name,
    }
}

fn parent_checkout_path_for_space(space: &crate::workspace::GitSpaceMetadata) -> PathBuf {
    if !space.is_linked_worktree {
        return space.repo_root.clone();
    }

    crate::worktree::list_existing_worktrees(&space.repo_root)
        .ok()
        .and_then(|entries| {
            entries.into_iter().find_map(|entry| {
                let entry_space = crate::workspace::git_space_metadata(&entry.path)?;
                if entry_space.key == space.key && !entry_space.is_linked_worktree {
                    Some(entry_space.repo_root)
                } else {
                    None
                }
            })
        })
        .unwrap_or_else(|| space.repo_root.clone())
}

fn worktree_membership(
    source: &WorktreeSource,
    checkout_path: PathBuf,
    is_linked_worktree: bool,
) -> crate::workspace::WorktreeSpaceMembership {
    crate::workspace::WorktreeSpaceMembership {
        key: source.repo_key.clone(),
        label: source.repo_name.clone(),
        repo_root: source.source_repo_root.clone(),
        checkout_path,
        is_linked_worktree,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::api::schema::{
        ErrorResponse, Request, SuccessResponse, WorktreeCreateParams, WorktreeRemoveParams,
    };
    use crate::events::{
        ApiWorktreeAddRequest, ApiWorktreeRemoveRequest, AppEvent, WorktreeAddResult,
        WorktreeRemoveResult,
    };
    use crate::{config::Config, workspace::Workspace};

    fn unique_temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("zynk-{name}-{}-{nanos}", std::process::id()))
    }

    fn wait_for_app_event(app: &mut App) -> AppEvent {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Ok(event) = app.event_rx.try_recv() {
                return event;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for app event"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn response_channel() -> (
        std::sync::mpsc::Sender<String>,
        std::sync::mpsc::Receiver<String>,
    ) {
        std::sync::mpsc::channel()
    }

    /// Drive a deferred worktree request to completion: dispatch it, pump the
    /// single background completion event through `handle_internal_event`, and
    /// return the response delivered on the response channel. Mirrors the
    /// runtime intercept (`handle_deferred_worktree_api_request`).
    fn run_deferred_api_request(app: &mut App, request: Request) -> String {
        let (respond_to, response_rx) = response_channel();
        assert!(app.handle_deferred_worktree_api_request(request, respond_to));
        if let Ok(response) = response_rx.recv_timeout(std::time::Duration::from_millis(50)) {
            return response;
        }

        let event = wait_for_app_event(app);
        app.handle_internal_event(event);
        response_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("deferred API request should respond after completion event")
    }

    /// Fixture git commands must never inherit the caller's git environment. With `GIT_DIR`
    /// exported, `git init` initialises the directory that variable names, leaves
    /// `<fixture>/.git` absent and still exits 0; every later `git -C <fixture> ...` then
    /// silently reads and writes the OUTER repository. Neutralising the global/system config
    /// keeps the host's own git settings out of the fixture as well.
    fn fixture_git_command() -> std::process::Command {
        let mut command = std::process::Command::new("git");
        crate::workspace::scrub_git_env(&mut command);
        command
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let mut command = std::process::Command::new("git");
        scrub_git_env(&mut command);
        let status = command.arg("-C").arg(repo).args(args).status().unwrap();
        assert!(
            status.success(),
            "git command failed: git -C {} {}",
            repo.display(),
            args.join(" ")
        );
    }

    /// Strip every inherited git environment variable that could point a fixture's git command at
    /// ANOTHER repository, and pin the config files it may read.
    ///
    /// The arbiter's reproduction: with `GIT_DIR` inherited, `git init` inside a child directory exits
    /// 0 while leaving `child/.git` ABSENT — git initialises the directory `GIT_DIR` names — and the
    /// `git -C child config …` that follows exits 0 too, writing into the OUTER repository, because
    /// `git config` walks up to the nearest parent repository. Every status code is success, so nothing
    /// in the fixture notices, and a real checkout is left authoring commits as
    /// `Zynk Test <zynk@example.invalid>`. A sanitised caller environment hides this, so a fixture
    /// cannot rely on having one.
    fn scrub_git_env(command: &mut std::process::Command) -> &mut std::process::Command {
        crate::workspace::scrub_git_env(command)
    }

    /// Seed the fixture repository's commit identity, with the write unable to leave the fixture.
    ///
    /// Containment is asserted BEFORE the write — a `git init` that did not take aborts the test rather
    /// than escaping — and the write then names the config file explicitly, which cannot walk up at all.
    fn set_repo_identity(repo: &Path) {
        let dot_git = repo.join(".git");
        assert!(
            dot_git.exists(),
            "fixture repository was not initialised, so a config write would escape into a parent repository: {}",
            repo.display()
        );
        let config_path = if dot_git.is_dir() {
            dot_git.join("config")
        } else {
            // A linked worktree or a submodule: `.git` is a FILE naming the real gitdir.
            let mut command = std::process::Command::new("git");
            scrub_git_env(&mut command);
            let output = command
                .arg("-C")
                .arg(repo)
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "could not resolve the git dir of {}",
                repo.display()
            );
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()).join("config")
        };
        let config_path = config_path.to_string_lossy().into_owned();
        for (key, value) in [
            ("user.email", "zynk@example.invalid"),
            ("user.name", "Zynk Test"),
        ] {
            run_git(repo, &["config", "--file", &config_path, key, value]);
        }
    }

    fn create_committed_repo(name: &str) -> PathBuf {
        let repo = unique_temp_path(name);
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "--quiet"]);
        set_repo_identity(&repo);
        std::fs::write(repo.join("README.md"), "test\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "--quiet", "-m", "initial"]);
        repo
    }

    fn test_app() -> App {
        test_app_with_event_hub(crate::api::EventHub::default())
    }

    fn test_app_with_event_hub(event_hub: crate::api::EventHub) -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(&Config::default(), true, None, api_rx, event_hub)
    }

    fn test_shell() -> &'static str {
        "/usr/bin/true"
    }

    fn app_with_parent(repo: &Path) -> App {
        let mut app = test_app();
        app.state.default_shell = test_shell().into();
        let mut parent = Workspace::test_new("main");
        parent.identity_cwd = repo.to_path_buf();
        app.state.workspaces = vec![parent];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        app
    }

    fn start_source_checkout_read(app: &mut App, repo: &Path) -> std::sync::mpsc::Receiver<String> {
        let (respond_to, response) = response_channel();
        let id = app.state.workspaces[0].id.clone();
        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "a2-read".into(),
                method: crate::api::schema::Method::WorktreeOpen(WorktreeOpenParams {
                    workspace_id: Some(id),
                    path: Some(repo.display().to_string()),
                    focus: true,
                    ..Default::default()
                }),
            },
            respond_to
        ));
        response
    }

    #[test]
    fn a2_worktree_read_completion_reresolves_stable_workspace_ids() {
        let repo = create_committed_repo("a2-read-reorder");
        let mut app = app_with_parent(&repo);
        let source_id = app.state.workspaces[0].id.clone();
        app.state.workspaces.push(Workspace::test_new("unrelated"));
        let unrelated_id = app.state.workspaces[1].id.clone();
        let response = start_source_checkout_read(&mut app, &repo);
        let finished = wait_for_app_event(&mut app);
        app.state.workspaces.swap(0, 1);
        app.state.active = Some(0);
        app.state.selected = 0;
        app.handle_internal_event(finished);
        let success: SuccessResponse = serde_json::from_str(&response.recv().unwrap()).unwrap();
        let ResponseResult::WorktreeOpened {
            workspace,
            already_open,
            ..
        } = success.result
        else {
            panic!("not opened");
        };
        assert_eq!(workspace.workspace_id, source_id);
        assert!(already_open);
        assert_eq!(app.state.active, Some(1));
        assert_eq!(app.state.workspaces[0].id, unrelated_id);
        assert!(app.state.workspaces[0].worktree_space().is_none());
        assert!(app.state.workspaces[1].worktree_space().is_some());
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a2_worktree_add_panic_completes_and_clears_pending() {
        assert_worktree_worker_panic(true);
    }

    #[test]
    fn a2_worktree_remove_panic_completes_and_clears_pending() {
        assert_worktree_worker_panic(false);
    }

    fn assert_worktree_worker_panic(create: bool) {
        let repo = create_committed_repo("a2-worker-panic");
        let checkout = tempfile::tempdir().unwrap();
        let mut app = app_with_parent(&repo);
        let id = app.state.workspaces[0].id.clone();
        app.state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "owned".into(),
            label: "owned".into(),
            repo_root: repo.clone(),
            checkout_path: repo.clone(),
            is_linked_worktree: !create,
        });
        crate::thread_spawn::test_hook::panic_next_worker(&repo);
        let (send, receive) = response_channel();
        let method = if create {
            crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                workspace_id: Some(id),
                branch: Some("panic-fixture".into()),
                path: Some(checkout.path().join("child").display().to_string()),
                ..Default::default()
            })
        } else {
            crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                workspace_id: id,
                force: false,
            })
        };
        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "worker-panic".into(),
                method
            },
            send
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok(event) = app.event_rx.try_recv() {
                app.handle_internal_event(event);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let response = receive.try_recv();
        let pending = !app.pending_api_worktree_creates.is_empty()
            || !app.pending_api_worktree_removes.is_empty()
            || !app.pending_api_worktree_remove_paths.is_empty();
        std::fs::remove_dir_all(repo).unwrap();
        assert!(
            !pending,
            "panic left the worktree operation pending: {response:?}"
        );
        let response: ErrorResponse = serde_json::from_str(&response.unwrap()).unwrap();
        assert_eq!(
            response.error.code,
            if create {
                "worktree_create_failed"
            } else {
                "worktree_remove_failed"
            }
        );
        assert!(response.error.message.contains("panicked"));
    }

    #[tokio::test]
    async fn a2_forced_worktree_remove_spawn_refusal_keeps_the_terminal() {
        let repo = create_committed_repo("a2-force-admission");
        let mut app = app_with_parent(&repo);
        let id = app.state.workspaces[0].id.clone();
        app.state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "owned".into(),
            label: "owned".into(),
            repo_root: repo.clone(),
            checkout_path: repo.clone(),
            is_linked_worktree: true,
        });
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let terminal = app.state.workspaces[0].tabs[0].panes[&pane]
            .attached_terminal_id
            .clone();
        let (runtime, mut input) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(terminal.clone(), runtime);
        crate::thread_spawn::test_hook::fail_next_spawns(1);
        let (send, receive) = response_channel();
        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "force-admission".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: id,
                    force: true
                }),
            },
            send
        ));
        let kept = app.terminal_runtimes.get(&terminal).is_some();
        let open = matches!(
            input.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        );
        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        std::fs::remove_dir_all(repo).unwrap();
        let response: ErrorResponse = serde_json::from_str(&receive.try_recv().unwrap()).unwrap();
        assert_eq!(response.error.code, "worktree_remove_failed");
        assert!(kept && open, "a refused worker must not terminate the pane");
        assert!(app.pending_api_worktree_removes.is_empty());
        assert!(app.pending_api_worktree_remove_paths.is_empty());
    }

    #[test]
    fn a2_worktree_read_ignores_unrelated_workspace_cwd_changes() {
        let repo = create_committed_repo("a2-read-unrelated-cwd");
        let unrelated = tempfile::tempdir().unwrap();
        std::fs::create_dir(unrelated.path().join("before")).unwrap();
        std::fs::create_dir(unrelated.path().join("after")).unwrap();
        for list in [false, true] {
            let mut app = app_with_parent(&repo);
            let mut other = Workspace::test_new("unrelated");
            other.identity_cwd = unrelated.path().join("before");
            let other_terminal = other.tabs[0].panes[&other.tabs[0].root_pane]
                .attached_terminal_id
                .clone();
            app.state.workspaces.push(other);
            app.state.ensure_test_terminals();
            let response = if list {
                let (send, receive) = response_channel();
                let id = app.state.workspaces[0].id.clone();
                assert!(app.handle_deferred_worktree_api_request(
                    Request {
                        id: "a2-read-unrelated".into(),
                        method: crate::api::schema::Method::WorktreeList(
                            crate::api::schema::WorktreeListParams {
                                workspace_id: Some(id),
                                ..Default::default()
                            }
                        ),
                    },
                    send
                ));
                receive
            } else {
                start_source_checkout_read(&mut app, &repo)
            };
            let finished = wait_for_app_event(&mut app);
            app.state.workspaces[1].identity_cwd = unrelated.path().join("after");
            app.state.terminals.get_mut(&other_terminal).unwrap().cwd =
                unrelated.path().join("after");
            app.handle_internal_event(finished);
            let response = finish_read_response(&mut app, response);
            let success: SuccessResponse = serde_json::from_str(&response)
                .unwrap_or_else(|error| panic!("list={list}: {error}: {response}"));
            assert!(matches!(
                success.result,
                ResponseResult::WorktreeList { .. } | ResponseResult::WorktreeOpened { .. }
            ));
            assert_eq!(app.worktree_read_slots.available_permits(), 8);
        }
        std::fs::remove_dir_all(repo).unwrap();
    }

    fn finish_read_response(app: &mut App, response: std::sync::mpsc::Receiver<String>) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match response.try_recv() {
                Ok(value) => return value,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    panic!("worktree response disconnected")
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            if let Ok(event) = app.event_rx.try_recv() {
                app.handle_internal_event(event);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worktree response did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[tokio::test]
    async fn a2_worktree_open_rejects_a_target_candidate_that_moved_away() {
        assert_worktree_open_cwd_match_is_revalidated(false);
    }

    #[tokio::test]
    async fn a2_worktree_open_rejects_a_newly_matching_target_candidate() {
        assert_worktree_open_cwd_match_is_revalidated(true);
    }

    fn assert_worktree_open_cwd_match_is_revalidated(entering: bool) {
        let repo = create_committed_repo("a2-open-cwd-dependency");
        let checkout = unique_temp_path("a2-open-cwd-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "r3-target",
                checkout.to_str().unwrap(),
            ],
        );
        let other = tempfile::tempdir().unwrap();
        let target = std::fs::canonicalize(&checkout).unwrap();
        let unrelated = other.path().canonicalize().unwrap();
        let (before, after) = if entering {
            (&unrelated, &target)
        } else {
            (&target, &unrelated)
        };
        let mut app = app_with_parent(&repo);
        let mut candidate = Workspace::test_new("do-not-relabel");
        candidate.identity_cwd = before.clone();
        let terminal = candidate.tabs[0].panes[&candidate.tabs[0].root_pane]
            .attached_terminal_id
            .clone();
        app.state.workspaces.push(candidate);
        app.state.ensure_test_terminals();
        let source_id = app.state.workspaces[0].id.clone();
        let (send, receive) = response_channel();
        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "held-open-cwd".into(),
                method: crate::api::schema::Method::WorktreeOpen(WorktreeOpenParams {
                    workspace_id: Some(source_id),
                    path: Some(checkout.display().to_string()),
                    label: Some("must-not-apply".into()),
                    focus: true,
                    ..Default::default()
                }),
            },
            send
        ));
        // Hold the completed discovery before it can mutate membership, focus or labels.
        let completed = wait_for_app_event(&mut app);
        app.state.workspaces[1].identity_cwd = after.clone();
        app.state.terminals.get_mut(&terminal).unwrap().cwd = after.clone();
        let before_state = app
            .state
            .workspaces
            .iter()
            .map(|workspace| {
                (
                    workspace.id.clone(),
                    workspace.custom_name.clone(),
                    workspace.worktree_space().cloned(),
                )
            })
            .collect::<Vec<_>>();
        let before_focus = (app.state.active, app.state.selected);
        app.handle_internal_event(completed);
        let response: serde_json::Value =
            serde_json::from_str(&finish_read_response(&mut app, receive)).unwrap();
        let after_state = app
            .state
            .workspaces
            .iter()
            .map(|workspace| {
                (
                    workspace.id.clone(),
                    workspace.custom_name.clone(),
                    workspace.worktree_space().cloned(),
                )
            })
            .collect::<Vec<_>>();
        let after_focus = (app.state.active, app.state.selected);
        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        run_git(
            &repo,
            &["worktree", "remove", "--force", checkout.to_str().unwrap()],
        );
        std::fs::remove_dir_all(repo).unwrap();
        assert_eq!(
            response["error"]["code"], "stale_worktree_operation",
            "{response}"
        );
        assert_eq!(
            after_state, before_state,
            "stale discovery changed membership or label"
        );
        assert_eq!(after_focus, before_focus, "stale discovery changed focus");
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
    }

    #[test]
    fn a2_worktree_match_validation_spawn_refusal_completes_without_mutation() {
        let repo = create_committed_repo("a2-read-match-spawn");
        let unrelated = tempfile::tempdir().unwrap();
        std::fs::create_dir(unrelated.path().join("before")).unwrap();
        std::fs::create_dir(unrelated.path().join("after")).unwrap();
        let mut app = app_with_parent(&repo);
        let mut other = Workspace::test_new("unrelated");
        other.identity_cwd = unrelated.path().join("before");
        let terminal = other.tabs[0].panes[&other.tabs[0].root_pane]
            .attached_terminal_id
            .clone();
        app.state.workspaces.push(other);
        app.state.ensure_test_terminals();
        let response = start_source_checkout_read(&mut app, &repo);
        let completed = wait_for_app_event(&mut app);
        app.state.workspaces[1].identity_cwd = unrelated.path().join("after");
        app.state.terminals.get_mut(&terminal).unwrap().cwd = unrelated.path().join("after");
        crate::thread_spawn::test_hook::fail_next_spawns(1);
        app.handle_internal_event(completed);
        let error: ErrorResponse = serde_json::from_str(&response.try_recv().unwrap()).unwrap();
        assert_eq!(error.error.code, "worktree_list_failed");
        assert!(error
            .error
            .message
            .contains("could not start worktree match validation"));
        assert!(app
            .state
            .workspaces
            .iter()
            .all(|workspace| workspace.worktree_space().is_none()));
        assert_eq!(app.state.active, Some(0));
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a2_worktree_read_rejects_closed_replaced_or_changed_sources() {
        let repo = create_committed_repo("a2-read-stale");
        let facts = |app: &App| {
            app.state
                .workspaces
                .iter()
                .map(|workspace| {
                    (
                        workspace.id.clone(),
                        workspace.identity_cwd.clone(),
                        workspace.worktree_space().cloned(),
                        workspace.git_space().cloned(),
                    )
                })
                .collect::<Vec<_>>()
        };
        for change in ["closed", "replacement", "cwd", "membership", "cache"] {
            let mut app = app_with_parent(&repo);
            let response = start_source_checkout_read(&mut app, &repo);
            let finished = wait_for_app_event(&mut app);
            match change {
                "closed" => app.state.workspaces.clear(),
                "replacement" => {
                    app.state.workspaces[0] = Workspace::test_new("replacement");
                    app.state.workspaces[0].identity_cwd = repo.clone();
                }
                "cwd" => {
                    app.state.workspaces[0].identity_cwd = repo.join("different");
                    for terminal in app.state.terminals.values_mut() {
                        terminal.cwd = repo.join("different");
                    }
                }
                "membership" => {
                    app.state.workspaces[0].worktree_space =
                        Some(crate::workspace::WorktreeSpaceMembership {
                            key: "different".into(),
                            label: "other".into(),
                            repo_root: repo.join("other"),
                            checkout_path: repo.join("other"),
                            is_linked_worktree: false,
                        })
                }
                "cache" => {
                    app.state.workspaces[0].cached_git_space =
                        Some(crate::workspace::GitSpaceMetadata {
                            key: "different".into(),
                            checkout_key: "different".into(),
                            repo_name: "other".into(),
                            repo_root: repo.join("other"),
                            is_linked_worktree: false,
                        })
                }
                _ => unreachable!(),
            }
            let before = facts(&app);
            app.handle_internal_event(finished);
            let response = response.recv().unwrap();
            let error: ErrorResponse = serde_json::from_str(&response)
                .unwrap_or_else(|error| panic!("{change}: {error}: {response}"));
            assert_eq!(error.error.code, "stale_worktree_operation", "{change}");
            assert_eq!(facts(&app), before, "{change}");
            assert_eq!(app.worktree_read_slots.available_permits(), 8);
        }
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a2_worktree_read_spawn_failure_does_not_enqueue_into_full_owner_queue() {
        let mut app = app_with_parent(Path::new("/not-read-on-spawn-failure"));
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        while app
            .event_tx
            .try_send(AppEvent::TerminalBell { pane_id, count: 1 })
            .is_ok()
        {}
        let queued = app.event_rx.len();
        crate::thread_spawn::test_hook::fail_next_spawns(1);
        let response =
            start_source_checkout_read(&mut app, Path::new("/not-read-on-spawn-failure"));
        let error: ErrorResponse = serde_json::from_str(&response.try_recv().unwrap()).unwrap();
        assert_eq!(error.error.code, "worktree_list_failed");
        assert!(error
            .error
            .message
            .contains("could not start worktree discovery"));
        assert_eq!(app.event_rx.len(), queued);
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
        assert!(app.state.workspaces[0].worktree_space().is_none());
    }

    #[test]
    fn a2_worktree_read_panic_completes_and_releases_its_slot() {
        let repo = create_committed_repo("a2-read-panic");
        let mut app = app_with_parent(&repo);
        crate::worktree::test_list_gate::panic_next(&repo);
        let response = start_source_checkout_read(&mut app, &repo);
        let finished = wait_for_app_event(&mut app);
        assert_eq!(app.worktree_read_slots.available_permits(), 7);
        app.handle_internal_event(finished);
        let error: ErrorResponse = serde_json::from_str(&response.recv().unwrap()).unwrap();
        assert_eq!(error.error.code, "worktree_list_failed");
        assert!(error.error.message.contains("panicked"));
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
        assert!(app.state.workspaces[0].worktree_space().is_none());
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a2_worktree_read_admission_is_bounded_and_abandoned_results_release_slots() {
        let repo = create_committed_repo("a2-read-bounded");
        let mut app = app_with_parent(&repo);
        let permits: Vec<_> = (0..8)
            .map(|_| app.worktree_read_slots.clone().try_acquire_owned().unwrap())
            .collect();
        let response = start_source_checkout_read(&mut app, &repo);
        let error: ErrorResponse = serde_json::from_str(&response.try_recv().unwrap()).unwrap();
        assert_eq!(error.error.code, "worktree_busy");
        drop(permits);
        let response = start_source_checkout_read(&mut app, &repo);
        let finished = wait_for_app_event(&mut app);
        assert_eq!(app.worktree_read_slots.available_permits(), 7);
        drop(finished);
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
        assert!(matches!(
            response.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(app.state.workspaces[0].worktree_space().is_none());
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a2_worktree_dialog_cancellation_never_applies_a_late_read() {
        let repo = create_committed_repo("a2-read-cancelled-dialog");
        let mut app = app_with_parent(&repo);
        app.state.mode = crate::app::Mode::Navigate;
        app.open_existing_worktree_dialog(0);
        let finished = wait_for_app_event(&mut app);
        assert!(app.state.worktree_open.is_none());
        app.state.mode = crate::app::Mode::Terminal;
        app.handle_internal_event(finished);
        assert!(app.state.worktree_open.is_none());
        assert!(app.pending_worktree_open.is_none());

        app.open_existing_worktree_dialog(0);
        let finished = wait_for_app_event(&mut app);
        app.handle_internal_event(finished);
        assert!(app.state.worktree_open.is_some());
        app.submit_worktree_open_via_api();
        let finished = wait_for_app_event(&mut app);
        app.handle_worktree_open_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::empty(),
        ));
        app.handle_internal_event(finished);
        assert_eq!(app.state.mode, crate::app::Mode::Terminal);
        assert!(app.state.worktree_open.is_none());
        assert!(app.state.workspaces[0].worktree_space().is_none());
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a2_worktree_read_list_completion_is_render_neutral() {
        let repo = create_committed_repo("a2-read-neutral");
        let mut app = app_with_parent(&repo);
        let (respond_to, response) = response_channel();
        let source_id = app.state.workspaces[0].id.clone();
        app.handle_deferred_worktree_api_request(
            Request {
                id: "read-only".into(),
                method: crate::api::schema::Method::WorktreeList(WorktreeListParams {
                    workspace_id: Some(source_id.clone()),
                    ..Default::default()
                }),
            },
            respond_to,
        );
        let event = wait_for_app_event(&mut app);
        assert!(!app.handle_internal_event_with_render_impact(event));
        let success: SuccessResponse = serde_json::from_str(&response.recv().unwrap()).unwrap();
        let ResponseResult::WorktreeList { source, .. } = success.result else {
            panic!("not listed");
        };
        assert_eq!(source.source_workspace_id, Some(source_id));
        assert!(app.state.workspaces[0].worktree_space().is_none());
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a2_worktree_read_preserves_api_and_picker_membership_precedence() {
        let repo = create_committed_repo("a2-read-membership");
        let checkout = unique_temp_path("a2-read-membership-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "a2-read",
                checkout.to_str().unwrap(),
            ],
        );
        let mut app = app_with_parent(&repo);
        let mut child = Workspace::test_new("child");
        child.identity_cwd = checkout.clone();
        child.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "other".into(),
            label: "other".into(),
            repo_root: repo.clone(),
            checkout_path: repo.join("elsewhere"),
            is_linked_worktree: true,
        });
        let child_id = child.id.clone();
        app.state.workspaces.push(child);
        let request = Request {
            id: "membership".into(),
            method: crate::api::schema::Method::WorktreeList(WorktreeListParams {
                workspace_id: Some(app.state.workspaces[0].id.clone()),
                ..Default::default()
            }),
        };
        let success: SuccessResponse =
            serde_json::from_str(&run_deferred_api_request(&mut app, request)).unwrap();
        let ResponseResult::WorktreeList { worktrees, .. } = success.result else {
            panic!("not listed");
        };
        let path = checkout.display().to_string();
        assert_eq!(
            worktrees
                .iter()
                .find(|worktree| worktree.path == path)
                .unwrap()
                .open_workspace_id
                .as_ref(),
            Some(&child_id)
        );

        app.open_existing_worktree_dialog(0);
        let event = wait_for_app_event(&mut app);
        app.handle_internal_event(event);
        let picker = app.state.worktree_open.as_ref().unwrap();
        assert_eq!(
            picker
                .entries
                .iter()
                .find(|entry| entry.path == checkout)
                .unwrap()
                .already_open_ws_idx,
            None
        );
        run_git(
            &repo,
            &["worktree", "remove", "--force", checkout.to_str().unwrap()],
        );
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn a2_worktree_dialog_keeps_the_linked_cache_refusal() {
        let repo = create_committed_repo("a2-read-linked-cache");
        let mut app = app_with_parent(&repo);
        let mut space = crate::workspace::git_space_metadata(&repo).unwrap();
        app.state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: space.key.clone(),
            label: space.repo_name.clone(),
            repo_root: repo.clone(),
            checkout_path: repo.clone(),
            is_linked_worktree: false,
        });
        space.is_linked_worktree = true;
        app.state.workspaces[0].cached_git_space = Some(space);
        app.open_existing_worktree_dialog(0);
        let event = wait_for_app_event(&mut app);
        app.handle_internal_event(event);
        assert!(app.state.worktree_open.is_none());
        assert_eq!(
            app.state.config_diagnostic.as_deref(),
            Some("New and open worktree actions start from the repo parent workspace.")
        );
        assert_eq!(app.worktree_read_slots.available_permits(), 8);
        std::fs::remove_dir_all(repo).unwrap();
    }

    #[tokio::test]
    async fn api_worktree_create_opens_workspace_and_marks_membership() {
        let repo = create_committed_repo("api-worktree-create-repo");
        let worktree_root = unique_temp_path("api-worktree-create-root");
        let mut app = app_with_parent(&repo);
        app.state.worktree_directory = worktree_root.clone();
        let workspace_id = app.state.workspaces[0].id.clone();

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                    workspace_id: Some(workspace_id),
                    branch: Some("worktree/api-create".into()),
                    ..WorktreeCreateParams::default()
                }),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorktreeCreated {
            workspace,
            tab,
            root_pane,
            worktree,
        } = success.result
        else {
            panic!("expected worktree_created response");
        };
        assert_eq!(tab.workspace_id, workspace.workspace_id);
        assert_eq!(root_pane.workspace_id, workspace.workspace_id);
        assert_eq!(worktree.branch.as_deref(), Some("worktree/api-create"));
        assert!(Path::new(&worktree.path).join("README.md").exists());
        assert_eq!(app.state.workspaces.len(), 2);
        assert!(
            !app.state.workspaces[0]
                .worktree_space()
                .unwrap()
                .is_linked_worktree
        );
        assert!(
            app.state.workspaces[1]
                .worktree_space()
                .unwrap()
                .is_linked_worktree
        );
        assert!(workspace.worktree.unwrap().is_linked_worktree);

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        let remove =
            crate::worktree::build_worktree_remove_command(&repo, Path::new(&worktree.path), false);
        crate::worktree::run_worktree_command(&remove).unwrap();
        let _ = std::fs::remove_dir_all(worktree_root);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[tokio::test]
    async fn deferred_api_worktree_create_checks_out_existing_branch() {
        // upstream 89ca3ba: the deferred API create path must check out an EXISTING
        // local branch (git worktree add <path> <branch>) rather than always passing -b.
        let repo = create_committed_repo("api-worktree-create-existing-branch-repo");
        let worktree_root = unique_temp_path("api-worktree-create-existing-branch-root");
        let branch = "foo";
        run_git(&repo, &["branch", branch]);
        let mut app = app_with_parent(&repo);
        app.state.worktree_directory = worktree_root.clone();
        let workspace_id = app.state.workspaces[0].id.clone();

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                    workspace_id: Some(workspace_id),
                    branch: Some(branch.into()),
                    ..WorktreeCreateParams::default()
                }),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorktreeCreated { worktree, .. } = success.result else {
            panic!("expected worktree_created response");
        };
        assert_eq!(worktree.branch.as_deref(), Some(branch));
        let checkout = Path::new(&worktree.path);
        assert!(checkout.join("README.md").exists());
        let current = fixture_git_command()
            .arg("-C")
            .arg(checkout)
            .args(["branch", "--show-current"])
            .output()
            .unwrap();
        assert!(current.status.success());
        assert_eq!(String::from_utf8(current.stdout).unwrap().trim(), branch);
        assert!(app.pending_api_worktree_creates.is_empty());

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        let remove = crate::worktree::build_worktree_remove_command(&repo, checkout, false);
        crate::worktree::run_worktree_command(&remove).unwrap();
        let _ = std::fs::remove_dir_all(worktree_root);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[tokio::test]
    async fn api_worktree_create_from_cwd_emits_parent_with_membership() {
        let repo = create_committed_repo("api-worktree-create-cwd-repo");
        let worktree_root = unique_temp_path("api-worktree-create-cwd-root");
        let event_hub = crate::api::EventHub::default();
        let mut app = test_app_with_event_hub(event_hub.clone());
        app.state.worktree_directory = worktree_root.clone();
        app.state.default_shell = test_shell().into();

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                    cwd: Some(repo.display().to_string()),
                    branch: Some("worktree/api-create-cwd".into()),
                    ..WorktreeCreateParams::default()
                }),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorktreeCreated { worktree, .. } = success.result else {
            panic!("expected worktree_created response");
        };

        let events = event_hub.events_after(0);
        let parent_created = events
            .iter()
            .filter_map(|(_, event)| match &event.data {
                EventData::WorkspaceCreated { workspace } => Some(workspace),
                _ => None,
            })
            .find(|workspace| {
                workspace
                    .worktree
                    .as_ref()
                    .is_some_and(|worktree| !worktree.is_linked_worktree)
            });
        assert!(
            parent_created.is_some(),
            "auto-created parent workspace event should include parent worktree membership"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        let remove =
            crate::worktree::build_worktree_remove_command(&repo, Path::new(&worktree.path), false);
        crate::worktree::run_worktree_command(&remove).unwrap();
        let _ = std::fs::remove_dir_all(worktree_root);
        let _ = std::fs::remove_dir_all(repo);
    }

    // Port upstream d74ba8c: the UI-driven create flows must emit the same
    // workspace/tab/pane plugin lifecycle events the socket API flows already emit.
    #[tokio::test]
    async fn ui_create_workspace_and_tab_emit_plugin_lifecycle_events() {
        let event_hub = crate::api::EventHub::default();
        let mut app = test_app_with_event_hub(event_hub.clone());
        app.state.default_shell = test_shell().into();
        app.state.mode = crate::app::Mode::Navigate;

        // UI new-workspace flow emits WorkspaceCreated + TabCreated + PaneCreated.
        app.create_workspace();
        let after_workspace = event_hub.events_after(0);
        assert!(
            after_workspace
                .iter()
                .any(|(_, e)| matches!(e.data, EventData::WorkspaceCreated { .. })),
            "ui create_workspace should emit WorkspaceCreated"
        );
        assert!(
            after_workspace
                .iter()
                .any(|(_, e)| matches!(e.data, EventData::TabCreated { .. })),
            "ui create_workspace should emit TabCreated"
        );
        assert!(
            after_workspace
                .iter()
                .any(|(_, e)| matches!(e.data, EventData::PaneCreated { .. })),
            "ui create_workspace should emit PaneCreated"
        );
        assert_eq!(
            after_workspace.last().unwrap().1.data,
            EventData::LayoutUpdated {
                layout: app.pane_layout_snapshot(0, 0).unwrap(),
            }
        );
        assert_eq!(
            after_workspace
                .iter()
                .map(|(_, e)| e.event)
                .collect::<Vec<_>>(),
            vec![
                EventKind::WorkspaceCreated,
                EventKind::TabCreated,
                EventKind::PaneCreated,
                EventKind::LayoutUpdated,
            ]
        );

        // UI new-tab flow on the existing workspace emits TabCreated + PaneCreated,
        // and NOT a second WorkspaceCreated.
        let baseline = event_hub.current_sequence();
        app.create_tab();
        let after_tab = event_hub.events_after(baseline);
        assert!(
            after_tab
                .iter()
                .any(|(_, e)| matches!(e.data, EventData::TabCreated { .. })),
            "ui create_tab should emit TabCreated"
        );
        assert!(
            after_tab
                .iter()
                .any(|(_, e)| matches!(e.data, EventData::PaneCreated { .. })),
            "ui create_tab should emit PaneCreated"
        );
        assert!(
            !after_tab
                .iter()
                .any(|(_, e)| matches!(e.data, EventData::WorkspaceCreated { .. })),
            "ui create_tab on an existing workspace should not emit WorkspaceCreated"
        );
        assert_eq!(
            after_tab.last().unwrap().1.data,
            EventData::LayoutUpdated {
                layout: app.pane_layout_snapshot(0, 1).unwrap(),
            }
        );
        assert_eq!(
            after_tab.iter().map(|(_, e)| e.event).collect::<Vec<_>>(),
            vec![
                EventKind::TabCreated,
                EventKind::PaneCreated,
                EventKind::LayoutUpdated,
            ]
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[test]
    fn invalid_worktree_create_from_cwd_does_not_create_parent_workspace() {
        let repo = create_committed_repo("api-worktree-create-invalid-cwd-repo");
        let mut app = test_app();

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                    cwd: Some(repo.display().to_string()),
                    branch: Some("   ".into()),
                    ..WorktreeCreateParams::default()
                }),
            },
        );

        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "invalid_request");
        assert!(app.state.workspaces.is_empty());
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn invalid_worktree_open_from_cwd_does_not_create_parent_workspace() {
        let repo = create_committed_repo("api-worktree-open-invalid-cwd-repo");
        let mut app = test_app();

        let response = app.handle_api_request(Request {
            id: "req".into(),
            method: crate::api::schema::Method::WorktreeOpen(WorktreeOpenParams {
                cwd: Some(repo.display().to_string()),
                path: Some("/tmp/one".into()),
                branch: Some("worktree/one".into()),
                ..WorktreeOpenParams::default()
            }),
        });

        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "invalid_request");
        assert!(app.state.workspaces.is_empty());
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn raw_api_worktree_create_rejects_relative_path_override() {
        let repo = create_committed_repo("api-worktree-relative-path-repo");
        let mut app = app_with_parent(&repo);
        let workspace_id = app.state.workspaces[0].id.clone();

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                    workspace_id: Some(workspace_id),
                    branch: Some("worktree/relative".into()),
                    path: Some("relative-checkout".into()),
                    ..WorktreeCreateParams::default()
                }),
            },
        );

        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "invalid_request");
        assert_eq!(app.state.workspaces.len(), 1);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn raw_api_worktree_create_rejects_relative_cwd() {
        let mut app = test_app();

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                    cwd: Some("relative-repo".into()),
                    branch: Some("worktree/relative-cwd".into()),
                    ..WorktreeCreateParams::default()
                }),
            },
        );

        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "invalid_request");
        assert!(app.state.workspaces.is_empty());
    }

    #[test]
    fn api_worktree_open_reuses_already_open_checkout_from_subdirectory() {
        let repo = create_committed_repo("api-worktree-open-repo");
        let checkout = unique_temp_path("api-worktree-open-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-open",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );
        let subdir = checkout.join("nested");
        std::fs::create_dir_all(&subdir).unwrap();

        let mut app = app_with_parent(&repo);
        let mut child = Workspace::test_new("child");
        child.identity_cwd = subdir;
        app.state.workspaces.push(child);
        app.state.ensure_test_terminals();

        let response = app.handle_api_request(Request {
            id: "req".into(),
            method: crate::api::schema::Method::WorktreeOpen(WorktreeOpenParams {
                workspace_id: Some(app.state.workspaces[0].id.clone()),
                branch: Some("worktree/api-open".into()),
                focus: true,
                ..WorktreeOpenParams::default()
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorktreeOpened {
            workspace,
            already_open,
            ..
        } = success.result
        else {
            panic!("expected worktree_opened response");
        };
        assert!(already_open);
        assert_eq!(app.state.workspaces.len(), 2);
        assert_eq!(app.state.active, Some(1));
        assert_eq!(workspace.workspace_id, app.state.workspaces[1].id);
        assert!(
            app.state.workspaces[1]
                .worktree_space()
                .unwrap()
                .is_linked_worktree
        );

        let remove = crate::worktree::build_worktree_remove_command(&repo, &checkout, false);
        crate::worktree::run_worktree_command(&remove).unwrap();
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn api_worktree_open_label_on_already_open_checkout_emits_rename_event() {
        let repo = create_committed_repo("api-worktree-open-label-repo");
        let checkout = unique_temp_path("api-worktree-open-label-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-open-label",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );

        let event_hub = crate::api::EventHub::default();
        let mut app = test_app_with_event_hub(event_hub.clone());
        let mut parent = Workspace::test_new("main");
        parent.identity_cwd = repo.clone();
        app.state.workspaces = vec![parent];
        let mut child = Workspace::test_new("child");
        child.identity_cwd = checkout.clone();
        let child_id = child.id.clone();
        app.state.workspaces.push(child);
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;

        let response = app.handle_api_request(Request {
            id: "req".into(),
            method: crate::api::schema::Method::WorktreeOpen(WorktreeOpenParams {
                workspace_id: Some(app.state.workspaces[0].id.clone()),
                branch: Some("worktree/api-open-label".into()),
                label: Some("review".into()),
                ..WorktreeOpenParams::default()
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorktreeOpened {
            workspace,
            already_open,
            ..
        } = success.result
        else {
            panic!("expected worktree_opened response");
        };
        assert!(already_open);
        assert_eq!(workspace.workspace_id, child_id);
        assert_eq!(workspace.label, "review");
        assert!(event_hub.events_after(0).iter().any(|(_, event)| {
            matches!(
                &event.data,
                EventData::WorkspaceUpdated { workspace }
                    if workspace.workspace_id == child_id
                        && workspace
                            .worktree
                            .as_ref()
                            .is_some_and(|worktree| worktree.is_linked_worktree)
            )
        }));
        assert!(event_hub.events_after(0).iter().any(|(_, event)| {
            matches!(
                &event.data,
                EventData::WorkspaceRenamed {
                    workspace_id,
                    label
                } if workspace_id == &child_id && label == "review"
            )
        }));

        let remove = crate::worktree::build_worktree_remove_command(&repo, &checkout, false);
        crate::worktree::run_worktree_command(&remove).unwrap();
        let _ = std::fs::remove_dir_all(repo);
    }

    #[tokio::test]
    async fn api_worktree_open_source_checkout_created_by_request_is_not_already_open() {
        let repo = create_committed_repo("api-worktree-open-source-repo");
        let event_hub = crate::api::EventHub::default();
        let mut app = test_app_with_event_hub(event_hub.clone());
        app.state.default_shell = test_shell().into();

        let response = app.handle_api_request(Request {
            id: "req".into(),
            method: crate::api::schema::Method::WorktreeOpen(WorktreeOpenParams {
                cwd: Some(repo.display().to_string()),
                path: Some(repo.display().to_string()),
                label: Some("source checkout".into()),
                ..WorktreeOpenParams::default()
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap_or_else(|err| {
            panic!("expected success response, got {response}: {err}");
        });
        let ResponseResult::WorktreeOpened {
            workspace,
            already_open,
            ..
        } = success.result
        else {
            panic!("expected worktree_opened response");
        };
        assert!(!already_open);
        assert_eq!(workspace.label, "source checkout");
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(
            app.state.workspaces[0].git_space(),
            crate::workspace::git_space_metadata(&repo).as_ref()
        );
        assert_eq!(
            app.state.workspaces[0].cached_git_branch,
            crate::workspace::git_branch(&repo)
        );
        assert!(event_hub.events_after(0).iter().any(|(_, event)| {
            matches!(
                &event.data,
                EventData::WorkspaceCreated { workspace }
                    if workspace.label == "source checkout"
                        && workspace
                            .worktree
                            .as_ref()
                            .is_some_and(|worktree| !worktree.is_linked_worktree)
            )
        }));
        assert!(!event_hub
            .events_after(0)
            .iter()
            .any(|(_, event)| { matches!(&event.data, EventData::WorkspaceRenamed { .. }) }));

        app.state.selected = 0;
        app.state.close_selected_workspace();
        app.shutdown_detached_terminal_runtimes();
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn api_worktree_list_reports_open_workspace_ids() {
        let repo = create_committed_repo("api-worktree-list-repo");
        let checkout = unique_temp_path("api-worktree-list-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-list",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );
        let mut app = app_with_parent(&repo);
        let mut child = Workspace::test_new("child");
        child.identity_cwd = checkout.clone();
        app.state.workspaces.push(child);
        app.state.ensure_test_terminals();

        let response = app.handle_api_request(Request {
            id: "req".into(),
            method: crate::api::schema::Method::WorktreeList(WorktreeListParams {
                workspace_id: Some(app.state.workspaces[0].id.clone()),
                cwd: None,
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorktreeList { worktrees, .. } = success.result else {
            panic!("expected worktree_list response");
        };
        let entry = worktrees
            .iter()
            .find(|entry| entry.branch.as_deref() == Some("worktree/api-list"))
            .unwrap();
        assert_eq!(
            entry.open_workspace_id.as_deref(),
            Some(app.state.workspaces[1].id.as_str())
        );
        assert!(entry.is_linked_worktree);

        let remove = crate::worktree::build_worktree_remove_command(&repo, &checkout, false);
        crate::worktree::run_worktree_command(&remove).unwrap();
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn api_worktree_list_accepts_linked_checkout_sources() {
        let repo = create_committed_repo("api-worktree-list-linked-repo");
        let checkout = unique_temp_path("api-worktree-list-linked-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-list-linked",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );
        let mut app = app_with_parent(&repo);
        let parent_id = app.state.workspaces[0].id.clone();
        let mut child = Workspace::test_new("child");
        child.identity_cwd = checkout.clone();
        let child_id = child.id.clone();
        app.state.workspaces.push(child);
        app.state.ensure_test_terminals();

        for method in [
            crate::api::schema::Method::WorktreeList(WorktreeListParams {
                workspace_id: Some(child_id),
                cwd: None,
            }),
            crate::api::schema::Method::WorktreeList(WorktreeListParams {
                workspace_id: None,
                cwd: Some(checkout.display().to_string()),
            }),
        ] {
            let response = app.handle_api_request(Request {
                id: "req".into(),
                method,
            });
            let success: SuccessResponse = serde_json::from_str(&response).unwrap();
            let ResponseResult::WorktreeList { source, worktrees } = success.result else {
                panic!("expected worktree_list response");
            };
            assert_eq!(
                crate::worktree::canonical_or_original(std::path::Path::new(&source.repo_root)),
                crate::worktree::canonical_or_original(&repo)
            );
            assert_eq!(
                source.source_workspace_id.as_deref(),
                Some(parent_id.as_str())
            );
            assert!(worktrees.iter().any(|entry| {
                entry.branch.as_deref() == Some("worktree/api-list-linked")
                    && entry.is_linked_worktree
            }));
        }

        let remove = crate::worktree::build_worktree_remove_command(&repo, &checkout, false);
        crate::worktree::run_worktree_command(&remove).unwrap();
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn api_worktree_list_preserves_prunable_entries() {
        let repo = create_committed_repo("api-worktree-list-prunable-repo");
        let checkout = unique_temp_path("api-worktree-list-prunable-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-list-prunable",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::remove_dir_all(&checkout).unwrap();
        let mut app = app_with_parent(&repo);

        let response = app.handle_api_request(Request {
            id: "req".into(),
            method: crate::api::schema::Method::WorktreeList(WorktreeListParams {
                workspace_id: Some(app.state.workspaces[0].id.clone()),
                cwd: None,
            }),
        });

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorktreeList { worktrees, .. } = success.result else {
            panic!("expected worktree_list response");
        };
        let entry = worktrees
            .iter()
            .find(|entry| entry.branch.as_deref() == Some("worktree/api-list-prunable"))
            .unwrap();
        assert!(entry.is_prunable);
        assert!(entry.is_linked_worktree);

        run_git(&repo, &["worktree", "prune"]);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn api_worktree_remove_requires_force_for_dirty_checkout() {
        let repo = create_committed_repo("api-worktree-remove-repo");
        let checkout = unique_temp_path("api-worktree-remove-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-remove",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(checkout.join("README.md"), "dirty\n").unwrap();

        let mut app = app_with_parent(&repo);
        let mut child = Workspace::test_new("child");
        child.identity_cwd = checkout.clone();
        child.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: crate::workspace::git_space_metadata(&repo).unwrap().key,
            label: "api-worktree-remove-repo".into(),
            repo_root: repo.clone(),
            checkout_path: checkout.clone(),
            is_linked_worktree: true,
        });
        let child_id = child.id.clone();
        app.state.workspaces.push(child);
        app.state.ensure_test_terminals();

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: child_id.clone(),
                    force: false,
                }),
            },
        );
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "dirty_worktree_requires_force");
        assert!(checkout.exists());
        assert_eq!(app.state.workspaces.len(), 2);

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: child_id,
                    force: true,
                }),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::WorktreeRemoved { forced, path, .. } = success.result else {
            panic!("expected worktree_removed response");
        };
        assert!(forced);
        assert_eq!(path, checkout.display().to_string());
        assert!(!checkout.exists());
        assert_eq!(app.state.workspaces.len(), 1);

        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn api_worktree_remove_emits_close_event_and_drains_runtime_shutdowns() {
        let repo = create_committed_repo("api-worktree-remove-event-repo");
        let checkout = unique_temp_path("api-worktree-remove-event-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-remove-event",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );

        let event_hub = crate::api::EventHub::default();
        let mut app = test_app_with_event_hub(event_hub.clone());
        let mut child = Workspace::test_new("child");
        child.identity_cwd = checkout.clone();
        child.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: crate::workspace::git_space_metadata(&repo).unwrap().key,
            label: "api-worktree-remove-event-repo".into(),
            repo_root: repo.clone(),
            checkout_path: checkout.clone(),
            is_linked_worktree: true,
        });
        let child_id = child.id.clone();
        app.state.workspaces.push(child);
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;

        let response = run_deferred_api_request(
            &mut app,
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: child_id.clone(),
                    force: false,
                }),
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorktreeRemoved { .. }
        ));
        assert!(app.state.workspaces.is_empty());
        assert!(app.state.terminal_runtime_shutdowns.is_empty());
        assert!(event_hub.events_after(0).iter().any(|(_, event)| {
            matches!(
                &event.data,
                EventData::WorkspaceClosed { workspace_id } if workspace_id == &child_id
            )
        }));

        let _ = std::fs::remove_dir_all(repo);
    }

    // The following tests exercise the deferral plumbing ported from upstream
    // 46a2b25 directly. Zynk diverges from upstream by not emitting dedicated
    // `worktree.created`/`worktree.removed` plugin events, so the upstream
    // plugin-context assertions are dropped; the operation-id / pending-guard /
    // stale-completion mechanics are identical.

    #[test]
    fn deferred_api_worktree_create_failure_clears_pending_checkout() {
        let repo = create_committed_repo("api-worktree-create-failure-repo");
        let worktree_root = unique_temp_path("api-worktree-create-failure-root");
        // Use a branch that already exists AND points somewhere git refuses to
        // re-check-out into a second worktree, forcing a create failure.
        let branch = "worktree/api-create-fail";
        run_git(&repo, &["branch", branch]);
        // Register the branch in a worktree so a second checkout of it fails.
        let existing = unique_temp_path("api-worktree-create-failure-existing");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                existing.to_str().unwrap(),
                branch,
            ],
        );
        let mut app = test_app();
        let mut parent = Workspace::test_new("main");
        parent.identity_cwd = repo.clone();
        let parent_id = parent.id.clone();
        app.state.workspaces = vec![parent];
        app.state.ensure_test_terminals();
        app.state.worktree_directory = worktree_root.clone();
        let request = || Request {
            id: "req".into(),
            method: crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                workspace_id: Some(parent_id.clone()),
                branch: Some(branch.into()),
                ..WorktreeCreateParams::default()
            }),
        };

        let (first_tx, first_rx) = response_channel();
        assert!(app.handle_deferred_worktree_api_request(request(), first_tx));
        let event = wait_for_app_event(&mut app);
        app.handle_internal_event(event);
        let response = first_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("failed create should respond");
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "worktree_create_failed");
        assert!(app.pending_api_worktree_creates.is_empty());

        // The pending guard cleared, so the retry reaches git again (not the
        // in-progress guard) and fails the same way.
        let (second_tx, second_rx) = response_channel();
        assert!(app.handle_deferred_worktree_api_request(request(), second_tx));
        assert!(second_rx.try_recv().is_err());
        let event = wait_for_app_event(&mut app);
        app.handle_internal_event(event);
        let response = second_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("retry should reach git instead of pending guard");
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "worktree_create_failed");
        assert_ne!(error.error.code, "worktree_operation_in_progress");

        let remove = crate::worktree::build_worktree_remove_command(&repo, &existing, true);
        let _ = crate::worktree::run_worktree_command(&remove);
        let _ = std::fs::remove_dir_all(worktree_root);
        let _ = std::fs::remove_dir_all(existing);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[tokio::test]
    async fn deferred_api_worktree_create_completes_after_source_workspace_changes() {
        let event_hub = crate::api::EventHub::default();
        let mut app = test_app_with_event_hub(event_hub.clone());
        let repo = create_committed_repo("api-worktree-create-changed-source-repo");
        let checkout = unique_temp_path("api-worktree-create-changed-source-checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        let checkout_key = crate::worktree::canonical_or_original(&checkout);
        let mut source = Workspace::test_new("source");
        source.identity_cwd = repo.clone();
        let source_id = source.id.clone();
        app.state.workspaces = vec![source];
        app.pending_api_worktree_creates
            .insert(checkout_key.clone(), 9);
        // The source workspace was re-keyed to an unrelated worktree while git ran.
        app.state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "other-key".into(),
            label: "other".into(),
            repo_root: "/repo/other".into(),
            checkout_path: "/repo/other".into(),
            is_linked_worktree: false,
        });
        let (respond_to, response_rx) = response_channel();

        app.handle_api_worktree_add_finished(WorktreeAddResult {
            path: checkout.clone(),
            api_request: Some(ApiWorktreeAddRequest {
                id: "req".into(),
                operation_id: 9,
                checkout_key,
                source_workspace_id: Some(source_id),
                source_existing_membership: None,
                source_checkout_path: repo.clone(),
                source_repo_root: repo.clone(),
                repo_key: "repo-key".into(),
                repo_name: "zynk".into(),
                label: None,
                focus: false,
                respond_to,
            }),
            result: Ok(()),
        });

        let response = response_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("changed-source create completion should respond");
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorktreeCreated { .. }
        ));
        // A new parent workspace was synthesized plus the created worktree.
        assert_eq!(app.state.workspaces.len(), 3);
        assert_eq!(
            app.state.workspaces[0]
                .worktree_space()
                .map(|membership| membership.label.as_str()),
            Some("other")
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        let _ = std::fs::remove_dir_all(checkout);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn deferred_api_worktree_remove_rejects_duplicate_in_flight_request() {
        let repo = create_committed_repo("api-worktree-remove-duplicate-repo");
        let checkout = unique_temp_path("api-worktree-remove-duplicate-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-remove-duplicate",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );

        let mut app = test_app();
        let mut child = Workspace::test_new("child");
        child.identity_cwd = checkout.clone();
        child.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: crate::workspace::git_space_metadata(&repo).unwrap().key,
            label: "api-worktree-remove-duplicate-repo".into(),
            repo_root: repo.clone(),
            checkout_path: checkout.clone(),
            is_linked_worktree: true,
        });
        let child_id = child.id.clone();
        app.state.workspaces.push(child);
        app.state.ensure_test_terminals();
        let (first_tx, _first_rx) = response_channel();
        let (second_tx, second_rx) = response_channel();

        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "first".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: child_id.clone(),
                    force: false,
                }),
            },
            first_tx,
        ));
        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "second".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: child_id,
                    force: false,
                }),
            },
            second_tx,
        ));
        let response = second_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("duplicate request should respond immediately");
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "worktree_operation_in_progress");

        let event = wait_for_app_event(&mut app);
        app.handle_internal_event(event);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn deferred_api_worktree_remove_rejects_duplicate_checkout_path_in_flight_request() {
        let repo = create_committed_repo("api-worktree-remove-duplicate-path-repo");
        let checkout = unique_temp_path("api-worktree-remove-duplicate-path-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-remove-duplicate-path",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );

        let mut app = test_app();
        let membership = crate::workspace::WorktreeSpaceMembership {
            key: crate::workspace::git_space_metadata(&repo).unwrap().key,
            label: "api-worktree-remove-duplicate-path-repo".into(),
            repo_root: repo.clone(),
            checkout_path: checkout.clone(),
            is_linked_worktree: true,
        };
        let mut first = Workspace::test_new("first");
        first.identity_cwd = checkout.clone();
        first.worktree_space = Some(membership.clone());
        let first_id = first.id.clone();
        let mut second = Workspace::test_new("second");
        second.identity_cwd = checkout.clone();
        second.worktree_space = Some(membership);
        let second_id = second.id.clone();
        app.state.workspaces = vec![first, second];
        app.state.ensure_test_terminals();
        let (first_tx, _first_rx) = response_channel();
        let (second_tx, second_rx) = response_channel();

        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "first".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: first_id,
                    force: true,
                }),
            },
            first_tx,
        ));
        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "second".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: second_id,
                    force: true,
                }),
            },
            second_tx,
        ));
        let response = second_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("duplicate path request should respond immediately");
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "worktree_operation_in_progress");

        let event = wait_for_app_event(&mut app);
        app.handle_internal_event(event);
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn deferred_api_worktree_create_rejects_checkout_with_remove_in_flight() {
        let repo = create_committed_repo("api-worktree-create-remove-in-flight-repo");
        let checkout = unique_temp_path("api-worktree-create-remove-in-flight-checkout");
        let mut app = test_app();
        app.pending_api_worktree_remove_paths
            .insert(crate::worktree::canonical_or_original(&checkout), 7);
        let (respond_to, response_rx) = response_channel();

        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeCreate(WorktreeCreateParams {
                    workspace_id: None,
                    cwd: Some(repo.display().to_string()),
                    branch: Some("worktree/create-remove-in-flight".into()),
                    base: None,
                    path: Some(checkout.display().to_string()),
                    label: None,
                    focus: false,
                }),
            },
            respond_to,
        ));

        let response = response_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("create should reject checkout with remove in flight");
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "worktree_operation_in_progress");
        assert!(app.event_rx.try_recv().is_err());
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn deferred_api_worktree_remove_rejects_checkout_with_create_in_flight() {
        let repo = create_committed_repo("api-worktree-remove-create-in-flight-repo");
        let checkout = unique_temp_path("api-worktree-remove-create-in-flight-checkout");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "worktree/api-remove-create-in-flight",
                checkout.to_str().unwrap(),
                "HEAD",
            ],
        );

        let mut app = test_app();
        let mut child = Workspace::test_new("child");
        child.identity_cwd = checkout.clone();
        child.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: crate::workspace::git_space_metadata(&repo).unwrap().key,
            label: "api-worktree-remove-create-in-flight-repo".into(),
            repo_root: repo.clone(),
            checkout_path: checkout.clone(),
            is_linked_worktree: true,
        });
        let child_id = child.id.clone();
        app.state.workspaces.push(child);
        app.state.ensure_test_terminals();
        app.pending_api_worktree_creates
            .insert(crate::worktree::canonical_or_original(&checkout), 7);
        let (respond_to, response_rx) = response_channel();

        assert!(app.handle_deferred_worktree_api_request(
            Request {
                id: "req".into(),
                method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                    workspace_id: child_id,
                    force: false,
                }),
            },
            respond_to,
        ));

        let response = response_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("remove should reject checkout with create in flight");
        let error: ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(error.error.code, "worktree_operation_in_progress");
        assert!(app.event_rx.try_recv().is_err());
        let remove = crate::worktree::build_worktree_remove_command(&repo, &checkout, true);
        let _ = crate::worktree::run_worktree_command(&remove);
        let _ = std::fs::remove_dir_all(repo);
    }

    fn remove_focus_app() -> (App, crate::api::EventHub) {
        let hub = crate::api::EventHub::default();
        let mut app = test_app_with_event_hub(hub.clone());
        // Same labels/root, different keys; the real parent follows the child.
        for (key, checkout, linked) in [
            ("other-key", "/repo/root", false),
            ("repo-key", "/repo/child", true),
            ("repo-key", "/repo/sibling", true),
            ("repo-key", "/repo/root", false),
        ] {
            let mut ws = Workspace::test_new("same-label");
            ws.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
                key: key.into(),
                label: "same-label".into(),
                repo_root: "/repo/root".into(),
                checkout_path: checkout.into(),
                is_linked_worktree: linked,
            });
            app.state.workspaces.push(ws);
        }
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        (app, hub)
    }

    fn prepare_focus_remove(
        app: &mut App,
        child_idx: usize,
        api: bool,
    ) -> (WorktreeRemoveResult, std::sync::mpsc::Receiver<String>) {
        app.open_remove_linked_worktree_confirmation(child_idx);
        let remove = app.state.worktree_remove.as_mut().unwrap();
        remove.removing = true;
        let child_id = remove.workspace_id.clone();
        let path = remove.path.clone();
        let checkout_key = crate::worktree::canonical_or_original(&path);
        let (respond_to, response_rx) = response_channel();
        if api {
            app.pending_api_worktree_removes
                .insert(child_id.clone(), 71);
            app.pending_api_worktree_remove_paths
                .insert(checkout_key.clone(), 71);
        }
        (
            WorktreeRemoveResult {
                workspace_id: child_id,
                path,
                workspace: api.then(|| Box::new(app.workspace_info(child_idx))),
                forced: true,
                api_request: api.then_some(ApiWorktreeRemoveRequest {
                    id: "remove-focus".into(),
                    operation_id: 71,
                    checkout_key,
                    respond_to,
                }),
                result: Ok(()),
            },
            response_rx,
        )
    }

    #[test]
    fn worktree_remove_api_focus_uses_surviving_nonlinked_parent() {
        let (mut app, hub) = remove_focus_app();
        let ids: Vec<_> = app
            .state
            .workspaces
            .iter()
            .map(|ws| ws.id.clone())
            .collect();
        let (result, response_rx) = prepare_focus_remove(&mut app, 1, true);

        app.handle_worktree_remove_finished(result);

        assert_eq!(app.state.active, Some(2));
        assert_eq!(app.state.selected, 2);
        assert_eq!(app.state.workspaces[2].id, ids[3]);
        assert_eq!(
            app.state
                .workspaces
                .iter()
                .map(|ws| &ws.id)
                .collect::<Vec<_>>(),
            vec![&ids[0], &ids[2], &ids[3]]
        );
        assert!(app.pending_api_worktree_removes.is_empty());
        assert!(app.pending_api_worktree_remove_paths.is_empty());
        assert!(app.state.terminal_runtime_shutdowns.is_empty());
        assert!(app.state.worktree_remove.is_none());
        assert_eq!(app.state.mode, crate::app::Mode::Terminal);
        let response = response_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let response: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(response.id, "remove-focus");
        assert!(matches!(response.result, ResponseResult::WorktreeRemoved {
            workspace_id, path, forced
        } if workspace_id == ids[1] && path == "/repo/child" && forced));
        assert_eq!(
            hub.events_after(0)
                .into_iter()
                .map(|(_, event)| event)
                .collect::<Vec<_>>(),
            vec![EventEnvelope {
                event: EventKind::WorkspaceClosed,
                data: EventData::WorkspaceClosed {
                    workspace_id: ids[1].clone()
                },
            }]
        );
    }

    #[test]
    fn worktree_remove_completion_without_parent_keeps_close_fallback() {
        for api in [false, true] {
            for last_child in [false, true] {
                let (mut app, _) = remove_focus_app();
                let survivor = app.state.workspaces[0].id.clone();
                app.state.workspaces[3].worktree_space.as_mut().unwrap().key = "other-key".into();
                let child_idx = if last_child {
                    let child = app.state.workspaces.remove(1);
                    app.state.workspaces = vec![child];
                    0
                } else {
                    1
                };
                let (result, response_rx) = prepare_focus_remove(&mut app, child_idx, api);

                app.handle_worktree_remove_finished(result);

                assert_eq!(app.state.active, (!last_child).then_some(0), "api={api}");
                assert_eq!(app.state.selected, 0);
                assert_eq!(app.state.workspaces.len(), if last_child { 0 } else { 3 });
                if !last_child {
                    assert_eq!(app.state.workspaces[0].id, survivor);
                }
                assert!(app.state.worktree_remove.is_none());
                assert_eq!(
                    app.state.mode,
                    if last_child {
                        crate::app::Mode::Navigate
                    } else {
                        crate::app::Mode::Terminal
                    }
                );
                if api {
                    let response = response_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap();
                    assert!(serde_json::from_str::<SuccessResponse>(&response).is_ok());
                    assert!(app.pending_api_worktree_removes.is_empty());
                    assert!(app.pending_api_worktree_remove_paths.is_empty());
                }
            }
        }
    }

    #[test]
    fn worktree_remove_completion_changed_membership_preserves_focus() {
        for api in [false, true] {
            for change in ["path", "nonlinked", "missing"] {
                let (mut app, hub) = remove_focus_app();
                let ids: Vec<_> = app
                    .state
                    .workspaces
                    .iter()
                    .map(|ws| ws.id.clone())
                    .collect();
                let (result, response_rx) = prepare_focus_remove(&mut app, 1, api);
                let membership = &mut app.state.workspaces[1].worktree_space;
                match change {
                    "path" => membership.as_mut().unwrap().checkout_path = "/repo/new-child".into(),
                    "nonlinked" => membership.as_mut().unwrap().is_linked_worktree = false,
                    "missing" => *membership = None,
                    _ => unreachable!(),
                }

                app.handle_worktree_remove_finished(result);

                assert_eq!(app.state.active, Some(0), "api={api}, change={change}");
                assert_eq!(app.state.selected, 1);
                assert_eq!(
                    app.state
                        .workspaces
                        .iter()
                        .map(|ws| ws.id.clone())
                        .collect::<Vec<_>>(),
                    ids
                );
                assert!(app.state.worktree_remove.is_none());
                assert!(hub.events_after(0).is_empty());
                if api {
                    let response = response_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap();
                    assert!(serde_json::from_str::<SuccessResponse>(&response).is_ok());
                    assert!(app.pending_api_worktree_removes.is_empty());
                    assert!(app.pending_api_worktree_remove_paths.is_empty());
                }
            }
        }
    }

    #[test]
    fn worktree_remove_failed_completion_does_not_close_or_refocus() {
        for api in [false, true] {
            let (mut app, hub) = remove_focus_app();
            let (mut result, response_rx) = prepare_focus_remove(&mut app, 1, api);
            result.result = Err("removal refused".into());

            app.handle_worktree_remove_finished(result);

            assert_eq!(app.state.workspaces.len(), 4);
            assert_eq!(app.state.active, Some(0));
            assert_eq!(app.state.selected, 1);
            assert_eq!(app.state.mode, crate::app::Mode::ConfirmRemoveWorktree);
            let remove = app.state.worktree_remove.as_ref().unwrap();
            assert!(!remove.removing);
            assert_eq!(remove.error.as_deref(), Some("removal refused"));
            assert!(hub.events_after(0).is_empty());
            if api {
                let response = response_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                let error: ErrorResponse = serde_json::from_str(&response).unwrap();
                assert_eq!(error.id, "remove-focus");
                assert_eq!(error.error.code, "worktree_remove_failed");
                assert_eq!(error.error.message, "removal refused");
                assert!(app.pending_api_worktree_removes.is_empty());
                assert!(app.pending_api_worktree_remove_paths.is_empty());
            }
        }
    }

    fn assert_partial_worktree_offers_explicit_retry(api: bool) {
        for message in [
            "fatal: '/repo/child' is not a working tree",
            "fatal: '/repo/child' is not a worktree",
        ] {
            let (mut app, hub) = remove_focus_app();
            let (mut result, response_rx) = prepare_focus_remove(&mut app, 1, api);
            result.forced = false;
            result.result = Err(message.into());
            app.handle_worktree_remove_finished(result);
            let remove = app.state.worktree_remove.as_ref().unwrap();
            assert!(!remove.removing);
            assert!(remove.force_confirmation, "api={api}: {message}");
            assert!(remove.error.is_none());
            assert_eq!(app.state.workspaces.len(), 4, "no automatic retry or close");
            assert_eq!(app.state.active, Some(0));
            assert_eq!(app.state.mode, crate::app::Mode::ConfirmRemoveWorktree);
            assert!(hub.events_after(0).is_empty());
            assert!(app.pending_api_worktree_removes.is_empty());
            assert!(app.pending_api_worktree_remove_paths.is_empty());
            if api {
                let response = response_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                let error: ErrorResponse = serde_json::from_str(&response).unwrap();
                assert_eq!(error.error.code, "worktree_remove_failed");
                assert_eq!(error.error.message, message);
            }
            app.handle_worktree_remove_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::empty(),
            ));
            assert!(
                app.state.worktree_remove.is_none(),
                "cancel remains available"
            );
            assert_eq!(app.state.workspaces.len(), 4);
            assert!(hub.events_after(0).is_empty());
        }
    }

    #[test]
    fn a2_partial_worktree_dialog_completion_offers_explicit_retry() {
        assert_partial_worktree_offers_explicit_retry(false);
    }

    #[test]
    fn a2_partial_worktree_api_completion_offers_explicit_retry() {
        assert_partial_worktree_offers_explicit_retry(true);
    }

    #[test]
    fn a2_partial_worktree_failed_force_keeps_its_error_without_resubmission() {
        for api in [false, true] {
            let (mut app, hub) = remove_focus_app();
            let (mut result, response_rx) = prepare_focus_remove(&mut app, 1, api);
            app.state
                .worktree_remove
                .as_mut()
                .unwrap()
                .force_confirmation = true;
            let message = "fatal: '/repo/child' is not a working tree";
            result.forced = true;
            result.result = Err(message.into());
            app.handle_worktree_remove_finished(result);
            let remove = app.state.worktree_remove.as_ref().unwrap();
            assert!(!remove.removing);
            assert_eq!(remove.error.as_deref(), Some(message));
            assert_eq!(app.state.workspaces.len(), 4);
            assert!(hub.events_after(0).is_empty());
            assert!(app.pending_api_worktree_removes.is_empty());
            assert!(app.pending_api_worktree_remove_paths.is_empty());
            if api {
                let response = response_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                let error: ErrorResponse = serde_json::from_str(&response).unwrap();
                assert_eq!(error.error.code, "worktree_remove_failed");
                assert_eq!(error.error.message, message);
            }
        }
    }

    #[test]
    fn worktree_remove_stale_completion_keeps_pending_modal_and_focus() {
        for superseded_key in ["workspace", "checkout"] {
            let (mut app, hub) = remove_focus_app();
            let (result, response_rx) = prepare_focus_remove(&mut app, 1, true);
            if superseded_key == "workspace" {
                app.pending_api_worktree_removes
                    .insert(result.workspace_id.clone(), 72);
            } else {
                app.pending_api_worktree_remove_paths
                    .insert(result.path.clone(), 72);
            }
            let pending_ids = app.pending_api_worktree_removes.clone();
            let pending_paths = app.pending_api_worktree_remove_paths.clone();

            app.handle_worktree_remove_finished(result);

            assert_eq!(app.state.workspaces.len(), 4);
            assert_eq!(app.state.active, Some(0));
            assert_eq!(app.state.selected, 1);
            assert_eq!(app.pending_api_worktree_removes, pending_ids);
            assert_eq!(app.pending_api_worktree_remove_paths, pending_paths);
            let remove = app.state.worktree_remove.as_ref().unwrap();
            assert!(remove.removing);
            assert!(remove.error.is_none());
            assert_eq!(app.state.mode, crate::app::Mode::ConfirmRemoveWorktree);
            assert!(hub.events_after(0).is_empty());
            let response = response_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let error: ErrorResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(error.id, "remove-focus");
            assert_eq!(error.error.code, "stale_worktree_operation");
        }
    }

    #[test]
    fn worktree_remove_legacy_completion_ignores_unrelated_modal() {
        for mismatch in ["workspace", "path"] {
            let (mut app, hub) = remove_focus_app();
            let (result, _) = prepare_focus_remove(&mut app, 1, false);
            let remove = app.state.worktree_remove.as_mut().unwrap();
            if mismatch == "workspace" {
                remove.workspace_id = "unrelated".into();
            } else {
                remove.path = "/repo/unrelated".into();
            }
            let modal_id = remove.workspace_id.clone();
            let modal_path = remove.path.clone();

            app.handle_worktree_remove_finished(result);

            assert_eq!(app.state.workspaces.len(), 4);
            assert_eq!(app.state.active, Some(0));
            assert_eq!(app.state.selected, 1);
            let remove = app.state.worktree_remove.as_ref().unwrap();
            assert_eq!(remove.workspace_id, modal_id);
            assert_eq!(remove.path, modal_path);
            assert!(remove.removing);
            assert!(hub.events_after(0).is_empty());
        }
    }

    struct RemoveFocusRoot(PathBuf);

    impl Drop for RemoveFocusRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn assert_real_worktree_remove_focus(tui: bool) {
        let root = std::env::var_os("ZYNK_TEST_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path = root.join(unique_temp_path("worktree-focus").file_name().unwrap());
        std::fs::create_dir(&path).unwrap();
        let fixture = RemoveFocusRoot(path);
        let repo = fixture.0.join("repo");
        let checkout = fixture.0.join("child");
        let sibling = fixture.0.join("sibling");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init", "--quiet"]);
        set_repo_identity(&repo);
        std::fs::write(repo.join("README.md"), "fixture\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "--quiet", "-m", "initial"]);
        for (path, branch) in [(&checkout, "child"), (&sibling, "sibling")] {
            run_git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    branch,
                    path.to_str().unwrap(),
                    "HEAD",
                ],
            );
        }
        let key = crate::workspace::git_space_metadata(&repo).unwrap().key;
        let (mut app, hub) = remove_focus_app();
        for (idx, path) in [&repo, &checkout, &sibling, &repo].into_iter().enumerate() {
            let ws = &mut app.state.workspaces[idx];
            ws.identity_cwd = path.clone();
            let space = ws.worktree_space.as_mut().unwrap();
            space.repo_root = repo.clone();
            space.checkout_path = path.clone();
            if idx != 0 {
                space.key = key.clone();
            }
        }
        let ids: Vec<_> = app
            .state
            .workspaces
            .iter()
            .map(|ws| ws.id.clone())
            .collect();
        assert_ne!(ids[0], ids[3]);
        app.open_remove_linked_worktree_confirmation(1);

        if tui {
            app.submit_worktree_remove_via_api();
            assert!(app.state.worktree_remove.as_ref().unwrap().removing);
            assert_eq!(app.pending_api_worktree_removes.len(), 1);
            let event = wait_for_app_event(&mut app);
            assert!(matches!(&event, AppEvent::WorktreeRemoveFinished(result)
                if result.api_request.is_some() && result.result.is_ok()
                    && result.workspace_id == ids[1] && result.path == checkout));
            app.handle_internal_event(event);
        } else {
            let response = run_deferred_api_request(
                &mut app,
                Request {
                    id: "real-remove-focus".into(),
                    method: crate::api::schema::Method::WorktreeRemove(WorktreeRemoveParams {
                        workspace_id: ids[1].clone(),
                        force: false,
                    }),
                },
            );
            let response: SuccessResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(response.id, "real-remove-focus");
            assert!(
                matches!(response.result, ResponseResult::WorktreeRemoved {workspace_id, path, forced}
                if workspace_id == ids[1] && path == checkout.display().to_string() && !forced)
            );
        }

        assert!(
            !checkout.exists(),
            "Git must finish removal before focus is assessed"
        );
        assert!(sibling.join("README.md").is_file());
        assert_eq!(
            app.state.active,
            Some(2),
            "tui={tui}: select the parent, not prior focus"
        );
        assert_eq!(app.state.selected, 2);
        assert_eq!(app.state.workspaces[2].id, ids[3]);
        assert_eq!(
            app.state
                .workspaces
                .iter()
                .map(|ws| &ws.id)
                .collect::<Vec<_>>(),
            vec![&ids[0], &ids[2], &ids[3]]
        );
        assert!(app.state.worktree_remove.is_none());
        assert!(app.pending_api_worktree_removes.is_empty());
        assert!(app.pending_api_worktree_remove_paths.is_empty());
        assert!(app.state.terminal_runtime_shutdowns.is_empty());
        assert_eq!(app.state.mode, crate::app::Mode::Terminal);
        assert_eq!(
            hub.events_after(0)
                .into_iter()
                .map(|(_, event)| event)
                .collect::<Vec<_>>(),
            vec![EventEnvelope {
                event: EventKind::WorkspaceClosed,
                data: EventData::WorkspaceClosed {
                    workspace_id: ids[1].clone()
                }
            }]
        );
    }

    #[test]
    fn worktree_remove_real_api_focuses_parent_after_git_completion() {
        assert_real_worktree_remove_focus(false);
    }

    #[test]
    fn worktree_remove_real_tui_focuses_parent_after_git_completion() {
        assert_real_worktree_remove_focus(true);
    }

    #[test]
    fn deferred_api_worktree_remove_emits_removed_after_workspace_changes() {
        let event_hub = crate::api::EventHub::default();
        let mut app = test_app_with_event_hub(event_hub.clone());
        let checkout = PathBuf::from("/repo/zynk-issue");
        let mut child = Workspace::test_new("child");
        child.worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "zynk".into(),
            repo_root: "/repo/zynk".into(),
            checkout_path: checkout.clone(),
            is_linked_worktree: true,
        });
        let child_id = child.id.clone();
        app.state.workspaces.push(child);
        let workspace_snapshot = app.workspace_info(0);
        app.pending_api_worktree_removes.insert(child_id.clone(), 7);
        app.pending_api_worktree_remove_paths
            .insert(crate::worktree::canonical_or_original(&checkout), 7);
        // The workspace was re-pointed to a different checkout while git ran.
        app.state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "zynk".into(),
            repo_root: "/repo/zynk".into(),
            checkout_path: "/repo/other".into(),
            is_linked_worktree: true,
        });
        let (respond_to, response_rx) = response_channel();

        app.handle_api_worktree_remove_finished(WorktreeRemoveResult {
            workspace_id: child_id,
            path: checkout.clone(),
            workspace: Some(Box::new(workspace_snapshot)),
            forced: true,
            api_request: Some(ApiWorktreeRemoveRequest {
                id: "req".into(),
                operation_id: 7,
                checkout_key: crate::worktree::canonical_or_original(&checkout),
                respond_to,
            }),
            result: Ok(()),
        });

        let response = response_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("changed-workspace remove completion should respond");
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert!(matches!(
            success.result,
            ResponseResult::WorktreeRemoved { .. }
        ));
        // The current workspace no longer matches the removed checkout, so it is
        // preserved (no WorkspaceClosed emitted).
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(
            app.state.workspaces[0]
                .worktree_space()
                .map(|membership| membership.checkout_path.as_path()),
            Some(Path::new("/repo/other"))
        );
    }
}
