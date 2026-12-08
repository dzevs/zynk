// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use ratatui::layout::Direction;
use tokio::sync::{mpsc, Notify};
use tracing::{error, warn};

#[cfg(test)]
use crate::detect::AgentState;
use crate::events::AppEvent;
use crate::layout::{Node, PaneId, TileLayout};
use crate::pane::{PaneLaunchEnv, PaneState};
use crate::render_signal::RenderSignal;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};
use crate::workspace::Workspace;

use super::snapshot::{
    PaneAgentSessionSnapshot, PaneHistorySnapshot, TabHistorySnapshot, WorkspaceHistorySnapshot,
};
use super::{
    DirectionSnapshot, LayoutSnapshot, SessionHistorySnapshot, SessionSnapshot, TabSnapshot,
    WorkspaceSnapshot,
};

struct AgentRestoreState<'a> {
    enabled: bool,
    resumed_sessions: &'a mut HashSet<String>,
    conflicting_sessions: &'a HashSet<String>,
}

struct PaneRestoreStartup<'a> {
    restore_plan: Option<crate::agent_resume::AgentResumePlan>,
    initial_history_ansi: Option<&'a str>,
    duplicate_agent_session: bool,
    reserved_agent_session: Option<String>,
}

/// What KIND of restore this is, so the two flags that differ between a cold restore and
/// a live handoff travel together instead of as two more positional booleans.
#[derive(Debug, Clone, Copy)]
struct RestoreMode {
    /// Whether a native agent pane may resume on restore.
    resume_agents: bool,
    /// Whether this is a live HANDOFF into a replacement server rather than a cold
    /// restore of a saved session. Only a handoff re-applies the hook retirement fences:
    /// after a handoff the agent processes are still running, so a retirement they
    /// earned in the old process is still true in this one, while after a full restart
    /// they are gone and a carried fence could only refuse a legitimate resume.
    handoff: bool,
}

struct RestoreRuntimeContext<'a> {
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'a>,
    resume_agents_on_restore: bool,
    handoff: bool,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
}

type RestoredSession = (
    Vec<Workspace>,
    HashMap<TerminalId, TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
);
type RestoredWorkspace = (
    Workspace,
    Vec<TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
);
type RestoredTab = (
    crate::workspace::Tab,
    Vec<TerminalState>,
    HashMap<TerminalId, TerminalRuntime>,
    HashMap<PaneId, u32>,
);
type RestoreFailures<T> = (T, usize);

/// Restore workspaces from a snapshot. Each pane gets a fresh shell in its saved cwd.
pub fn restore(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    default_shell: &str,
    shell_mode: crate::config::ShellModeConfig,
    resume_agents_on_restore: bool,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoredSession {
    let mut imported_panes = HashMap::new();
    restore_with_imports(
        snapshot,
        history,
        rows,
        cols,
        scrollback_limit_bytes,
        crate::pane::PaneShellConfig::new(default_shell, shell_mode),
        resume_agents_on_restore,
        &mut imported_panes,
        events,
        render_notify,
        render_dirty,
    )
}

pub fn restore_handoff(
    snapshot: &SessionSnapshot,
    scrollback_limit_bytes: usize,
    default_shell: &str,
    shell_mode: crate::config::ShellModeConfig,
    imports: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> std::io::Result<RestoredSession> {
    restore_with_imports_strict(
        snapshot,
        None,
        24,
        80,
        scrollback_limit_bytes,
        crate::pane::PaneShellConfig::new(default_shell, shell_mode),
        true,
        imports,
        events,
        render_notify,
        render_dirty,
    )
}

pub fn handoff_pane_aliases(
    snapshot: &SessionSnapshot,
    workspaces: &[Workspace],
) -> HashMap<u32, PaneId> {
    let mut aliases = HashMap::new();
    for (ws_snap, workspace) in snapshot.workspaces.iter().zip(workspaces) {
        for (tab_snap, tab) in ws_snap.tabs.iter().zip(&workspace.tabs) {
            let old_ids = collect_snapshot_pane_ids(&tab_snap.layout);
            let new_ids = tab.layout.pane_ids();
            for (old_id, new_id) in old_ids.into_iter().zip(new_ids) {
                if old_id != new_id.raw() {
                    aliases.insert(old_id, new_id);
                }
            }
        }
    }
    aliases
}

fn collect_snapshot_pane_ids(node: &LayoutSnapshot) -> Vec<u32> {
    let mut ids = Vec::new();
    collect_snapshot_ids_inner(node, &mut ids);
    ids
}

fn collect_snapshot_ids_inner(node: &LayoutSnapshot, ids: &mut Vec<u32>) {
    match node {
        LayoutSnapshot::Pane(id) => ids.push(*id),
        LayoutSnapshot::Split { first, second, .. } => {
            collect_snapshot_ids_inner(first, ids);
            collect_snapshot_ids_inner(second, ids);
        }
    }
}

struct SnapshotAgentSessionConflicts {
    keys: HashSet<String>,
    descriptions: Vec<String>,
}

fn conflicting_snapshot_agent_sessions(
    snapshot: &SessionSnapshot,
) -> SnapshotAgentSessionConflicts {
    let mut owners: HashMap<String, (String, Vec<String>)> = HashMap::new();
    for (workspace_index, workspace) in snapshot.workspaces.iter().enumerate() {
        let workspace_label = workspace
            .id
            .clone()
            .unwrap_or_else(|| format!("workspace[{workspace_index}]"));
        for tab in &workspace.tabs {
            for old_pane_id in collect_snapshot_pane_ids(&tab.layout) {
                let Some(session) = tab
                    .panes
                    .get(&old_pane_id)
                    .and_then(|pane| pane.agent_session.as_ref())
                    .and_then(persisted_agent_session_from_snapshot)
                else {
                    continue;
                };
                let key = crate::agent_resume::dedupe_key(
                    &session.source,
                    &session.agent,
                    &session.session_ref,
                );
                let descriptor = format!(
                    "{}/{} {:?} {}",
                    session.source,
                    session.agent,
                    session.session_ref.kind,
                    session.session_ref.value
                );
                let pane_label = workspace
                    .public_pane_numbers
                    .get(&old_pane_id)
                    .map(|number| {
                        format!(
                            "{}:p{}",
                            workspace_label,
                            crate::workspace::encode_public_number(*number)
                        )
                    })
                    .unwrap_or_else(|| format!("{workspace_label}/pane[{old_pane_id}]"));
                owners
                    .entry(key)
                    .or_insert_with(|| (descriptor, Vec::new()))
                    .1
                    .push(pane_label);
            }
        }
    }

    let mut conflicts: Vec<_> = owners
        .into_iter()
        .filter(|(_, (_, owners))| owners.len() > 1)
        .collect();
    conflicts.sort_by(|left, right| left.0.cmp(&right.0));
    let mut keys = HashSet::new();
    let mut descriptions = Vec::new();
    for (key, (session, mut panes)) in conflicts {
        panes.sort();
        let panes = panes.join(", ");
        descriptions.push(format!("{session} on {panes}"));
        keys.insert(key);
    }
    SnapshotAgentSessionConflicts { keys, descriptions }
}

pub(crate) fn snapshot_agent_session_conflict_diagnostic(
    snapshot: &SessionSnapshot,
) -> Option<String> {
    let conflicts = conflicting_snapshot_agent_sessions(snapshot);
    (!conflicts.descriptions.is_empty()).then(|| {
        format!(
            "Duplicate agent session detected: {}. The complete layout was preserved: cold restore uses plain shells, live handoff keeps imported processes, and every conflicting identity anchor was removed.",
            conflicts.descriptions.join("; ")
        )
    })
}

fn migrated_public_pane_numbers_by_old_raw(
    snap: &WorkspaceSnapshot,
    next_public_pane_number: &mut usize,
) -> HashMap<u32, usize> {
    let mut public_numbers = snap.public_pane_numbers.clone();
    for tab in &snap.tabs {
        let mut pane_ids = Vec::new();
        collect_layout_snapshot_pane_ids(&tab.layout, &mut pane_ids);
        for old_raw in pane_ids {
            public_numbers.entry(old_raw).or_insert_with(|| {
                let number = *next_public_pane_number;
                *next_public_pane_number += 1;
                number
            });
        }
    }
    public_numbers
}

fn collect_layout_snapshot_pane_ids(node: &LayoutSnapshot, ids: &mut Vec<u32>) {
    match node {
        LayoutSnapshot::Pane(id) => ids.push(*id),
        LayoutSnapshot::Split { first, second, .. } => {
            collect_layout_snapshot_pane_ids(first, ids);
            collect_layout_snapshot_pane_ids(second, ids);
        }
    }
}

fn restore_with_imports_strict(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'_>,
    resume_agents_on_restore: bool,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> std::io::Result<RestoredSession> {
    let (restored, failed_imports) = restore_with_imports_and_failures(
        snapshot,
        history,
        rows,
        cols,
        scrollback_limit_bytes,
        shell_config,
        RestoreMode {
            resume_agents: resume_agents_on_restore,
            handoff: true,
        },
        imported_panes,
        events,
        render_notify,
        render_dirty,
    );
    if failed_imports > 0 {
        return Err(std::io::Error::other(format!(
            "handoff failed to restore {failed_imports} imported pane runtime(s)"
        )));
    }
    if !imported_panes.is_empty() {
        return Err(std::io::Error::other(format!(
            "handoff import did not consume {} pane runtime(s)",
            imported_panes.len()
        )));
    }
    Ok(restored)
}

fn restore_with_imports(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'_>,
    resume_agents_on_restore: bool,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoredSession {
    restore_with_imports_and_failures(
        snapshot,
        history,
        rows,
        cols,
        scrollback_limit_bytes,
        shell_config,
        RestoreMode {
            resume_agents: resume_agents_on_restore,
            handoff: false,
        },
        imported_panes,
        events,
        render_notify,
        render_dirty,
    )
    .0
}

fn restore_with_imports_and_failures(
    snapshot: &SessionSnapshot,
    history: Option<&SessionHistorySnapshot>,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    shell_config: crate::pane::PaneShellConfig<'_>,
    mode: RestoreMode,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    events: mpsc::Sender<AppEvent>,
    render_notify: Arc<Notify>,
    render_dirty: Arc<RenderSignal>,
) -> RestoreFailures<RestoredSession> {
    let history = history.filter(|history| {
        let matches = history
            .layout_fingerprint
            .as_ref()
            .is_none_or(|fingerprint| {
                super::snapshot::layout_fingerprint(snapshot).as_ref() == Some(fingerprint)
            });
        if !matches {
            warn!("ignoring pane history with a different session layout fingerprint");
        }
        matches
    });
    let mut workspaces = Vec::new();
    let mut terminals = HashMap::new();
    let mut terminal_runtimes = HashMap::new();
    let mut resumed_agent_sessions = HashSet::new();
    let conflicts = conflicting_snapshot_agent_sessions(snapshot);
    for conflict in &conflicts.descriptions {
        warn!(
            conflict,
            "snapshot contains a duplicate agent session; preserving the panes and dropping every conflicting identity anchor"
        );
    }
    let conflicting_agent_sessions = conflicts.keys;
    let mut failed_imports = 0;
    for (idx, ws_snap) in snapshot.workspaces.iter().enumerate() {
        let runtime_context = RestoreRuntimeContext {
            scrollback_limit_bytes,
            shell_config,
            resume_agents_on_restore: mode.resume_agents,
            handoff: mode.handoff,
            events: events.clone(),
            render_notify: render_notify.clone(),
            render_dirty: render_dirty.clone(),
        };
        let (restored, workspace_failed_imports) = restore_workspace(
            ws_snap,
            history.and_then(|history| history.workspaces.get(idx)),
            rows,
            cols,
            &runtime_context,
            &mut resumed_agent_sessions,
            &conflicting_agent_sessions,
            imported_panes,
        );
        failed_imports += workspace_failed_imports;
        if let Some((workspace, restored_terminals, restored_runtimes)) = restored {
            for terminal in restored_terminals {
                terminals.insert(terminal.id.clone(), terminal);
            }
            terminal_runtimes.extend(restored_runtimes);
            workspaces.push(workspace);
        }
    }
    crate::workspace::reserve_workspace_ids(&workspaces);
    ((workspaces, terminals, terminal_runtimes), failed_imports)
}

fn restore_workspace(
    snap: &WorkspaceSnapshot,
    history: Option<&WorkspaceHistorySnapshot>,
    rows: u16,
    cols: u16,
    runtime_context: &RestoreRuntimeContext<'_>,
    resumed_agent_sessions: &mut HashSet<String>,
    conflicting_agent_sessions: &HashSet<String>,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
) -> RestoreFailures<Option<RestoredWorkspace>> {
    let mut tabs = Vec::new();
    let mut terminals = Vec::new();
    let mut terminal_runtimes = HashMap::new();
    let workspace_id = snap
        .id
        .clone()
        .unwrap_or_else(crate::workspace::generate_workspace_id);
    let mut next_public_pane_number = snap
        .public_pane_numbers
        .values()
        .copied()
        .max()
        .and_then(|max| max.checked_add(1))
        .unwrap_or(1)
        .max(snap.next_public_pane_number);
    let public_pane_numbers_by_old_raw =
        migrated_public_pane_numbers_by_old_raw(snap, &mut next_public_pane_number);
    let public_pane_ids_by_old_raw: HashMap<u32, String> = public_pane_numbers_by_old_raw
        .iter()
        .map(|(old_raw, public_number)| {
            (
                *old_raw,
                format!(
                    "{}:p{}",
                    workspace_id,
                    crate::workspace::encode_public_number(*public_number)
                ),
            )
        })
        .collect();
    let mut public_pane_numbers = HashMap::new();
    let mut next_public_tab_number = snap
        .public_tab_numbers
        .iter()
        .copied()
        .max()
        .and_then(|max| max.checked_add(1))
        .unwrap_or(1)
        .max(snap.next_public_tab_number);
    let mut failed_imports = 0;

    for (idx, tab_snap) in snap.tabs.iter().enumerate() {
        let (restored_tab, tab_failed_imports) = restore_tab(
            tab_snap,
            history.and_then(|history| history.tabs.get(idx)),
            idx + 1,
            rows,
            cols,
            runtime_context,
            resumed_agent_sessions,
            conflicting_agent_sessions,
            imported_panes,
            &public_pane_ids_by_old_raw,
            &workspace_id,
        );
        failed_imports += tab_failed_imports;
        let Some((mut tab, restored_terminals, restored_runtimes, reverse_id_map)) = restored_tab
        else {
            continue;
        };
        if let Some(public_tab_number) = snap.public_tab_numbers.get(idx).copied() {
            tab.number = public_tab_number;
        }
        next_public_tab_number = next_public_tab_number.max(tab.number + 1);
        for pane_id in tab.layout.pane_ids() {
            let public_number = public_pane_numbers_by_old_raw
                .get(
                    &reverse_id_map
                        .get(&pane_id)
                        .copied()
                        .unwrap_or(pane_id.raw()),
                )
                .copied()
                .unwrap_or_else(|| {
                    let number = next_public_pane_number;
                    next_public_pane_number += 1;
                    number
                });
            public_pane_numbers.insert(pane_id, public_number);
            next_public_pane_number = next_public_pane_number.max(public_number + 1);
        }
        terminals.extend(restored_terminals);
        terminal_runtimes.extend(restored_runtimes);
        tabs.push(tab);
    }

    if tabs.is_empty() {
        return (None, failed_imports);
    }

    let worktree_space = restored_worktree_space_membership(snap.worktree_space.clone());
    let (cached_git_space, cached_auto_label, cached_git_status_key) =
        crate::workspace::discover_workspace_git_identity(&snap.identity_cwd);

    (
        Some(Workspace {
            id: workspace_id,
            custom_name: snap.custom_name.clone(),
            identity_cwd: snap.identity_cwd.clone(),
            cached_identity_cwd: snap.identity_cwd.clone(),
            cached_auto_label,
            cached_git_status_key,
            cached_git_branch: crate::workspace::git_branch(&snap.identity_cwd),
            cached_git_ahead_behind: None,
            cached_git_space,
            worktree_space,
            metadata_tokens: crate::metadata_tokens::MetadataTokens::default(),
            metadata_token_sequences: HashMap::new(),
            public_pane_numbers,
            next_public_pane_number,
            next_public_tab_number,
            active_tab: snap.active_tab.min(tabs.len().saturating_sub(1)),
            tabs,
            #[cfg(test)]
            test_runtimes: HashMap::new(),
        })
        .map(|workspace| (workspace, terminals, terminal_runtimes)),
        failed_imports,
    )
}

/// Re-apply a pane's hook RETIREMENT fences, and ONLY on a live handoff.
///
/// After a handoff the agent processes are still running, so a retirement they earned in
/// the old server is still true in the new one, and the fences have to be in place before
/// the replacement accepts a single report — otherwise an ordinary same-session report
/// re-anchors a released session and the message addressed to it reads `received`
/// (Gate-3 arbiter `msg_24fa384d30dfa9af`). A COLD restore deliberately ignores the
/// field: those processes are gone, every session restarts under the fresh-session rule,
/// and a carried fence could only refuse a legitimate resume.
fn apply_handoff_hook_retirement(
    terminal: &mut TerminalState,
    handoff: bool,
    retirement: Option<crate::terminal::state::HookRetirementSnapshot>,
) {
    if !handoff {
        return;
    }
    if let Some(retirement) = retirement {
        let imported_at = std::time::Instant::now();
        terminal.restore_hook_retirement(retirement, imported_at);
        // The old detector can observe an exit AFTER capture. No snapshot can
        // prove its transferred identity is still alive when the importer starts.
        terminal.require_imported_hook_identity_confirmation(imported_at);
    }
}

fn restored_worktree_space_membership(
    space: Option<crate::workspace::WorktreeSpaceMembership>,
) -> Option<crate::workspace::WorktreeSpaceMembership> {
    space.filter(|space| {
        space.checkout_path.exists()
            && crate::workspace::git_space_metadata(&space.checkout_path)
                .is_some_and(|current| current.key == space.key)
    })
}

fn unavailable_restored_terminal(
    pane: Option<&super::snapshot::PaneSnapshot>,
    cwd: PathBuf,
    reason: String,
    duplicate_agent_session: bool,
) -> TerminalState {
    warn!(cwd = %cwd.display(), reason, "preserving unavailable restored pane");
    let mut terminal = TerminalState::new(TerminalId::alloc(), cwd);
    terminal.restore_error = Some(reason);
    if let Some(pane) = pane {
        terminal.manual_label = pane.label.clone();
        terminal.launch_argv = pane.launch_argv.clone();
        if let Some(session) =
            restored_terminal_agent_session(pane.agent_session.as_ref(), duplicate_agent_session)
        {
            terminal.set_persisted_agent_session(session);
        }
        match (
            pane.agent_name.as_ref(),
            pane.managed_agent_kind
                .as_deref()
                .and_then(crate::detect::parse_canonical_agent_label),
        ) {
            (Some(name), Some(agent)) => terminal.restore_managed_agent(name.clone(), agent),
            (Some(name), None) => terminal.set_agent_name(name.clone()),
            _ => {}
        }
    }
    terminal
}

fn restore_tab(
    snap: &TabSnapshot,
    history: Option<&TabHistorySnapshot>,
    number: usize,
    rows: u16,
    cols: u16,
    runtime_context: &RestoreRuntimeContext<'_>,
    resumed_agent_sessions: &mut HashSet<String>,
    conflicting_agent_sessions: &HashSet<String>,
    imported_panes: &mut HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>,
    public_pane_ids_by_old_raw: &HashMap<u32, String>,
    workspace_id: &str,
) -> RestoreFailures<Option<RestoredTab>> {
    let (node, id_map) = restore_node_remapped(&snap.layout);
    let reverse_id_map: HashMap<PaneId, u32> = id_map
        .iter()
        .map(|(&old_id, &new_id)| (new_id, old_id))
        .collect();
    let pane_ids = collect_pane_ids(&node);

    let mut panes = HashMap::new();
    let mut terminals = Vec::new();
    let mut terminal_runtimes = HashMap::new();
    let mut failed_imports = 0;
    for id in &pane_ids {
        let old_id = reverse_id_map.get(id);
        let saved_pane = old_id.and_then(|old_id| snap.panes.get(old_id));
        let saved_cwd = saved_pane
            .map(|p| p.cwd.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()));

        let cwd = saved_cwd;

        let saved_label = saved_pane.and_then(|p| p.label.clone());
        let saved_agent_name = saved_pane.and_then(|p| p.agent_name.clone());
        let saved_managed_agent = saved_pane
            .and_then(|pane| pane.managed_agent_kind.as_deref())
            .and_then(|kind| {
                let agent = crate::detect::parse_canonical_agent_label(kind);
                if agent.is_none() {
                    warn!(%kind, "ignoring invalid saved managed agent kind");
                }
                agent
            });
        let saved_launch_argv = saved_pane.and_then(|p| p.launch_argv.clone());
        let saved_agent_session = saved_pane.and_then(|p| p.agent_session.as_ref());
        let saved_hook_retirement = saved_pane.and_then(|p| p.hook_retirement.clone());
        let saved_history =
            old_id.and_then(|old_id| history.and_then(|history| history.panes.get(old_id)));
        let startup = {
            let mut agent_restore = AgentRestoreState {
                enabled: runtime_context.resume_agents_on_restore,
                resumed_sessions: resumed_agent_sessions,
                conflicting_sessions: conflicting_agent_sessions,
            };
            pane_restore_startup(
                saved_agent_session,
                saved_history,
                &mut agent_restore,
                saved_launch_argv.as_deref(),
            )
        };
        let initial_restore_agent = startup
            .restore_plan
            .as_ref()
            .and_then(|plan| crate::detect::parse_agent_label(&plan.agent));

        let old_pane_id = reverse_id_map.get(id).copied();
        let public_pane_id = old_pane_id
            .and_then(|old_id| public_pane_ids_by_old_raw.get(&old_id))
            .map(String::as_str);
        // Restore the pane identity triple (ZYNK_WORKSPACE_ID/ZYNK_TAB_ID/
        // ZYNK_PANE_ID) so a restored pane keeps the id it had before.
        let launch_env = public_pane_id
            .map(|pane_id| {
                PaneLaunchEnv::from_extra(Vec::new()).with_identity(
                    workspace_id.to_string(),
                    crate::workspace::public_tab_id_for_number(workspace_id, number),
                    pane_id.to_string(),
                )
            })
            .unwrap_or_default();
        // A duplicate snapshot identity invalidates both anchors, not either
        // running process. Handoff keeps the imported PTY alive while
        // `restored_terminal_agent_session` and `pane_restore_startup` drop the
        // conflicting identity/resume state.
        let imported_runtime = old_pane_id.and_then(|old_id| imported_panes.remove(&old_id));
        let was_imported = imported_runtime.is_some();
        let handoff_hook = imported_runtime
            .as_ref()
            .and_then(|imported| imported.state.hook_state.clone());
        let handoff_terminal_anchor = imported_runtime
            .as_ref()
            .and_then(|imported| imported.state.terminal_anchor.clone());
        if !was_imported && !cwd.is_dir() {
            if let Some(key) = startup.reserved_agent_session.as_deref() {
                resumed_agent_sessions.remove(key);
            }
            let terminal = unavailable_restored_terminal(
                saved_pane,
                cwd,
                "Saved directory is unavailable. Restore the directory and restart this session."
                    .into(),
                startup.duplicate_agent_session,
            );
            panes.insert(*id, PaneState::new(terminal.id.clone()));
            terminals.push(terminal);
            continue;
        }
        let pending_native_agent_restore = if was_imported {
            None
        } else {
            startup.restore_plan.clone()
        };
        if let Some(plan) = pending_native_agent_restore {
            let terminal_id = TerminalId::alloc();
            let mut terminal = TerminalState::new(terminal_id.clone(), cwd.clone())
                .with_pending_agent_resume_plan(plan);
            // Carry the original launch argv onto the deferred terminal so a re-snapshot taken
            // before the resume actually launches still preserves the operator's flags. Do NOT set
            // respawn_shell_on_exit — that is the handoff lifecycle, not native agent resume.
            if let Some(argv) = saved_launch_argv.clone() {
                terminal = terminal.with_launch_argv(argv);
            }
            if let Some(label) = saved_label {
                terminal.set_manual_label(label);
            }
            match (saved_agent_name, saved_managed_agent) {
                (Some(name), Some(kind)) => terminal.restore_managed_agent(name, kind),
                (Some(name), None) => terminal.set_agent_name(name),
                (None, _) => {}
            }
            if let Some(agent) = initial_restore_agent {
                terminal.seed_restored_agent_presentation(agent);
            }
            if let Some(session) = restored_terminal_agent_session(
                saved_agent_session,
                startup.duplicate_agent_session,
            ) {
                terminal.set_persisted_agent_session(session);
            }
            apply_handoff_hook_retirement(
                &mut terminal,
                runtime_context.handoff,
                saved_hook_retirement,
            );
            panes.insert(*id, PaneState::new(terminal_id));
            terminals.push(terminal);
            continue;
        }

        let runtime_result = if let Some(imported) = imported_runtime {
            TerminalRuntime::from_handoff_fd(
                crate::handoff_runtime::ImportedHandoffRuntime {
                    master_fd: imported.master_fd,
                    state: imported.state.with_pane_id(*id),
                },
                runtime_context.scrollback_limit_bytes,
                crate::terminal_theme::TerminalTheme::default(),
                None,
                runtime_context.events.clone(),
                runtime_context.render_notify.clone(),
                runtime_context.render_dirty.clone(),
            )
        } else {
            TerminalRuntime::spawn_with_initial_history(
                *id,
                rows,
                cols,
                cwd.clone(),
                runtime_context.scrollback_limit_bytes,
                crate::terminal_theme::TerminalTheme::default(),
                None,
                runtime_context.shell_config,
                &launch_env,
                startup.initial_history_ansi,
                runtime_context.events.clone(),
                runtime_context.render_notify.clone(),
                runtime_context.render_dirty.clone(),
            )
        };

        match runtime_result {
            Ok(runtime) => {
                let terminal_id = TerminalId::alloc();
                let mut terminal = TerminalState::new(terminal_id.clone(), cwd.clone());
                if was_imported {
                    if let Some(argv) = saved_launch_argv {
                        terminal = terminal.with_launch_argv(argv).with_respawn_shell_on_exit();
                    }
                }
                if let Some(label) = saved_label {
                    terminal.set_manual_label(label);
                }
                match (saved_agent_name, saved_managed_agent) {
                    (Some(name), Some(kind)) if was_imported => {
                        terminal.restore_managed_agent(name, kind)
                    }
                    (Some(_), Some(_)) => {}
                    (Some(name), None) => terminal.set_agent_name(name),
                    (None, _) => {}
                }
                if let Some(agent) = initial_restore_agent {
                    terminal.seed_restored_agent_presentation(agent);
                }
                if let Some(session) = restored_terminal_agent_session(
                    saved_agent_session,
                    startup.duplicate_agent_session,
                ) {
                    terminal.set_persisted_agent_session(session);
                }
                apply_handoff_hook_retirement(
                    &mut terminal,
                    runtime_context.handoff,
                    saved_hook_retirement,
                );
                if runtime_context.handoff {
                    if let Some((pid, start_time)) =
                        runtime.child_pid().zip(runtime.child_start_time())
                    {
                        let root = crate::platform::ProcessPrincipal { pid, start_time };
                        if let Some(anchor) = handoff_terminal_anchor {
                            anchor.restore(&mut terminal, root);
                        }
                        if let Some(hook) = handoff_hook {
                            hook.restore(&mut terminal, root);
                        }
                    }
                }
                let terminal_id = terminal.id.clone();
                panes.insert(*id, PaneState::new(terminal_id.clone()));
                terminal_runtimes.insert(terminal_id, runtime);
                terminals.push(terminal);
            }
            Err(e) => {
                if let Some(key) = startup.reserved_agent_session.as_deref() {
                    resumed_agent_sessions.remove(key);
                }
                if was_imported {
                    failed_imports += 1;
                    error!(
                        tab = ?snap.custom_name,
                        pane_id = id.raw(),
                        err = %e,
                        "failed to restore imported pane"
                    );
                }
                error!(
                    tab = ?snap.custom_name,
                    pane_id = id.raw(),
                    err = %e,
                    "failed to restore pane"
                );
                if !was_imported {
                    let terminal = unavailable_restored_terminal(
                        saved_pane,
                        cwd,
                        format!("Could not start the saved shell: {e}. Fix the shell configuration and restart this session."),
                        startup.duplicate_agent_session,
                    );
                    panes.insert(*id, PaneState::new(terminal.id.clone()));
                    terminals.push(terminal);
                }
            }
        }
    }

    if panes.is_empty() {
        warn!(
            tab = ?snap.custom_name,
            "no panes could be restored for tab, dropping it"
        );
        return (None, failed_imports);
    }

    let surviving: HashSet<PaneId> = panes.keys().copied().collect();
    let Some(node) = prune_restored_node(node, &surviving) else {
        warn!(
            tab = ?snap.custom_name,
            "restored tab lost all panes after pruning missing layout nodes"
        );
        return (None, failed_imports);
    };
    let pane_ids = collect_pane_ids(&node);
    let Some(focus) = resolve_restored_pane(snap.focused, &id_map, &surviving, &pane_ids) else {
        return (None, failed_imports);
    };
    let Some(root_pane) = resolve_restored_pane(snap.root_pane, &id_map, &surviving, &pane_ids)
    else {
        return (None, failed_imports);
    };
    let layout = TileLayout::from_saved(node, focus);

    (
        Some((
            crate::workspace::Tab {
                custom_name: snap.custom_name.clone(),
                number,
                root_pane,
                layout,
                panes,
                #[cfg(test)]
                runtimes: HashMap::new(),
                zoomed: snap.zoomed,
                events: runtime_context.events.clone(),
                render_notify: runtime_context.render_notify.clone(),
                render_dirty: runtime_context.render_dirty.clone(),
            },
            terminals,
            terminal_runtimes,
            reverse_id_map,
        )),
        failed_imports,
    )
}

fn pane_restore_startup<'a>(
    session: Option<&PaneAgentSessionSnapshot>,
    history: Option<&'a PaneHistorySnapshot>,
    agent_restore: &mut AgentRestoreState<'_>,
    original_argv: Option<&[String]>,
) -> PaneRestoreStartup<'a> {
    // Native agent resume owns the conversation history. If a pane has a
    // resumable agent session and resume is enabled, do not replay saved pane
    // presentation history into that terminal, even when this pane is a
    // duplicate suppressed by session de-duplication.
    let restore_plan = session.and_then(|session| {
        restore_plan_for_snapshot(session, agent_restore.enabled, original_argv)
    });
    let has_native_agent_restore = restore_plan.is_some();
    let snapshot_session_key =
        session
            .and_then(persisted_agent_session_from_snapshot)
            .map(|session| {
                crate::agent_resume::dedupe_key(
                    &session.source,
                    &session.agent,
                    &session.session_ref,
                )
            });
    // Reserve before spawning so later panes in the same restore pass cannot
    // launch the same native agent session. The caller rolls this reservation
    // back if runtime spawn fails before any agent process is started.
    let mut reserved_agent_session = None;
    let duplicate_agent_session = snapshot_session_key
        .as_ref()
        .is_some_and(|key| agent_restore.conflicting_sessions.contains(key))
        || restore_plan.as_ref().is_some_and(|plan| {
            if agent_restore
                .resumed_sessions
                .insert(plan.dedupe_key.clone())
            {
                reserved_agent_session = Some(plan.dedupe_key.clone());
                false
            } else {
                true
            }
        });
    let restore_plan = if duplicate_agent_session {
        None
    } else {
        restore_plan
    };

    PaneRestoreStartup {
        restore_plan,
        initial_history_ansi: if has_native_agent_restore {
            None
        } else {
            history.map(|history| history.ansi.as_str())
        },
        duplicate_agent_session,
        reserved_agent_session,
    }
}

fn restore_plan_for_snapshot(
    session: &PaneAgentSessionSnapshot,
    resume_agents_on_restore: bool,
    original_argv: Option<&[String]>,
) -> Option<crate::agent_resume::AgentResumePlan> {
    if !resume_agents_on_restore {
        return None;
    }
    let persisted = persisted_agent_session_from_snapshot(session)?;
    crate::agent_resume::plan(
        &session.source,
        &session.agent,
        &persisted.session_ref,
        original_argv,
    )
}

fn persisted_agent_session_from_snapshot(
    session: &PaneAgentSessionSnapshot,
) -> Option<crate::agent_resume::PersistedAgentSession> {
    crate::agent_resume::session_ref_from_snapshot(
        &session.source,
        &session.agent,
        session.kind,
        &session.value,
    )
}

fn restored_terminal_agent_session(
    session: Option<&PaneAgentSessionSnapshot>,
    duplicate_agent_session: bool,
) -> Option<crate::agent_resume::PersistedAgentSession> {
    if duplicate_agent_session {
        return None;
    }
    session.and_then(persisted_agent_session_from_snapshot)
}

#[cfg(test)]
fn take_restore_plan_for_snapshot(
    session: &PaneAgentSessionSnapshot,
    resume_agents_on_restore: bool,
    resumed_agent_sessions: &mut HashSet<String>,
) -> Option<crate::agent_resume::AgentResumePlan> {
    restore_plan_for_snapshot(session, resume_agents_on_restore, None)
        .filter(|plan| resumed_agent_sessions.insert(plan.dedupe_key.clone()))
}

pub(super) fn prune_restored_node(node: Node, surviving: &HashSet<PaneId>) -> Option<Node> {
    match node {
        Node::Pane(id) => surviving.contains(&id).then_some(Node::Pane(id)),
        Node::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let first = prune_restored_node(*first, surviving);
            let second = prune_restored_node(*second, surviving);
            match (first, second) {
                (Some(first), Some(second)) => Some(Node::Split {
                    direction,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(remaining), None) | (None, Some(remaining)) => Some(remaining),
                (None, None) => None,
            }
        }
    }
}

pub(super) fn resolve_restored_pane(
    saved_old_id: Option<u32>,
    id_map: &HashMap<u32, PaneId>,
    surviving: &HashSet<PaneId>,
    pane_ids: &[PaneId],
) -> Option<PaneId> {
    saved_old_id
        .and_then(|old_id| id_map.get(&old_id).copied())
        .filter(|pane_id| surviving.contains(pane_id))
        .or_else(|| pane_ids.first().copied())
}

/// Restore a layout tree, remapping every pane ID to a fresh globally unique one.
/// Returns the new tree and a map of old_raw_id → new PaneId.
pub(super) fn restore_node_remapped(snap: &LayoutSnapshot) -> (Node, HashMap<u32, PaneId>) {
    let mut id_map = HashMap::new();
    let node = remap_inner(snap, &mut id_map);
    (node, id_map)
}

fn remap_inner(snap: &LayoutSnapshot, id_map: &mut HashMap<u32, PaneId>) -> Node {
    match snap {
        LayoutSnapshot::Pane(old_id) => {
            let new_id = PaneId::alloc();
            id_map.insert(*old_id, new_id);
            Node::Pane(new_id)
        }
        LayoutSnapshot::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let first_node = remap_inner(first, id_map);
            let second_node = remap_inner(second, id_map);
            let dir = match direction {
                DirectionSnapshot::Horizontal => Direction::Horizontal,
                DirectionSnapshot::Vertical => Direction::Vertical,
            };
            Node::Split {
                direction: dir,
                ratio: *ratio,
                first: Box::new(first_node),
                second: Box::new(second_node),
            }
        }
    }
}

pub(super) fn collect_pane_ids(node: &Node) -> Vec<PaneId> {
    let mut ids = Vec::new();
    collect_ids_inner(node, &mut ids);
    ids
}

fn collect_ids_inner(node: &Node, ids: &mut Vec<PaneId>) {
    match node {
        Node::Pane(id) => ids.push(*id),
        Node::Split { first, second, .. } => {
            collect_ids_inner(first, ids);
            collect_ids_inner(second, ids);
        }
    }
}

#[cfg(test)]
mod tests {
    struct M839RestoredRuntimes(HashMap<TerminalId, TerminalRuntime>);

    impl Drop for M839RestoredRuntimes {
        fn drop(&mut self) {
            for (_, runtime) in self.0.drain() {
                runtime.shutdown();
            }
        }
    }

    #[tokio::test]
    async fn m839a_cold_restore_classifies_legacy_invalid_and_managed_markers() {
        for (kind, expected_name) in [
            (None, Some("worker")),
            (Some("codex"), None),
            (Some("omp"), Some("worker")),
        ] {
            let mut snapshot = snapshot_with_hook_retirement(None);
            let saved = snapshot.workspaces[0].tabs[0].panes.get_mut(&0).unwrap();
            saved.label = Some("manual label".into());
            saved.agent_name = Some("worker".into());
            saved.managed_agent_kind = kind.map(str::to_string);
            saved.agent_session = None;
            let (events, _rx) = mpsc::channel(32);
            let (workspaces, terminals, runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                0,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let runtimes = M839RestoredRuntimes(runtimes);
            assert_eq!(workspaces.len(), 1);
            assert_eq!(terminals.len(), 1);
            assert_eq!(runtimes.0.len(), 1);
            let terminal = terminals.values().next().unwrap();
            assert_eq!(terminal.manual_label.as_deref(), Some("manual label"));
            assert_eq!(
                terminal.agent_name.as_deref(),
                expected_name,
                "kind={kind:?}"
            );
            assert_eq!(terminal.managed_agent_kind(), None);
            assert!(!terminal.managed_agent_launch_pending());
            assert!(!terminal.managed_agent_interactive_ready());
            assert_eq!(terminal.confirmed_hook_owner(), None);
            assert_eq!(terminal.persisted_agent_session, None);
        }
    }

    #[tokio::test]
    async fn m839a_native_resume_restores_active_marker_without_fresh_readiness() {
        let mut snapshot = snapshot_with_hook_retirement(None);
        let saved = snapshot.workspaces[0].tabs[0].panes.get_mut(&0).unwrap();
        saved.label = Some("manual label".into());
        saved.agent_name = Some("worker".into());
        saved.managed_agent_kind = Some("codex".into());
        saved.agent_session = Some(super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:codex".into(),
            agent: "codex".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "saved-session".into(),
        });
        let (events, _rx) = mpsc::channel(32);
        let (workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            true,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let runtimes = M839RestoredRuntimes(runtimes);
        assert_eq!(workspaces.len(), 1);
        assert_eq!(terminals.len(), 1);
        assert!(runtimes.0.is_empty());
        let mut terminal = terminals.into_values().next().unwrap();
        assert!(terminal.pending_agent_resume_plan.is_some());
        assert_eq!(terminal.agent_name.as_deref(), Some("worker"));
        assert_eq!(terminal.manual_label.as_deref(), Some("manual label"));
        assert_eq!(
            terminal.managed_agent_kind(),
            Some(crate::detect::Agent::Codex)
        );
        assert!(!terminal.managed_agent_launch_pending());
        assert!(!terminal.managed_agent_interactive_ready());
        assert_eq!(terminal.next_managed_agent_deadline(), None);
        assert_eq!(
            terminal.effective_known_agent(),
            Some(crate::detect::Agent::Codex)
        );
        assert_eq!(terminal.state, crate::detect::AgentState::Idle);
        assert_eq!(terminal.confirmed_hook_owner(), None);
        assert_eq!(
            terminal
                .persisted_agent_session
                .as_ref()
                .unwrap()
                .session_ref
                .value,
            "saved-session"
        );
        assert!(terminal.hook_authority.is_none());
        assert!(terminal.hook_identity.is_none());
        let fresh = std::time::Instant::now();
        terminal.set_detected_state_with_screen_signals_at(
            Some(crate::detect::Agent::Codex),
            crate::detect::AgentState::Idle,
            false,
            false,
            false,
            false,
            fresh,
        );
        terminal.reconcile_managed_agent_at(fresh, None);
        assert!(terminal.managed_agent_interactive_ready());
        assert!(!terminal.managed_agent_launch_pending());
        assert_eq!(terminal.next_managed_agent_deadline(), None);
        assert_eq!(terminal.agent_name.as_deref(), Some("worker"));
        assert_eq!(
            terminal.managed_agent_kind(),
            Some(crate::detect::Agent::Codex)
        );
        assert_eq!(
            terminal
                .persisted_agent_session
                .as_ref()
                .unwrap()
                .session_ref
                .value,
            "saved-session"
        );
        assert!(terminal.hook_authority.is_none());
        assert!(terminal.hook_identity.is_none());
    }

    #[tokio::test]
    async fn m839a_restore_seed_does_not_supply_visible_blocker_observation() {
        use crate::detect::{Agent, AgentState};
        let mut snapshot = snapshot_with_hook_retirement(None);
        let saved = snapshot.workspaces[0].tabs[0].panes.get_mut(&0).unwrap();
        saved.agent_session = Some(super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "ordinary-saved-session".into(),
        });
        saved.managed_agent_kind = None;
        let (events, _rx) = mpsc::channel(32);
        let (_, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            true,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let _runtimes = M839RestoredRuntimes(runtimes);
        let mut terminal = terminals.into_values().next().unwrap();
        assert_eq!(terminal.managed_agent_kind(), None);
        assert_eq!(terminal.effective_known_agent(), Some(Agent::Claude));
        assert_eq!(terminal.state, AgentState::Idle);
        let hook_at = std::time::Instant::now();
        terminal
            .set_hook_authority_at(
                "zynk:claude".into(),
                "claude".into(),
                AgentState::Working,
                None,
                None,
                Some(10),
                hook_at,
            )
            .unwrap();
        assert_eq!(terminal.state, AgentState::Working);
        terminal.reconcile_managed_agent_at(hook_at, None);
        assert_eq!(terminal.state, AgentState::Working);
        terminal.set_detected_state_with_screen_signals_at(
            Some(Agent::Claude),
            AgentState::Blocked,
            true,
            false,
            false,
            false,
            hook_at + std::time::Duration::from_millis(1),
        );
        assert_eq!(terminal.state, AgentState::Blocked);
    }

    #[tokio::test]
    async fn m839a_imported_runtime_restores_active_marker_without_pending_or_session() {
        use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
        use std::time::{Duration, Instant};
        struct PendingImports(HashMap<u32, crate::handoff_runtime::ImportedHandoffRuntime>);
        impl Drop for PendingImports {
            fn drop(&mut self) {
                for (_, imported) in self.0.drain() {
                    drop(unsafe { OwnedFd::from_raw_fd(imported.master_fd) });
                }
            }
        }
        for saved_session in [None, Some("imported-saved-session")] {
            let mut snapshot = snapshot_with_hook_retirement(None);
            let saved = snapshot.workspaces[0].tabs[0].panes.get_mut(&0).unwrap();
            saved.label = Some("manual label".into());
            saved.agent_name = Some("worker".into());
            saved.managed_agent_kind = Some("codex".into());
            saved.agent_session =
                saved_session.map(|value| super::super::snapshot::PaneAgentSessionSnapshot {
                    source: "zynk:codex".into(),
                    agent: "codex".into(),
                    kind: crate::agent_resume::AgentSessionRefKind::Id,
                    value: value.into(),
                });
            let (events, _rx) = mpsc::channel(32);
            let launch = PaneLaunchEnv::from_extra(vec![("ZYNK_AGENT".into(), String::new())])
                .without_pane_identity();
            let source = TerminalRuntime::spawn_argv_command(
                PaneId::from_raw(0),
                24,
                80,
                std::env::current_dir().unwrap(),
                &["/bin/cat".into()],
                &launch,
                crate::pane::AgentDetection::Disabled,
                0,
                crate::terminal_theme::TerminalTheme::default(),
                None,
                events.clone(),
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            )
            .unwrap();
            source.pause_handoff_reader(Duration::from_secs(1)).unwrap();
            // SAFETY: duplicate_handoff_fd returns a new owned descriptor; this
            // test transfers that sole ownership into ImportedHandoffRuntime.
            let fd = unsafe { OwnedFd::from_raw_fd(source.duplicate_handoff_fd().unwrap()) };
            let state = source.handoff_runtime_state(0);
            let mut imports = PendingImports(HashMap::from([(
                0,
                crate::handoff_runtime::ImportedHandoffRuntime {
                    master_fd: fd.into_raw_fd(),
                    state,
                },
            )]));
            let (workspaces, terminals, runtimes) = restore_handoff(
                &snapshot,
                0,
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
                &mut imports.0,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            )
            .unwrap();
            let mut runtimes = M839RestoredRuntimes(runtimes);
            for runtime in runtimes.0.values_mut() {
                runtime.assume_handoff_ownership();
            }
            source.preserve_for_handoff();
            assert!(imports.0.is_empty());
            assert_eq!(workspaces.len(), 1);
            assert_eq!(terminals.len(), 1);
            assert_eq!(runtimes.0.len(), 1);
            let mut terminal = terminals.into_values().next().unwrap();
            assert_eq!(terminal.agent_name.as_deref(), Some("worker"));
            assert_eq!(terminal.manual_label.as_deref(), Some("manual label"));
            assert_eq!(
                terminal.managed_agent_kind(),
                Some(crate::detect::Agent::Codex)
            );
            assert!(!terminal.managed_agent_launch_pending());
            assert!(!terminal.managed_agent_interactive_ready());
            assert_eq!(terminal.next_managed_agent_deadline(), None);
            assert_eq!(terminal.confirmed_hook_owner(), None);
            assert_eq!(
                terminal
                    .persisted_agent_session
                    .as_ref()
                    .map(|session| session.session_ref.value.as_str()),
                saved_session
            );
            if saved_session.is_some() {
                assert_eq!(
                    terminal.effective_known_agent(),
                    Some(crate::detect::Agent::Codex)
                );
                assert_eq!(terminal.state, crate::detect::AgentState::Idle);
            }
            assert!(terminal.hook_authority.is_none());
            assert!(terminal.hook_identity.is_none());
            let observed_at = Instant::now();
            terminal.set_detected_state_with_screen_signals_at(
                Some(crate::detect::Agent::Codex),
                crate::detect::AgentState::Idle,
                false,
                false,
                false,
                false,
                observed_at,
            );
            terminal.reconcile_managed_agent_at(observed_at, None);
            assert!(terminal.managed_agent_interactive_ready());
            assert_eq!(terminal.confirmed_hook_owner(), None);
            assert_eq!(
                terminal
                    .persisted_agent_session
                    .as_ref()
                    .map(|session| session.session_ref.value.as_str()),
                saved_session
            );
            assert!(terminal.hook_authority.is_none());
            assert!(terminal.hook_identity.is_none());
        }
    }

    use super::*;

    fn test_session_path(name: &str) -> String {
        std::env::current_dir()
            .unwrap()
            .join(name)
            .display()
            .to_string()
    }

    fn test_restore_shell() -> &'static str {
        "/bin/sh"
    }

    #[tokio::test]
    async fn m828c_cold_restore_starts_without_observed_title_or_revision() {
        struct RestoredRuntimes(HashMap<TerminalId, TerminalRuntime>);
        impl Drop for RestoredRuntimes {
            fn drop(&mut self) {
                for (_, runtime) in self.0.drain() {
                    runtime.shutdown();
                }
            }
        }

        let mut state = crate::app::AppState::test_new();
        state.workspaces = vec![Workspace::test_new("cold-title")];
        state.workspaces[0].identity_cwd = std::env::current_dir().unwrap();
        state.active = Some(0);
        state.ensure_test_terminals();
        let pane = state.workspaces[0].tabs[0].root_pane;
        let id = state.workspaces[0].terminal_id(pane).cloned().unwrap();
        let mut source_runtimes = crate::terminal::TerminalRuntimeRegistry::new();
        let runtime = TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        let raw = "\u{25d0} cold-title-sentinel";
        runtime.test_process_pty_bytes(format!("\x1b]2;{raw}\x07").as_bytes());
        assert_eq!(runtime.terminal_title().as_deref(), Some(raw));
        source_runtimes.insert(id.clone(), runtime);
        let source = state.terminals.get_mut(&id).unwrap();
        let change = source.set_terminal_title(Some(raw.into()));
        assert!(change.raw_changed && change.stripped_changed);
        assert_eq!(source.terminal_title(), Some(raw));
        assert_eq!(
            source.terminal_title_stripped().as_deref(),
            Some("cold-title-sentinel")
        );
        assert_eq!(source.revision, 1);
        let snapshot = crate::persist::capture(
            &state.workspaces,
            &state.terminals,
            &source_runtimes,
            state.active,
            state.selected,
            state.sidebar_width,
            state.sidebar_section_split,
            state.collapsed_space_keys.clone(),
        );
        let (events, _rx) = mpsc::channel(32);
        let (workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let runtimes = RestoredRuntimes(runtimes);
        assert_eq!(workspaces.len(), 1);
        assert_eq!(terminals.len(), 1);
        assert_eq!(runtimes.0.len(), 1);
        let terminal = terminals.values().next().unwrap();
        assert_eq!(terminal.terminal_title(), None);
        assert_eq!(terminal.terminal_title_stripped(), None);
        assert_eq!(terminal.revision, 0);
        assert_eq!(runtimes.0.get(&terminal.id).unwrap().terminal_title(), None);
        assert_eq!(state.terminals[&id].terminal_title(), Some(raw));
        assert_eq!(state.terminals[&id].revision, 1);
        assert_eq!(
            source_runtimes
                .get(&id)
                .unwrap()
                .terminal_title()
                .as_deref(),
            Some(raw)
        );
    }

    #[tokio::test]
    async fn m828b_handoff_preserves_token_admission_and_cold_restore_resets_it() {
        struct RestoredRuntimes(HashMap<TerminalId, TerminalRuntime>);
        impl Drop for RestoredRuntimes {
            fn drop(&mut self) {
                for (_, runtime) in self.0.drain() {
                    runtime.shutdown();
                }
            }
        }

        let mut source = TerminalState::new(TerminalId::alloc(), std::env::current_dir().unwrap());
        for index in 0..32 {
            assert_eq!(
                source.accept_metadata_report(&format!("token-{index}"), Some(7), true),
                Ok(true)
            );
        }
        assert_eq!(
            source.accept_metadata_report("legacy source", Some(9), false),
            Ok(true)
        );
        assert!(source.metadata_tokens.patch(
            HashMap::from([("build".into(), Some("ephemeral".into()))]),
            Some(std::time::Duration::from_secs(30)),
            std::time::Instant::now(),
        ));
        source.revision = 23;
        let snapshot =
            snapshot_with_hook_retirement(source.export_hook_retirement(std::time::Instant::now()));
        for (handoff, old_format) in [(true, false), (false, false), (true, true)] {
            let mut encoded = serde_json::to_value(&snapshot).unwrap();
            if old_format {
                encoded["workspaces"][0]["tabs"][0]["panes"]["0"]["hook_retirement"]
                    .as_object_mut()
                    .unwrap()
                    .remove("metadata_token_sequence_sources");
            }
            let decoded: SessionSnapshot = serde_json::from_value(encoded).unwrap();
            let (events, _event_rx) = mpsc::channel(32);
            let (workspaces, terminals, runtimes) = if handoff {
                restore_handoff(
                    &decoded,
                    0,
                    test_restore_shell(),
                    crate::config::ShellModeConfig::NonLogin,
                    &mut HashMap::new(),
                    events,
                    Arc::new(Notify::new()),
                    Arc::new(RenderSignal::new()),
                )
                .expect("handoff restore")
            } else {
                restore(
                    &decoded,
                    None,
                    24,
                    80,
                    0,
                    test_restore_shell(),
                    crate::config::ShellModeConfig::NonLogin,
                    false,
                    events,
                    Arc::new(Notify::new()),
                    Arc::new(RenderSignal::new()),
                )
            };
            let _runtimes = RestoredRuntimes(runtimes);
            assert_eq!(workspaces.len(), 1);
            assert_eq!(terminals.len(), 1);
            let mut terminal = terminals.into_values().next().unwrap();
            assert!(terminal.metadata_tokens.values().is_empty());
            assert_eq!(terminal.metadata_tokens.next_expiry(), None);
            assert!(terminal.agent_metadata.is_empty());
            assert_eq!(terminal.revision, 0);
            let restored = terminal.export_hook_retirement(std::time::Instant::now());
            if handoff {
                let restored = restored.unwrap();
                assert_eq!(restored.metadata_sequences.len(), 33);
                assert_eq!(
                    restored.metadata_token_sequence_sources.len(),
                    if old_format { 0 } else { 32 }
                );
            } else {
                assert!(restored.is_none());
            }
            assert_eq!(
                terminal.accept_metadata_report("token-0", Some(7), true),
                Ok(!handoff),
                "replay: {handoff}/{old_format}"
            );
            assert_eq!(
                terminal.accept_metadata_report("legacy source", Some(9), false),
                Ok(!handoff),
                "legacy replay: {handoff}/{old_format}"
            );
            assert_eq!(
                terminal.accept_metadata_report("new-source", Some(1), true),
                if handoff && !old_format {
                    Err(())
                } else {
                    Ok(true)
                },
                "source cap: {handoff}/{old_format}"
            );
            assert_eq!(
                terminal.accept_metadata_report("token-0", Some(8), true),
                Ok(true)
            );
        }
    }

    #[tokio::test]
    async fn m828a_workspace_metadata_is_ephemeral_across_capture_and_restore() {
        struct RestoredRuntimes(HashMap<TerminalId, TerminalRuntime>);
        impl Drop for RestoredRuntimes {
            fn drop(&mut self) {
                for (_, runtime) in self.0.drain() {
                    runtime.shutdown();
                }
            }
        }

        let mut state = crate::app::AppState::test_new();
        state.workspaces = vec![Workspace::test_new("ephemeral")];
        state.workspaces[0].identity_cwd = std::env::current_dir().unwrap();
        state.active = Some(0);
        state.ensure_test_terminals();
        let capture = |state: &crate::app::AppState| {
            crate::persist::capture(
                &state.workspaces,
                &state.terminals,
                &crate::terminal::TerminalRuntimeRegistry::new(),
                state.active,
                state.selected,
                state.sidebar_width,
                state.sidebar_section_split,
                state.collapsed_space_keys.clone(),
            )
        };
        let before = serde_json::to_value(capture(&state)).unwrap();
        assert!(state.workspaces[0].metadata_tokens.patch(
            HashMap::from([("build".into(), Some("ready".into()))]),
            None,
            std::time::Instant::now(),
        ));
        state.workspaces[0]
            .metadata_token_sequences
            .insert("user:build".into(), 9);
        assert_eq!(
            state.workspaces[0].metadata_tokens.values()["build"],
            "ready"
        );
        let snapshot = capture(&state);
        let encoded = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(encoded, before);
        let saved_workspace = &encoded["workspaces"][0];
        for field in ["tokens", "metadata_tokens", "metadata_token_sequences"] {
            assert!(
                saved_workspace.get(field).is_none(),
                "{field}: {saved_workspace}"
            );
        }
        let (events, _event_rx) = mpsc::channel(32);
        let (workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let runtimes = RestoredRuntimes(runtimes);
        assert_eq!(workspaces.len(), 1);
        assert_eq!(terminals.len(), 1);
        assert_eq!(runtimes.0.len(), 1);
        assert!(workspaces[0].metadata_tokens.values().is_empty());
        assert_eq!(workspaces[0].metadata_tokens.next_expiry(), None);
        assert!(workspaces[0].metadata_token_sequences.is_empty());
    }

    #[test]
    fn capture_and_restore_node_round_trip() {
        let node = Node::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(Node::Pane(PaneId::from_raw(0))),
            second: Box::new(Node::Split {
                direction: Direction::Vertical,
                ratio: 0.3,
                first: Box::new(Node::Pane(PaneId::from_raw(1))),
                second: Box::new(Node::Pane(PaneId::from_raw(2))),
            }),
        };

        let snap = super::super::snapshot::capture_node(&node);
        let (restored, id_map) = restore_node_remapped(&snap);

        assert_eq!(id_map.len(), 3);
        let ids = collect_pane_ids(&restored);
        assert_eq!(ids.len(), 3);
        let unique: std::collections::HashSet<u32> = ids.iter().map(|id| id.raw()).collect();
        assert_eq!(unique.len(), 3);
    }

    #[test]
    fn prune_restored_node_collapses_missing_branch() {
        let keep = PaneId::from_raw(11);
        let missing = PaneId::from_raw(12);
        let node = Node::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(Node::Pane(keep)),
            second: Box::new(Node::Pane(missing)),
        };
        let surviving = std::collections::HashSet::from([keep]);

        let pruned = prune_restored_node(node, &surviving).expect("remaining pane should survive");

        assert!(matches!(pruned, Node::Pane(id) if id == keep));
    }

    #[test]
    fn resolve_restored_pane_prefers_surviving_saved_id_and_falls_back_to_first_remaining() {
        let first = PaneId::from_raw(21);
        let second = PaneId::from_raw(22);
        let id_map = HashMap::from([(0_u32, first), (1_u32, second)]);
        let surviving = std::collections::HashSet::from([first]);
        let pane_ids = vec![first];

        assert_eq!(
            resolve_restored_pane(Some(0), &id_map, &surviving, &pane_ids),
            Some(first)
        );
        assert_eq!(
            resolve_restored_pane(Some(1), &id_map, &surviving, &pane_ids),
            Some(first)
        );
    }

    #[test]
    fn restored_worktree_space_membership_drops_missing_checkout() {
        let missing =
            std::env::temp_dir().join(format!("zynk-missing-worktree-{}", std::process::id()));
        let membership = crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "zynk".into(),
            repo_root: missing.join("repo"),
            checkout_path: missing.join("checkout"),
            is_linked_worktree: true,
        };

        assert_eq!(restored_worktree_space_membership(Some(membership)), None);
    }

    #[test]
    fn restore_plan_respects_opt_in_and_allowlist() {
        let pi_session_path = test_session_path("pi-session.jsonl");
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: pi_session_path.clone(),
        };

        assert!(restore_plan_for_snapshot(&session, false, None).is_none());
        assert_eq!(
            restore_plan_for_snapshot(&session, true, None)
                .unwrap()
                .argv,
            vec!["pi", "--session", pi_session_path.as_str()]
        );

        let unsupported_path = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("claude-session"),
        };
        assert!(restore_plan_for_snapshot(&unsupported_path, true, None).is_none());
    }

    #[test]
    fn restore_plan_threads_launch_argv_into_resume() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "new-id".into(),
        };
        let argv = vec![
            "claude".to_string(),
            "--continue".to_string(),
            "--dangerously-skip-permissions".to_string(),
        ];
        let plan = restore_plan_for_snapshot(&session, true, Some(argv.as_slice())).unwrap();
        // Selector-index semantics: `--continue` was at the front, so `--resume <id>` replaces it
        // there, ahead of the preserved policy flag. Matches the agent_resume adapter contract.
        assert_eq!(
            plan.argv,
            vec![
                "claude",
                "--resume",
                "new-id",
                "--dangerously-skip-permissions"
            ]
        );
    }

    #[test]
    fn restore_plan_without_launch_argv_falls_back_to_identity() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "new-id".into(),
        };
        let plan = restore_plan_for_snapshot(&session, true, None).unwrap();
        assert_eq!(plan.argv, vec!["claude", "--resume", "new-id"]);
    }

    #[test]
    fn restore_plan_selection_suppresses_duplicates() {
        let pi_session_path = test_session_path("pi-session.jsonl");
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: pi_session_path.clone(),
        };
        let mut resumed = HashSet::new();

        assert!(take_restore_plan_for_snapshot(&session, false, &mut resumed).is_none());
        assert!(resumed.is_empty());

        let first = take_restore_plan_for_snapshot(&session, true, &mut resumed)
            .expect("first restore should get a plan");
        assert_eq!(
            first.argv,
            vec!["pi", "--session", pi_session_path.as_str()]
        );
        assert!(take_restore_plan_for_snapshot(&session, true, &mut resumed).is_none());
    }

    #[test]
    fn pane_restore_startup_suppresses_history_for_native_agent_resume() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
        };
        let history = super::super::snapshot::PaneHistorySnapshot {
            ansi: "RESTORED_HISTORY\r\n".into(),
            lines: 1,
        };
        let mut resumed = HashSet::new();
        let conflicts = HashSet::new();
        let mut agent_restore = AgentRestoreState {
            enabled: true,
            resumed_sessions: &mut resumed,
            conflicting_sessions: &conflicts,
        };

        let startup =
            pane_restore_startup(Some(&session), Some(&history), &mut agent_restore, None);

        assert!(startup.restore_plan.is_some());
        assert!(startup.initial_history_ansi.is_none());
        assert!(!startup.duplicate_agent_session);
    }

    #[test]
    fn pane_restore_startup_suppresses_history_for_duplicate_native_agent_session() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
        };
        let history = super::super::snapshot::PaneHistorySnapshot {
            ansi: "RESTORED_HISTORY\r\n".into(),
            lines: 1,
        };
        let mut resumed = HashSet::new();
        let conflicts = HashSet::new();
        let mut agent_restore = AgentRestoreState {
            enabled: true,
            resumed_sessions: &mut resumed,
            conflicting_sessions: &conflicts,
        };

        let first = pane_restore_startup(Some(&session), Some(&history), &mut agent_restore, None);
        let duplicate =
            pane_restore_startup(Some(&session), Some(&history), &mut agent_restore, None);

        assert!(first.restore_plan.is_some());
        assert!(first.initial_history_ansi.is_none());
        assert!(duplicate.restore_plan.is_none());
        assert!(duplicate.initial_history_ansi.is_none());
        assert!(duplicate.duplicate_agent_session);
    }

    #[test]
    fn pane_restore_startup_keeps_history_without_native_agent_resume() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
        };
        let history = super::super::snapshot::PaneHistorySnapshot {
            ansi: "RESTORED_HISTORY\r\n".into(),
            lines: 1,
        };
        let mut resumed = HashSet::new();
        let conflicts = HashSet::new();
        let mut agent_restore = AgentRestoreState {
            enabled: false,
            resumed_sessions: &mut resumed,
            conflicting_sessions: &conflicts,
        };

        let startup =
            pane_restore_startup(Some(&session), Some(&history), &mut agent_restore, None);

        assert!(startup.restore_plan.is_none());
        assert_eq!(startup.initial_history_ansi, Some("RESTORED_HISTORY\r\n"));
        assert!(!startup.duplicate_agent_session);
        assert!(resumed.is_empty());
    }

    #[test]
    fn restore_rehydrates_agent_session_metadata() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:hermes".into(),
            agent: "hermes".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "hermes-session".into(),
        };

        let preserved = restored_terminal_agent_session(Some(&session), false)
            .expect("restore should preserve metadata");
        assert_eq!(preserved.source, "zynk:hermes");
        assert_eq!(preserved.agent, "hermes");
        assert_eq!(preserved.session_ref.value, "hermes-session");
    }

    #[test]
    fn restore_does_not_rehydrate_duplicate_agent_session_metadata() {
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: test_session_path("pi-session.jsonl"),
        };
        let mut resumed = HashSet::new();
        assert!(take_restore_plan_for_snapshot(&session, true, &mut resumed).is_some());
        assert!(take_restore_plan_for_snapshot(&session, true, &mut resumed).is_none());

        assert!(restored_terminal_agent_session(Some(&session), true).is_none());
    }

    #[tokio::test]
    async fn duplicate_restore_keeps_both_imported_runtimes_but_drops_identity_anchors() {
        use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
        use std::time::Duration;

        let cwd = std::env::current_dir().unwrap();
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:codex".into(),
            agent: "codex".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "shared-codex-session".into(),
        };
        let pane = |cwd: &std::path::Path| super::super::snapshot::PaneSnapshot {
            cwd: cwd.to_path_buf(),
            label: None,
            agent_name: Some("codex".into()),
            managed_agent_kind: Some("codex".into()),
            agent_session: Some(session.clone()),
            launch_argv: Some(vec!["codex".into(), "resume".into(), session.value.clone()]),
            hook_retirement: None,
        };
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("w1".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(10, 1), (20, 2)]),
                next_public_pane_number: 3,
                public_tab_numbers: vec![1],
                next_public_tab_number: 2,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Split {
                        direction: super::super::snapshot::DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(10)),
                        second: Box::new(LayoutSnapshot::Pane(20)),
                    },
                    panes: HashMap::from([(10, pane(&cwd)), (20, pane(&cwd))]),
                    zoomed: false,
                    focused: Some(10),
                    root_pane: Some(10),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(32);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());
        let launch = PaneLaunchEnv::from_extra(vec![("ZYNK_AGENT".into(), String::new())])
            .without_pane_identity();
        let mut sources = Vec::new();
        let mut imports = HashMap::new();
        let mut child_pids = Vec::new();
        for old_pane_id in [10, 20] {
            let source = TerminalRuntime::spawn_argv_command(
                PaneId::from_raw(old_pane_id),
                24,
                80,
                cwd.clone(),
                &["/bin/cat".into()],
                &launch,
                crate::pane::AgentDetection::Disabled,
                0,
                crate::terminal_theme::TerminalTheme::default(),
                None,
                events.clone(),
                render_notify.clone(),
                render_dirty.clone(),
            )
            .unwrap();
            source.pause_handoff_reader(Duration::from_secs(1)).unwrap();
            child_pids.push(source.child_pid().expect("source child pid"));
            let fd = unsafe { OwnedFd::from_raw_fd(source.duplicate_handoff_fd().unwrap()) };
            imports.insert(
                old_pane_id,
                crate::handoff_runtime::ImportedHandoffRuntime {
                    master_fd: fd.into_raw_fd(),
                    state: source.handoff_runtime_state(old_pane_id),
                },
            );
            sources.push(source);
        }

        let (workspaces, terminals, mut runtimes) = restore_handoff(
            &snapshot,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            &mut imports,
            events,
            render_notify,
            render_dirty,
        )
        .expect("duplicate identity must not terminate imported runtimes");
        for source in sources {
            source.preserve_for_handoff();
        }
        for runtime in runtimes.values_mut() {
            runtime.assume_handoff_ownership();
        }

        assert!(imports.is_empty());
        assert_eq!(workspaces[0].tabs[0].panes.len(), 2);
        assert_eq!(runtimes.len(), 2);
        let mut restored_pids = runtimes
            .values()
            .filter_map(TerminalRuntime::child_pid)
            .collect::<Vec<_>>();
        child_pids.sort_unstable();
        restored_pids.sort_unstable();
        assert_eq!(restored_pids, child_pids);
        for terminal in terminals.values() {
            assert!(terminal.persisted_agent_session.is_none());
            assert!(terminal.pending_agent_resume_plan.is_none());
        }
        for (_, runtime) in runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[tokio::test]
    async fn restore_carries_persisted_agent_session_metadata() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            cwd,
                            label: None,
                            agent_name: None,
                            managed_agent_kind: None,
                            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                                source: "zynk:opencode".into(),
                                agent: "opencode".into(),
                                kind: crate::agent_resume::AgentSessionRefKind::Id,
                                value: "opencode-session".into(),
                            }),
                            launch_argv: None,
                            hook_retirement: None,
                        },
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (_workspaces, terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let terminal = terminals
            .values()
            .next()
            .expect("restored terminal should exist");
        assert!(
            !terminal.respawn_shell_on_exit,
            "agent sessions should not use native restore lifecycle when resume_agents_on_restore is disabled"
        );
        let session = terminal
            .persisted_agent_session
            .as_ref()
            .expect("persisted agent session should survive restore");
        assert_eq!(session.source, "zynk:opencode");
        assert_eq!(session.agent, "opencode");
        assert_eq!(session.session_ref.value, "opencode-session");
    }

    #[tokio::test]
    async fn duplicate_snapshot_session_resumes_neither_owner_and_keeps_the_layout() {
        let cwd = std::env::current_dir().unwrap();
        let session = super::super::snapshot::PaneAgentSessionSnapshot {
            source: "zynk:codex".into(),
            agent: "codex".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "shared-codex-session".into(),
        };
        let pane = |cwd: &std::path::Path| super::super::snapshot::PaneSnapshot {
            cwd: cwd.to_path_buf(),
            label: None,
            agent_name: Some("codex".into()),
            managed_agent_kind: Some("codex".into()),
            agent_session: Some(session.clone()),
            launch_argv: Some(vec!["codex".into(), "resume".into(), session.value.clone()]),
            hook_retirement: None,
        };
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("w1".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(10, 1), (20, 2)]),
                next_public_pane_number: 3,
                public_tab_numbers: vec![1],
                next_public_tab_number: 2,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Split {
                        direction: super::super::snapshot::DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(10)),
                        second: Box::new(LayoutSnapshot::Pane(20)),
                    },
                    panes: HashMap::from([(10, pane(&cwd)), (20, pane(&cwd))]),
                    zoomed: false,
                    focused: Some(10),
                    root_pane: Some(10),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let diagnostic = snapshot_agent_session_conflict_diagnostic(&snapshot)
            .expect("duplicate sessions must surface a startup diagnostic");
        assert!(diagnostic.contains("shared-codex-session"));
        assert!(diagnostic.contains("w1:p1"));
        assert!(diagnostic.contains("w1:p2"));
        assert!(diagnostic.contains("complete layout was preserved"));
        assert!(diagnostic.contains("cold restore uses plain shells"));
        assert!(diagnostic.contains("live handoff keeps imported processes"));

        let (workspaces, terminals, mut runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            true,
            mpsc::channel(4).0,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].tabs[0].panes.len(), 2);
        assert_eq!(terminals.len(), 2);
        assert_eq!(runtimes.len(), 2, "both conflicting owners become shells");
        for terminal in terminals.values() {
            assert!(terminal.pending_agent_resume_plan.is_none());
            assert!(terminal.persisted_agent_session.is_none());
            assert!(terminal.managed_agent_kind().is_none());
        }
        for (_, runtime) in runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[tokio::test]
    async fn distinct_codex_snapshot_sessions_restore_as_distinct_no_daemon_resumes() {
        let cwd = std::env::current_dir().unwrap();
        let pane = |session: &str| super::super::snapshot::PaneSnapshot {
            cwd: cwd.clone(),
            label: None,
            agent_name: Some("codex".into()),
            managed_agent_kind: Some("codex".into()),
            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                source: "zynk:codex".into(),
                agent: "codex".into(),
                kind: crate::agent_resume::AgentSessionRefKind::Id,
                value: session.into(),
            }),
            launch_argv: Some(vec!["codex".into(), "resume".into(), session.into()]),
            hook_retirement: None,
        };
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("w1".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(10, 1), (20, 2)]),
                next_public_pane_number: 3,
                public_tab_numbers: vec![1],
                next_public_tab_number: 2,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Split {
                        direction: super::super::snapshot::DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(10)),
                        second: Box::new(LayoutSnapshot::Pane(20)),
                    },
                    panes: HashMap::from([
                        (10, pane("codex-session-a")),
                        (20, pane("codex-session-b")),
                    ]),
                    zoomed: false,
                    focused: Some(10),
                    root_pane: Some(10),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        assert!(snapshot_agent_session_conflict_diagnostic(&snapshot).is_none());

        let (workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            true,
            mpsc::channel(4).0,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        assert_eq!(workspaces[0].tabs[0].panes.len(), 2);
        assert!(
            runtimes.is_empty(),
            "native resumes stay pending until startup"
        );
        let mut restored = terminals
            .values()
            .map(|terminal| {
                let session = terminal
                    .persisted_agent_session
                    .as_ref()
                    .expect("distinct session anchor");
                let plan = terminal
                    .pending_agent_resume_plan
                    .as_ref()
                    .expect("distinct pending Codex resume");
                assert_eq!(
                    plan.argv
                        .iter()
                        .filter(|arg| arg.as_str() == "--no-daemon")
                        .count(),
                    1
                );
                assert!(!plan.argv.iter().any(|arg| arg == "--managed-daemon"));
                (session.session_ref.value.clone(), plan.argv.clone())
            })
            .collect::<Vec<_>>();
        restored.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            restored,
            vec![
                (
                    "codex-session-a".into(),
                    vec![
                        "codex".into(),
                        "--no-daemon".into(),
                        "resume".into(),
                        "codex-session-a".into(),
                    ]
                ),
                (
                    "codex-session-b".into(),
                    vec![
                        "codex".into(),
                        "--no-daemon".into(),
                        "resume".into(),
                        "codex-session-b".into(),
                    ]
                ),
            ]
        );
    }

    #[tokio::test]
    async fn restore_preserves_public_id_mapping_after_pane_id_remap() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("w1".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(10, 1), (20, 3)]),
                next_public_pane_number: 4,
                public_tab_numbers: vec![5],
                next_public_tab_number: 6,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Split {
                        direction: super::super::snapshot::DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(10)),
                        second: Box::new(LayoutSnapshot::Pane(20)),
                    },
                    panes: HashMap::from([
                        (
                            10,
                            super::super::snapshot::PaneSnapshot {
                                cwd: cwd.clone(),
                                label: None,
                                agent_name: None,
                                managed_agent_kind: None,
                                agent_session: None,
                                launch_argv: None,
                                hook_retirement: None,
                            },
                        ),
                        (
                            20,
                            super::super::snapshot::PaneSnapshot {
                                cwd: cwd.clone(),
                                label: None,
                                agent_name: None,
                                managed_agent_kind: None,
                                agent_session: None,
                                launch_argv: None,
                                hook_retirement: None,
                            },
                        ),
                    ]),
                    zoomed: false,
                    focused: Some(10),
                    root_pane: Some(10),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, _terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("workspace should restore");
        let mut public_numbers: Vec<_> = workspace.public_pane_numbers.values().copied().collect();
        public_numbers.sort_unstable();
        assert_eq!(public_numbers, vec![1, 3]);
        assert_eq!(workspace.next_public_pane_number, 4);
        assert_eq!(workspace.tabs[0].number, 5);
        assert_eq!(workspace.next_public_tab_number, 6);
    }

    #[tokio::test]
    async fn restore_with_gapped_public_tab_numbers_keeps_agent_panel_tab_indices() {
        let cwd = std::env::current_dir().unwrap();
        let pane_snap = |id: &str| {
            (
                id.parse::<u32>().unwrap(),
                super::super::snapshot::PaneSnapshot {
                    cwd: cwd.clone(),
                    label: None,
                    agent_name: None,
                    managed_agent_kind: None,
                    agent_session: None,
                    launch_argv: None,
                    hook_retirement: None,
                },
            )
        };
        let final_pane = super::super::snapshot::PaneSnapshot {
            cwd: cwd.clone(),
            label: Some("planner".into()),
            agent_name: Some("planner".into()),
            managed_agent_kind: None,
            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                source: "zynk:codex".into(),
                agent: "codex".into(),
                kind: crate::agent_resume::AgentSessionRefKind::Id,
                value: "codex-session".into(),
            }),
            launch_argv: None,
            hook_retirement: None,
        };
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("w1".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(10, 1), (11, 2), (12, 3), (13, 4)]),
                next_public_pane_number: 5,
                public_tab_numbers: vec![1, 3, 4, 5],
                next_public_tab_number: 6,
                tabs: vec![
                    TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(10),
                        panes: HashMap::from([pane_snap("10")]),
                        zoomed: false,
                        focused: Some(10),
                        root_pane: Some(10),
                    },
                    TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(11),
                        panes: HashMap::from([pane_snap("11")]),
                        zoomed: false,
                        focused: Some(11),
                        root_pane: Some(11),
                    },
                    TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(12),
                        panes: HashMap::from([pane_snap("12")]),
                        zoomed: false,
                        focused: Some(12),
                        root_pane: Some(12),
                    },
                    TabSnapshot {
                        custom_name: None,
                        layout: LayoutSnapshot::Pane(13),
                        panes: HashMap::from([(13, final_pane)]),
                        zoomed: false,
                        focused: Some(13),
                        root_pane: Some(13),
                    },
                ],
                active_tab: 3,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (workspaces, terminals, _runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let workspace = workspaces.first().expect("workspace should restore");
        let agent_pane = workspace.tabs[3].root_pane;
        let detail = workspace
            .pane_details(&terminals)
            .into_iter()
            .find(|detail| detail.pane_id == agent_pane)
            .expect("restored agent pane should be listed");

        assert_eq!(workspace.active_tab, 3);
        assert_eq!(workspace.tabs[3].number, 5);
        assert_eq!(detail.tab_idx, 3);
        assert_eq!(detail.agent_label, "planner");
    }

    #[test]
    fn legacy_restore_precomputes_missing_public_pane_numbers() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = WorkspaceSnapshot {
            id: Some("w1".into()),
            custom_name: None,
            identity_cwd: cwd,
            worktree_space: None,
            public_pane_numbers: HashMap::new(),
            next_public_pane_number: 0,
            public_tab_numbers: Vec::new(),
            next_public_tab_number: 0,
            tabs: vec![TabSnapshot {
                custom_name: None,
                layout: LayoutSnapshot::Split {
                    direction: super::super::snapshot::DirectionSnapshot::Horizontal,
                    ratio: 0.5,
                    first: Box::new(LayoutSnapshot::Pane(10)),
                    second: Box::new(LayoutSnapshot::Pane(20)),
                },
                panes: HashMap::new(),
                zoomed: false,
                focused: Some(10),
                root_pane: Some(10),
            }],
            active_tab: 0,
        };
        let mut next_public_pane_number = 1;

        let public_numbers =
            migrated_public_pane_numbers_by_old_raw(&snapshot, &mut next_public_pane_number);

        assert_eq!(public_numbers, HashMap::from([(10, 1), (20, 2)]));
        assert_eq!(next_public_pane_number, 3);
    }

    /// A one-pane snapshot carrying a retired `zynk:pi` session, the shape a live
    /// handoff hands the replacement server.
    fn snapshot_with_hook_retirement(
        retirement: Option<crate::terminal::state::HookRetirementSnapshot>,
    ) -> SessionSnapshot {
        let cwd = std::env::current_dir().unwrap();
        SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            cwd,
                            label: None,
                            agent_name: None,
                            managed_agent_kind: None,
                            agent_session: None,
                            launch_argv: None,
                            hook_retirement: retirement,
                        },
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        }
    }

    /// The retirement a released `zynk:pi` session leaves behind, exported the way the
    /// handoff capture exports it.
    fn released_pi_retirement() -> crate::terminal::state::HookRetirementSnapshot {
        let mut terminal =
            TerminalState::new(TerminalId::alloc(), std::env::current_dir().unwrap());
        terminal
            .set_hook_authority_with_session_ref(
                "zynk:pi".into(),
                "pi".into(),
                AgentState::Working,
                None,
                crate::agent_resume::AgentSessionRef::id("pi-1"),
                Some(20),
            )
            .expect("pi authority");
        terminal
            .release_agent_with_mutation("zynk:pi", "pi", Some(21))
            .expect("release");
        terminal
            .export_hook_retirement(std::time::Instant::now())
            .expect("the release is a retirement")
    }

    /// Whether this owner's ordinary same-session report would be accepted.
    fn ordinary_pi_report_survives(terminal: &mut TerminalState) -> bool {
        terminal
            .set_hook_authority_with_session_ref(
                "zynk:pi".into(),
                "pi".into(),
                AgentState::Working,
                None,
                crate::agent_resume::AgentSessionRef::id("pi-1"),
                Some(30),
            )
            .is_some()
    }

    #[tokio::test]
    async fn handoff_restore_carries_the_hook_retirement_fences() {
        // Gate-3 arbiter finding (msg_24fa384d30dfa9af): after a handoff the agent
        // processes are still running, so a retirement they earned in the old server is
        // still true in the new one and must be in place before it accepts any report.
        let snapshot = snapshot_with_hook_retirement(Some(released_pi_retirement()));
        let mut imports = HashMap::new();
        let (_workspaces, terminals, _runtimes) = restore_handoff(
            &snapshot,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            &mut imports,
            mpsc::channel(4).0,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        )
        .expect("handoff restore");
        let mut terminal = terminals.into_values().next().expect("restored terminal");
        assert!(
            terminal.hook_authority.is_none(),
            "the restore must re-install the FENCE, never the live authority"
        );
        assert!(
            !ordinary_pi_report_survives(&mut terminal),
            "an ordinary same-session report re-anchored a released session after a handoff"
        );
    }

    #[test]
    fn imported_hook_identity_needs_a_post_import_process_observation() {
        use crate::detect::Agent;
        use std::time::{Duration, Instant};

        let mut original = TerminalState::new(TerminalId::alloc(), PathBuf::from("/"));
        let before_import = Instant::now() - Duration::from_secs(1);
        original.record_identity_only_hook_report_at(
            "zynk:hermes".into(),
            "hermes".into(),
            crate::agent_resume::AgentSessionRef::id("handoff-session"),
            Some(1),
            before_import,
        );
        let snapshot = original.export_hook_retirement(Instant::now()).unwrap();
        let mut imported = TerminalState::new(TerminalId::alloc(), PathBuf::from("/"));
        apply_handoff_hook_retirement(&mut imported, true, Some(snapshot));
        assert_eq!(
            imported.confirmed_hook_owner(),
            None,
            "a snapshot is not post-import liveness"
        );
        imported.record_identity_only_hook_report_at(
            "zynk:hermes".into(),
            "hermes".into(),
            crate::agent_resume::AgentSessionRef::id("handoff-session"),
            Some(2),
            Instant::now(),
        );
        assert_eq!(
            imported.confirmed_hook_owner(),
            None,
            "a hook cannot confirm itself"
        );
        imported.set_detected_state_with_screen_signals_at(
            Some(Agent::Hermes),
            AgentState::Idle,
            false,
            false,
            false,
            false,
            before_import,
        );
        assert_eq!(
            imported.confirmed_hook_owner(),
            None,
            "a pre-import observation is too old"
        );
        imported.set_detected_state_with_screen_signals_at(
            Some(Agent::Hermes),
            AgentState::Idle,
            false,
            false,
            false,
            false,
            Instant::now(),
        );
        assert_eq!(
            imported.confirmed_hook_owner(),
            Some(("zynk:hermes", "hermes"))
        );
        assert_eq!(
            imported
                .persisted_agent_session
                .as_ref()
                .unwrap()
                .session_ref
                .value,
            "handoff-session"
        );
    }

    #[tokio::test]
    async fn cold_restore_ignores_the_hook_retirement_fences() {
        // The deliberate asymmetry: after a full restart the agent processes are gone,
        // every session starts fresh, and a carried fence could only refuse a legitimate
        // resume.
        let snapshot = snapshot_with_hook_retirement(Some(released_pi_retirement()));
        let mut imports = HashMap::new();
        let (_workspaces, terminals, _runtimes) = restore_with_imports(
            &snapshot,
            None,
            24,
            80,
            0,
            crate::pane::PaneShellConfig::new(
                test_restore_shell(),
                crate::config::ShellModeConfig::NonLogin,
            ),
            false,
            &mut imports,
            mpsc::channel(4).0,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let mut terminal = terminals.into_values().next().expect("restored terminal");
        assert!(
            ordinary_pi_report_survives(&mut terminal),
            "a cold restore carried a fence and refused a legitimate fresh session"
        );
    }

    #[tokio::test]
    async fn handoff_restore_accepts_a_snapshot_without_hook_retirement() {
        // An older snapshot has no such field at all, and loads unchanged.
        let json = serde_json::to_string(&snapshot_with_hook_retirement(None)).unwrap();
        assert!(
            !json.contains("hook_retirement"),
            "the field must be skipped when absent: {json}"
        );
        let snapshot: SessionSnapshot = serde_json::from_str(&json).unwrap();
        let mut imports = HashMap::new();
        let (_workspaces, terminals, _runtimes) = restore_handoff(
            &snapshot,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            &mut imports,
            mpsc::channel(4).0,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        )
        .expect("handoff restore of a snapshot with no retirement");
        let mut terminal = terminals.into_values().next().expect("restored terminal");
        assert!(ordinary_pi_report_survives(&mut terminal));
    }

    #[tokio::test]
    async fn native_agent_restore_defers_runtime_launch() {
        let cwd = std::env::current_dir().unwrap();
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd.clone(),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneSnapshot {
                            cwd,
                            label: None,
                            agent_name: None,
                            managed_agent_kind: None,
                            agent_session: Some(super::super::snapshot::PaneAgentSessionSnapshot {
                                source: "zynk:codex".into(),
                                agent: "codex".into(),
                                kind: crate::agent_resume::AgentSessionRefKind::Id,
                                value: "codex-session".into(),
                            }),
                            launch_argv: None,
                            hook_retirement: None,
                        },
                    )]),
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: None,
            sidebar_section_split: None,
            collapsed_space_keys: Default::default(),
        };
        let (events, _event_rx) = mpsc::channel(4);

        let (_workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            true,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );

        let terminal = terminals
            .values()
            .next()
            .expect("native agent restore should create terminal state");
        assert!(
            terminal.pending_agent_resume_plan.is_some(),
            "restored native agent panes should defer resume until client terminal context is known"
        );
        assert!(
            !terminal.respawn_shell_on_exit,
            "deferred agent resume should not use native restore lifecycle before launch"
        );
        assert!(
            runtimes.is_empty(),
            "native agent restore should not spawn a fallback-size runtime during snapshot restore"
        );
        let mut imports = HashMap::new();
        let (_handoff_workspaces, handoff_terminals, handoff_runtimes) = restore_handoff(
            &snapshot,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            &mut imports,
            mpsc::channel(4).0,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        )
        .expect("handoff restore should preserve pending native agent resume");
        let handoff_terminal = handoff_terminals
            .values()
            .next()
            .expect("handoff restore should create terminal state");
        assert!(
            handoff_terminal.pending_agent_resume_plan.is_some(),
            "handoff restore should preserve pending native agent resume intent"
        );
        assert!(
            handoff_runtimes.is_empty(),
            "handoff restore should not replace pending native agent resume with a shell runtime"
        );
    }

    #[tokio::test]
    async fn restore_seeds_saved_pane_history_into_runtime() {
        let (snapshot, history) = snapshot_with_saved_pane_history();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());

        let (_workspaces, _terminals, runtimes) = restore(
            &snapshot,
            Some(&history),
            5,
            40,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            render_notify,
            render_dirty,
        );
        let runtime = runtimes
            .values()
            .next()
            .expect("restored runtime should exist");

        let restored_text = runtime.recent_unwrapped_text(10);
        assert!(
            restored_text.contains("RESTORED_HISTORY 👨‍👩‍👧 LINK"),
            "styled Unicode and hyperlink text should survive history replay"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.cwd().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = runtime.try_send_bytes(bytes::Bytes::from_static(b"exit\n"));
    }

    #[tokio::test]
    async fn restore_without_history_snapshot_keeps_pane_contents_empty() {
        let (snapshot, _history) = snapshot_with_saved_pane_history();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());

        let (_workspaces, _terminals, runtimes) = restore(
            &snapshot,
            None,
            5,
            40,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            render_notify,
            render_dirty,
        );
        let runtime = runtimes
            .values()
            .next()
            .expect("restored runtime should exist");

        assert!(
            !runtime
                .recent_unwrapped_text(10)
                .contains("RESTORED_HISTORY"),
            "pane history should not restore unless a history snapshot is supplied"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.cwd().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = runtime.try_send_bytes(bytes::Bytes::from_static(b"exit\n"));
    }

    fn a2_history_reference_fingerprint(snapshot: &SessionSnapshot) -> String {
        use sha2::{Digest, Sha256};
        let mut value = serde_json::to_value(snapshot).unwrap();
        let mut collapsed: Vec<_> = snapshot.collapsed_space_keys.iter().collect();
        collapsed.sort_unstable();
        value["collapsed_space_keys"] = serde_json::to_value(collapsed).unwrap();
        value.sort_all_objects();
        format!("{:x}", Sha256::digest(serde_json::to_vec(&value).unwrap()))
    }

    fn a2_restore_history_contains_marker(
        snapshot: &SessionSnapshot,
        history: &SessionHistorySnapshot,
    ) -> bool {
        let (events, _rx) = mpsc::channel(8);
        let (_, _, runtimes) = restore(
            snapshot,
            Some(history),
            5,
            80,
            4096,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            false,
            events,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        let contains = runtimes
            .values()
            .next()
            .expect("owned restored pane")
            .recent_unwrapped_text(10)
            .contains("RESTORED_HISTORY");
        for (_, runtime) in runtimes {
            runtime.shutdown();
        }
        contains
    }

    #[tokio::test]
    async fn a2_restore_history_rejects_another_tagged_layout() {
        let (mut snapshot, history) = snapshot_with_saved_pane_history();
        let mut value = serde_json::to_value(history).unwrap();
        value["layout_fingerprint"] =
            serde_json::json!(a2_history_reference_fingerprint(&snapshot));
        snapshot.workspaces[0].tabs[0].custom_name = Some("different confirmed layout".into());
        let history = serde_json::from_value(value).unwrap();
        assert!(
            !a2_restore_history_contains_marker(&snapshot, &history),
            "newly tagged history from a different layout must not be replayed"
        );
    }

    #[tokio::test]
    async fn a2_restore_history_accepts_legacy_null_and_matching_tags() {
        let (snapshot, history) = snapshot_with_saved_pane_history();
        let original = serde_json::to_value(history).unwrap();
        for fingerprint in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!(a2_history_reference_fingerprint(
                &snapshot
            ))),
        ] {
            let mut value = original.clone();
            value.as_object_mut().unwrap().remove("layout_fingerprint");
            if let Some(fingerprint) = fingerprint {
                value["layout_fingerprint"] = fingerprint;
            }
            let history = serde_json::from_value(value).unwrap();
            assert!(a2_restore_history_contains_marker(&snapshot, &history));
        }
    }

    #[test]
    fn a2_history_fingerprint_rejects_wrong_field_types() {
        let (_, history) = snapshot_with_saved_pane_history();
        let original = serde_json::to_value(history).unwrap();
        for fingerprint in [
            serde_json::json!(12),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
        ] {
            let mut value = original.clone();
            value["layout_fingerprint"] = fingerprint;
            assert!(
                super::super::snapshot::parse_history_snapshot(&value.to_string()).is_err(),
                "malformed history provenance was accepted: {value}"
            );
        }
    }

    #[tokio::test]
    async fn a2_failed_cold_restore_keeps_cwd_layout_and_session_intent() {
        for case in ["missing-cwd", "file-cwd", "missing-shell"] {
            let root = tempfile::tempdir().unwrap();
            let root_path = root.path().canonicalize().unwrap();
            let bad_cwd = root_path.join(case);
            if case == "file-cwd" {
                std::fs::write(&bad_cwd, b"not a directory").unwrap();
            }
            let (mut snapshot, _) = snapshot_with_saved_pane_history();
            let expected_cwd = if case == "missing-shell" {
                root_path
            } else {
                bad_cwd
            };
            let saved = snapshot.workspaces[0].tabs[0].panes.get_mut(&0).unwrap();
            saved.cwd = expected_cwd.clone();
            saved.label = Some("keep this pane".into());
            saved.agent_name = Some("worker".into());
            saved.agent_session = Some(PaneAgentSessionSnapshot {
                source: "zynk:hermes".into(),
                agent: "hermes".into(),
                kind: crate::agent_resume::AgentSessionRefKind::Id,
                value: "saved-intent".into(),
            });
            let (events, _rx) = mpsc::channel(8);
            let (workspaces, terminals, runtimes) = restore(
                &snapshot,
                None,
                24,
                80,
                0,
                if case == "missing-shell" {
                    "__zynk_missing_restore_shell__"
                } else {
                    test_restore_shell()
                },
                crate::config::ShellModeConfig::NonLogin,
                false,
                events,
                Arc::new(Notify::new()),
                Arc::new(RenderSignal::new()),
            );
            let mut registry = crate::terminal::TerminalRuntimeRegistry::from(runtimes);
            let captured = crate::persist::capture(
                &workspaces,
                &terminals,
                &registry,
                Some(0),
                0,
                26,
                0.5,
                Default::default(),
            );
            let runtime_count = registry.len();
            for (_, runtime) in registry.drain() {
                runtime.shutdown();
            }
            assert_eq!(
                captured.workspaces.len(),
                1,
                "{case}: failed launch deleted the workspace"
            );
            assert_eq!(captured.workspaces[0].tabs.len(), 1, "{case}");
            let pane = captured.workspaces[0].tabs[0]
                .panes
                .values()
                .next()
                .unwrap();
            assert_eq!(
                pane.cwd, expected_cwd,
                "{case}: do not replace saved intent with HOME"
            );
            assert_eq!(pane.label.as_deref(), Some("keep this pane"), "{case}");
            assert_eq!(pane.agent_name.as_deref(), Some("worker"), "{case}");
            assert_eq!(
                pane.agent_session
                    .as_ref()
                    .map(|session| session.value.as_str()),
                Some("saved-intent"),
                "{case}"
            );
            assert_eq!(
                runtime_count, 0,
                "{case}: no fallback or fabricated running shell"
            );
            for terminal in terminals.values() {
                assert!(terminal
                    .restore_error
                    .as_deref()
                    .is_some_and(|cause| cause.contains("Saved directory is unavailable")
                        || cause.contains("Could not start the saved shell")));
                assert!(terminal.confirmed_hook_owner().is_none());
                assert!(!terminal.managed_agent_interactive_ready());
                assert!(terminal.pending_agent_resume_plan.is_none());
            }
            let mut state = crate::app::AppState::test_new();
            state.workspaces = workspaces;
            state.terminals = terminals;
            state.active = Some(0);
            state.assert_invariants_for_test();
        }
    }

    #[tokio::test]
    async fn a2_unavailable_restore_does_not_retain_conflicting_session_anchors() {
        let root = tempfile::tempdir().unwrap();
        let (mut snapshot, _) = snapshot_with_saved_pane_history();
        let tab = &mut snapshot.workspaces[0].tabs[0];
        let first = tab.panes.get_mut(&0).unwrap();
        first.cwd = root.path().join("unavailable");
        first.agent_session = Some(PaneAgentSessionSnapshot {
            source: "zynk:hermes".into(),
            agent: "hermes".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "duplicate".into(),
        });
        let second = serde_json::from_value(serde_json::to_value(first).unwrap()).unwrap();
        tab.panes.insert(1, second);
        tab.layout = LayoutSnapshot::Split {
            direction: DirectionSnapshot::Horizontal,
            ratio: 0.5,
            first: Box::new(LayoutSnapshot::Pane(0)),
            second: Box::new(LayoutSnapshot::Pane(1)),
        };
        let (workspaces, terminals, runtimes) = restore(
            &snapshot,
            None,
            24,
            80,
            0,
            test_restore_shell(),
            crate::config::ShellModeConfig::NonLogin,
            true,
            mpsc::channel(8).0,
            Arc::new(Notify::new()),
            Arc::new(RenderSignal::new()),
        );
        assert!(runtimes.is_empty());
        assert_eq!(workspaces[0].tabs[0].panes.len(), 2);
        for terminal in terminals.values() {
            assert!(terminal.restore_error.is_some());
            assert!(terminal.persisted_agent_session.is_none());
            assert!(terminal.confirmed_hook_owner().is_none());
        }
    }

    fn snapshot_with_saved_pane_history() -> (SessionSnapshot, SessionHistorySnapshot) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let mut panes = HashMap::new();
        panes.insert(
            0,
            super::super::snapshot::PaneSnapshot {
                cwd: cwd.clone(),
                label: None,
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                launch_argv: None,
                hook_retirement: None,
            },
        );
        let history = SessionHistorySnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            layout_fingerprint: None,
            workspaces: vec![WorkspaceHistorySnapshot {
                tabs: vec![super::super::snapshot::TabHistorySnapshot {
                    panes: HashMap::from([(
                        0,
                        super::super::snapshot::PaneHistorySnapshot {
                            ansi: concat!(
                                "\x1b[31mRESTORED_HISTORY 👨‍👩‍👧\x1b[0m ",
                                "\x1b]8;;https://example.com\x1b\\LINK\x1b]8;;\x1b\\\r\n"
                            )
                            .to_string(),
                            lines: 1,
                        },
                    )]),
                }],
            }],
        };
        let snapshot = SessionSnapshot {
            version: super::super::snapshot::SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("workspace".into()),
                custom_name: None,
                identity_cwd: cwd,
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Pane(0),
                    panes,
                    zoomed: false,
                    focused: Some(0),
                    root_pane: Some(0),
                }],
                active_tab: 0,
            }],
            active: Some(0),
            selected: 0,
            sidebar_width: Some(26),
            sidebar_section_split: Some(0.5),
            collapsed_space_keys: Default::default(),
        };
        (snapshot, history)
    }
}
