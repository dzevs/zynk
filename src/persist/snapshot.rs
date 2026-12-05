// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::collections::HashMap;
use std::path::PathBuf;

use ratatui::layout::Direction;
use serde::{Deserialize, Serialize};

use crate::layout::Node;
use crate::terminal::TerminalRuntimeRegistry;
use crate::workspace::Workspace;

/// Current snapshot format version.
pub(super) const SNAPSHOT_VERSION: u32 = 3;

/// Serializable snapshot of the entire zynk session.
#[derive(Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Format version — used to detect incompatible changes.
    #[serde(default)]
    pub version: u32,
    pub workspaces: Vec<WorkspaceSnapshot>,
    pub active: Option<usize>,
    pub selected: usize,
    #[serde(default)]
    pub sidebar_width: Option<u16>,
    #[serde(default)]
    pub sidebar_section_split: Option<f32>,
    #[serde(default)]
    pub collapsed_space_keys: std::collections::HashSet<String>,
}

#[derive(Serialize, Deserialize)]
pub struct SessionHistorySnapshot {
    /// Format version follows the matching session snapshot version.
    #[serde(default)]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_fingerprint: Option<String>,
    pub workspaces: Vec<WorkspaceHistorySnapshot>,
}

#[derive(Serialize, Deserialize)]
pub struct WorkspaceHistorySnapshot {
    pub tabs: Vec<TabHistorySnapshot>,
}

#[derive(Serialize, Deserialize)]
pub struct TabHistorySnapshot {
    pub panes: HashMap<u32, PaneHistorySnapshot>,
}

#[derive(Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub custom_name: Option<String>,
    pub identity_cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_space: Option<crate::workspace::WorktreeSpaceMembership>,
    #[serde(default)]
    pub public_pane_numbers: HashMap<u32, usize>,
    #[serde(default)]
    pub next_public_pane_number: usize,
    #[serde(default)]
    pub public_tab_numbers: Vec<usize>,
    #[serde(default)]
    pub next_public_tab_number: usize,
    pub tabs: Vec<TabSnapshot>,
    #[serde(default)]
    pub active_tab: usize,
}

#[derive(Deserialize)]
struct LegacyWorkspaceSnapshot {
    #[serde(default)]
    custom_name: Option<String>,
    layout: LayoutSnapshot,
    panes: HashMap<u32, PaneSnapshot>,
    zoomed: bool,
    #[serde(default)]
    focused: Option<u32>,
    #[serde(default)]
    root_pane: Option<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct TabSnapshot {
    #[serde(default)]
    pub custom_name: Option<String>,
    pub layout: LayoutSnapshot,
    pub panes: HashMap<u32, PaneSnapshot>,
    pub zoomed: bool,
    #[serde(default)]
    pub focused: Option<u32>,
    #[serde(default)]
    pub root_pane: Option<u32>,
}

#[derive(Serialize, Deserialize)]
pub struct PaneSnapshot {
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_agent_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<PaneAgentSessionSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_argv: Option<Vec<String>>,
    /// The pane's hook RETIREMENT fences, so a live handoff cannot void them. Absent in
    /// every older snapshot and in every pane that has nothing retired; only
    /// `restore_handoff` applies it (see `crate::persist::restore`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_retirement: Option<crate::terminal::state::HookRetirementSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAgentSessionSnapshot {
    pub source: String,
    pub agent: String,
    pub kind: crate::agent_resume::AgentSessionRefKind,
    pub value: String,
}

#[derive(Serialize, Deserialize)]
pub struct PaneHistorySnapshot {
    pub ansi: String,
    pub lines: usize,
}

/// Serializable BSP tree.
#[derive(Serialize, Deserialize)]
pub enum LayoutSnapshot {
    Pane(u32),
    Split {
        direction: DirectionSnapshot,
        ratio: f32,
        first: Box<LayoutSnapshot>,
        second: Box<LayoutSnapshot>,
    },
}

#[derive(Serialize, Deserialize)]
pub enum DirectionSnapshot {
    Horizontal,
    Vertical,
}

impl From<LegacyWorkspaceSnapshot> for WorkspaceSnapshot {
    fn from(snap: LegacyWorkspaceSnapshot) -> Self {
        let identity_cwd = legacy_identity_cwd(&snap);
        let tab = TabSnapshot {
            custom_name: None,
            layout: snap.layout,
            panes: snap.panes,
            zoomed: snap.zoomed,
            focused: snap.focused,
            root_pane: snap.root_pane,
        };

        Self {
            id: None,
            custom_name: snap.custom_name,
            identity_cwd,
            worktree_space: None,
            public_pane_numbers: HashMap::new(),
            next_public_pane_number: 0,
            public_tab_numbers: Vec::new(),
            next_public_tab_number: 0,
            tabs: vec![tab],
            active_tab: 0,
        }
    }
}

#[derive(Deserialize)]
struct RawSessionSnapshot {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    workspaces: Vec<serde_json::Value>,
    #[serde(default)]
    active: Option<usize>,
    #[serde(default)]
    selected: usize,
    #[serde(default)]
    sidebar_width: Option<u16>,
    #[serde(default)]
    sidebar_section_split: Option<f32>,
    #[serde(default)]
    collapsed_space_keys: std::collections::HashSet<String>,
}

fn migrate_snapshot(raw: RawSessionSnapshot) -> Result<SessionSnapshot, String> {
    Ok(SessionSnapshot {
        version: raw.version,
        workspaces: raw
            .workspaces
            .into_iter()
            .map(migrate_workspace)
            .collect::<Result<Vec<_>, _>>()?,
        active: raw.active,
        selected: raw.selected,
        sidebar_width: raw.sidebar_width,
        sidebar_section_split: raw.sidebar_section_split,
        collapsed_space_keys: raw.collapsed_space_keys,
    })
}

fn migrate_workspace(raw: serde_json::Value) -> Result<WorkspaceSnapshot, String> {
    if raw.get("identity_cwd").is_some() {
        return serde_json::from_value(raw).map_err(|e| e.to_string());
    }

    if raw.get("layout").is_some() {
        let legacy =
            serde_json::from_value::<LegacyWorkspaceSnapshot>(raw).map_err(|e| e.to_string())?;
        return Ok(legacy.into());
    }

    Err("workspace snapshot is neither current nor legacy format".to_string())
}

fn legacy_identity_cwd(snap: &LegacyWorkspaceSnapshot) -> PathBuf {
    let root_pane = snap
        .root_pane
        .or_else(|| first_pane_id_in_layout(&snap.layout));

    root_pane
        .and_then(|pane_id| snap.panes.get(&pane_id))
        .map(|pane| pane.cwd.clone())
        .or_else(|| {
            first_pane_id_in_layout(&snap.layout)
                .and_then(|pane_id| snap.panes.get(&pane_id))
                .map(|pane| pane.cwd.clone())
        })
        .or_else(|| {
            snap.panes
                .keys()
                .min()
                .and_then(|pane_id| snap.panes.get(pane_id))
                .map(|pane| pane.cwd.clone())
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()))
}

fn first_pane_id_in_layout(layout: &LayoutSnapshot) -> Option<u32> {
    match layout {
        LayoutSnapshot::Pane(id) => Some(*id),
        LayoutSnapshot::Split { first, second, .. } => {
            first_pane_id_in_layout(first).or_else(|| first_pane_id_in_layout(second))
        }
    }
}

/// Capture the current app state into a serializable snapshot.
pub fn capture(
    workspaces: &[Workspace],
    terminals: &std::collections::HashMap<
        crate::terminal::TerminalId,
        crate::terminal::TerminalState,
    >,
    terminal_runtimes: &TerminalRuntimeRegistry,
    active: Option<usize>,
    selected: usize,
    sidebar_width: u16,
    sidebar_section_split: f32,
    collapsed_space_keys: std::collections::HashSet<String>,
) -> SessionSnapshot {
    SessionSnapshot {
        version: SNAPSHOT_VERSION,
        workspaces: workspaces
            .iter()
            .map(|workspace| capture_workspace(workspace, terminals, terminal_runtimes))
            .collect(),
        active,
        selected,
        sidebar_width: Some(sidebar_width),
        sidebar_section_split: Some(sidebar_section_split),
        collapsed_space_keys,
    }
}

fn capture_workspace(
    ws: &Workspace,
    terminals: &std::collections::HashMap<
        crate::terminal::TerminalId,
        crate::terminal::TerminalState,
    >,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> WorkspaceSnapshot {
    WorkspaceSnapshot {
        id: Some(ws.id.clone()),
        custom_name: ws.custom_name.clone(),
        identity_cwd: ws
            .resolved_identity_cwd_from(terminals, terminal_runtimes)
            .unwrap_or_else(|| ws.identity_cwd.clone()),
        worktree_space: ws.worktree_space.clone(),
        public_pane_numbers: ws
            .public_pane_numbers
            .iter()
            .map(|(pane_id, number)| (pane_id.raw(), *number))
            .collect(),
        next_public_pane_number: ws.next_public_pane_number,
        public_tab_numbers: ws.tabs.iter().map(|tab| tab.number).collect(),
        next_public_tab_number: ws.next_public_tab_number,
        tabs: ws
            .tabs
            .iter()
            .map(|tab| capture_tab(tab, terminals, terminal_runtimes))
            .collect(),
        active_tab: ws.active_tab,
    }
}

/// Choose the `launch_argv` to persist for a pane.
///
/// For a pane with a valid official native `agent_session`, persist ONLY a sanitized resume argv
/// (Tier B from the live foreground command, or Tier A from a safe existing argv) — or `None`. We
/// NEVER fall back to the raw `existing_launch_argv` here: it feeds the native resume path and could
/// carry secrets/unknown/`--` payload/config/variadic forms that must not be persisted or replayed
/// (TB-001). When nothing safe is preserved, `None` lets restore rebuild the canonical resume from
/// the session ref.
///
/// Non-agent panes (and panes whose `agent_session` is not a valid official native session, i.e.
/// outside native agent resume) keep their existing `launch_argv` unchanged — that is the handoff
/// respawn argv and the operator's own chosen command, not a resume input.
fn persisted_agent_launch_argv(
    agent_session: Option<&PaneAgentSessionSnapshot>,
    child_pid: Option<u32>,
    existing_launch_argv: Option<Vec<String>>,
    runtime: Option<&crate::terminal::TerminalRuntime>,
) -> Option<Vec<String>> {
    let Some(sess) = agent_session else {
        return existing_launch_argv;
    };
    let Some(persisted) = crate::agent_resume::session_ref_from_snapshot(
        &sess.source,
        &sess.agent,
        sess.kind,
        &sess.value,
    ) else {
        return existing_launch_argv;
    };
    let foreground_argv =
        child_pid.and_then(|pid| crate::detect::foreground_agent_argv(pid, &sess.agent));
    // Official native agent session: sanitized-or-None ONLY. No raw `existing_launch_argv` fallback.
    if let Some(runtime) = runtime {
        return runtime
            .with_agent_resume_observation(|observation| {
                crate::agent_resume::persisted_resume_argv_with_observation(
                    &sess.source,
                    &sess.agent,
                    &persisted.session_ref,
                    foreground_argv.as_deref(),
                    existing_launch_argv.as_deref(),
                    observation,
                )
            })
            .flatten();
    }

    crate::agent_resume::persisted_resume_argv(
        &sess.source,
        &sess.agent,
        &persisted.session_ref,
        foreground_argv.as_deref(),
        existing_launch_argv.as_deref(),
    )
}

fn capture_tab(
    tab: &crate::workspace::Tab,
    terminals: &std::collections::HashMap<
        crate::terminal::TerminalId,
        crate::terminal::TerminalState,
    >,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> TabSnapshot {
    let mut panes = HashMap::new();
    for id in tab.panes.keys() {
        let cwd = tab
            .cwd_for_pane(*id, terminals, terminal_runtimes)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()));
        let label = tab
            .panes
            .get(id)
            .and_then(|pane| terminals.get(&pane.attached_terminal_id))
            .and_then(|terminal| terminal.manual_label.clone());
        let agent_name = tab
            .panes
            .get(id)
            .and_then(|pane| terminals.get(&pane.attached_terminal_id))
            .filter(|terminal| !terminal.managed_agent_launch_pending())
            .and_then(|terminal| terminal.agent_name.clone());
        let managed_agent_kind = tab
            .panes
            .get(id)
            .and_then(|pane| terminals.get(&pane.attached_terminal_id))
            .filter(|terminal| !terminal.managed_agent_launch_pending())
            .and_then(|terminal| terminal.managed_agent_kind())
            .map(|agent| crate::detect::agent_label(agent).to_string());
        let attached_terminal_id = tab
            .panes
            .get(id)
            .map(|pane| pane.attached_terminal_id.clone());
        let agent_session = attached_terminal_id
            .as_ref()
            .and_then(|tid| terminals.get(tid))
            .and_then(|terminal| {
                if let Some(authority) = terminal.hook_authority.as_ref() {
                    if let Some(session_ref) = authority.session_ref.as_ref() {
                        return Some(PaneAgentSessionSnapshot {
                            source: authority.source.clone(),
                            agent: authority.agent_label.clone(),
                            kind: session_ref.kind,
                            value: session_ref.value.clone(),
                        });
                    }
                }
                terminal
                    .persisted_agent_session
                    .as_ref()
                    .map(|session| PaneAgentSessionSnapshot {
                        source: session.source.clone(),
                        agent: session.agent.clone(),
                        kind: session.session_ref.kind,
                        value: session.session_ref.value.clone(),
                    })
            });
        let existing_launch_argv = attached_terminal_id
            .as_ref()
            .and_then(|tid| terminals.get(tid))
            .and_then(|terminal| terminal.launch_argv.clone());
        // Tier B: for an official agent pane, prefer a resume argv sanitized from the live foreground
        // command so manual shell launches (which never populate launch_argv) preserve their flags.
        let runtime = attached_terminal_id
            .as_ref()
            .and_then(|tid| terminal_runtimes.get(tid));
        let child_pid = runtime.and_then(|runtime| runtime.child_pid());
        let launch_argv = persisted_agent_launch_argv(
            agent_session.as_ref(),
            child_pid,
            existing_launch_argv,
            runtime,
        );
        // Ages are relative to ONE capture instant per pane, so every boundary keeps its
        // gaps when the restoring server re-bases them against its own clock.
        let hook_retirement = attached_terminal_id
            .as_ref()
            .and_then(|tid| terminals.get(tid))
            .and_then(|terminal| {
                let pending = terminal_runtimes
                    .get(&terminal.id)
                    .map(|runtime| runtime.pending_process_exits())
                    .unwrap_or_default();
                if pending.is_empty() {
                    return terminal.export_hook_retirement(std::time::Instant::now());
                }
                // Project captured exits through the existing state machine, without
                // consuming events or mutating the live state if handoff rolls back.
                let mut projected = terminal.clone();
                for (agent, observed_at) in pending {
                    projected.set_detected_state_with_screen_signals_at(
                        agent,
                        crate::detect::AgentState::Idle,
                        false,
                        false,
                        false,
                        true,
                        observed_at,
                    );
                }
                projected.export_hook_retirement(std::time::Instant::now())
            });
        panes.insert(
            id.raw(),
            PaneSnapshot {
                cwd,
                label,
                agent_name,
                managed_agent_kind,
                agent_session,
                launch_argv,
                hook_retirement,
            },
        );
    }
    TabSnapshot {
        custom_name: tab.custom_name.clone(),
        layout: capture_node(tab.layout.root()),
        panes,
        zoomed: tab.zoomed,
        focused: Some(tab.layout.focused().raw()),
        root_pane: Some(tab.root_pane.raw()),
    }
}

pub(super) fn layout_fingerprint(snapshot: &SessionSnapshot) -> Option<String> {
    use sha2::{Digest, Sha256};

    let mut value = serde_json::to_value(snapshot).ok()?;
    let mut collapsed: Vec<_> = snapshot.collapsed_space_keys.iter().collect();
    collapsed.sort_unstable();
    value["collapsed_space_keys"] = serde_json::to_value(collapsed).ok()?;
    value.sort_all_objects();
    Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&value).ok()?)
    ))
}

/// Capture pane screen history separately, tagged with its paired structural snapshot.
pub fn capture_history(
    snapshot: &SessionSnapshot,
    workspaces: &[Workspace],
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> SessionHistorySnapshot {
    SessionHistorySnapshot {
        version: SNAPSHOT_VERSION,
        layout_fingerprint: layout_fingerprint(snapshot),
        workspaces: workspaces
            .iter()
            .map(|workspace| WorkspaceHistorySnapshot {
                tabs: workspace
                    .tabs
                    .iter()
                    .map(|tab| TabHistorySnapshot {
                        panes: capture_tab_history(tab, terminal_runtimes),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn capture_tab_history(
    tab: &crate::workspace::Tab,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> HashMap<u32, PaneHistorySnapshot> {
    let mut panes = HashMap::new();
    for (id, pane) in &tab.panes {
        if let Some(history) = capture_pane_history(Some(pane), terminal_runtimes) {
            panes.insert(id.raw(), history);
        }
    }
    panes
}

fn capture_pane_history(
    pane: Option<&crate::pane::PaneState>,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> Option<PaneHistorySnapshot> {
    let ansi = terminal_runtimes
        .get(&pane?.attached_terminal_id)?
        .snapshot_history()?;
    let lines = ansi.lines().count();
    Some(PaneHistorySnapshot { ansi, lines })
}

pub(super) fn capture_node(node: &Node) -> LayoutSnapshot {
    match node {
        Node::Pane(id) => LayoutSnapshot::Pane(id.raw()),
        Node::Split {
            direction,
            ratio,
            first,
            second,
        } => LayoutSnapshot::Split {
            direction: match direction {
                Direction::Horizontal => DirectionSnapshot::Horizontal,
                Direction::Vertical => DirectionSnapshot::Vertical,
            },
            ratio: *ratio,
            first: Box::new(capture_node(first)),
            second: Box::new(capture_node(second)),
        },
    }
}

pub(super) fn parse_snapshot(content: &str) -> Result<SessionSnapshot, String> {
    let raw = serde_json::from_str::<RawSessionSnapshot>(content).map_err(|e| e.to_string())?;
    if raw.version > SNAPSHOT_VERSION {
        return Err(format!(
            "snapshot version {} is newer than supported {}",
            raw.version, SNAPSHOT_VERSION
        ));
    }
    migrate_snapshot(raw)
}

pub(super) fn parse_history_snapshot(content: &str) -> Result<SessionHistorySnapshot, String> {
    let snapshot =
        serde_json::from_str::<SessionHistorySnapshot>(content).map_err(|e| e.to_string())?;
    if snapshot.version > SNAPSHOT_VERSION {
        return Err(format!(
            "history snapshot version {} is newer than supported {}",
            snapshot.version, SNAPSHOT_VERSION
        ));
    }
    Ok(snapshot)
}

pub(super) fn snapshot_file_version(content: &str) -> Option<u32> {
    serde_json::from_str::<RawSessionSnapshot>(content)
        .ok()
        .map(|raw| raw.version)
}

#[cfg(test)]
mod tests {
    #[test]
    fn m839a_snapshot_omits_pending_reservation_but_preserves_manual_label() {
        use crate::detect::{Agent, AgentState};
        use std::time::{Duration, Instant};
        let mut state = state_with_workspaces(&["managed-snapshot"]);
        let pane = state.workspaces[0].tabs[0].root_pane;
        let id = state.workspaces[0].terminal_id(pane).cloned().unwrap();
        let now = Instant::now();
        let terminal = state.terminals.get_mut(&id).unwrap();
        terminal.set_manual_label("manual label".into());
        terminal.set_agent_name("ordinary".into());
        let ordinary = capture_from_state(&state);
        let ordinary = &ordinary.workspaces[0].tabs[0].panes[&pane.raw()];
        assert_eq!(ordinary.agent_name.as_deref(), Some("ordinary"));
        assert_eq!(ordinary.managed_agent_kind, None);
        assert_eq!(ordinary.label.as_deref(), Some("manual label"));
        let terminal = state.terminals.get_mut(&id).unwrap();
        terminal.begin_managed_agent(
            "worker".into(),
            Agent::Codex,
            now,
            Duration::from_secs(3),
            Duration::from_secs(30),
        );
        assert!(terminal.hook_authority.is_none());
        assert!(terminal.hook_identity.is_none());
        let pending = capture_from_state(&state);
        let pending = &pending.workspaces[0].tabs[0].panes[&pane.raw()];
        assert_eq!(pending.label.as_deref(), Some("manual label"));
        assert_eq!(pending.agent_name, None);
        assert_eq!(pending.managed_agent_kind, None);
        assert!(pending.agent_session.is_none());
        assert!(pending.hook_retirement.is_none());
        let encoded = serde_json::to_value(pending).unwrap();
        assert!(encoded.get("managed_agent_kind").is_none());
        assert!(encoded.get("agent_name").is_none());

        let terminal = state.terminals.get_mut(&id).unwrap();
        terminal.set_detected_state_with_screen_signals_at(
            Some(Agent::Codex),
            AgentState::Idle,
            false,
            false,
            false,
            false,
            now + Duration::from_secs(3),
        );
        terminal.reconcile_managed_agent_at(now + Duration::from_secs(3), None);
        assert!(terminal.hook_authority.is_none());
        assert!(terminal.hook_identity.is_none());
        let active = capture_from_state(&state);
        let active = &active.workspaces[0].tabs[0].panes[&pane.raw()];
        assert_eq!(active.label.as_deref(), Some("manual label"));
        assert_eq!(active.agent_name.as_deref(), Some("worker"));
        assert_eq!(active.managed_agent_kind.as_deref(), Some("codex"));
        assert!(active.agent_session.is_none());
        assert!(active.hook_retirement.is_none());

        let terminal = state.terminals.get_mut(&id).unwrap();
        let exit = now + Duration::from_secs(4);
        terminal.set_detected_state_with_screen_signals_at(
            Some(Agent::Codex),
            AgentState::Unknown,
            false,
            false,
            false,
            true,
            exit,
        );
        terminal.reconcile_managed_agent_at(exit, Some(exit));
        let ended = capture_from_state(&state);
        let ended = &ended.workspaces[0].tabs[0].panes[&pane.raw()];
        assert_eq!(ended.agent_name, None);
        assert_eq!(ended.managed_agent_kind, None);
        assert_eq!(ended.label.as_deref(), Some("manual label"));
    }

    #[test]
    fn m839a_snapshot_legacy_shape_and_managed_marker_never_mint_session() {
        let legacy = serde_json::json!({"cwd":"/", "label":"manual", "agent_name":"ordinary"});
        let parsed: PaneSnapshot = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(parsed.managed_agent_kind, None);
        assert!(parsed.agent_session.is_none());
        assert_eq!(serde_json::to_value(parsed).unwrap(), legacy);
        let mut active = legacy;
        active["managed_agent_kind"] = serde_json::json!("codex");
        let parsed: PaneSnapshot = serde_json::from_value(active.clone()).unwrap();
        assert_eq!(parsed.managed_agent_kind.as_deref(), Some("codex"));
        assert!(parsed.agent_session.is_none());
        assert_eq!(serde_json::to_value(parsed).unwrap(), active);
    }

    use std::collections::HashMap;
    use std::path::PathBuf;

    use ratatui::layout::{Direction, Rect};

    use super::*;
    use crate::app::{AppState, Mode};
    use crate::layout::NavDirection;
    use crate::workspace::Workspace;

    fn session_fixture(name: &str) -> &'static str {
        match name {
            "current-zynk" => {
                include_str!("../../tests/fixtures/session/current-zynk-session.json")
            }
            "current-zynk-dev" => {
                include_str!("../../tests/fixtures/session/current-zynk-dev-session.json")
            }
            "legacy-pre-tabs-v2" => {
                include_str!("../../tests/fixtures/session/legacy-pre-tabs-v2.json")
            }
            other => panic!("unknown session fixture: {other}"),
        }
    }

    fn test_session_path(name: &str) -> String {
        std::env::current_dir()
            .unwrap()
            .join(name)
            .display()
            .to_string()
    }

    fn state_with_workspaces(names: &[&str]) -> AppState {
        let mut state = AppState::test_new();
        state.workspaces = names.iter().map(|name| Workspace::test_new(name)).collect();
        state.ensure_test_terminals();
        if !state.workspaces.is_empty() {
            state.active = Some(0);
            state.selected = 0;
            state.mode = Mode::Terminal;
        }
        state
    }

    #[tokio::test]
    async fn m828c_persisted_capture_omits_title_while_runtime_export_keeps_it() {
        let mut state = state_with_workspaces(&["title-capture"]);
        let pane = state.workspaces[0].tabs[0].root_pane;
        let id = state.workspaces[0].terminal_id(pane).cloned().unwrap();
        let mut runtimes = TerminalRuntimeRegistry::new();
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        runtimes.insert(id.clone(), runtime);
        let before =
            serde_json::to_value(capture_from_state_with_runtimes(&state, &runtimes)).unwrap();
        let raw = "\u{25d0} never-persist-observed-title";
        let runtime = runtimes.get(&id).unwrap();
        runtime.test_process_pty_bytes(format!("\x1b]2;{raw}\x07").as_bytes());
        assert_eq!(runtime.terminal_title().as_deref(), Some(raw));
        let terminal = state.terminals.get_mut(&id).unwrap();
        let change = terminal.set_terminal_title(Some(raw.into()));
        assert!(change.raw_changed && change.stripped_changed);
        assert_eq!(terminal.terminal_title(), Some(raw));
        assert_eq!(
            terminal.terminal_title_stripped().as_deref(),
            Some("never-persist-observed-title")
        );
        assert_eq!(terminal.revision, 1);
        let source = terminal.clone();

        let captured = capture_from_state_with_runtimes(&state, &runtimes);
        let encoded = serde_json::to_value(&captured).unwrap();
        assert_eq!(encoded, before);
        let saved_panes = encoded["workspaces"][0]["tabs"][0]["panes"]
            .as_object()
            .unwrap();
        assert_eq!(saved_panes.len(), 1);
        for saved in saved_panes.values() {
            for field in ["terminal_title", "terminal_title_stripped", "revision"] {
                assert!(saved.get(field).is_none(), "{field}: {saved}");
            }
        }
        let serialized = serde_json::to_string(&captured).unwrap();
        assert!(!serialized.contains("never-persist-observed-title"));
        let exported = serde_json::to_value(runtime.handoff_runtime_state(pane.raw())).unwrap();
        assert_eq!(exported["terminal_title"], raw);
        assert_eq!(runtime.terminal_title().as_deref(), Some(raw));
        let terminal = &state.terminals[&id];
        assert_eq!(terminal.terminal_title(), source.terminal_title());
        assert_eq!(
            terminal.terminal_title_stripped(),
            source.terminal_title_stripped()
        );
        assert_eq!(terminal.revision, source.revision);
        assert_eq!(terminal.agent_metadata, source.agent_metadata);
        assert_eq!(terminal.metadata_tokens, source.metadata_tokens);
        assert_eq!(terminal.state, source.state);
        assert_eq!(terminal.detected_agent, source.detected_agent);
        assert_eq!(terminal.hook_authority, source.hook_authority);
    }

    #[tokio::test]
    async fn m828b_capture_preserves_token_fences_but_not_values() {
        use std::time::{Duration, Instant};

        for projected in [false, true] {
            let mut state = state_with_workspaces(&["token-capture"]);
            let pane = state.workspaces[0].tabs[0].root_pane;
            let terminal_id = state.workspaces[0].tabs[0].panes[&pane]
                .attached_terminal_id
                .clone();
            let terminal = state.terminals.get_mut(&terminal_id).unwrap();
            terminal
                .set_agent_session_ref_for_session_start(
                    "zynk:hermes".into(),
                    "hermes".into(),
                    crate::agent_resume::AgentSessionRef::id("capture-session"),
                    Some(10),
                    Some("startup".into()),
                )
                .expect("hook identity");
            terminal.set_agent_metadata(crate::terminal::state::AgentMetadataReport {
                source: "legacy source".into(),
                agent_label: None,
                applies_to_source: None,
                title: Some("never-persist-title".into()),
                display_agent: None,

                state_labels: HashMap::new(),
                clear_title: false,
                clear_display_agent: false,

                clear_state_labels: false,
                ttl: Some(Duration::from_secs(30)),
                seq: Some(7),
            });
            for index in (0..32).rev() {
                assert_eq!(
                    terminal.accept_metadata_report(&format!("token-{index:02}"), Some(1), true),
                    Ok(true)
                );
            }
            assert!(terminal.metadata_tokens.patch(
                HashMap::from([("build".into(), Some("never-persist-token".into()))]),
                Some(Duration::from_secs(30)),
                Instant::now(),
            ));
            let before_tokens = terminal.metadata_tokens.clone();
            let before_presentation = terminal.agent_metadata.clone();
            let before_fences = terminal.export_hook_retirement(Instant::now()).unwrap();
            let mut runtimes = TerminalRuntimeRegistry::new();
            runtimes.insert(
                terminal_id.clone(),
                crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
            );
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            tx.try_send(crate::events::AppEvent::UpdateReady {
                version: "capture-decoy".into(),
                install_command: String::new(),
            })
            .unwrap();
            let publish = runtimes
                .get(&terminal_id)
                .unwrap()
                .test_publish_process_exit(tx, pane, crate::detect::Agent::Hermes, Instant::now());
            tokio::pin!(publish);
            if projected {
                assert!(
                    tokio::time::timeout(Duration::from_millis(10), &mut publish)
                        .await
                        .is_err()
                );
            }
            assert_eq!(
                runtimes
                    .get(&terminal_id)
                    .unwrap()
                    .pending_process_exits()
                    .is_empty(),
                !projected
            );
            let snapshot = capture_from_state_with_runtimes(&state, &runtimes);
            let saved = &snapshot.workspaces[0].tabs[0].panes[&pane.raw()];
            let retirement = saved.hook_retirement.as_ref().unwrap();
            assert_eq!(
                retirement.metadata_sequences,
                before_fences.metadata_sequences
            );
            assert_eq!(
                retirement.metadata_token_sequence_sources,
                before_fences.metadata_token_sequence_sources
            );
            assert_eq!(retirement.metadata_token_sequence_sources.len(), 32);
            assert_eq!(retirement.hook_identity.is_none(), projected);
            assert_eq!(
                retirement
                    .suppressed
                    .iter()
                    .any(|report| report.source == "zynk:hermes"
                        && report.reason
                            == crate::terminal::state::HookSuppressionReason::ProcessExit),
                projected
            );
            let encoded = serde_json::to_value(saved).unwrap();
            for field in [
                "tokens",
                "metadata_tokens",
                "agent_metadata",
                "ttl",
                "expires_at",
                "revision",
            ] {
                assert!(encoded.get(field).is_none(), "{field}: {encoded}");
            }
            let text = encoded.to_string();
            assert!(!text.contains("never-persist-token"));
            assert!(!text.contains("never-persist-title"));
            assert_eq!(state.terminals[&terminal_id].metadata_tokens, before_tokens);
            assert_eq!(
                state.terminals[&terminal_id].agent_metadata,
                before_presentation
            );
            assert!(state.terminals[&terminal_id]
                .confirmed_hook_owner()
                .is_some());
            assert_eq!(
                state.terminals[&terminal_id]
                    .export_hook_retirement(Instant::now())
                    .unwrap()
                    .metadata_sequences,
                before_fences.metadata_sequences
            );
            rx.recv().await.unwrap();
            if projected {
                publish.await;
            }
        }
    }

    fn capture_from_state(state: &AppState) -> SessionSnapshot {
        let terminal_runtimes = TerminalRuntimeRegistry::new();
        capture_from_state_with_runtimes(state, &terminal_runtimes)
    }

    fn capture_from_state_with_runtimes(
        state: &AppState,
        terminal_runtimes: &TerminalRuntimeRegistry,
    ) -> SessionSnapshot {
        capture(
            &state.workspaces,
            &state.terminals,
            terminal_runtimes,
            state.active,
            state.selected,
            state.sidebar_width,
            state.sidebar_section_split,
            state.collapsed_space_keys.clone(),
        )
    }

    fn capture_history_from_state_with_runtimes(
        state: &AppState,
        terminal_runtimes: &TerminalRuntimeRegistry,
    ) -> SessionHistorySnapshot {
        let snapshot = capture_from_state_with_runtimes(state, terminal_runtimes);
        capture_history(&snapshot, &state.workspaces, terminal_runtimes)
    }

    #[test]
    fn a2_history_capture_tags_the_paired_structural_snapshot() {
        use sha2::{Digest, Sha256};
        let mut state = state_with_workspaces(&["paired-history"]);
        state.collapsed_space_keys = ["z", "a", "m"].map(String::from).into();
        let runtimes = TerminalRuntimeRegistry::new();
        let history = capture_history_from_state_with_runtimes(&state, &runtimes);
        let mut value = serde_json::to_value(capture_from_state(&state)).unwrap();
        value["collapsed_space_keys"] = serde_json::json!(["a", "m", "z"]);
        value.sort_all_objects();
        let expected = format!("{:x}", Sha256::digest(serde_json::to_vec(&value).unwrap()));
        assert_eq!(
            serde_json::to_value(history).unwrap()["layout_fingerprint"],
            expected
        );
    }

    #[test]
    fn a2_history_fingerprint_normalizes_objects_and_sets_not_layout_order() {
        let mut state = state_with_workspaces(&["one", "two"]);
        state.collapsed_space_keys = ["z", "a", "m"].map(String::from).into();
        let mut snapshot = capture_from_state(&state);
        let expected = layout_fingerprint(&snapshot).unwrap();
        assert_eq!(expected.len(), 64);
        for _ in 0..16 {
            let value = serde_json::to_value(&snapshot).unwrap();
            snapshot = parse_snapshot(&value.to_string()).unwrap();
            snapshot.collapsed_space_keys = ["m", "z", "a"].map(String::from).into();
            assert_eq!(layout_fingerprint(&snapshot).as_ref(), Some(&expected));
        }
        snapshot.workspaces.swap(0, 1);
        assert_ne!(layout_fingerprint(&snapshot).as_ref(), Some(&expected));
    }

    #[test]
    fn a2_history_fingerprint_is_optional_and_old_readers_ignore_it() {
        #[derive(Deserialize)]
        struct OldHistory {
            version: u32,
            workspaces: Vec<WorkspaceHistorySnapshot>,
        }
        let state = state_with_workspaces(&["compatibility"]);
        let history =
            capture_history_from_state_with_runtimes(&state, &TerminalRuntimeRegistry::new());
        let encoded = serde_json::to_string(&history).unwrap();
        let old: OldHistory = serde_json::from_str(&encoded).unwrap();
        assert_eq!(old.version, SNAPSHOT_VERSION);
        assert_eq!(old.workspaces.len(), history.workspaces.len());
        let parsed = parse_history_snapshot(&encoded).unwrap();
        assert_eq!(parsed.layout_fingerprint, history.layout_fingerprint);
        let mut value = serde_json::to_value(history).unwrap();
        value.as_object_mut().unwrap().remove("layout_fingerprint");
        let legacy = parse_history_snapshot(&value.to_string()).unwrap();
        assert_eq!(legacy.layout_fingerprint, None);
        assert!(serde_json::to_value(legacy)
            .unwrap()
            .get("layout_fingerprint")
            .is_none());
        value["layout_fingerprint"] = serde_json::Value::Null;
        assert_eq!(
            parse_history_snapshot(&value.to_string())
                .unwrap()
                .layout_fingerprint,
            None
        );
    }

    fn root_split_ratio(tab: &TabSnapshot) -> Option<f32> {
        match &tab.layout {
            LayoutSnapshot::Split { ratio, .. } => Some(*ratio),
            LayoutSnapshot::Pane(_) => None,
        }
    }

    #[test]
    fn round_trip_empty_session() {
        let snap = SessionSnapshot {
            version: SNAPSHOT_VERSION,
            workspaces: vec![],
            active: None,
            selected: 0,
            sidebar_width: Some(26),
            sidebar_section_split: Some(0.5),
            collapsed_space_keys: std::collections::HashSet::new(),
        };
        let json = serde_json::to_string(&snap).unwrap();
        let restored = parse_snapshot(&json).unwrap();
        assert!(restored.workspaces.is_empty());
        assert_eq!(restored.active, None);
        assert_eq!(restored.sidebar_width, Some(26));
        assert_eq!(restored.sidebar_section_split, Some(0.5));
    }

    #[test]
    fn round_trip_layout_snapshot() {
        let layout = LayoutSnapshot::Split {
            direction: DirectionSnapshot::Horizontal,
            ratio: 0.6,
            first: Box::new(LayoutSnapshot::Pane(0)),
            second: Box::new(LayoutSnapshot::Split {
                direction: DirectionSnapshot::Vertical,
                ratio: 0.5,
                first: Box::new(LayoutSnapshot::Pane(1)),
                second: Box::new(LayoutSnapshot::Pane(2)),
            }),
        };
        let json = serde_json::to_string(&layout).unwrap();
        let restored: LayoutSnapshot = serde_json::from_str(&json).unwrap();

        match restored {
            LayoutSnapshot::Split { ratio, .. } => assert!((ratio - 0.6).abs() < 0.01),
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn round_trip_full_workspace_snapshot() {
        let mut panes = HashMap::new();
        panes.insert(
            0,
            PaneSnapshot {
                cwd: PathBuf::from("/home/user/Projects/zynk"),
                label: None,
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                launch_argv: None,
                hook_retirement: None,
            },
        );
        panes.insert(
            1,
            PaneSnapshot {
                cwd: PathBuf::from("/home/user/Projects/website"),
                label: Some("website".into()),
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                launch_argv: None,
                hook_retirement: None,
            },
        );

        let snap = SessionSnapshot {
            workspaces: vec![WorkspaceSnapshot {
                id: Some("wproj".to_string()),
                custom_name: Some("pi-mono".to_string()),
                identity_cwd: PathBuf::from("/home/user/Projects/zynk"),
                worktree_space: None,
                public_pane_numbers: HashMap::from([(0, 1), (1, 2)]),
                next_public_pane_number: 3,
                public_tab_numbers: vec![1],
                next_public_tab_number: 2,
                tabs: vec![TabSnapshot {
                    custom_name: Some("api".to_string()),
                    layout: LayoutSnapshot::Split {
                        direction: DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(0)),
                        second: Box::new(LayoutSnapshot::Pane(1)),
                    },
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
            collapsed_space_keys: std::collections::HashSet::new(),
            version: SNAPSHOT_VERSION,
        };

        let json = serde_json::to_string_pretty(&snap).unwrap();
        let restored = parse_snapshot(&json).unwrap();

        assert_eq!(restored.workspaces.len(), 1);
        assert_eq!(restored.workspaces[0].id.as_deref(), Some("wproj"));
        assert_eq!(
            restored.workspaces[0].custom_name.as_deref(),
            Some("pi-mono")
        );
        assert_eq!(restored.workspaces[0].tabs.len(), 1);
        assert_eq!(restored.workspaces[0].tabs[0].panes.len(), 2);
        assert_eq!(
            restored.workspaces[0].tabs[0].panes[&0].cwd,
            PathBuf::from("/home/user/Projects/zynk")
        );
        assert_eq!(
            restored.workspaces[0].tabs[0].panes[&1].label.as_deref(),
            Some("website")
        );
        assert_eq!(restored.sidebar_width, Some(26));
        assert_eq!(restored.sidebar_section_split, Some(0.5));
    }

    #[test]
    fn current_session_fixture_parses() {
        let snap = parse_snapshot(session_fixture("current-zynk")).unwrap();

        assert_eq!(snap.version, 3);
        assert_eq!(snap.workspaces.len(), 2);
        assert_eq!(snap.active, Some(0));
        assert_eq!(snap.selected, 0);
        assert_eq!(snap.sidebar_width, None);
        assert_eq!(snap.sidebar_section_split, None);
        assert_eq!(snap.workspaces[0].tabs.len(), 2);
        assert_eq!(
            snap.workspaces[1].identity_cwd,
            PathBuf::from("/home/test/projects/project-b")
        );
    }

    #[test]
    fn current_dev_session_fixture_parses_additive_fields() {
        let snap = parse_snapshot(session_fixture("current-zynk-dev")).unwrap();

        assert_eq!(snap.version, 3);
        assert_eq!(snap.workspaces.len(), 2);
        assert_eq!(snap.sidebar_section_split, Some(0.4));
        assert_eq!(snap.workspaces[0].active_tab, 1);
        assert_eq!(snap.workspaces[1].tabs[0].panes.len(), 2);
    }

    #[test]
    fn old_snapshot_defaults_sidebar_fields() {
        let json = serde_json::json!({
            "version": SNAPSHOT_VERSION,
            "workspaces": [],
            "active": null,
            "selected": 0
        })
        .to_string();

        let restored = parse_snapshot(&json).unwrap();

        assert_eq!(restored.sidebar_width, None);
        assert_eq!(restored.sidebar_section_split, None);
    }

    #[test]
    fn old_pane_snapshot_with_embedded_history_is_ignored() {
        let json = serde_json::json!({
            "version": SNAPSHOT_VERSION,
            "workspaces": [{
                "id": "wtest",
                "identity_cwd": "/tmp",
                "tabs": [{
                    "layout": { "Pane": 0 },
                    "panes": {
                        "0": {
                            "cwd": "/tmp",
                            "history": {
                                "ansi": "legacy-secret",
                                "lines": 1
                            }
                        }
                    },
                    "zoomed": false,
                    "focused": 0,
                    "root_pane": 0
                }],
                "active_tab": 0
            }],
            "active": 0,
            "selected": 0
        })
        .to_string();

        let restored = parse_snapshot(&json).unwrap();

        let encoded = serde_json::to_string(&restored).unwrap();
        assert!(!encoded.contains("legacy-secret"));
        assert!(!encoded.contains("\"history\""));
    }

    #[test]
    fn legacy_workspace_snapshot_migrates_to_single_tab() {
        let snap = parse_snapshot(session_fixture("legacy-pre-tabs-v2")).unwrap();
        let ws = &snap.workspaces[0];

        assert_eq!(snap.version, 2);
        assert_eq!(snap.workspaces.len(), 1);
        assert_eq!(ws.custom_name.as_deref(), Some("legacy"));
        assert_eq!(ws.identity_cwd, PathBuf::from("/tmp/pion"));
        assert_eq!(ws.active_tab, 0);
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].focused, Some(1));
        assert_eq!(ws.tabs[0].root_pane, Some(0));
        assert_eq!(ws.tabs[0].panes[&0].cwd, PathBuf::from("/tmp/pion"));
        assert_eq!(ws.tabs[0].panes[&1].cwd, PathBuf::from("/tmp/zynk"));
    }

    #[test]
    fn capture_contract_tracks_workspace_order_active_and_selected() {
        let mut state = state_with_workspaces(&["a", "b", "c"]);
        state.active = Some(1);
        state.selected = 2;

        state.move_workspace(1, 0);

        let snapshot = capture_from_state(&state);
        let ids: Vec<_> = state.workspaces.iter().map(|ws| ws.id.clone()).collect();
        let captured_ids: Vec<_> = snapshot
            .workspaces
            .iter()
            .map(|ws| ws.id.clone().unwrap())
            .collect();
        assert_eq!(captured_ids, ids);
        assert_eq!(snapshot.active, state.active);
        assert_eq!(snapshot.selected, state.selected);
    }

    #[test]
    fn capture_contract_tracks_workspace_and_tab_names_and_active_tab() {
        let mut state = state_with_workspaces(&["one"]);
        state.workspaces[0].set_custom_name("renamed-workspace".into());
        let second_tab = state.workspaces[0].test_add_tab(Some("logs"));
        state.workspaces[0].switch_tab(second_tab);
        state.workspaces[0].tabs[0].set_custom_name("main".into());

        let snapshot = capture_from_state(&state);
        let workspace = &snapshot.workspaces[0];
        assert_eq!(workspace.custom_name.as_deref(), Some("renamed-workspace"));
        assert_eq!(workspace.active_tab, second_tab);
        assert_eq!(workspace.tabs[0].custom_name.as_deref(), Some("main"));
        assert_eq!(workspace.tabs[1].custom_name.as_deref(), Some("logs"));
    }

    #[test]
    fn capture_contract_tracks_workspace_closure() {
        let mut state = state_with_workspaces(&["one", "two"]);
        state.selected = 1;
        state.active = Some(1);

        state.close_selected_workspace();

        let snapshot = capture_from_state(&state);
        assert_eq!(snapshot.workspaces.len(), 1);
        assert_eq!(snapshot.workspaces[0].custom_name.as_deref(), Some("one"));
        assert_eq!(snapshot.active, Some(0));
        assert_eq!(snapshot.selected, 0);
    }

    #[test]
    fn capture_contract_tracks_sidebar_state() {
        let mut state = state_with_workspaces(&["one"]);
        state.sidebar_width = 31;
        state.sidebar_section_split = 0.4;
        state.collapsed_space_keys.insert("repo-key".into());

        let snapshot = capture_from_state(&state);
        assert_eq!(snapshot.sidebar_width, Some(31));
        assert_eq!(snapshot.sidebar_section_split, Some(0.4));
        assert!(snapshot.collapsed_space_keys.contains("repo-key"));
    }

    #[test]
    fn capture_contract_tracks_worktree_space_membership() {
        let mut state = state_with_workspaces(&["main"]);
        state.workspaces[0].worktree_space = Some(crate::workspace::WorktreeSpaceMembership {
            key: "repo-key".into(),
            label: "zynk".into(),
            repo_root: PathBuf::from("/repo/zynk"),
            checkout_path: PathBuf::from("/repo/zynk/worktree-a"),
            is_linked_worktree: true,
        });

        let snapshot = capture_from_state(&state);

        assert_eq!(
            snapshot.workspaces[0].worktree_space,
            state.workspaces[0].worktree_space
        );
    }

    #[test]
    fn capture_contract_tracks_layout_focus_zoom_and_root_pane() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        state.workspaces[0].tabs[0].layout.focus_pane(second);
        state.toggle_zoom();

        let snapshot = capture_from_state(&state);
        let tab = &snapshot.workspaces[0].tabs[0];
        assert!(matches!(tab.layout, LayoutSnapshot::Split { .. }));
        assert_eq!(tab.focused, Some(second.raw()));
        assert_eq!(tab.root_pane, Some(root.raw()));
        assert!(tab.zoomed);
        assert_eq!(tab.panes.len(), 2);
    }

    #[test]
    fn capture_contract_tracks_focus_navigation() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        crate::ui::compute_view(&mut state, Rect::new(0, 0, 106, 20));

        state.navigate_pane(NavDirection::Right);

        let snapshot = capture_from_state(&state);
        assert_eq!(snapshot.workspaces[0].tabs[0].focused, Some(second.raw()));
        assert_ne!(snapshot.workspaces[0].tabs[0].focused, Some(root.raw()));
    }

    #[test]
    fn capture_contract_tracks_resize_ratio_changes() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.workspaces[0].test_split(Direction::Horizontal);
        state.workspaces[0].layout.focus_pane(root);
        crate::ui::compute_view(&mut state, Rect::new(0, 0, 106, 20));
        let before = capture_from_state(&state);

        state.resize_pane(NavDirection::Right);

        let after = capture_from_state(&state);
        let before_ratio = root_split_ratio(&before.workspaces[0].tabs[0]).unwrap();
        let after_ratio = root_split_ratio(&after.workspaces[0].tabs[0]).unwrap();
        assert_ne!(before_ratio, after_ratio);
    }

    #[test]
    fn capture_contract_tracks_tab_closure() {
        let mut state = state_with_workspaces(&["one"]);
        let second_tab = state.workspaces[0].test_add_tab(Some("logs"));
        state.switch_tab(second_tab);

        state.close_tab();

        let snapshot = capture_from_state(&state);
        let workspace = &snapshot.workspaces[0];
        assert_eq!(workspace.tabs.len(), 1);
        assert_eq!(workspace.active_tab, 0);
        assert!(workspace.tabs[0].custom_name.is_none());
    }

    #[test]
    fn capture_contract_tracks_pane_closure() {
        let mut state = state_with_workspaces(&["one"]);
        state.workspaces[0].test_split(Direction::Horizontal);

        state.close_pane();

        let snapshot = capture_from_state(&state);
        let tab = &snapshot.workspaces[0].tabs[0];
        assert_eq!(tab.panes.len(), 1);
        assert!(matches!(tab.layout, LayoutSnapshot::Pane(_)));
        assert!(!tab.zoomed);
    }

    #[test]
    fn capture_contract_tracks_public_id_counters() {
        let mut state = state_with_workspaces(&["one"]);
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        let third = state.workspaces[0].test_split(Direction::Vertical);
        let second_tab = state.workspaces[0].test_add_tab(None);

        state.workspaces[0].close_pane(second);

        let snapshot = capture_from_state(&state);
        let workspace = &snapshot.workspaces[0];
        assert_eq!(
            workspace.public_pane_numbers,
            HashMap::from([
                (state.workspaces[0].tabs[0].root_pane.raw(), 1),
                (third.raw(), 3),
                (state.workspaces[0].tabs[second_tab].root_pane.raw(), 4),
            ])
        );
        assert_eq!(workspace.next_public_pane_number, 5);
        assert_eq!(workspace.public_tab_numbers, vec![1, 2]);
        assert_eq!(workspace.next_public_tab_number, 3);
    }

    #[test]
    fn capture_contract_tracks_workspace_identity_and_pane_cwds() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.workspaces[0].identity_cwd = PathBuf::from("/tmp/pion");
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        state.ensure_test_terminals();
        let root_terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state.terminals.get_mut(&root_terminal_id).unwrap().cwd = PathBuf::from("/tmp/pion");
        let second_terminal_id = state.workspaces[0].tabs[0].panes[&second]
            .attached_terminal_id
            .clone();
        state.terminals.get_mut(&second_terminal_id).unwrap().cwd = PathBuf::from("/tmp/zynk");

        let snapshot = capture_from_state(&state);
        let workspace = &snapshot.workspaces[0];
        let tab = &workspace.tabs[0];
        assert_eq!(workspace.identity_cwd, PathBuf::from("/tmp/pion"));
        assert_eq!(tab.panes[&root.raw()].cwd, PathBuf::from("/tmp/pion"));
        assert_eq!(tab.panes[&second.raw()].cwd, PathBuf::from("/tmp/zynk"));
    }

    #[tokio::test]
    async fn capture_contract_tracks_pane_history_from_runtime() {
        let state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let mut terminal_runtimes = TerminalRuntimeRegistry::new();
        terminal_runtimes.insert(
            terminal_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                3,
                4096,
                b"alpha\r\nbeta\r\ngamma\r\n",
            ),
        );

        let snapshot = capture_from_state_with_runtimes(&state, &terminal_runtimes);
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(!encoded.contains("alpha"));
        assert!(!encoded.contains("\"history\""));

        let history_snapshot = capture_history_from_state_with_runtimes(&state, &terminal_runtimes);
        let history = &history_snapshot.workspaces[0].tabs[0].panes[&root.raw()];

        assert!(history.ansi.contains("alpha"));
        assert!(history.ansi.contains("gamma"));
        assert!(history.lines >= 3);
    }

    #[tokio::test]
    async fn capture_contract_tracks_history_for_each_pane() {
        let mut state = state_with_workspaces(&["one"]);
        let first = state.workspaces[0].tabs[0].root_pane;
        let second = state.workspaces[0].test_split(Direction::Horizontal);
        let first_terminal_id = state.workspaces[0].tabs[0].panes[&first]
            .attached_terminal_id
            .clone();
        let second_terminal_id = state.workspaces[0].tabs[0].panes[&second]
            .attached_terminal_id
            .clone();
        let mut terminal_runtimes = TerminalRuntimeRegistry::new();
        terminal_runtimes.insert(
            first_terminal_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                3,
                4096,
                b"first-pane-history\r\n",
            ),
        );
        terminal_runtimes.insert(
            second_terminal_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                20,
                3,
                4096,
                b"second-pane-history\r\n",
            ),
        );

        let snapshot = capture_from_state_with_runtimes(&state, &terminal_runtimes);
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(!encoded.contains("first-pane-history"));
        assert!(!encoded.contains("second-pane-history"));

        let history_snapshot = capture_history_from_state_with_runtimes(&state, &terminal_runtimes);
        let tab = &history_snapshot.workspaces[0].tabs[0];
        let first_history = &tab.panes[&first.raw()];
        let second_history = &tab.panes[&second.raw()];

        assert!(first_history.ansi.contains("first-pane-history"));
        assert!(second_history.ansi.contains("second-pane-history"));
    }

    #[test]
    fn capture_contract_tracks_hook_authority_agent_session() {
        let mut state = state_with_workspaces(&["one"]);
        let session_path = test_session_path("pi-session.jsonl");
        let root = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_hook_authority_with_session_ref(
                "zynk:pi".into(),
                "pi".into(),
                crate::detect::AgentState::Working,
                None,
                crate::agent_resume::AgentSessionRef::path(session_path.clone()),
                Some(20),
            );

        let snapshot = capture_from_state(&state);
        let agent_session = snapshot.workspaces[0].tabs[0].panes[&root.raw()]
            .agent_session
            .as_ref()
            .expect("agent session should be captured");

        assert_eq!(agent_session.source, "zynk:pi");
        assert_eq!(agent_session.agent, "pi");
        assert_eq!(
            agent_session.kind,
            crate::agent_resume::AgentSessionRefKind::Path
        );
        assert_eq!(agent_session.value, session_path);
    }

    #[test]
    fn capture_contract_tracks_hook_retirement() {
        // Gate-3 arbiter finding (msg_24fa384d30dfa9af): the capture carried the pane's
        // agent SESSION and nothing of the identity machine, so every retirement the
        // fork enforces was void across a live handoff.
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        assert!(
            capture_from_state(&state).workspaces[0].tabs[0].panes[&root.raw()]
                .hook_retirement
                .is_none(),
            "a pane no hook ever reported on must not grow the snapshot"
        );

        let terminal = state.terminals.get_mut(&terminal_id).unwrap();
        terminal
            .set_hook_authority_with_session_ref(
                "zynk:pi".into(),
                "pi".into(),
                crate::detect::AgentState::Working,
                None,
                crate::agent_resume::AgentSessionRef::id("pi-1"),
                Some(20),
            )
            .expect("pi authority");

        // A LIVE session has nothing retired, but it does have a replay fence, and the
        // fence is exactly what must not reset when the server is replaced.
        let live = capture_from_state(&state).workspaces[0].tabs[0].panes[&root.raw()]
            .hook_retirement
            .clone()
            .expect("the sequence fence is captured");
        assert_eq!(live.sequences, vec![("zynk:pi".to_string(), 20)]);
        assert!(live.suppressed.is_empty() && live.stale.is_empty());

        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .release_agent_with_mutation("zynk:pi", "pi", Some(21))
            .expect("release");

        let retirement = capture_from_state(&state).workspaces[0].tabs[0].panes[&root.raw()]
            .hook_retirement
            .clone()
            .expect("the release is a retirement and must be captured");
        assert_eq!(retirement.sequences, vec![("zynk:pi".to_string(), 21)]);
        let suppressed = &retirement.suppressed[0];
        assert_eq!(suppressed.source, "zynk:pi");
        assert_eq!(suppressed.agent_label, "pi");
        assert_eq!(
            suppressed.session_ref.as_ref().map(|s| s.value.as_str()),
            Some("pi-1")
        );
    }

    #[tokio::test]
    async fn capture_keeps_an_exit_still_waiting_for_event_queue_space() {
        use crate::detect::{Agent, AgentState};
        use std::time::{Duration, Instant};

        for captured_before_hook in [false, true] {
            let earlier_exit = Instant::now() - Duration::from_secs(1);
            let mut state = state_with_workspaces(&["pending-exit"]);
            let pane = state.workspaces[0].tabs[0].root_pane;
            let terminal_id = state.workspaces[0].tabs[0].panes[&pane]
                .attached_terminal_id
                .clone();
            state
                .terminals
                .get_mut(&terminal_id)
                .unwrap()
                .set_agent_session_ref_for_session_start(
                    "zynk:hermes".into(),
                    "hermes".into(),
                    crate::agent_resume::AgentSessionRef::id("old-session"),
                    Some(10),
                    Some("startup".into()),
                )
                .expect("hook identity");
            let mut runtimes = TerminalRuntimeRegistry::new();
            runtimes.insert(
                terminal_id.clone(),
                crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
            );
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            tx.try_send(crate::events::AppEvent::UpdateReady {
                version: "test".into(),
                install_command: String::new(),
            })
            .unwrap();
            let publish = runtimes
                .get(&terminal_id)
                .unwrap()
                .test_publish_process_exit(
                    tx,
                    pane,
                    Agent::Hermes,
                    if captured_before_hook {
                        earlier_exit
                    } else {
                        Instant::now()
                    },
                );
            tokio::pin!(publish);
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut publish)
                    .await
                    .is_err()
            );

            let snapshot = capture_from_state_with_runtimes(&state, &runtimes);
            let retirement = snapshot.workspaces[0].tabs[0].panes[&pane.raw()]
                .hook_retirement
                .as_ref()
                .unwrap();
            let round_trip =
                serde_json::from_slice(&serde_json::to_vec(retirement).unwrap()).unwrap();
            let mut restored = crate::terminal::TerminalState::new(terminal_id.clone(), "/".into());
            restored.restore_hook_retirement(round_trip, Instant::now());
            assert!(
                restored.confirmed_hook_owner().is_none(),
                "handoff restored a confirmed identity whose exit was captured before the snapshot"
            );
            let resume = restored.set_agent_session_ref_for_session_start(
                "zynk:hermes".into(),
                "hermes".into(),
                crate::agent_resume::AgentSessionRef::id("old-session"),
                Some(11),
                Some("resume".into()),
            );
            if !captured_before_hook {
                assert!(
                    resume.is_none(),
                    "the delayed old report must remain retired after handoff"
                );
            }
            assert!(
                restored.confirmed_hook_owner().is_none(),
                "a report after the exit cannot answer its own pending confirmation"
            );
            restored.set_detected_state(Some(Agent::Hermes), AgentState::Idle);
            restored
                .set_agent_session_ref_for_session_start(
                    "zynk:hermes".into(),
                    "hermes".into(),
                    crate::agent_resume::AgentSessionRef::id("old-session"),
                    Some(12),
                    Some("resume".into()),
                )
                .expect("a genuinely observed restart can resume");
            assert!(restored.confirmed_hook_owner().is_some());
            assert!(
                state.terminals[&terminal_id]
                    .confirmed_hook_owner()
                    .is_some(),
                "capturing must not mutate AppState or consume the queued exit on rollback"
            );
            rx.recv().await.unwrap();
            publish.await;
            assert_eq!(
                capture_from_state_with_runtimes(&state, &runtimes).workspaces[0].tabs[0].panes
                    [&pane.raw()]
                    .hook_retirement
                    .as_ref()
                    .unwrap()
                    .hook_identity
                    .is_none(),
                !captured_before_hook
            );
        }
    }

    #[test]
    fn capture_contract_preserves_restored_agent_session() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "zynk:opencode".into(),
                agent: "opencode".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id("opencode-session").unwrap(),
            });

        let snapshot = capture_from_state(&state);
        let agent_session = snapshot.workspaces[0].tabs[0].panes[&root.raw()]
            .agent_session
            .as_ref()
            .expect("persisted agent session should be captured");

        assert_eq!(agent_session.source, "zynk:opencode");
        assert_eq!(agent_session.agent, "opencode");
        assert_eq!(
            agent_session.kind,
            crate::agent_resume::AgentSessionRefKind::Id
        );
        assert_eq!(agent_session.value, "opencode-session");
    }

    #[test]
    fn launch_argv_round_trips_through_snapshot() {
        let mut state = state_with_workspaces(&["one"]);
        let root = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let argv = vec![
            "claude".to_string(),
            "--dangerously-skip-permissions".to_string(),
            "--resume".to_string(),
            "id".to_string(),
        ];
        state.terminals.get_mut(&terminal_id).unwrap().launch_argv = Some(argv.clone());

        let snapshot = capture_from_state(&state);
        let json = serde_json::to_string(&snapshot).unwrap();
        let restored = parse_snapshot(&json).unwrap();

        assert_eq!(
            restored.workspaces[0].tabs[0].panes[&root.raw()].launch_argv,
            Some(argv)
        );
    }

    #[test]
    fn persisted_agent_launch_argv_gates_and_falls_back() {
        // Non-agent pane (no agent_session): existing launch_argv passes through unchanged.
        let plain = Some(vec!["sh".to_string(), "-c".to_string(), "x".to_string()]);
        assert_eq!(
            persisted_agent_launch_argv(None, None, plain.clone(), None),
            plain
        );

        let sess = PaneAgentSessionSnapshot {
            source: "zynk:claude".into(),
            agent: "claude".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Id,
            value: "X".into(),
        };
        // Agent pane, no live foreground (child_pid None): a flag-preserving Tier A launch_argv is
        // sanitized into a resume argv.
        let tier_a = Some(vec![
            "claude".to_string(),
            "--dangerously-skip-permissions".to_string(),
        ]);
        assert_eq!(
            persisted_agent_launch_argv(Some(&sess), None, tier_a, None),
            Some(vec![
                "claude".to_string(),
                "--dangerously-skip-permissions".to_string(),
                "--resume".to_string(),
                "X".to_string(),
            ])
        );
        // Agent pane, no foreground, canonical-only existing argv (nothing to preserve): None — the
        // raw argv is NOT persisted; restore rebuilds canonical from the session ref.
        let canonical = Some(vec![
            "claude".to_string(),
            "--resume".to_string(),
            "X".to_string(),
        ]);
        assert_eq!(
            persisted_agent_launch_argv(Some(&sess), None, canonical, None),
            None
        );
    }

    #[test]
    fn persisted_agent_launch_argv_never_persists_raw_unsafe_argv_for_official_agent() {
        // TB-001: an official agent pane whose existing launch_argv is secret-bearing must NOT have
        // that raw argv persisted when sanitization rejects it; the helper returns None.
        let pi = PaneAgentSessionSnapshot {
            source: "zynk:pi".into(),
            agent: "pi".into(),
            kind: crate::agent_resume::AgentSessionRefKind::Path,
            value: std::env::current_dir()
                .unwrap()
                .join("s.jsonl")
                .display()
                .to_string(),
        };
        let secret = Some(vec![
            "pi".to_string(),
            "--api-key".to_string(),
            "sk-secret".to_string(),
            "--model".to_string(),
            "x".to_string(),
        ]);
        assert_eq!(
            persisted_agent_launch_argv(Some(&pi), None, secret, None),
            None
        );
    }

    #[tokio::test]
    async fn final_snapshot_uses_cached_manual_flags_after_foreground_exit() {
        let mut state = state_with_workspaces(&["manual-codex"]);
        let pane = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&pane]
            .attached_terminal_id
            .clone();
        state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_hook_authority_with_session_ref(
                "zynk:codex".into(),
                "codex".into(),
                crate::detect::AgentState::Idle,
                None,
                crate::agent_resume::AgentSessionRef::id("manual-session"),
                Some(1),
            );
        let session = crate::agent_resume::AgentSessionRef::id("manual-session").unwrap();
        let plan = crate::agent_resume::plan(
            "zynk:codex",
            "codex",
            &session,
            Some(&["codex".to_string(), "--yolo".to_string()]),
        )
        .unwrap();
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        assert!(runtime.replace_agent_resume_observation(
            crate::agent_resume::managed_resume_observation(&plan),
        ));
        let mut runtimes = TerminalRuntimeRegistry::new();
        runtimes.insert(terminal_id, runtime);

        let snapshot = capture_from_state_with_runtimes(&state, &runtimes);
        assert_eq!(
            snapshot.workspaces[0].tabs[0].panes[&pane.raw()]
                .launch_argv
                .as_deref(),
            Some(plan.argv.as_slice()),
            "a final save after process exit must retain the newest safe manual flags",
        );
    }

    #[tokio::test]
    async fn final_snapshot_tombstone_suppresses_stale_tier_a_flags() {
        let mut state = state_with_workspaces(&["manual-codex-canonical"]);
        let pane = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&pane]
            .attached_terminal_id
            .clone();
        let terminal = state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_hook_authority_with_session_ref(
            "zynk:codex".into(),
            "codex".into(),
            crate::detect::AgentState::Idle,
            None,
            crate::agent_resume::AgentSessionRef::id("manual-session"),
            Some(1),
        );
        terminal.launch_argv = Some(vec!["codex".into(), "--yolo".into()]);

        let session = crate::agent_resume::AgentSessionRef::id("manual-session").unwrap();
        let canonical = crate::agent_resume::plan("zynk:codex", "codex", &session, None).unwrap();
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        assert!(runtime.replace_agent_resume_observation(Some(
            crate::agent_resume::ResumeArgvObservation::ObservedCanonical {
                dedupe_key: canonical.dedupe_key,
            },
        )));
        let mut runtimes = TerminalRuntimeRegistry::new();
        runtimes.insert(terminal_id, runtime);

        let snapshot = capture_from_state_with_runtimes(&state, &runtimes);
        assert_eq!(
            snapshot.workspaces[0].tabs[0].panes[&pane.raw()].launch_argv,
            None,
            "a final save must not resurrect stale Tier-A flags after a canonical launch",
        );
    }

    #[tokio::test]
    async fn poisoned_resume_observation_fails_closed_without_tier_a_replay() {
        let mut state = state_with_workspaces(&["manual-codex-poisoned"]);
        let pane = state.workspaces[0].tabs[0].root_pane;
        state.ensure_test_terminals();
        let terminal_id = state.workspaces[0].tabs[0].panes[&pane]
            .attached_terminal_id
            .clone();
        let terminal = state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_hook_authority_with_session_ref(
            "zynk:codex".into(),
            "codex".into(),
            crate::detect::AgentState::Idle,
            None,
            crate::agent_resume::AgentSessionRef::id("manual-session"),
            Some(1),
        );
        terminal.launch_argv = Some(vec!["codex".into(), "--yolo".into()]);

        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        runtime.poison_agent_resume_observation_for_test();
        let mut runtimes = TerminalRuntimeRegistry::new();
        runtimes.insert(terminal_id, runtime);

        let snapshot = capture_from_state_with_runtimes(&state, &runtimes);
        assert_eq!(
            snapshot.workspaces[0].tabs[0].panes[&pane.raw()].launch_argv,
            None,
            "an unavailable cache must fail canonical instead of replaying Tier A",
        );
    }

    #[test]
    fn old_unversioned_snapshot_loads_as_version_0() {
        let json = r#"{"workspaces":[],"active":null,"selected":0}"#;
        let snap = parse_snapshot(json).unwrap();
        assert_eq!(snap.version, 0);
    }

    #[test]
    fn future_version_is_rejected() {
        let json = r#"{"version":999,"workspaces":[],"active":null,"selected":0}"#;
        assert!(parse_snapshot(json).is_err());
    }

    #[test]
    fn active_tab_default_is_zero() {
        let json = r#"{"custom_name":"test","identity_cwd":"/tmp","tabs":[]}"#;
        let ws: WorkspaceSnapshot = serde_json::from_str(json).unwrap();
        assert_eq!(ws.active_tab, 0);
    }

    #[test]
    fn restore_falls_back_to_home_when_cwd_missing() {
        let mut panes = HashMap::new();
        panes.insert(
            0,
            PaneSnapshot {
                cwd: PathBuf::from("/tmp/this-directory-does-not-exist-for-zynk-test"),
                label: None,
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                launch_argv: None,
                hook_retirement: None,
            },
        );
        panes.insert(
            1,
            PaneSnapshot {
                cwd: std::env::var("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|_| PathBuf::from("/tmp")),
                label: None,
                agent_name: None,
                managed_agent_kind: None,
                agent_session: None,
                launch_argv: None,
                hook_retirement: None,
            },
        );

        let snap = SessionSnapshot {
            version: SNAPSHOT_VERSION,
            workspaces: vec![WorkspaceSnapshot {
                id: Some("test-ws".to_string()),
                custom_name: Some("fallback test".to_string()),
                identity_cwd: PathBuf::from("/tmp"),
                worktree_space: None,
                public_pane_numbers: HashMap::new(),
                next_public_pane_number: 0,
                public_tab_numbers: Vec::new(),
                next_public_tab_number: 0,
                tabs: vec![TabSnapshot {
                    custom_name: None,
                    layout: LayoutSnapshot::Split {
                        direction: DirectionSnapshot::Horizontal,
                        ratio: 0.5,
                        first: Box::new(LayoutSnapshot::Pane(0)),
                        second: Box::new(LayoutSnapshot::Pane(1)),
                    },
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
            collapsed_space_keys: std::collections::HashSet::new(),
        };

        let json = serde_json::to_string(&snap).unwrap();
        let restored = parse_snapshot(&json).unwrap();
        assert_eq!(restored.workspaces.len(), 1);
        assert_eq!(
            restored.workspaces[0].tabs[0].panes[&0].cwd,
            PathBuf::from("/tmp/this-directory-does-not-exist-for-zynk-test")
        );
    }
}
