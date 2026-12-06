// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use crate::api::schema::{Method, Request, ResponseResult, WorktreeInfo};
use crate::app::App;
use crate::events::AppEvent;
use crate::workspace::{GitSpaceMetadata, WorktreeSpaceMembership};

use super::super::responses::{encode_error, encode_success};
use super::{absolute_user_path, worktree_source_from_space, ApiFailure, WorktreeSource};

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceInput {
    id: String,
    membership: Option<WorktreeSpaceMembership>,
    git_space: Option<GitSpaceMetadata>,
    cwd: Option<PathBuf>,
}

impl WorkspaceInput {
    fn space(&self) -> Option<GitSpaceMetadata> {
        self.git_space.clone().or_else(|| {
            self.cwd
                .as_deref()
                .and_then(crate::workspace::git_space_metadata)
        })
    }

    fn parent_key(&self, key: &str) -> bool {
        self.membership
            .as_ref()
            .is_some_and(|space| !space.is_linked_worktree && space.key == key)
            || self
                .git_space
                .as_ref()
                .is_some_and(|space| !space.is_linked_worktree && space.key == key)
    }

    fn checkout_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Some(membership) = &self.membership {
            paths.push(crate::worktree::canonical_or_original(
                &membership.checkout_path,
            ));
        }
        // Explicit membership does not suppress the fork's cached/cwd fallbacks.
        if let Some(space) = self.space() {
            paths.push(PathBuf::from(space.checkout_key));
        }
        if let Some(cwd) = &self.cwd {
            paths.push(crate::worktree::canonical_or_original(cwd));
        }
        paths
    }
}

#[derive(Debug)]
struct Entry {
    worktree: crate::worktree::ExistingWorktree,
    canonical_path: PathBuf,
}

#[derive(Debug)]
struct ReadData {
    source: WorktreeSource,
    source_workspace_id: Option<String>,
    source_match_from_cwd: bool,
    source_path: PathBuf,
    repo_root: PathBuf,
    open_paths: Vec<(String, Vec<PathBuf>)>,
    entries: Vec<Entry>,
    identities: Option<(
        crate::workspace::WorkspaceGitIdentity,
        crate::workspace::WorkspaceGitIdentity,
    )>,
}

#[derive(Debug)]
enum ReadPurpose {
    Api,
    OpenDialog(u64),
    ListDialog {
        operation: u64,
        source_id: String,
        selected_id: Option<String>,
        mode: crate::app::Mode,
    },
}

impl ReadPurpose {
    fn operation(&self) -> Option<u64> {
        match self {
            Self::Api => None,
            Self::OpenDialog(operation) | Self::ListDialog { operation, .. } => Some(*operation),
        }
    }
}

#[derive(Debug)]
pub(crate) struct WorktreeReadResult {
    _permit: tokio::sync::OwnedSemaphorePermit,
    request: Request,
    workspaces: Vec<WorkspaceInput>,
    result: Result<ReadData, ApiFailure>,
    respond_to: Sender<String>,
    purpose: ReadPurpose,
    target_cwds_revalidated: bool,
}

impl WorktreeReadResult {
    pub(crate) fn affects_ui(&self) -> bool {
        !matches!(self.purpose, ReadPurpose::Api)
            || matches!(self.request.method, Method::WorktreeOpen(_))
    }
}

fn discover(
    inputs: &[WorkspaceInput],
    source_id: Option<&str>,
    cwd: Option<PathBuf>,
    method: &Method,
    dialog_list: bool,
) -> Result<ReadData, ApiFailure> {
    let allow_linked = matches!(method, Method::WorktreeList(_)) && !dialog_list;
    let input = source_id.and_then(|id| inputs.iter().find(|input| input.id == id));
    if dialog_list
        && input
            .and_then(WorkspaceInput::space)
            .is_some_and(|space| space.is_linked_worktree)
    {
        return Err(ApiFailure::new(
            "linked_worktree_source",
            "New and open worktree actions start from the repo parent workspace.",
        ));
    }
    let (source, direct_source, prefer_parent_key) =
        if let Some(membership) = input.and_then(|input| input.membership.as_ref()) {
            if membership.is_linked_worktree && !allow_linked {
                return Err(ApiFailure::new(
                    "linked_worktree_source",
                    "New and open worktree actions start from the repo parent workspace.",
                ));
            }
            let source = WorktreeSource {
                workspace_idx: None,
                source_checkout_path: if membership.is_linked_worktree {
                    membership.repo_root.clone()
                } else {
                    membership.checkout_path.clone()
                },
                source_repo_root: membership.repo_root.clone(),
                repo_key: membership.key.clone(),
                repo_name: membership.label.clone(),
            };
            (
                source,
                source_id
                    .filter(|_| !membership.is_linked_worktree)
                    .map(str::to_owned),
                false,
            )
        } else {
            let space = input
                .and_then(WorkspaceInput::space)
                .or_else(|| {
                    cwd.as_deref()
                        .and_then(crate::workspace::git_space_metadata)
                })
                .ok_or_else(|| {
                    ApiFailure::new(
                        "not_git_worktree",
                        if source_id.is_some() {
                            "Zynk worktree actions require a workspace inside a Git work tree"
                        } else {
                            "Zynk worktree actions require a path inside a Git work tree"
                        },
                    )
                })?;
            if space.is_linked_worktree && !allow_linked {
                return Err(ApiFailure::new(
                    "linked_worktree_source",
                    "New and open worktree actions start from the repo parent workspace.",
                ));
            }
            let linked = space.is_linked_worktree;
            (
                worktree_source_from_space(space, None, allow_linked),
                source_id.filter(|_| !linked).map(str::to_owned),
                source_id.is_none() && !linked,
            )
        };
    let open_paths: Vec<_> = inputs
        .iter()
        .map(|input| {
            let paths = if dialog_list {
                if let Some(membership) = &input.membership {
                    vec![crate::worktree::canonical_or_original(
                        &membership.checkout_path,
                    )]
                } else {
                    input.checkout_paths()
                }
            } else {
                input.checkout_paths()
            };
            (input.id.clone(), paths)
        })
        .collect();
    let source_path = crate::worktree::canonical_or_original(&source.source_checkout_path);
    let repo_root = crate::worktree::canonical_or_original(&source.source_repo_root);
    let source_workspace_id = direct_source.or_else(|| {
        prefer_parent_key
            .then(|| {
                inputs
                    .iter()
                    .find(|input| input.parent_key(&source.repo_key))
                    .map(|input| input.id.clone())
            })
            .flatten()
    });
    let source_match_from_cwd = source_workspace_id.is_none();
    let source_workspace_id = source_workspace_id.or_else(|| {
        open_paths
            .iter()
            .find(|(_, paths)| paths.contains(&source_path))
            .map(|(id, _)| id.clone())
    });
    let entries = crate::worktree::list_existing_worktrees(&source.source_repo_root)
        .map_err(|message| ApiFailure::new("worktree_list_failed", message))?;
    let entries = if let Method::WorktreeOpen(params) = method {
        vec![super::find_worktree_entry(
            entries,
            params.path.clone(),
            params.branch.clone(),
        )?]
    } else {
        entries
    };
    let entries: Vec<_> = entries
        .into_iter()
        .map(|worktree| Entry {
            canonical_path: crate::worktree::canonical_or_original(&worktree.path),
            worktree,
        })
        .collect();
    let identities = if matches!(method, Method::WorktreeOpen(_)) {
        let target = entries
            .first()
            .ok_or_else(|| ApiFailure::new("worktree_not_found", "worktree path not found"))?;
        if target.worktree.is_bare || target.worktree.is_prunable {
            return Err(ApiFailure::new(
                "worktree_not_found",
                "worktree cannot be opened",
            ));
        }
        Some((
            crate::workspace::WorkspaceGitIdentity::discover(&source.source_checkout_path),
            crate::workspace::WorkspaceGitIdentity::discover(&target.worktree.path),
        ))
    } else {
        None
    };
    Ok(ReadData {
        source,
        source_workspace_id,
        source_match_from_cwd,
        source_path,
        repo_root,
        open_paths,
        entries,
        identities,
    })
}

impl ReadData {
    fn revalidate_cwd_matches(&mut self, inputs: &[WorkspaceInput]) -> Result<(), ApiFailure> {
        let target = self
            .entries
            .first()
            .ok_or_else(|| ApiFailure::new("worktree_not_found", "worktree path not found"))?;
        let paths: Vec<_> = inputs
            .iter()
            .map(|input| (input.id.clone(), input.checkout_paths()))
            .collect();
        let matching = |paths: &[(String, Vec<PathBuf>)], target: &PathBuf| {
            paths
                .iter()
                .filter(|(_, paths)| paths.contains(target))
                .map(|(id, _)| id.clone())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let changed = matching(&self.open_paths, &target.canonical_path)
            != matching(&paths, &target.canonical_path)
            || (self.source_match_from_cwd
                && matching(&self.open_paths, &self.source_path)
                    != matching(&paths, &self.source_path));
        if changed {
            return Err(ApiFailure::new(
                "stale_worktree_operation",
                "worktree checkout matches changed during discovery",
            ));
        }
        self.open_paths = paths;
        Ok(())
    }
}

impl App {
    fn worktree_read_inputs(&self) -> Vec<WorkspaceInput> {
        self.state
            .workspaces
            .iter()
            .map(|workspace| WorkspaceInput {
                id: workspace.id.clone(),
                membership: workspace.worktree_space().cloned(),
                git_space: workspace.git_space().cloned(),
                cwd: workspace
                    .resolved_identity_cwd_from(&self.state.terminals, &self.terminal_runtimes),
            })
            .collect()
    }

    pub(super) fn start_api_worktree_read(&mut self, request: Request, respond_to: Sender<String>) {
        self.start_worktree_read(request, respond_to, ReadPurpose::Api);
    }

    pub(crate) fn start_worktree_list_for_dialog(&mut self, ws_idx: usize) {
        let Some(workspace) = self.state.workspaces.get(ws_idx) else {
            return;
        };
        let source_id = workspace.id.clone();
        let mode = self.state.mode;
        let selected_id = self
            .state
            .workspaces
            .get(self.state.selected)
            .map(|workspace| workspace.id.clone());
        let operation = self.next_api_worktree_operation_id();
        self.pending_worktree_open = Some(operation);
        let request = Request {
            id: "tui.worktree.list".into(),
            method: Method::WorktreeList(crate::api::schema::WorktreeListParams {
                workspace_id: Some(source_id.clone()),
                ..Default::default()
            }),
        };
        let (respond_to, response_rx) = std::sync::mpsc::channel();
        self.start_worktree_read(
            request,
            respond_to,
            ReadPurpose::ListDialog {
                operation,
                source_id,
                selected_id,
                mode,
            },
        );
        if let Ok(response) = response_rx.try_recv() {
            if self.pending_worktree_open == Some(operation) {
                self.pending_worktree_open = None;
                if let Ok(error) =
                    serde_json::from_str::<crate::api::schema::ErrorResponse>(&response)
                {
                    self.state.config_diagnostic = Some(error.error.message);
                }
            }
        }
    }

    pub(crate) fn start_worktree_open_from_dialog(
        &mut self,
        params: crate::api::schema::WorktreeOpenParams,
    ) {
        if self.pending_worktree_open.is_some() {
            return;
        }
        let operation = self.next_api_worktree_operation_id();
        self.pending_worktree_open = Some(operation);
        let request = Request {
            id: "tui.worktree.open".into(),
            method: Method::WorktreeOpen(params),
        };
        let (respond_to, response_rx) = std::sync::mpsc::channel();
        self.start_worktree_read(request, respond_to, ReadPurpose::OpenDialog(operation));
        if let Ok(response) = response_rx.try_recv() {
            self.finish_worktree_open_dialog(operation, &response);
        }
    }

    fn finish_worktree_open_dialog(&mut self, operation: u64, response: &str) {
        if self.pending_worktree_open != Some(operation) {
            return;
        }
        self.pending_worktree_open = None;
        if serde_json::from_str::<crate::api::schema::SuccessResponse>(response).is_ok() {
            self.state.worktree_open = None;
            self.state.mode = crate::app::Mode::Terminal;
        } else if let Ok(error) =
            serde_json::from_str::<crate::api::schema::ErrorResponse>(response)
        {
            if let Some(open) = &mut self.state.worktree_open {
                open.error = Some(error.error.message);
            }
        }
    }

    fn start_worktree_read(
        &mut self,
        request: Request,
        respond_to: Sender<String>,
        purpose: ReadPurpose,
    ) {
        let (workspace_id, cwd) = match &request.method {
            Method::WorktreeList(params) => (&params.workspace_id, &params.cwd),
            Method::WorktreeOpen(params) => {
                if params.path.is_some() == params.branch.is_some() {
                    let _ = respond_to.send(encode_error(
                        request.id,
                        "invalid_request",
                        "exactly one of path or branch is required",
                    ));
                    return;
                }
                (&params.workspace_id, &params.cwd)
            }
            _ => return,
        };
        let input = (|| {
            if workspace_id.is_some() && cwd.is_some() {
                return Err(ApiFailure::new(
                    "invalid_request",
                    "only one of workspace_id or cwd may be supplied",
                ));
            }
            if let Some(cwd) = cwd {
                return Ok((None, Some(absolute_user_path(cwd)?)));
            }
            let index = if let Some(id) = workspace_id {
                self.parse_workspace_id(id).ok_or_else(|| {
                    ApiFailure::new("workspace_not_found", format!("workspace {id} not found"))
                })?
            } else {
                self.state
                    .active
                    .or_else(|| {
                        self.state
                            .workspaces
                            .get(self.state.selected)
                            .map(|_| self.state.selected)
                    })
                    .ok_or_else(|| {
                        ApiFailure::new(
                            "invalid_request",
                            "workspace_id or cwd is required when no workspace is active",
                        )
                    })?
            };
            Ok((Some(self.state.workspaces[index].id.clone()), None))
        })();
        let (source_id, cwd) = match input {
            Ok(input) => input,
            Err(error) => {
                let _ = respond_to.send(encode_error(request.id, error.code, error.message));
                return;
            }
        };
        let Ok(permit) = self.worktree_read_slots.clone().try_acquire_owned() else {
            let _ = respond_to.send(encode_error(
                request.id,
                "worktree_busy",
                "too many worktree checks are pending; retry shortly",
            ));
            return;
        };
        let pending = WorktreeReadResult {
            _permit: permit,
            request,
            workspaces: self.worktree_read_inputs(),
            result: Err(ApiFailure::new(
                "worktree_list_failed",
                "worktree discovery did not complete",
            )),
            respond_to,
            purpose,
            target_cwds_revalidated: false,
        };
        let event_tx = self.event_tx.clone();
        let spawn = crate::thread_spawn::spawn_named_with(
            "zynk-worktree-read",
            pending,
            move |mut pending| {
                pending.result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    discover(
                        &pending.workspaces,
                        source_id.as_deref(),
                        cwd,
                        &pending.request.method,
                        matches!(pending.purpose, ReadPurpose::ListDialog { .. }),
                    )
                }))
                .unwrap_or_else(|_| {
                    Err(ApiFailure::new(
                        "worktree_list_failed",
                        "worktree discovery panicked",
                    ))
                });
                let _ = event_tx.blocking_send(AppEvent::WorktreeReadFinished(Box::new(pending)));
            },
        );
        if let Err((mut pending, error)) = spawn {
            pending.result = Err(ApiFailure::new(
                "worktree_list_failed",
                format!("could not start worktree discovery: {error}"),
            ));
            self.handle_api_worktree_read_finished(pending);
        }
    }

    fn revalidate_worktree_cwd_matches(&mut self, mut pending: WorktreeReadResult) {
        pending.target_cwds_revalidated = true;
        let event_tx = self.event_tx.clone();
        let spawned = crate::thread_spawn::spawn_named_with(
            "zynk-worktree-read",
            pending,
            move |mut pending| {
                let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Ok(data) = &mut pending.result {
                        data.revalidate_cwd_matches(&pending.workspaces)?;
                    }
                    Ok::<_, ApiFailure>(())
                }))
                .unwrap_or_else(|_| {
                    Err(ApiFailure::new(
                        "worktree_list_failed",
                        "worktree match validation panicked",
                    ))
                });
                if let Err(error) = checked {
                    pending.result = Err(error);
                }
                let _ = event_tx.blocking_send(AppEvent::WorktreeReadFinished(Box::new(pending)));
            },
        );
        if let Err((mut pending, error)) = spawned {
            pending.result = Err(ApiFailure::new(
                "worktree_list_failed",
                format!("could not start worktree match validation: {error}"),
            ));
            self.handle_api_worktree_read_finished(pending);
        }
    }

    pub(crate) fn handle_api_worktree_read_finished(&mut self, mut result: WorktreeReadResult) {
        if let Some(operation) = result.purpose.operation() {
            let current_dialog = match &result.purpose {
                ReadPurpose::Api => true,
                ReadPurpose::OpenDialog(_) => {
                    self.state.mode == crate::app::Mode::OpenExistingWorktree
                        && self.state.worktree_open.as_ref().is_some_and(|open| {
                            matches!(&result.request.method, Method::WorktreeOpen(params)
                            if params.workspace_id.as_ref() == Some(&open.source_workspace_id))
                        })
                }
                ReadPurpose::ListDialog {
                    selected_id, mode, ..
                } => {
                    self.state.mode == *mode
                        && self
                            .state
                            .workspaces
                            .get(self.state.selected)
                            .map(|workspace| &workspace.id)
                            == selected_id.as_ref()
                }
            };
            if self.pending_worktree_open != Some(operation) || !current_dialog {
                if self.pending_worktree_open == Some(operation) {
                    self.pending_worktree_open = None;
                }
                return;
            }
        }
        let response = match result.result {
            Err(error) => encode_error(result.request.id, error.code, error.message),
            Ok(mut data) => {
                // All path and Git work is already done. Compare provenance by stable ID,
                // not a captured vector index, before using any worker observation.
                let current = self.worktree_read_inputs();
                let changed_cwds = matches!(&result.request.method, Method::WorktreeOpen(_))
                    && current.iter().any(|input| {
                        result
                            .workspaces
                            .iter()
                            .find(|old| old.id == input.id)
                            .is_some_and(|old| old.cwd != input.cwd)
                    });
                if current.len() != result.workspaces.len()
                    || (changed_cwds && result.target_cwds_revalidated)
                    || current.iter().any(|input| {
                        result
                            .workspaces
                            .iter()
                            .find(|old| old.id == input.id)
                            .is_none_or(|old| {
                                old.membership != input.membership
                                    || old.git_space != input.git_space
                                    || (data.source_workspace_id.as_ref() == Some(&input.id)
                                        && old.cwd != input.cwd)
                            })
                    })
                {
                    encode_error(
                        result.request.id,
                        "stale_worktree_operation",
                        "worktree source or workspace provenance changed during discovery",
                    )
                } else if changed_cwds {
                    // Canonicalization and cwd-derived matches stay off the app loop.
                    // One validation phase only; another concurrent change refuses above.
                    result.result = Ok(data);
                    result.workspaces = current;
                    self.revalidate_worktree_cwd_matches(result);
                    return;
                } else {
                    data.source.workspace_idx = data.source_workspace_id.as_ref().and_then(|id| {
                        self.state
                            .workspaces
                            .iter()
                            .position(|workspace| &workspace.id == id)
                    });
                    match result.request.method {
                        Method::WorktreeList(_) => {
                            if let ReadPurpose::ListDialog { source_id, .. } = &result.purpose {
                                self.finish_worktree_list_dialog(
                                    &data,
                                    &result.workspaces,
                                    source_id,
                                );
                            }
                            let worktrees = data
                                .entries
                                .into_iter()
                                .map(|entry| {
                                    self.discovered_worktree_info(
                                        &data.source,
                                        &data.repo_root,
                                        &data.open_paths,
                                        entry,
                                    )
                                })
                                .collect();
                            encode_success(
                                result.request.id,
                                ResponseResult::WorktreeList {
                                    source: self.worktree_source_info(&data.source),
                                    worktrees,
                                },
                            )
                        }
                        Method::WorktreeOpen(params) => {
                            self.finish_discovered_worktree_open(result.request.id, params, data)
                        }
                        _ => encode_error(
                            result.request.id,
                            "invalid_request",
                            "not a worktree read",
                        ),
                    }
                }
            }
        };
        match result.purpose {
            ReadPurpose::Api => {}
            ReadPurpose::OpenDialog(operation) => {
                self.finish_worktree_open_dialog(operation, &response)
            }
            ReadPurpose::ListDialog { .. } => {
                self.pending_worktree_open = None;
                if let Ok(error) =
                    serde_json::from_str::<crate::api::schema::ErrorResponse>(&response)
                {
                    self.state.config_diagnostic = Some(error.error.message);
                }
            }
        }
        let _ = result.respond_to.send(response);
    }

    fn discovered_workspace_idx(
        &self,
        paths: &[(String, Vec<PathBuf>)],
        path: &PathBuf,
    ) -> Option<usize> {
        self.state.workspaces.iter().position(|workspace| {
            paths
                .iter()
                .any(|(id, paths)| id == &workspace.id && paths.contains(path))
        })
    }

    fn finish_worktree_list_dialog(
        &mut self,
        data: &ReadData,
        inputs: &[WorkspaceInput],
        source_id: &str,
    ) {
        let entries: Vec<_> = data
            .entries
            .iter()
            .filter(|entry| !entry.worktree.is_bare && !entry.worktree.is_prunable)
            .map(|entry| crate::app::state::WorktreeOpenEntry {
                path: entry.worktree.path.clone(),
                branch: entry.worktree.branch.clone(),
                is_linked_worktree: entry.canonical_path != data.repo_root,
                already_open_ws_idx: self
                    .discovered_workspace_idx(&data.open_paths, &entry.canonical_path),
            })
            .collect();
        if entries.is_empty() {
            self.state.config_diagnostic = Some("No Git worktrees found for this repo.".into());
            return;
        }
        if let Some(index) = self
            .state
            .workspaces
            .iter()
            .position(|workspace| workspace.id == source_id)
        {
            self.state.selected = index;
        }
        self.state.worktree_open = Some(crate::app::state::WorktreeOpenState {
            source_workspace_id: source_id.to_owned(),
            source_existing_membership: inputs
                .iter()
                .find(|input| input.id == source_id)
                .and_then(|input| input.membership.clone()),
            source_checkout_path: data.source.source_checkout_path.clone(),
            source_repo_root: data.source.source_repo_root.clone(),
            repo_key: data.source.repo_key.clone(),
            repo_name: data.source.repo_name.clone(),
            entries,
            selected: 0,
            query: String::new(),
            search_focused: false,
            error: None,
        });
        self.state.mode = crate::app::Mode::OpenExistingWorktree;
    }

    fn discovered_worktree_info(
        &self,
        source: &WorktreeSource,
        root: &PathBuf,
        open_paths: &[(String, Vec<PathBuf>)],
        entry: Entry,
    ) -> WorktreeInfo {
        WorktreeInfo {
            open_workspace_id: self
                .discovered_workspace_idx(open_paths, &entry.canonical_path)
                .map(|idx| self.public_workspace_id(idx)),
            is_linked_worktree: &entry.canonical_path != root,
            path: entry.worktree.path.display().to_string(),
            branch: entry.worktree.branch,
            is_bare: entry.worktree.is_bare,
            is_prunable: entry.worktree.is_prunable,
            is_detached: entry.worktree.is_detached,
            label: source.repo_name.clone(),
        }
    }

    fn finish_discovered_worktree_open(
        &mut self,
        id: String,
        params: crate::api::schema::WorktreeOpenParams,
        mut data: ReadData,
    ) -> String {
        use crate::api::schema::{EventData, EventEnvelope, EventKind};

        let Some(entry) = data.entries.pop() else {
            return encode_error(id, "worktree_not_found", "worktree path not found");
        };
        let Some((source_identity, target_identity)) = data.identities else {
            return encode_error(
                id,
                "worktree_open_failed",
                "workspace discovery is unavailable",
            );
        };
        let target_is_source = entry.canonical_path == data.source_path;
        let already_open = self.discovered_workspace_idx(&data.open_paths, &entry.canonical_path);
        let created_source = match self.ensure_source_parent_membership_with_identity(
            &mut data.source,
            !(target_is_source && already_open.is_none()),
            Some(source_identity),
        ) {
            Ok(created) => created,
            Err(error) => return encode_error(id, error.code, error.message),
        };
        let (ws_idx, created) = if let Some(index) = already_open {
            if params.focus {
                self.state.switch_workspace(index);
            }
            (index, false)
        } else if target_is_source {
            let Some(index) = data.source.workspace_idx else {
                return encode_error(
                    id,
                    "worktree_open_failed",
                    "source workspace is unavailable",
                );
            };
            if params.focus {
                self.state.switch_workspace(index);
            }
            (index, created_source)
        } else {
            match self.create_workspace_with_git_identity(
                entry.worktree.path.clone(),
                params.focus,
                Some(target_identity),
            ) {
                Ok(index) => (index, true),
                Err(error) => return encode_error(id, "worktree_open_failed", error.to_string()),
            }
        };
        self.mark_worktree_membership(
            &data.source,
            ws_idx,
            entry.worktree.path.clone(),
            entry.canonical_path != data.repo_root,
            !created,
        );
        if let Some(label) = params.label {
            let workspace_id = self.public_workspace_id(ws_idx);
            if let Some(workspace) = self.state.workspaces.get_mut(ws_idx) {
                workspace.set_custom_name(label.clone());
                crate::logging::workspace_renamed(&workspace.id);
            }
            if !created {
                self.emit_event(EventEnvelope {
                    event: EventKind::WorkspaceRenamed,
                    data: EventData::WorkspaceRenamed {
                        workspace_id,
                        label,
                    },
                });
            }
        }
        self.state.mark_session_dirty();
        if created {
            self.emit_workspace_open_events(ws_idx);
        }
        let mut worktree =
            self.discovered_worktree_info(&data.source, &data.repo_root, &data.open_paths, entry);
        worktree.open_workspace_id = Some(self.public_workspace_id(ws_idx));
        let tab_idx = self.state.workspaces[ws_idx].active_tab;
        let (Some(tab), Some(root_pane)) = (
            self.tab_info(ws_idx, tab_idx),
            self.root_pane_info(ws_idx, tab_idx),
        ) else {
            return encode_error(
                id,
                "worktree_open_failed",
                "opened workspace has no active pane",
            );
        };
        encode_success(
            id,
            ResponseResult::WorktreeOpened {
                workspace: self.workspace_info(ws_idx),
                tab,
                root_pane,
                worktree,
                already_open: already_open.is_some(),
            },
        )
    }
}
