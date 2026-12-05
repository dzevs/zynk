// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::time::{Duration, Instant};

mod agent_view;
mod agents;
pub(crate) mod caller;
mod env;
mod integrations;
mod layouts;
mod pane_graphics;
mod panes;
pub(crate) mod plugins;
mod responses;
mod session;
mod tabs;
mod workspaces;
pub(crate) mod worktrees;
mod zynk;

use super::{api_helpers::pane_agent_status, App, Mode, OverlayPaneState, ToastKind};
use crate::events::AppEvent;

fn unavailable_socket_pane_authority(
    request: &crate::api::schema::Request,
    caller: crate::api::ApiCaller,
) -> Option<String> {
    if caller
        .mach_authority
        .is_some_and(|proof| proof.validate().is_some())
    {
        return None;
    }
    let reason = crate::platform::pane_authority_unavailable_reason()?;
    let (_, pane_id) = caller::pane_bound_target(&request.method)?;
    Some(responses::encode_error(
        request.id.clone(),
        caller::CALLER_OUTSIDE_PANE,
        format!("{reason}: cannot authorize requests for pane {pane_id}"),
    ))
}

const API_NOTIFICATION_RATE_LIMIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeExitAction {
    RespawnShell,
    ClosePane,
}

impl App {
    pub(crate) fn dispatch_api_request(
        &mut self,
        id: &'static str,
        method: crate::api::schema::Method,
    ) -> String {
        self.handle_api_request(crate::api::schema::Request {
            id: id.to_string(),
            method,
        })
    }

    pub(crate) fn dispatch_deferred_api_request(
        &mut self,
        id: &'static str,
        method: crate::api::schema::Method,
    ) -> Option<String> {
        let (respond_to, response_rx) = std::sync::mpsc::channel();
        if !self.handle_deferred_worktree_api_request(
            crate::api::schema::Request {
                id: id.to_string(),
                method,
            },
            respond_to,
        ) {
            return None;
        }

        response_rx.try_recv().ok()
    }

    pub(crate) fn handle_internal_event_with_render_impact(&mut self, ev: AppEvent) -> bool {
        match ev {
            AppEvent::WorktreeReadFinished(result) => {
                let changes_ui = result.affects_ui();
                self.handle_api_worktree_read_finished(*result);
                changes_ui
            }
            AppEvent::GitStatusRefreshed {
                results,
                cache_updates,
            } => self.handle_git_status_refreshed(results, cache_updates),
            AppEvent::GitStatusRefreshFailed {
                previous_repo_discovery_refresh,
                identity_refresh_requested,
            } => {
                self.handle_git_status_refresh_failed(
                    previous_repo_discovery_refresh,
                    identity_refresh_requested,
                    Instant::now(),
                );
                false
            }
            AppEvent::TabBarCommandFinished {
                generation,
                segment_index,
                result,
            } => self.handle_tab_bar_command_finished(generation, segment_index, result),
            ev @ AppEvent::TerminalBell { .. } => {
                self.handle_internal_event(ev);
                false
            }
            ev => {
                self.handle_internal_event(ev);
                true
            }
        }
    }

    fn handle_git_status_refreshed(
        &mut self,
        results: Vec<crate::workspace::WorkspaceGitStatus>,
        cache_updates: Vec<(std::path::PathBuf, crate::workspace::GitStatusCacheEntry)>,
    ) -> bool {
        self.git_refresh_in_flight = false;
        self.git_refresh_retry_pending = false;
        for (key, entry) in cache_updates {
            self.git_status_cache.insert(key, entry);
        }
        if self.git_refresh_due_after_in_flight {
            self.mark_git_status_refresh_due(Instant::now());
            self.git_refresh_due_after_in_flight = false;
        } else {
            self.last_git_remote_status_refresh = Instant::now();
        }
        let changed = self
            .state
            .apply_workspace_git_statuses(&self.terminal_runtimes, results);
        if changed {
            self.render_dirty.request_generic();
            self.render_notify.notify_one();
        }
        changed
    }

    pub(super) fn handle_git_status_refresh_failed(
        &mut self,
        previous_repo_discovery_refresh: Instant,
        identity_refresh_requested: bool,
        now: Instant,
    ) {
        self.git_refresh_in_flight = false;
        self.git_refresh_retry_pending = true;
        self.git_identity_refresh_requested |= identity_refresh_requested;
        self.git_refresh_due_after_in_flight = false;
        self.last_git_repo_discovery_refresh = previous_repo_discovery_refresh;
        self.last_git_remote_status_refresh = now;
    }

    pub(crate) fn handle_internal_event(&mut self, ev: AppEvent) {
        if let AppEvent::GitStatusRefreshFailed {
            previous_repo_discovery_refresh,
            identity_refresh_requested,
        } = ev
        {
            self.handle_git_status_refresh_failed(
                previous_repo_discovery_refresh,
                identity_refresh_requested,
                Instant::now(),
            );
            return;
        }

        if let AppEvent::TerminalBell { count, .. } = ev {
            if let Err(err) =
                crate::terminal_effects::write_terminal_bells(&mut std::io::stdout(), count)
            {
                tracing::warn!(err = %err, "failed to emit terminal bell");
            }
            return;
        }

        if let AppEvent::ClipboardWrite { content } = ev {
            #[cfg(not(test))]
            crate::selection::write_osc52_bytes(&content);
            #[cfg(test)]
            let _ = content;
            self.show_clipboard_feedback();
            return;
        }

        if let AppEvent::GitStatusRefreshed {
            results,
            cache_updates,
        } = ev
        {
            self.handle_git_status_refreshed(results, cache_updates);
            return;
        }

        if let AppEvent::TabBarCommandFinished {
            generation,
            segment_index,
            result,
        } = ev
        {
            let _ = self.handle_tab_bar_command_finished(generation, segment_index, result);
            return;
        }

        if let AppEvent::PluginCommandFinished {
            log_id,
            finished_unix_ms,
            exit_code,
            stdout,
            stderr,
            error,
        } = ev
        {
            self.state.plugin_commands_in_flight =
                self.state.plugin_commands_in_flight.saturating_sub(1);
            if let Some(log) = self
                .state
                .plugin_command_logs
                .iter_mut()
                .find(|log| log.log_id == log_id)
            {
                log.finished_unix_ms = Some(finished_unix_ms);
                log.exit_code = exit_code;
                log.stdout = Some(stdout);
                log.stderr = Some(stderr);
                log.error = error;
                log.status = if log.error.is_none() && log.exit_code == Some(0) {
                    crate::api::schema::PluginCommandStatus::Succeeded
                } else {
                    crate::api::schema::PluginCommandStatus::Failed
                };
            }
            return;
        }

        if let AppEvent::WorktreeAddFinished(result) = ev {
            self.handle_worktree_add_finished(*result);
            return;
        }

        if let AppEvent::WorktreeRemoveFinished(result) = ev {
            self.handle_worktree_remove_finished(*result);
            return;
        }

        if let AppEvent::WorktreeReadFinished(result) = ev {
            self.handle_api_worktree_read_finished(*result);
            return;
        }

        if let AppEvent::PaneDied { pane_id, .. } = &ev {
            if self
                .state
                .popup_pane
                .as_ref()
                .is_some_and(|popup| popup.pane_id == *pane_id)
            {
                self.close_popup_pane();
                return;
            }
            let previous_toast = self.state.toast.clone();
            if let Some(update) = self.state.publish_pane_process_exit_if_agent(*pane_id) {
                self.sync_full_lifecycle_authority_detection_pauses();
                self.refresh_new_zynk_toast_context_for_update(&update, &previous_toast);
                self.emit_pane_state_update(&update);
                self.emit_terminal_or_system_agent_notifications(std::slice::from_ref(&update));
            }
            if self.runtime_exit_action(*pane_id) == RuntimeExitAction::RespawnShell
                && self.respawn_shell_for_launch_pane(*pane_id)
            {
                self.overlay_panes.remove(pane_id);
                self.render_dirty.request_generic();
                self.render_notify.notify_one();
                return;
            }
        }

        let checkpointed_pane_exit = matches!(
            &ev,
            AppEvent::PaneDied { pane_id, exit_reason }
                if exit_reason.requires_session_checkpoint()
                    && self.find_pane(*pane_id).is_some()
                    && !self.overlay_panes.contains_key(pane_id)
        );
        if checkpointed_pane_exit {
            self.checkpoint_session_before_pane_exit();
        }

        let overlay_state = if let AppEvent::PaneDied { pane_id, .. } = &ev {
            self.overlay_panes.remove(pane_id).map(|overlay| {
                let was_overlay_active =
                    self.state
                        .is_active_pane(overlay.ws_idx, overlay.tab_idx, *pane_id);
                let tab_before_exit = self
                    .state
                    .workspaces
                    .get(overlay.ws_idx)
                    .and_then(|ws| ws.tabs.get(overlay.tab_idx));
                let was_overlay_focused_in_tab =
                    tab_before_exit.is_some_and(|tab| tab.layout.focused() == *pane_id);
                let tab_zoomed_before_exit = tab_before_exit.map(|tab| tab.zoomed);
                (
                    overlay,
                    was_overlay_active,
                    was_overlay_focused_in_tab,
                    tab_zoomed_before_exit,
                )
            })
        } else {
            None
        };

        if let AppEvent::PaneDied { pane_id, .. } = &ev {
            if let Some((ws_idx, _)) = self.find_pane(*pane_id) {
                if let Some(public_pane_id) = self.public_pane_id(ws_idx, *pane_id) {
                    self.emit_event(crate::api::schema::EventEnvelope {
                        event: crate::api::schema::EventKind::PaneExited,
                        data: crate::api::schema::EventData::PaneExited {
                            pane_id: public_pane_id,
                            workspace_id: self.public_workspace_id(ws_idx),
                        },
                    });
                }
            }
        }

        let pane_exit_layout_target = if let AppEvent::PaneDied { pane_id, .. } = &ev {
            self.find_pane(*pane_id).and_then(|(ws_idx, _)| {
                self.layout_update_target_after_pane_removal(ws_idx, *pane_id)
            })
        } else {
            None
        };

        let released_agent = if let AppEvent::HookAgentReleased {
            pane_id,
            known_agent,
            ..
        } = &ev
        {
            known_agent.map(|agent| (*pane_id, agent))
        } else {
            None
        };

        let update_ready = if let AppEvent::UpdateReady {
            version,
            install_command,
        } = &ev
        {
            Some((version.clone(), install_command.clone()))
        } else {
            None
        };
        let manifest_update_agents =
            if let AppEvent::AgentDetectionManifestsUpdated { activated, .. } = &ev {
                Some(activated.clone())
            } else {
                None
            };
        let terminal_cwd_reported = matches!(ev, AppEvent::TerminalCwdReported { .. });
        let applied_exit = if let AppEvent::StateChanged {
            pane_id,
            agent,
            process_exited: true,
            observed_at,
            ..
        } = &ev
        {
            Some((*pane_id, *agent, *observed_at))
        } else {
            None
        };
        let previous_toast = self.state.toast.clone();
        let pane_updates = if let AppEvent::AgentSessionReported { pane_id, .. } = &ev {
            let observation = self.find_pane(*pane_id).and_then(|(ws_idx, _)| {
                self.lookup_runtime_sender(ws_idx, *pane_id)
                    .and_then(|runtime| runtime.foreground_process_observation())
            });
            // Capture AFTER the slot read: a probe during queue delay remains
            // eligible. Neither this time nor the observation comes from IPC.
            self.state
                .handle_app_event_with_process_observation_at(ev, observation, Instant::now())
        } else {
            self.state.handle_app_event(ev)
        };
        if checkpointed_pane_exit {
            self.finish_checkpointed_pane_exit();
        }
        if let Some((pane_id, agent, observed_at)) = applied_exit {
            if let Some((ws_idx, _)) = self.find_pane(pane_id) {
                if let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) {
                    runtime.acknowledge_process_exit(agent, observed_at);
                }
            }
        }
        if let Some(agents) = manifest_update_agents {
            self.reset_agent_detection_for_agents(&agents);
        }
        if let Some((pane_id, agent)) = released_agent {
            if pane_updates.iter().any(|update| update.pane_id == pane_id) {
                if let Some((ws_idx, _)) = self.find_pane(pane_id) {
                    if let Some(runtime) = self.state.runtime_for_pane_in_workspace(
                        &self.terminal_runtimes,
                        ws_idx,
                        pane_id,
                    ) {
                        runtime.begin_graceful_release(agent);
                    }
                }
            }
        }
        self.sync_full_lifecycle_authority_detection_pauses();
        if terminal_cwd_reported {
            self.request_git_identity_refresh(Instant::now());
            self.render_dirty.request_generic();
            self.render_notify.notify_one();
        }
        for update in &pane_updates {
            self.refresh_new_zynk_toast_context_for_update(update, &previous_toast);
            self.emit_pane_state_update(update);
        }
        self.sync_agent_metadata_deadline();
        if let Some((
            overlay,
            was_overlay_active,
            was_overlay_focused_in_tab,
            tab_zoomed_before_exit,
        )) = overlay_state
        {
            self.restore_overlay_after_exit(
                overlay,
                was_overlay_active,
                was_overlay_focused_in_tab,
                tab_zoomed_before_exit,
            );
        }
        if let Some((ws_idx, tab_idx)) = pane_exit_layout_target {
            self.emit_layout_updated_event(ws_idx, tab_idx);
        }

        if self.local_terminal_notifications
            && matches!(
                self.state.toast_config.delivery,
                crate::config::ToastDelivery::Terminal | crate::config::ToastDelivery::System
            )
        {
            let notify = match self.state.toast_config.delivery {
                crate::config::ToastDelivery::Terminal => crate::terminal_notify::show_notification,
                crate::config::ToastDelivery::System => crate::platform::show_desktop_notification,
                _ => unreachable!("toast delivery was checked above"),
            };

            if let Some((version, install_command)) = update_ready {
                let instruction = crate::update::update_install_instruction(&install_command);
                let _ = notify(&format!("v{version} available"), Some(&instruction));
            } else if self.state.toast_config.delay_seconds == 0 {
                self.emit_terminal_or_system_agent_notifications(&pane_updates);
            }
        }

        self.sync_toast_deadline(previous_toast);
        self.shutdown_detached_terminal_runtimes();
    }

    fn reset_agent_detection_for_agents(&self, agents: &[crate::detect::Agent]) {
        if agents.is_empty() {
            return;
        }
        for (terminal_id, terminal) in &self.state.terminals {
            let Some(agent) = terminal.effective_known_agent().or(terminal.detected_agent) else {
                continue;
            };
            if !agents.contains(&agent) {
                continue;
            }
            if let Some(runtime) = self.terminal_runtimes.get(terminal_id) {
                runtime.reset_agent_detection();
            }
        }
    }

    fn reset_all_agent_detection_runtimes(&self) {
        for runtime in self.terminal_runtimes.values() {
            runtime.reset_agent_detection();
        }
    }

    pub(crate) fn refresh_new_zynk_toast_context_for_update(
        &mut self,
        update: &crate::app::actions::PaneStateUpdate,
        previous_toast: &Option<crate::app::state::ToastNotification>,
    ) {
        if !matches!(
            self.state.toast_config.delivery,
            crate::config::ToastDelivery::Zynk
        ) || self.state.toast == *previous_toast
        {
            return;
        }

        let Some(target) = self
            .state
            .toast
            .as_ref()
            .and_then(|toast| toast.target.as_ref())
        else {
            return;
        };
        if target.pane_id != update.pane_id {
            return;
        }
        let Some(ws) = self.state.workspaces.get(update.ws_idx) else {
            return;
        };
        if ws.id != target.workspace_id {
            return;
        }

        let workspace_label = ws.display_name_from(&self.state.terminals, &self.terminal_runtimes);
        let context = crate::app::actions::notification_context(
            ws,
            &workspace_label,
            update.ws_idx,
            update.pane_id,
        );
        if let Some(toast) = self.state.toast.as_mut() {
            toast.context = context;
        }
    }

    fn sync_full_lifecycle_authority_detection_pauses(&self) {
        for workspace in &self.state.workspaces {
            for tab in &workspace.tabs {
                for pane in tab.panes.values() {
                    let Some(terminal) = self.state.terminals.get(&pane.attached_terminal_id)
                    else {
                        continue;
                    };
                    let Some(runtime) = self.terminal_runtimes.get(&pane.attached_terminal_id)
                    else {
                        continue;
                    };
                    runtime.set_full_lifecycle_authority_active(
                        terminal.full_lifecycle_hook_authority_active(),
                    );
                }
            }
        }
    }

    pub(crate) fn show_clipboard_feedback(&mut self) {
        if !self.state.toast_config.clipboard.enabled {
            self.state.copy_feedback = None;
            self.copy_feedback_deadline = None;
            return;
        }
        self.state.copy_feedback = Some(crate::app::state::CopyFeedback {
            message: "copied to clipboard".to_string(),
        });
        self.copy_feedback_deadline = Some(Instant::now() + super::COPY_FEEDBACK_DURATION);
    }

    fn restore_overlay_after_exit(
        &mut self,
        overlay: OverlayPaneState,
        was_overlay_active: bool,
        was_overlay_focused_in_tab: bool,
        tab_zoomed_before_exit: Option<bool>,
    ) {
        for temp_file in &overlay.temp_files {
            let _ = std::fs::remove_file(temp_file);
        }

        let Some(ws) = self.state.workspaces.get_mut(overlay.ws_idx) else {
            return;
        };
        if overlay.tab_idx >= ws.tabs.len() {
            return;
        }

        if !was_overlay_focused_in_tab {
            if let Some(tab_zoomed_before_exit) = tab_zoomed_before_exit {
                ws.tabs[overlay.tab_idx].zoomed = tab_zoomed_before_exit;
            }
            return;
        }

        if was_overlay_active {
            ws.active_tab = overlay.tab_idx;
        }
        let tab = &mut ws.tabs[overlay.tab_idx];
        if tab.panes.contains_key(&overlay.previous_focus) {
            tab.layout.focus_pane(overlay.previous_focus);
        }
        tab.zoomed = overlay.previous_zoomed;

        if was_overlay_active && self.state.active == Some(overlay.ws_idx) {
            self.state.mode = Mode::Terminal;
        }
    }

    fn runtime_exit_action(&self, pane_id: crate::layout::PaneId) -> RuntimeExitAction {
        let Some((_, pane_state)) = self.find_pane(pane_id) else {
            return RuntimeExitAction::ClosePane;
        };
        let Some(terminal) = self.state.terminals.get(&pane_state.attached_terminal_id) else {
            return RuntimeExitAction::ClosePane;
        };

        if terminal.respawn_shell_on_exit {
            RuntimeExitAction::RespawnShell
        } else {
            RuntimeExitAction::ClosePane
        }
    }

    fn respawn_shell_for_launch_pane(&mut self, pane_id: crate::layout::PaneId) -> bool {
        let Some((ws_idx, pane_state)) = self.find_pane(pane_id) else {
            return false;
        };
        let terminal_id = pane_state.attached_terminal_id.clone();
        // Preserve the pane identity (ZYNK_WORKSPACE_ID/ZYNK_TAB_ID/ZYNK_PANE_ID)
        // across a launch-pane respawn so hooks keep recognizing the pane.
        let launch_env = self
            .pane_launch_env(ws_idx, pane_id, Vec::new())
            .unwrap_or_default();
        let Some(terminal) = self.state.terminals.get(&terminal_id) else {
            return false;
        };

        let cwd = terminal.cwd.clone();
        let (rows, cols) = self
            .terminal_runtimes
            .get(&terminal_id)
            .map(|runtime| runtime.current_size())
            .unwrap_or_else(|| self.state.estimate_pane_size());
        let runtime = match crate::terminal::TerminalRuntime::spawn(
            pane_id,
            rows,
            cols,
            cwd,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.state.host_terminal_appearance,
            crate::pane::PaneShellConfig::new(&self.state.default_shell, self.state.shell_mode),
            &launch_env,
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
        ) {
            Ok(runtime) => runtime,
            Err(err) => {
                tracing::warn!(
                    pane = pane_id.raw(),
                    terminal = %terminal_id,
                    err = %err,
                    "failed to respawn shell after launch command exited"
                );
                return false;
            }
        };

        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.clear_agent_runtime_identity_after_respawn();
        }
        self.state.focus_pane_in_workspace(ws_idx, pane_id);
        self.schedule_session_save();
        true
    }

    pub(crate) fn emit_pane_updated(&mut self, ws_idx: usize, pane_id: crate::layout::PaneId) {
        if let Some(pane) = self.pane_info(ws_idx, pane_id) {
            self.emit_event(crate::api::schema::EventEnvelope {
                event: crate::api::schema::EventKind::PaneUpdated,
                data: crate::api::schema::EventData::PaneUpdated { pane },
            });
        }
    }

    pub(crate) fn emit_pane_state_update(&mut self, update: &crate::app::actions::PaneStateUpdate) {
        let Some(pane_id) = self.public_pane_id(update.ws_idx, update.pane_id) else {
            return;
        };
        let workspace_id = self.public_workspace_id(update.ws_idx);

        if update.previous_agent_label != update.agent_label || update.agent_released {
            self.emit_event(crate::api::schema::EventEnvelope {
                event: crate::api::schema::EventKind::PaneAgentDetected,
                data: crate::api::schema::EventData::PaneAgentDetected {
                    pane_id: pane_id.clone(),
                    workspace_id: workspace_id.clone(),
                    agent: update.agent_label.clone(),
                    released: update.agent_released,
                    final_status: update.agent_release_status,
                },
            });
        }

        let previous_agent_status = pane_agent_status(update.previous_state, update.previous_seen);
        let agent_status = self
            .state
            .workspaces
            .get(update.ws_idx)
            .and_then(|ws| ws.pane_state(update.pane_id))
            .map(|pane| pane_agent_status(update.state, pane.seen))
            .unwrap_or_else(|| pane_agent_status(update.state, update.seen));

        if previous_agent_status != agent_status
            || update.previous_presentation != update.presentation
        {
            let presentation = update.presentation.clone();
            self.emit_event(crate::api::schema::EventEnvelope {
                event: crate::api::schema::EventKind::PaneAgentStatusChanged,
                data: crate::api::schema::EventData::PaneAgentStatusChanged {
                    pane_id,
                    workspace_id,
                    agent_status,
                    agent: update.agent_label.clone(),
                    title: presentation.title,
                    display_agent: presentation.display_agent,

                    state_labels: presentation.state_labels,
                },
            });
        }
    }

    fn emit_terminal_or_system_agent_notifications(
        &self,
        pane_updates: &[crate::app::actions::PaneStateUpdate],
    ) {
        if !self.local_terminal_notifications
            || self.state.toast_config.delay_seconds != 0
            || !matches!(
                self.state.toast_config.delivery,
                crate::config::ToastDelivery::Terminal | crate::config::ToastDelivery::System
            )
        {
            return;
        }

        let notify = match self.state.toast_config.delivery {
            crate::config::ToastDelivery::Terminal => crate::terminal_notify::show_notification,
            crate::config::ToastDelivery::System => crate::platform::show_desktop_notification,
            _ => return,
        };

        for update in pane_updates {
            let is_active_tab = self
                .state
                .pane_is_in_active_tab(update.ws_idx, update.pane_id);
            let suppress_active_tab_notifications =
                crate::app::actions::active_tab_suppresses_notifications(
                    is_active_tab,
                    self.state.outer_terminal_focus,
                );
            let Some(kind) = crate::app::actions::notification_toast_for_pane_state_update(
                suppress_active_tab_notifications,
                update,
            ) else {
                continue;
            };
            let Some(ws) = self.state.workspaces.get(update.ws_idx) else {
                continue;
            };
            let Some(pane) = ws
                .tabs
                .iter()
                .find_map(|tab| tab.panes.get(&update.pane_id))
            else {
                continue;
            };
            let Some(agent_label) = self
                .state
                .terminals
                .get(&pane.attached_terminal_id)
                .and_then(|terminal| terminal.effective_agent_label())
            else {
                continue;
            };
            let event_text = match kind {
                ToastKind::NeedsAttention => "needs attention",
                ToastKind::Finished => "finished",
                ToastKind::UpdateInstalled => "updated",
            };
            let workspace_label =
                ws.display_name_from(&self.state.terminals, &self.terminal_runtimes);
            let _ = notify(
                &format!("{} {}", agent_label, event_text),
                Some(&crate::app::actions::notification_context(
                    ws,
                    &workspace_label,
                    update.ws_idx,
                    update.pane_id,
                )),
            );
        }
    }

    pub(crate) fn sync_toast_deadline(
        &mut self,
        previous_toast: Option<crate::app::state::ToastNotification>,
    ) {
        if self.state.toast != previous_toast {
            self.toast_deadline = self.state.toast.as_ref().map(|toast| {
                let duration = match toast.kind {
                    ToastKind::NeedsAttention => Duration::from_secs(8),
                    ToastKind::Finished => Duration::from_secs(5),
                    ToastKind::UpdateInstalled => Duration::from_secs(3),
                };
                Instant::now() + duration
            });
        }
    }

    pub(crate) fn emit_delayed_client_local_agent_notifications(
        &self,
        deliveries: &[crate::app::state::AgentNotificationDelivery],
    ) {
        if !self.local_terminal_notifications
            || !matches!(
                self.state.toast_config.delivery,
                crate::config::ToastDelivery::Terminal | crate::config::ToastDelivery::System
            )
        {
            return;
        }

        let notify = match self.state.toast_config.delivery {
            crate::config::ToastDelivery::Terminal => crate::terminal_notify::show_notification,
            crate::config::ToastDelivery::System => crate::platform::show_desktop_notification,
            _ => unreachable!("toast delivery was checked above"),
        };

        for delivery in deliveries {
            let Some(toast) = &delivery.client_notification else {
                continue;
            };
            let _ = notify(&toast.title, Some(&toast.context));
        }
    }

    pub(crate) fn refresh_agent_notification_delivery_contexts(
        &mut self,
        deliveries: &mut [crate::app::state::AgentNotificationDelivery],
    ) {
        for delivery in deliveries {
            let Some(ws_idx) = self
                .state
                .workspaces
                .iter()
                .position(|ws| ws.id == delivery.workspace_id)
            else {
                continue;
            };
            let ws = &self.state.workspaces[ws_idx];
            let workspace_label =
                ws.display_name_from(&self.state.terminals, &self.terminal_runtimes);
            let context = crate::app::actions::notification_context(
                ws,
                &workspace_label,
                ws_idx,
                delivery.pane_id,
            );
            if let Some(toast) = delivery.toast.as_mut() {
                toast.context = context.clone();
            }
            if let Some(toast) = delivery.client_notification.as_mut() {
                toast.context = context.clone();
            }
            if let Some(toast) = self.state.toast.as_mut() {
                if toast.target.as_ref().is_some_and(|target| {
                    target.workspace_id == delivery.workspace_id
                        && target.pane_id == delivery.pane_id
                }) {
                    toast.context = context;
                }
            }
        }
    }

    pub(super) fn emit_event(&mut self, event: crate::api::schema::EventEnvelope) {
        self.run_plugin_event_hooks(&event);
        self.event_hub.push(event);
    }

    pub(crate) fn emit_workspace_token_updated(&mut self, ws_idx: usize) {
        // Token updates bypass plugin hooks so a hook cannot refresh its own
        // token and recursively trigger workspace.updated.
        self.event_hub.push(crate::api::schema::EventEnvelope {
            event: crate::api::schema::EventKind::WorkspaceMetadataUpdated,
            data: crate::api::schema::EventData::WorkspaceMetadataUpdated {
                workspace: self.workspace_info(ws_idx),
            },
        });
    }

    pub(crate) fn sync_focus_events(&mut self) {
        self.sync_focus_events_with_outer_event(None);
    }

    pub(super) fn send_outer_focus_event(&mut self, event: crate::ghostty::FocusEvent) {
        self.sync_focus_events_with_outer_event(Some(event));
    }

    fn sync_focus_events_with_outer_event(
        &mut self,
        outer_event: Option<crate::ghostty::FocusEvent>,
    ) {
        let current_focus = self.state.active.and_then(|idx| {
            self.state
                .workspaces
                .get(idx)
                .and_then(|ws| ws.focused_pane_id().map(|pane_id| (idx, pane_id)))
        });
        if current_focus == self.last_focus {
            if let (Some((ws_idx, pane_id)), Some(event)) = (current_focus, outer_event) {
                self.send_pane_focus_event(ws_idx, pane_id, event);
            }
            return;
        }

        if let Some((ws_idx, pane_id)) = self.last_focus {
            self.send_pane_focus_event(ws_idx, pane_id, crate::ghostty::FocusEvent::Lost);
        }
        if let Some((ws_idx, pane_id)) = current_focus {
            let event = outer_event.unwrap_or_else(|| {
                if self.state.outer_terminal_focus == Some(false) {
                    crate::ghostty::FocusEvent::Lost
                } else {
                    crate::ghostty::FocusEvent::Gained
                }
            });
            self.send_pane_focus_event(ws_idx, pane_id, event);
            self.emit_event(crate::api::schema::EventEnvelope {
                event: crate::api::schema::EventKind::WorkspaceFocused,
                data: crate::api::schema::EventData::WorkspaceFocused {
                    workspace_id: self.public_workspace_id(ws_idx),
                },
            });
            if let Some(tab_id) =
                self.public_tab_id(ws_idx, self.state.workspaces[ws_idx].active_tab)
            {
                self.emit_event(crate::api::schema::EventEnvelope {
                    event: crate::api::schema::EventKind::TabFocused,
                    data: crate::api::schema::EventData::TabFocused {
                        tab_id,
                        workspace_id: self.public_workspace_id(ws_idx),
                    },
                });
            }
            if let Some(public_pane_id) = self.public_pane_id(ws_idx, pane_id) {
                self.emit_event(crate::api::schema::EventEnvelope {
                    event: crate::api::schema::EventKind::PaneFocused,
                    data: crate::api::schema::EventData::PaneFocused {
                        pane_id: public_pane_id,
                        workspace_id: self.public_workspace_id(ws_idx),
                    },
                });
            }
        }

        self.last_focus = current_focus;
    }

    fn send_pane_focus_event(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        event: crate::ghostty::FocusEvent,
    ) {
        let Some(runtime) = self.state.workspaces.get(ws_idx).and_then(|_| {
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        }) else {
            return;
        };
        runtime.try_send_focus_event(event);
    }

    /// Handle a request that did NOT arrive over the API socket.
    ///
    /// The caller is the fail-closed `ApiCaller::default()`, so the pane-bound
    /// methods of ADR 0014 are refused: nothing inside the server raises one for
    /// itself, and a future path that did would have to say who it is.
    ///
    /// Internal UI dispatch and unit tests use this caller-less entry. Only the
    /// socket entry carries credentials; internal actions gain no pane identity.
    pub(crate) fn handle_api_request(&mut self, request: crate::api::schema::Request) -> String {
        self.drain_all_internal_events();
        self.handle_api_request_after_internal_events_drained(request)
    }

    /// Handle a request that arrived on the API socket, carrying the peer
    /// credentials the kernel reported for that connection (ADR 0014).
    pub(crate) fn handle_api_request_from_socket(
        &mut self,
        request: crate::api::schema::Request,
        caller: crate::api::ApiCaller,
    ) -> String {
        self.drain_all_internal_events();
        self.handle_api_request_after_internal_events_drained_from_socket(request, caller)
    }

    pub(crate) fn handle_api_request_after_internal_events_drained(
        &mut self,
        request: crate::api::schema::Request,
    ) -> String {
        self.handle_api_request_after_internal_events_drained_with_process_facts(
            request,
            crate::api::ApiCaller::default(),
            &mut caller::SystemCallerProcessFacts,
        )
    }

    pub(crate) fn handle_api_request_after_internal_events_drained_from_socket(
        &mut self,
        request: crate::api::schema::Request,
        caller: crate::api::ApiCaller,
    ) -> String {
        if let Some(response) = unavailable_socket_pane_authority(&request, caller) {
            return response;
        }
        let mut facts = caller::SystemCallerProcessFacts;
        self.handle_api_request_after_internal_events_drained_with_process_facts(
            request, caller, &mut facts,
        )
    }

    fn handle_api_request_after_internal_events_drained_with_process_facts(
        &mut self,
        request: crate::api::schema::Request,
        caller: crate::api::ApiCaller,
        facts: &mut impl caller::CallerProcessFacts,
    ) -> String {
        use crate::api::schema::{
            ErrorBody, ErrorResponse, Method, ResponseResult, SuccessResponse,
        };

        // ADR 0014: pane-scoped requests are accepted only from a process
        // inside the TARGET pane's tree. The check lives here, at the
        // socket-to-state boundary, so no bound handler can be reached without
        // it, and the bound set is one greppable list (`pane_bound_target`).
        if let Some((method, pane_id)) = caller::pane_bound_target(&request.method) {
            if caller.mach_authority.is_some_and(|proof| {
                proof
                    .validate()
                    .is_none_or(|peer| Some(peer) != caller.peer)
            }) {
                return responses::encode_error(
                    request.id,
                    caller::CALLER_OUTSIDE_PANE,
                    "Mach sender generation changed or request expired",
                );
            }
            let placement = if caller::is_codex_session_report(&request.method) {
                self.codex_session_report_has_per_pane_ancestry(pane_id, caller, facts)
            } else {
                self.caller_is_inside_pane(pane_id, caller, facts)
                    .map_err(|rejection| (caller::CALLER_OUTSIDE_PANE, rejection.message(pane_id)))
            };
            if let Err((code, message)) = placement {
                tracing::warn!(
                    method,
                    pane_id,
                    rejection = %message,
                    "refusing a pane-bound request from outside the pane (ADR 0014)"
                );
                return responses::encode_error(request.id, code, message);
            }
        }
        if let Some(expectation) = caller::codex_hint_expectation(&request.method) {
            let pane_id = expectation.pane_id();
            match self.caller_codex_hints_match_method(&request.method, caller, facts) {
                Ok(crate::zynk::identity::CodexHintVerification::Unverified) => {
                    tracing::debug!(
                        pane_id,
                        "Codex session hint arrived before hook-authoritative identity; proceeding unverified"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        pane_id,
                        rejection = %error.message,
                        "refusing a pane-bound request with contradictory Codex identity hints"
                    );
                    return responses::encode_error(request.id, error.code, error.message);
                }
            }
        }

        if caller.mach_authority.is_some_and(|proof| {
            proof
                .validate()
                .is_none_or(|peer| Some(peer) != caller.peer)
        }) {
            return responses::encode_error(
                request.id,
                caller::CALLER_OUTSIDE_PANE,
                "Mach sender generation changed or request expired",
            );
        }
        if caller.mach_authority.is_some() {
            if let Method::ZynkMessageReceived(params) = &request.method {
                if let Some(refusal) = self.preflight_mach_receipt(&request.id, params) {
                    return refusal;
                }
            }
            if let Some(response) =
                crate::api::authority::preflight_reply(&request.id, ResponseResult::Ok {})
            {
                return response;
            }
        }
        self.sync_pending_terminal_titles();

        let response = match request.method {
            Method::SessionSnapshot(_) => {
                return self.handle_session_snapshot(request.id);
            }
            Method::ServerStop(_) => {
                self.state.should_quit = true;
                SuccessResponse {
                    id: request.id,
                    result: ResponseResult::Ok {},
                }
            }
            Method::ServerLiveHandoff(_) => {
                let response = ErrorResponse {
                    id: request.id,
                    error: ErrorBody {
                        code: "unsupported_in_app_mode".into(),
                        message: "live handoff is only supported by the headless server".into(),
                    },
                };
                return serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
            }
            Method::ServerReloadConfig(_) => {
                let report = self.reload_config();
                SuccessResponse {
                    id: request.id,
                    result: ResponseResult::ConfigReload {
                        status: report.status,
                        diagnostics: report.diagnostics,
                    },
                }
            }
            Method::ServerAgentManifests(_) => {
                self.state.refresh_agent_manifest_summaries();
                let update_status = crate::detect::manifest_update::load_status();
                SuccessResponse {
                    id: request.id,
                    result: ResponseResult::AgentManifestStatus {
                        last_check_unix: update_status.last_check_unix,
                        last_result: update_status.last_result.clone(),
                        manifests: self
                            .state
                            .agent_manifest_summaries
                            .clone()
                            .into_iter()
                            .map(|summary| agent_manifest_info(summary, &update_status))
                            .collect(),
                    },
                }
            }
            Method::ServerReloadAgentManifests(_) => {
                let summaries = crate::detect::manifest::reload_manifests();
                self.state.agent_manifest_summaries = summaries.clone();
                let update_status = crate::detect::manifest_update::load_status();
                self.reset_all_agent_detection_runtimes();
                SuccessResponse {
                    id: request.id,
                    result: ResponseResult::AgentManifestReload {
                        manifests: summaries
                            .into_iter()
                            .map(|summary| agent_manifest_info(summary, &update_status))
                            .collect(),
                    },
                }
            }
            Method::NotificationShow(params) => {
                return self.handle_notification_show(request.id, params);
            }
            Method::ClientWindowTitleSet(_) | Method::ClientWindowTitleClear(_) => {
                return responses::encode_success(
                    request.id,
                    ResponseResult::ClientWindowTitle {
                        changed: false,
                        reason: crate::api::schema::ClientWindowTitleReason::NoForegroundClient,
                    },
                );
            }
            Method::WorkspaceList(_) => return self.handle_workspace_list(request.id),
            Method::WorkspaceGet(target) => return self.handle_workspace_get(request.id, target),
            Method::WorkspaceCreate(params) => {
                return self.handle_workspace_create(request.id, params);
            }
            Method::WorkspaceFocus(target) => {
                return self.handle_workspace_focus(request.id, target)
            }
            Method::WorkspaceRename(params) => {
                return self.handle_workspace_rename(request.id, params);
            }
            Method::WorkspaceMove(params) => {
                return self.handle_workspace_move(request.id, params);
            }
            Method::WorkspaceMoveBlock(params) => {
                return self.handle_workspace_move_block(request.id, params);
            }
            Method::WorkspaceReportMetadata(params) => {
                return self.handle_workspace_report_metadata(request.id, params);
            }
            Method::WorkspaceClose(target) => {
                return self.handle_workspace_close(request.id, target)
            }
            Method::WorktreeList(params) => {
                #[cfg(test)]
                return self.handle_worktree_list(request.id, params);
                #[cfg(not(test))]
                {
                    let _ = params;
                    return responses::encode_error(
                        request.id,
                        "invalid_request",
                        "worktree.list is handled asynchronously by the app runtime",
                    );
                }
            }
            Method::WorktreeCreate(params) => {
                // Worktree create is dispatched asynchronously via the app-runtime
                // deferral path (handle_deferred_worktree_api_request); reaching the
                // synchronous dispatch means the intercept was bypassed. (upstream 46a2b25)
                let _ = params;
                return responses::encode_error(
                    request.id,
                    "invalid_request",
                    "worktree.create is handled asynchronously by the app runtime",
                );
            }
            Method::WorktreeOpen(params) => {
                #[cfg(test)]
                return self.handle_worktree_open(request.id, params);
                #[cfg(not(test))]
                {
                    let _ = params;
                    return responses::encode_error(
                        request.id,
                        "invalid_request",
                        "worktree.open is handled asynchronously by the app runtime",
                    );
                }
            }
            Method::WorktreeRemove(params) => {
                // Worktree remove is dispatched asynchronously via the app-runtime
                // deferral path. (upstream 46a2b25)
                let _ = params;
                return responses::encode_error(
                    request.id,
                    "invalid_request",
                    "worktree.remove is handled asynchronously by the app runtime",
                );
            }
            Method::TabList(params) => return self.handle_tab_list(request.id, params),
            Method::TabGet(target) => return self.handle_tab_get(request.id, target),
            Method::TabCreate(params) => return self.handle_tab_create(request.id, params),
            Method::TabFocus(target) => return self.handle_tab_focus(request.id, target),
            Method::TabRename(params) => return self.handle_tab_rename(request.id, params),
            Method::TabMove(params) => return self.handle_tab_move(request.id, params),
            Method::TabClose(target) => return self.handle_tab_close(request.id, target),
            Method::AgentList(_) => return self.handle_agent_list(request.id),
            Method::AgentGet(target) => return self.handle_agent_get(request.id, target),
            Method::AgentFocus(target) => return self.handle_agent_focus(request.id, target),
            Method::AgentRename(params) => return self.handle_agent_rename(request.id, params),
            Method::AgentViewSet(params) => return self.handle_agent_view_set(request.id, params),
            Method::AgentViewClear(params) => {
                return self.handle_agent_view_clear(request.id, params)
            }
            Method::AgentStart(params) => return self.handle_agent_start(request.id, params),
            Method::AgentPrompt(params) => return self.handle_agent_prompt(request.id, params),
            Method::AgentWait(_) => {
                return responses::encode_error(
                    request.id,
                    "invalid_request",
                    "agent.wait is handled by the socket server",
                )
            }
            Method::AgentRead(params) => return self.handle_agent_read(request.id, params),
            Method::AgentExplain(target) => return self.handle_agent_explain(request.id, target),
            Method::AgentSend(params) => return self.handle_agent_send(request.id, params),
            Method::AgentSendKeys(params) => {
                return self.handle_agent_send_keys(request.id, params)
            }
            Method::PaneSplit(params) => return self.handle_pane_split(request.id, params),
            Method::PaneSwap(params) => return self.handle_pane_swap(request.id, params),
            Method::PaneMove(params) => return self.handle_pane_move(request.id, params),
            Method::PaneZoom(params) => return self.handle_pane_zoom(request.id, params),
            Method::PaneLayout(params) => return self.handle_pane_layout(request.id, params),
            Method::PaneProcessInfo(params) => {
                return self.handle_pane_process_info(request.id, params);
            }
            Method::LayoutExport(params) => return self.handle_layout_export(request.id, params),
            Method::LayoutApply(params) => return self.handle_layout_apply(request.id, params),
            Method::LayoutSetSplitRatio(params) => {
                return self.handle_layout_set_split_ratio(request.id, params);
            }
            Method::PaneNeighbor(params) => return self.handle_pane_neighbor(request.id, params),
            Method::PaneEdges(params) => return self.handle_pane_edges(request.id, params),
            Method::PaneFocusDirection(params) => {
                return self.handle_pane_focus_direction(request.id, params);
            }
            Method::PaneResize(params) => return self.handle_pane_resize(request.id, params),
            Method::PaneList(params) => return self.handle_pane_list(request.id, params),
            Method::PaneCurrent(params) => return self.handle_pane_current(request.id, params),
            Method::PaneGet(target) => return self.handle_pane_get(request.id, target),
            Method::PaneFocus(target) => return self.handle_pane_focus(request.id, target),
            Method::PaneInputSet(params) => return self.handle_pane_input_set(request.id, params),
            Method::PaneRename(params) => return self.handle_pane_rename(request.id, params),
            Method::PaneRead(params) => return self.handle_pane_read(request.id, params),
            Method::PaneGraphicsSet(params) => {
                return self.handle_pane_graphics_set(request.id, params);
            }
            Method::PaneGraphicsClear(params) => {
                return self.handle_pane_graphics_clear(request.id, params);
            }
            Method::PaneGraphicsInfo(target) => {
                return self.handle_pane_graphics_info(request.id, target);
            }
            Method::PaneGraphicsStream(_) => {
                return responses::encode_error(request.id,
                    if self.state.kitty_graphics_enabled { "stream_transport_required" } else { "feature_disabled" },
                    "pane graphics require experimental.kitty_graphics and the streaming socket transport");
            }
            Method::PaneGraphicsStreamSet(params) => {
                return self.handle_pane_graphics_stream_set(request.id, params);
            }
            Method::PaneGraphicsStreamDirect(params) => {
                return self.handle_pane_graphics_stream_direct(request.id, params);
            }
            Method::PaneGraphicsStreamOpen(params) => {
                return self.handle_pane_graphics_stream_open(request.id, params);
            }
            Method::PaneGraphicsStreamClose(params) => {
                return self.handle_pane_graphics_stream_close(request.id, params);
            }
            Method::PaneReportAgent(params) => {
                return self.handle_pane_report_agent(request.id, params);
            }
            Method::PaneReportAgentSession(params) => {
                return self.handle_pane_report_agent_session(request.id, params);
            }
            Method::PaneReportMetadata(params) => {
                return self.handle_pane_report_metadata(request.id, params);
            }
            Method::PaneClearAgentAuthority(params) => {
                return self.handle_pane_clear_agent_authority(request.id, params);
            }
            Method::PaneReleaseAgent(params) => {
                return self.handle_pane_release_agent(request.id, params);
            }
            Method::PaneSendText(params) => return self.handle_pane_send_text(request.id, params),
            Method::PaneSendInput(params) => {
                return self.handle_pane_send_input(request.id, params)
            }
            Method::PaneClose(target) => return self.handle_pane_close(request.id, target),
            Method::PopupClose(_) => {
                return if self.close_popup_pane() {
                    responses::encode_success(request.id, ResponseResult::Ok {})
                } else {
                    responses::encode_error(request.id, "popup_not_open", "no popup is open")
                };
            }
            Method::PaneSendKeys(params) => return self.handle_pane_send_keys(request.id, params),
            Method::IntegrationInstall(params) => {
                return self.handle_integration_install(request.id, params);
            }
            Method::IntegrationUninstall(params) => {
                return self.handle_integration_uninstall(request.id, params);
            }
            Method::PluginLink(params) => {
                return self.handle_plugin_link(request.id, params);
            }
            Method::PluginList(params) => {
                return self.handle_plugin_list(request.id, params);
            }
            Method::PluginUnlink(params) => {
                return self.handle_plugin_unlink(request.id, params);
            }
            Method::PluginEnable(params) => {
                return self.handle_plugin_enable(request.id, params);
            }
            Method::PluginDisable(params) => {
                return self.handle_plugin_disable(request.id, params);
            }
            Method::PluginActionList(params) => {
                return self.handle_plugin_action_list(request.id, params);
            }
            Method::PluginActionInvoke(params) => {
                return self.handle_plugin_action_invoke(request.id, params);
            }
            Method::PluginLogList(params) => {
                return self.handle_plugin_log_list(request.id, params);
            }
            Method::PluginPaneOpen(params) => {
                return self.handle_plugin_pane_open(request.id, params);
            }
            Method::PluginPaneFocus(params) => {
                return self.handle_plugin_pane_focus(request.id, params);
            }
            Method::PluginPaneClose(params) => {
                return self.handle_plugin_pane_close(request.id, params);
            }
            Method::ZynkMessageReceived(params) => {
                return self.handle_zynk_message_received(request.id, params);
            }
            _ => {
                return responses::encode_error(
                    request.id,
                    "not_implemented",
                    "method not implemented yet",
                );
            }
        };

        serde_json::to_string(&response).unwrap()
    }

    fn handle_notification_show(
        &mut self,
        id: String,
        params: crate::api::schema::NotificationShowParams,
    ) -> String {
        use crate::api::schema::{NotificationShowReason, ResponseResult};

        let requested_sound = params.sound;
        let Some(title) = sanitized_notification_text(&params.title, 80) else {
            return responses::encode_error(id, "invalid_params", "notification title is empty");
        };
        let body = params
            .body
            .as_deref()
            .and_then(|body| sanitized_notification_text(body, 240));

        let reason = match self.state.toast_config.delivery {
            crate::config::ToastDelivery::Off => NotificationShowReason::Disabled,
            crate::config::ToastDelivery::Zynk => {
                if self.state.toast.is_some() {
                    NotificationShowReason::Busy
                } else if self.api_notification_rate_limited(Instant::now()) {
                    NotificationShowReason::RateLimited
                } else {
                    let previous_toast = self.state.toast.clone();
                    self.mark_api_notification_shown(Instant::now());
                    self.state.toast = Some(crate::app::state::ToastNotification {
                        kind: ToastKind::UpdateInstalled,
                        title,
                        context: body.unwrap_or_default(),
                        position: params.position,
                        target: None,
                    });
                    self.sync_toast_deadline(previous_toast);
                    self.emit_api_notification_sound(requested_sound);
                    NotificationShowReason::Shown
                }
            }
            crate::config::ToastDelivery::Terminal | crate::config::ToastDelivery::System => {
                if self.api_notification_rate_limited(Instant::now()) {
                    NotificationShowReason::RateLimited
                } else {
                    let notify = match self.state.toast_config.delivery {
                        crate::config::ToastDelivery::Terminal => {
                            crate::terminal_notify::show_notification
                        }
                        crate::config::ToastDelivery::System => {
                            crate::platform::show_desktop_notification
                        }
                        _ => unreachable!("notification delivery was checked above"),
                    };
                    match notify(&title, body.as_deref()) {
                        Ok(true) => {
                            self.mark_api_notification_shown(Instant::now());
                            self.emit_api_notification_sound(requested_sound);
                            NotificationShowReason::Shown
                        }
                        Ok(false) | Err(_) => NotificationShowReason::NoForegroundClient,
                    }
                }
            }
        };

        responses::encode_success(
            id,
            ResponseResult::NotificationShow {
                shown: matches!(reason, NotificationShowReason::Shown),
                reason,
            },
        )
    }

    fn emit_api_notification_sound(&self, sound: crate::api::schema::NotificationShowSound) {
        if !self.state.local_sound_playback || !self.state.sound.allows(None) {
            return;
        }
        if let Some(sound) = sound.to_sound() {
            crate::sound::play(sound, &self.state.sound);
        }
    }

    pub(crate) fn api_notification_rate_limited(&self, now: Instant) -> bool {
        self.last_api_notification_at
            .is_some_and(|last| now.duration_since(last) < API_NOTIFICATION_RATE_LIMIT)
    }

    pub(crate) fn mark_api_notification_shown(&mut self, now: Instant) {
        self.last_api_notification_at = Some(now);
    }
}

fn sanitized_notification_text(value: &str, max_chars: usize) -> Option<String> {
    let mut sanitized = String::new();
    let mut previous_space = false;
    for ch in value.chars() {
        let replacement = if ch == '\n' || ch == '\r' || ch == '\t' {
            Some(' ')
        } else if ch.is_control() {
            None
        } else {
            Some(ch)
        };
        let Some(ch) = replacement else {
            continue;
        };
        if ch.is_whitespace() {
            if previous_space {
                continue;
            }
            previous_space = true;
            sanitized.push(' ');
        } else {
            previous_space = false;
            sanitized.push(ch);
        }
        if sanitized.chars().count() >= max_chars {
            break;
        }
    }
    let sanitized = sanitized.trim().to_string();
    (!sanitized.is_empty()).then_some(sanitized)
}

fn agent_manifest_info(
    summary: crate::detect::manifest::AgentManifestSummary,
    update_status: &crate::detect::manifest_update::ManifestUpdateStatus,
) -> crate::api::schema::AgentManifestInfo {
    let remote = update_status.agent_status(summary.agent);
    crate::api::schema::AgentManifestInfo {
        agent: crate::detect::agent_label(summary.agent).to_string(),
        source: summary.active_source.label(),
        source_kind: summary.active_source.kind().to_string(),
        active_version: summary.active_version,
        cached_remote_version: summary.cached_remote_version,
        local_override_shadowing_remote: summary.local_override_shadowing_remote,
        remote_update_result: remote.as_ref().map(|status| status.last_result.clone()),
        remote_update_error: remote.as_ref().and_then(|status| status.last_error.clone()),
        remote_last_checked_unix: remote.and_then(|status| status.last_checked_unix),
        warning: summary.warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::{EventData, EventKind};
    use crate::detect::{Agent, AgentState};

    #[derive(Default)]
    struct TestCallerProcessFacts {
        uid: u32,
        parents: std::collections::HashMap<u32, (u32, u64)>,
        inspections: std::collections::HashMap<u32, crate::platform::ProcessInspection>,
        hints: Option<(Option<String>, Option<String>)>,
        parent_reads: usize,
        inspection_reads: Vec<u32>,
        hint_reads: usize,
    }

    impl caller::CallerProcessFacts for TestCallerProcessFacts {
        fn current_uid(&mut self) -> u32 {
            self.uid
        }

        fn process_parent_and_start_time(&mut self, pid: u32) -> Option<(u32, u64)> {
            self.parent_reads += 1;
            self.parents.get(&pid).copied()
        }

        fn process_inspection(&mut self, pid: u32) -> Option<crate::platform::ProcessInspection> {
            self.inspection_reads.push(pid);
            self.inspections.get(&pid).cloned()
        }

        fn codex_session_hints(
            &mut self,
            _principal: crate::platform::ProcessPrincipal,
        ) -> Option<(Option<String>, Option<String>)> {
            self.hint_reads += 1;
            self.hints.clone()
        }
    }

    fn inspected_process(
        pid: u32,
        start_time: u64,
        parent_pid: u32,
        argv: &[&str],
    ) -> crate::platform::ProcessInspection {
        crate::platform::ProcessInspection {
            principal: crate::platform::ProcessPrincipal { pid, start_time },
            parent_pid,
            argv: argv.iter().map(|value| (*value).to_string()).collect(),
        }
    }

    fn codex_report_fixture(
        session_id: &str,
    ) -> (
        App,
        String,
        crate::terminal::TerminalId,
        TestCallerProcessFacts,
    ) {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("codex-report")];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let pane_id = app.public_pane_id(0, pane).unwrap();
        let terminal_id = app.state.workspaces[0].terminal_id(pane).cloned().unwrap();
        let (runtime, _input_rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        runtime.test_set_child_principal(100, 10);
        runtime.test_record_foreground_probe(
            Some(7),
            Some(7),
            Some(Agent::Codex),
            std::time::Instant::now(),
        );
        app.terminal_runtimes.insert(terminal_id.clone(), runtime);
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.detected_agent = Some(Agent::Codex);
        terminal.set_hook_authority_with_session_ref(
            "zynk:codex".into(),
            "codex".into(),
            AgentState::Idle,
            None,
            crate::agent_resume::AgentSessionRef::id(session_id),
            Some(1),
        );
        terminal.launch_argv = Some(vec![
            "codex".into(),
            "--no-daemon".into(),
            "resume".into(),
            session_id.into(),
        ]);
        app.state.session_dirty = false;

        let inspections = std::collections::HashMap::from([
            (400, inspected_process(400, 40, 200, &["hook"])),
            (
                200,
                inspected_process(200, 20, 100, &["codex", "--no-daemon"]),
            ),
            (100, inspected_process(100, 10, 1, &["zsh"])),
        ]);
        (
            app,
            pane_id,
            terminal_id,
            TestCallerProcessFacts {
                uid: 1000,
                inspections,
                ..Default::default()
            },
        )
    }

    fn test_api_caller() -> crate::api::ApiCaller {
        crate::api::ApiCaller {
            mach_authority: None,
            peer: Some(crate::platform::PeerCredentials {
                pid: 400,
                uid: 1000,
                start_time: Some(40),
            }),
            #[cfg(debug_assertions)]
            trusted_as_pane_child: false,
        }
    }

    #[tokio::test]
    async fn codex_same_pane_session_change_validates_hint_against_the_reported_session() {
        for start_source in ["clear", "resume", "compact"] {
            let (mut app, pane_id, terminal_id, mut facts) = codex_report_fixture("old-session");
            let new_session = format!("new-{start_source}-session");
            facts.hints = Some((Some(new_session.clone()), Some(new_session.clone())));
            let request = serde_json::from_value(serde_json::json!({
                "id": start_source,
                "method": "pane.report_agent_session",
                "params": {
                    "pane_id": pane_id,
                    "source": "zynk:codex",
                    "agent": "codex",
                    "seq": 2,
                    "agent_session_id": new_session,
                    "session_start_source": start_source
                }
            }))
            .unwrap();

            let response: serde_json::Value = serde_json::from_str(
                &app.handle_api_request_after_internal_events_drained_with_process_facts(
                    request,
                    test_api_caller(),
                    &mut facts,
                ),
            )
            .unwrap();

            assert_eq!(
                response["result"]["type"], "ok",
                "{start_source}: {response}"
            );
            assert_eq!(
                app.state.terminals[&terminal_id]
                    .persisted_agent_session
                    .as_ref()
                    .map(|session| session.session_ref.value.as_str()),
                Some(new_session.as_str()),
                "{start_source} did not replace the same-pane Codex session"
            );
            assert_eq!(facts.parent_reads, 0, "Codex used the split ancestry walk");
            assert_eq!(facts.inspection_reads, vec![400, 200, 100]);
            assert_eq!(facts.hint_reads, 1);
        }
    }

    #[tokio::test]
    async fn codex_state_report_validates_hint_against_its_reported_session() {
        let (mut app, pane_id, _terminal_id, mut facts) = codex_report_fixture("old-session");
        facts.hints = Some((Some("new-session".into()), Some("new-session".into())));
        let request = serde_json::from_value(serde_json::json!({
            "id": "state-session-change",
            "method": "pane.report_agent",
            "params": {
                "pane_id": pane_id,
                "source": "zynk:codex",
                "agent": "codex",
                "state": "working",
                "seq": 2,
                "agent_session_id": "new-session"
            }
        }))
        .unwrap();

        let response: serde_json::Value = serde_json::from_str(
            &app.handle_api_request_after_internal_events_drained_with_process_facts(
                request,
                test_api_caller(),
                &mut facts,
            ),
        )
        .unwrap();

        assert_eq!(response["result"]["type"], "ok", "{response}");
        assert_eq!(facts.inspection_reads, vec![400, 200, 100]);
        assert_eq!(facts.hint_reads, 1);
    }

    #[tokio::test]
    async fn reused_codex_peer_is_rejected_before_hint_or_dispatch() {
        let (mut app, pane_id, terminal_id, mut facts) = codex_report_fixture("session-a");
        facts
            .inspections
            .insert(400, inspected_process(400, 41, 200, &["hook"]));
        facts.hints = Some((Some("session-a".into()), None));
        let before = app.state.terminals[&terminal_id].test_identity_mutation_fingerprint();
        let request = serde_json::from_value(serde_json::json!({
            "id": "reused-peer",
            "method": "pane.report_agent_session",
            "params": {
                "pane_id": pane_id,
                "source": "zynk:codex",
                "agent": "codex",
                "seq": 2,
                "agent_session_id": "session-a",
                "session_start_source": "resume"
            }
        }))
        .unwrap();

        let response: serde_json::Value = serde_json::from_str(
            &app.handle_api_request_after_internal_events_drained_with_process_facts(
                request,
                test_api_caller(),
                &mut facts,
            ),
        )
        .unwrap();

        assert_eq!(response["error"]["code"], "caller_outside_pane");
        assert_eq!(facts.inspection_reads, vec![400]);
        assert_eq!(facts.hint_reads, 0);
        assert_eq!(
            app.state.terminals[&terminal_id].test_identity_mutation_fingerprint(),
            before
        );
        assert!(!app.state.session_dirty);
    }

    #[tokio::test]
    async fn server_hint_validation_fails_only_on_a_present_contradiction() {
        for (name, hints, expected_code) in [
            (
                "pair-conflict",
                Some((Some("thread-a".into()), Some("session-b".into()))),
                Some("caller_identity_conflict"),
            ),
            ("unreadable", None, None),
        ] {
            let (mut app, pane_id, terminal_id, mut facts) = codex_report_fixture("session-a");
            facts.hints = hints;
            let before = app.state.terminals[&terminal_id].test_identity_mutation_fingerprint();
            let request = serde_json::from_value(serde_json::json!({
                "id": name,
                "method": "pane.report_agent_session",
                "params": {
                    "pane_id": pane_id,
                    "source": "zynk:codex",
                    "agent": "codex",
                    "seq": 2,
                    "agent_session_id": "session-a",
                    "session_start_source": "resume"
                }
            }))
            .unwrap();

            let response: serde_json::Value = serde_json::from_str(
                &app.handle_api_request_after_internal_events_drained_with_process_facts(
                    request,
                    test_api_caller(),
                    &mut facts,
                ),
            )
            .unwrap();

            if let Some(code) = expected_code {
                assert_eq!(response["error"]["code"], code, "{name}: {response}");
                assert_eq!(
                    app.state.terminals[&terminal_id].test_identity_mutation_fingerprint(),
                    before,
                    "{name} mutated state"
                );
            } else {
                assert_eq!(response["result"]["type"], "ok", "{name}: {response}");
            }
            assert_eq!(facts.hint_reads, 1, "{name}");
        }
    }

    #[tokio::test]
    async fn shared_codex_daemon_refuses_both_report_methods_before_any_mutation() {
        for (placement, method) in [
            ("below-root", "pane.report_agent"),
            ("below-root", "pane.report_agent_session"),
            ("daemon-root", "pane.report_agent"),
            ("daemon-root", "pane.report_agent_session"),
            ("peer-is-root", "pane.report_agent"),
            ("peer-is-root", "pane.report_agent_session"),
        ] {
            let (mut app, pane_id, terminal_id, mut facts) = codex_report_fixture("shared-session");
            match placement {
                "below-root" => {
                    facts.inspections.insert(
                        200,
                        inspected_process(
                            200,
                            20,
                            100,
                            &["codex", "app-server", "--managed-daemon"],
                        ),
                    );
                }
                "daemon-root" => {
                    facts
                        .inspections
                        .insert(400, inspected_process(400, 40, 100, &["hook"]));
                    facts.inspections.insert(
                        100,
                        inspected_process(100, 10, 1, &["codex", "app-server", "--managed-daemon"]),
                    );
                    facts.inspections.remove(&200);
                }
                "peer-is-root" => {
                    app.terminal_runtimes
                        .get(&terminal_id)
                        .unwrap()
                        .test_set_child_principal(400, 40);
                    facts.inspections.clear();
                    facts.inspections.insert(
                        400,
                        inspected_process(400, 40, 1, &["codex", "app-server", "--managed-daemon"]),
                    );
                }
                _ => unreachable!(),
            }
            facts.hints = Some((Some("shared-session".into()), None));
            let before = app.state.terminals[&terminal_id].test_identity_mutation_fingerprint();
            let render_pending = app.render_dirty.is_pending();
            let event_sequence = app.event_hub.current_sequence();
            let params = if method == "pane.report_agent" {
                serde_json::json!({
                    "pane_id": pane_id,
                    "source": "zynk:codex",
                    "agent": "codex",
                    "state": "working",
                    "seq": 2,
                    "agent_session_id": "shared-session"
                })
            } else {
                serde_json::json!({
                    "pane_id": pane_id,
                    "source": "zynk:codex",
                    "agent": "codex",
                    "seq": 2,
                    "agent_session_id": "shared-session",
                    "session_start_source": "resume"
                })
            };
            let request = serde_json::from_value(serde_json::json!({
                "id": method,
                "method": method,
                "params": params
            }))
            .unwrap();

            let response: serde_json::Value = serde_json::from_str(
                &app.handle_api_request_after_internal_events_drained_with_process_facts(
                    request,
                    test_api_caller(),
                    &mut facts,
                ),
            )
            .unwrap();

            assert_eq!(
                response["error"]["code"], "shared_codex_daemon",
                "{placement}/{method}: {response}"
            );
            assert_eq!(
                app.state.terminals[&terminal_id].test_identity_mutation_fingerprint(),
                before,
                "{placement}/{method} mutated identity state before rejecting shared ancestry"
            );
            assert!(
                !app.state.session_dirty,
                "{placement}/{method} dirtied the session"
            );
            assert_eq!(
                app.render_dirty.is_pending(),
                render_pending,
                "{placement}/{method} changed render dirtiness"
            );
            assert!(app.event_hub.events_after(event_sequence).is_empty());
            assert_eq!(
                facts.hint_reads, 0,
                "{placement}/{method}: hint read happened after ancestry refusal"
            );
        }
    }

    #[tokio::test]
    async fn m828c_caller_refusal_precedes_title_sync() {
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            tokio::sync::mpsc::unbounded_channel().1,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("caller-title")];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let target = app.public_pane_id(0, pane).unwrap();
        let terminal = app.state.workspaces[0].terminal_id(pane).cloned().unwrap();
        app.terminal_runtimes.insert(
            terminal.clone(),
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
        );
        let runtime = app.terminal_runtimes.get(&terminal).unwrap();
        runtime.test_process_pty_bytes(b"\x1b]2;pending-title\x07");
        assert_eq!(runtime.agent_osc_title(), "pending-title");
        app.render_dirty.request_terminal_title(pane);
        let sequence = app.event_hub.current_sequence();
        let refused = serde_json::from_value(serde_json::json!({"id": "refused", "method": "pane.report_agent", "params": {"pane_id": target, "source": "zynk:claude", "agent": "claude", "state": "working"}})).unwrap();
        let response: serde_json::Value = serde_json::from_str(
            &app.handle_api_request_after_internal_events_drained_from_socket(
                refused,
                crate::api::ApiCaller::default(),
            ),
        )
        .unwrap();
        assert_eq!(response["error"]["code"], "caller_outside_pane");
        assert_eq!(app.state.terminals[&terminal].revision, 0);
        assert!(app.event_hub.events_after(sequence).is_empty());
        assert!(app.state.terminals[&terminal].hook_authority.is_none());
        let allowed = serde_json::from_value(serde_json::json!({"id": "allowed", "method": "pane.get", "params": {"pane_id": target}})).unwrap();
        let response: serde_json::Value = serde_json::from_str(
            &app.handle_api_request_after_internal_events_drained_from_socket(
                allowed,
                crate::api::ApiCaller::default(),
            ),
        )
        .unwrap();
        assert_eq!(response["id"], "allowed");
        let info = &response["result"]["pane"];
        assert_eq!(info["terminal_title"], "pending-title");
        assert_eq!(info["terminal_title_stripped"], "pending-title");
        assert_eq!(info["revision"], 1);
        let events: Vec<_> = app
            .event_hub
            .events_after(sequence)
            .into_iter()
            .map(|(_, event)| serde_json::to_value(event).unwrap())
            .collect();
        assert_eq!(
            events,
            vec![
                serde_json::json!({"event": "pane_updated", "data": {"type": "pane_updated", "pane": info}})
            ]
        );
    }

    fn init_repo(path: &std::path::Path) {
        let mut command = std::process::Command::new("git");
        crate::workspace::scrub_git_env(&mut command);
        let status = command
            .args(["init", "-q"])
            .current_dir(path)
            .status()
            .unwrap();
        assert!(status.success(), "git init failed for {}", path.display());
        assert!(
            path.join(".git").is_dir(),
            "fixture init left no .git: {}",
            path.display()
        );
    }

    fn app_with_overlay(
        workspace: crate::workspace::Workspace,
        overlay_pane: crate::layout::PaneId,
        previous_focus: crate::layout::PaneId,
        previous_zoomed: bool,
    ) -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.mode = Mode::Terminal;
        app.overlay_panes.insert(
            overlay_pane,
            OverlayPaneState {
                ws_idx: 0,
                tab_idx: 0,
                previous_focus,
                previous_zoomed,
                temp_files: Vec::new(),
            },
        );
        app
    }

    #[tokio::test]
    async fn queued_session_report_uses_process_evidence_captured_before_dispatch() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("owner-transition")];
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .cloned()
            .unwrap();
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "zynk:codex".into(),
            agent: "codex".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("old-session").unwrap(),
        });
        terminal.set_detected_state(Some(Agent::Claude), AgentState::Idle);
        let report = || AppEvent::AgentSessionReported {
            pane_id,
            source: "zynk:claude".into(),
            agent_label: "claude".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("new-session"),
            seq: Some(21),
            session_start_source: Some("startup".into()),
        };
        app.state.session_dirty = false;
        // Missing runtime and an empty runtime must both refuse without spending seq21.
        app.handle_internal_event(report());
        let (runtime, _rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(terminal_id.clone(), runtime);
        app.handle_internal_event(report());
        assert_eq!(
            app.state.terminals[&terminal_id]
                .persisted_agent_session
                .as_ref()
                .unwrap()
                .agent,
            "codex"
        );
        assert!(!app.state.session_dirty);

        let received_at = Instant::now();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.send(report()).await.unwrap();
        let captured_at = loop {
            let captured = Instant::now();
            if captured > received_at {
                break captured;
            }
            std::hint::spin_loop();
        };
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_record_foreground_probe(Some(7), Some(7), Some(Agent::Claude), captured_at);
        // The same event through pure-state dispatch has no runtime evidence.
        assert!(app.state.handle_app_event(report()).is_empty());
        assert!(!app.state.session_dirty);
        app.handle_internal_event(rx.recv().await.unwrap());
        let terminal = &app.state.terminals[&terminal_id];
        let session = terminal.persisted_agent_session.as_ref().unwrap();
        assert_eq!(
            (
                &*session.source,
                &*session.agent,
                &*session.session_ref.value
            ),
            ("zynk:claude", "claude", "new-session"),
            "queued report did not use post-receipt, pre-dispatch process evidence"
        );
        assert!(app.state.session_dirty);
        assert!(
            terminal.hook_authority.is_none(),
            "session-only report created lifecycle authority"
        );
        assert!(terminal.confirmed_hook_owner().is_none());
    }

    #[tokio::test]
    async fn terminal_cwd_report_schedules_identity_refresh_and_render() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("cwd-report")];
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        let cwd = std::env::temp_dir();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = cwd.join("old-cwd");
        app.state.session_dirty = false;
        app.git_identity_refresh_requested = false;
        app.render_dirty.take();
        app.render_notify = std::sync::Arc::new(tokio::sync::Notify::new());
        app.handle_internal_event(AppEvent::TerminalCwdReported {
            pane_id,
            cwd: cwd.clone(),
        });

        assert_eq!(app.state.terminals[&terminal_id].cwd, cwd);
        assert!(app.state.session_dirty);
        assert!(app.git_identity_refresh_requested);
        assert!(app.git_refresh_deadline().unwrap() <= Instant::now());
        assert!(
            app.render_dirty.take().generic,
            "CWD change did not request render"
        );
        tokio::time::timeout(Duration::from_millis(100), app.render_notify.notified())
            .await
            .expect("CWD change did not wake the renderer");
    }

    #[tokio::test]
    async fn internal_dispatch_has_no_pane_tree_identity() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("internal-caller")];
        app.state.ensure_test_terminals();
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let pane_id = app.public_pane_id(0, pane).unwrap();
        for method in [
            serde_json::json!({
                "method": "pane.report_agent",
                "params": {"pane_id": pane_id, "source": "zynk:pi", "agent": "pi", "state": "idle"}
            }),
            serde_json::json!({
                "method": "pane.report_agent_session",
                "params": {"pane_id": pane_id, "source": "zynk:pi", "agent": "pi", "agent_session_id": "internal"}
            }),
            serde_json::json!({
                "method": "zynk.message_received",
                "params": {"pane_id": pane_id, "message_id": "m", "conversation_id": "c",
                    "conversation_seq": 1, "runtime_session_id": "rt", "socket_namespace": "sock"}
            }),
        ] {
            let response = app
                .dispatch_api_request("internal-caller", serde_json::from_value(method).unwrap());
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["error"]["code"], "caller_outside_pane");
            assert!(response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no peer credentials"));
        }
    }

    #[tokio::test]
    async fn a2_manifest_activation_resets_detection_without_a_new_disk_commit() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("manifest-reset")];
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .detected_agent = Some(Agent::Codex);
        let (runtime, _rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        let reset_notify = runtime.agent_detection_reset_notify_for_test();
        app.terminal_runtimes.insert(terminal_id, runtime);

        app.handle_internal_event(AppEvent::AgentDetectionManifestsUpdated {
            updated: Vec::new(),
            activated: vec![Agent::Codex],
            status: crate::detect::manifest_update::ManifestUpdateStatus::default(),
        });

        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            reset_notify.notified(),
        )
        .await
        .expect("matching agent detection runtime should be reset");
    }

    #[tokio::test]
    async fn server_reload_agent_manifests_resets_detection_runtimes() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("manifest-reload")];
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        let (runtime, _rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        let reset_notify = runtime.agent_detection_reset_notify_for_test();
        app.terminal_runtimes.insert(terminal_id, runtime);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "reload_manifests".into(),
            method: crate::api::schema::Method::ServerReloadAgentManifests(
                crate::api::schema::EmptyParams::default(),
            ),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["type"], "agent_manifest_reload");
        assert!(!response["result"]["manifests"]
            .as_array()
            .unwrap()
            .is_empty());

        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            reset_notify.notified(),
        )
        .await
        .expect("manual manifest reload should reset detection runtimes");
    }

    #[tokio::test]
    async fn server_agent_manifests_reports_status_without_resetting_runtimes() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("manifest-status")];
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        let (runtime, _rx) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        let reset_notify = runtime.agent_detection_reset_notify_for_test();
        app.terminal_runtimes.insert(terminal_id, runtime);

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "manifest_status".into(),
            method: crate::api::schema::Method::ServerAgentManifests(
                crate::api::schema::EmptyParams::default(),
            ),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["type"], "agent_manifest_status");
        assert!(!response["result"]["manifests"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(10),
                reset_notify.notified(),
            )
            .await
            .is_err(),
            "status request should not reset detection runtimes"
        );
    }

    #[tokio::test]
    async fn agent_explain_evaluates_with_server_manifest_cache() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("agent-explain")];
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .detected_agent = Some(Agent::Codex);
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(
            80,
            24,
            b"press enter to confirm or esc to cancel",
        );
        app.terminal_runtimes.insert(terminal_id, runtime);
        let target = app.public_pane_id(0, pane_id).unwrap();

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "agent_explain".into(),
            method: crate::api::schema::Method::AgentExplain(crate::api::schema::AgentTarget {
                target,
            }),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();

        assert_eq!(response["result"]["type"], "agent_explain");
        assert_eq!(response["result"]["explain"]["state"], "blocked");
        assert_eq!(
            response["result"]["explain"]["matched_rule"]["id"],
            "live_strong_blocker"
        );
    }

    #[tokio::test]
    async fn agent_explain_reports_hook_only_full_lifecycle_authority() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("agent-explain-omp")];
        app.state.ensure_test_terminals();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_hook_authority(
                "zynk:omp".to_string(),
                "omp".to_string(),
                AgentState::Working,
                None,
                Some(1),
            );
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        app.terminal_runtimes.insert(terminal_id, runtime);
        let target = app.public_pane_id(0, pane_id).unwrap();

        let response = app.handle_api_request(crate::api::schema::Request {
            id: "agent_explain_omp".into(),
            method: crate::api::schema::Method::AgentExplain(crate::api::schema::AgentTarget {
                target,
            }),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();

        assert_eq!(response["result"]["type"], "agent_explain");
        assert_eq!(response["result"]["explain"]["agent"], "omp");
        assert_eq!(response["result"]["explain"]["state"], "working");
        assert_eq!(
            response["result"]["explain"]["screen_detection_skip_reason"],
            "full_lifecycle_hook_authority"
        );
        assert_eq!(
            response["result"]["explain"]["matched_rule"],
            serde_json::Value::Null
        );
    }

    #[tokio::test]
    async fn zynk_toast_context_uses_live_root_runtime_cwd_label() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );

        let mut workspace = crate::workspace::Workspace::test_new("stale");
        workspace.custom_name = None;
        let root = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(root).cloned().unwrap();
        let temp_root = std::env::temp_dir().join(format!(
            "zynk-toast-context-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let stale_cwd = temp_root.join("__zynk_original__");
        let live_cwd = temp_root.join("__zynk_projects__");
        std::fs::create_dir_all(&stale_cwd).unwrap();
        std::fs::create_dir_all(&live_cwd).unwrap();
        init_repo(&stale_cwd);
        init_repo(&live_cwd);

        workspace.identity_cwd = stale_cwd.clone();
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = stale_cwd;
        app.state.active = None;
        app.state.selected = 0;
        app.state.mode = Mode::Terminal;
        app.state.toast_config.delivery = crate::config::ToastDelivery::Zynk;
        app.state.toast_config.delay_seconds = 0;

        let (events, _) = tokio::sync::mpsc::channel(4);
        let runtime = crate::terminal::TerminalRuntime::spawn(
            root,
            24,
            80,
            live_cwd.clone(),
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            crate::pane::PaneShellConfig::new("/bin/sh", crate::config::ShellModeConfig::NonLogin),
            &crate::pane::PaneLaunchEnv::default(),
            events,
            std::sync::Arc::new(tokio::sync::Notify::new()),
            std::sync::Arc::new(crate::render_signal::RenderSignal::new()),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.cwd() != Some(live_cwd.clone()) && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        app.terminal_runtimes.insert(terminal_id, runtime);

        app.handle_internal_event(AppEvent::StateChanged {
            pane_id: root,
            agent: Some(Agent::Codex),
            state: AgentState::Working,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: std::time::Instant::now(),
        });
        app.handle_internal_event(AppEvent::StateChanged {
            pane_id: root,
            agent: Some(Agent::Codex),
            state: AgentState::Idle,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: std::time::Instant::now(),
        });

        assert_eq!(
            app.state.toast.as_ref().map(|toast| toast.context.as_str()),
            Some("__zynk_projects__ · 1")
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        let _ = std::fs::remove_dir_all(temp_root);
    }

    #[tokio::test]
    async fn delayed_zynk_toast_context_uses_live_root_runtime_cwd_label() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );

        let mut workspace = crate::workspace::Workspace::test_new("stale");
        workspace.custom_name = None;
        let root = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(root).cloned().unwrap();
        let temp_root = std::env::temp_dir().join(format!(
            "zynk-delayed-toast-context-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let stale_cwd = temp_root.join("__zynk_original__");
        let live_cwd = temp_root.join("__zynk_projects__");
        std::fs::create_dir_all(&stale_cwd).unwrap();
        std::fs::create_dir_all(&live_cwd).unwrap();
        init_repo(&stale_cwd);
        init_repo(&live_cwd);

        workspace.identity_cwd = stale_cwd.clone();
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = stale_cwd;
        app.state.active = None;
        app.state.selected = 0;
        app.state.mode = Mode::Terminal;
        app.state.toast_config.delivery = crate::config::ToastDelivery::Zynk;
        app.state.toast_config.delay_seconds = 1;

        let (events, _) = tokio::sync::mpsc::channel(4);
        let runtime = crate::terminal::TerminalRuntime::spawn(
            root,
            24,
            80,
            live_cwd.clone(),
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            crate::pane::PaneShellConfig::new("/bin/sh", crate::config::ShellModeConfig::NonLogin),
            &crate::pane::PaneLaunchEnv::default(),
            events,
            std::sync::Arc::new(tokio::sync::Notify::new()),
            std::sync::Arc::new(crate::render_signal::RenderSignal::new()),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.cwd() != Some(live_cwd.clone()) && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        app.terminal_runtimes.insert(terminal_id, runtime);

        app.handle_internal_event(AppEvent::StateChanged {
            pane_id: root,
            agent: Some(Agent::Codex),
            state: AgentState::Working,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: std::time::Instant::now(),
        });
        app.handle_internal_event(AppEvent::StateChanged {
            pane_id: root,
            agent: Some(Agent::Codex),
            state: AgentState::Idle,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: std::time::Instant::now(),
        });

        let notification_deadline = app
            .state
            .next_pending_agent_notification_deadline()
            .expect("pending notification deadline");
        assert!(app.handle_scheduled_tasks(notification_deadline, false));
        assert_eq!(
            app.state.toast.as_ref().map(|toast| toast.context.as_str()),
            Some("__zynk_projects__ · 1")
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
        let _ = std::fs::remove_dir_all(temp_root);
    }

    #[test]
    fn m813_pane_exit_emits_post_removal_layout() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut workspace = crate::workspace::Workspace::test_new("exit-layout");
        let survivor = workspace.tabs[0].root_pane;
        let dead = workspace.test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        crate::ui::compute_view(&mut app.state, ratatui::layout::Rect::new(0, 0, 100, 20));
        let before = app.event_hub.current_sequence();

        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: dead,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });

        assert_eq!(app.state.workspaces[0].tabs[0].layout.pane_count(), 1);
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(survivor));
        let events: Vec<_> = app
            .event_hub
            .events_after(before)
            .into_iter()
            .map(|(_, event)| serde_json::to_value(event).unwrap())
            .collect();
        let exited = events
            .iter()
            .position(|event| event["event"] == "pane_exited")
            .expect("exit must be reported before checking the layout update");
        let updated = events
            .iter()
            .position(|event| event["event"] == "layout_updated")
            .expect("surviving tab must emit layout_updated after removal");
        assert!(exited < updated);
        assert_eq!(events[updated]["data"]["type"], "layout_updated");
        assert_eq!(
            events[updated]["data"]["layout"],
            serde_json::to_value(app.pane_layout_snapshot(0, 0).unwrap()).unwrap()
        );
    }

    #[test]
    fn m840_idle_agent_exit_emits_release_without_an_effective_state_change() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            event_hub.clone(),
        );
        let workspace = crate::workspace::Workspace::test_new("idle-agent-exit");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state(Some(Agent::Pi), AgentState::Idle);

        app.handle_internal_event(AppEvent::StateChanged {
            pane_id,
            agent: Some(Agent::Pi),
            state: AgentState::Idle,
            visible_blocker: false,
            visible_working: false,
            process_exited: true,
            observed_at: std::time::Instant::now(),
        });

        assert!(event_hub.events_after(0).iter().any(|(_, event)| matches!(
            &event.data,
            crate::api::schema::EventData::PaneAgentDetected {
                released: true,
                final_status: Some(crate::api::schema::AgentStatus::Idle),
                ..
            }
        )));
    }

    #[test]
    fn m840_stale_exit_does_not_publish_release_for_provisional_hook_owner() {
        let event_hub = crate::api::EventHub::default();
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            event_hub.clone(),
        );
        let workspace = crate::workspace::Workspace::test_new("stale-agent-exit");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        let observed_at = std::time::Instant::now();
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_detected_state(Some(Agent::Codex), AgentState::Idle);
        terminal
            .set_hook_authority_at(
                "zynk:codex".into(),
                "codex".into(),
                AgentState::Idle,
                None,
                None,
                Some(1),
                observed_at + std::time::Duration::from_secs(1),
            )
            .unwrap();

        app.handle_internal_event(AppEvent::StateChanged {
            pane_id,
            agent: Some(Agent::Codex),
            state: AgentState::Idle,
            visible_blocker: false,
            visible_working: false,
            process_exited: true,
            observed_at,
        });

        let terminal = &app.state.terminals[&terminal_id];
        assert!(terminal.hook_authority.is_some());
        assert!(terminal.confirmed_hook_owner().is_none());
        assert!(!event_hub.events_after(0).iter().any(|(_, event)| matches!(
            event.data,
            crate::api::schema::EventData::PaneAgentDetected { released: true, .. }
        )));
    }

    #[test]
    fn overlay_exit_preserves_focus_changed_before_exit() {
        let mut workspace = crate::workspace::Workspace::test_new("overlay");
        let previous_focus = workspace.tabs[0].root_pane;
        let overlay_pane = workspace.test_split(ratatui::layout::Direction::Horizontal);
        workspace.tabs[0].zoomed = true;
        let new_tab = workspace.test_add_tab(Some("new"));
        workspace.switch_tab(new_tab);
        let mut app = app_with_overlay(workspace, overlay_pane, previous_focus, true);

        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: overlay_pane,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });

        let overlay_tab = &app.state.workspaces[0].tabs[0];
        assert_eq!(app.state.workspaces[0].active_tab, new_tab);
        assert_eq!(overlay_tab.layout.focused(), previous_focus);
        assert!(overlay_tab.zoomed);
        assert!(app.overlay_panes.is_empty());
        assert_exit_layout(&app, 0, 0);
    }

    #[test]
    fn overlay_exit_preserves_same_tab_focus_changed_before_exit() {
        let mut workspace = crate::workspace::Workspace::test_new("overlay");
        let previous_focus = workspace.tabs[0].root_pane;
        let overlay_pane = workspace.test_split(ratatui::layout::Direction::Horizontal);
        workspace.tabs[0].layout.focus_pane(previous_focus);
        workspace.tabs[0].zoomed = true;
        let mut app = app_with_overlay(workspace, overlay_pane, previous_focus, false);

        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: overlay_pane,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });

        let tab = &app.state.workspaces[0].tabs[0];
        assert_eq!(app.state.workspaces[0].active_tab, 0);
        assert_eq!(tab.layout.focused(), previous_focus);
        assert!(tab.zoomed);
        assert!(app.overlay_panes.is_empty());
        assert_exit_layout(&app, 0, 0);
    }

    #[test]
    fn overlay_exit_restores_previous_focus_when_overlay_still_focused() {
        let mut workspace = crate::workspace::Workspace::test_new("overlay");
        let previous_focus = workspace.tabs[0].root_pane;
        let overlay_pane = workspace.test_split(ratatui::layout::Direction::Horizontal);
        workspace.tabs[0].zoomed = true;
        let mut app = app_with_overlay(workspace, overlay_pane, previous_focus, false);

        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: overlay_pane,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });

        let tab = &app.state.workspaces[0].tabs[0];
        assert_eq!(app.state.workspaces[0].active_tab, 0);
        assert_eq!(tab.layout.focused(), previous_focus);
        assert!(!tab.zoomed);
        assert!(app.overlay_panes.is_empty());
        assert_exit_layout(&app, 0, 0);
    }

    fn assert_exit_layout(app: &App, ws_idx: usize, tab_idx: usize) {
        let events = app.event_hub.events_after(0);
        let layouts: Vec<_> = events
            .iter()
            .filter_map(|(_, event)| match &event.data {
                EventData::LayoutUpdated { layout } => Some(layout.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            layouts,
            vec![app.pane_layout_snapshot(ws_idx, tab_idx).unwrap()]
        );
        let exited = events
            .iter()
            .position(|(_, event)| event.event == EventKind::PaneExited)
            .unwrap();
        let updated = events
            .iter()
            .position(|(_, event)| event.event == EventKind::LayoutUpdated)
            .unwrap();
        assert!(exited < updated);
    }

    #[test]
    fn m813_focused_overlay_reports_restored_focus_and_prior_zoom() {
        let mut workspace = crate::workspace::Workspace::test_new("focused-overlay");
        let previous_focus = workspace.tabs[0].root_pane;
        let _sibling = workspace.test_split(ratatui::layout::Direction::Horizontal);
        let overlay = workspace.test_split(ratatui::layout::Direction::Vertical);
        assert_eq!(workspace.tabs[0].layout.focused(), overlay);
        assert_ne!(overlay, previous_focus);
        workspace.tabs[0].zoomed = true;
        let mut app = app_with_overlay(workspace, overlay, previous_focus, true);
        crate::ui::compute_view(&mut app.state, ratatui::layout::Rect::new(0, 0, 103, 27));
        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: overlay,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });
        let tab = &app.state.workspaces[0].tabs[0];
        assert_eq!(tab.layout.pane_count(), 2);
        assert_eq!(tab.layout.focused(), previous_focus);
        assert!(tab.zoomed);
        assert!(app.overlay_panes.is_empty());
        assert_exit_layout(&app, 0, 0);
    }

    #[test]
    fn m813_last_pane_exit_does_not_report_a_vanished_tab() {
        let mut workspace = crate::workspace::Workspace::test_new("vanished");
        let dead = workspace.tabs[0].root_pane;
        workspace.test_add_tab(Some("survivor"));
        let survivor = workspace.tabs[1].root_pane;
        let mut app = app_with_overlay(workspace, dead, survivor, false);
        app.overlay_panes.clear();
        app.handle_internal_event(AppEvent::PaneDied {
            pane_id: dead,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });
        assert_eq!(app.state.workspaces[0].tabs.len(), 1);
        assert_eq!(app.state.workspaces[0].tabs[0].root_pane, survivor);
        assert!(app
            .event_hub
            .events_after(0)
            .iter()
            .all(|(_, event)| event.event != EventKind::LayoutUpdated));
    }

    #[tokio::test]
    async fn pane_died_respawns_shell_and_clears_restored_agent_session() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let workspace = crate::workspace::Workspace::test_new("restored");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        let terminal = app
            .state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist");
        terminal.respawn_shell_on_exit = true;
        terminal.set_agent_name("codex".into());
        terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "zynk:codex".into(),
            agent: "codex".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("codex-session")
                .expect("test session id should be valid"),
        });

        app.handle_internal_event(AppEvent::PaneDied {
            pane_id,
            exit_reason: crate::platform::ChildExitReason::Exited,
        });

        assert!(
            app.find_pane(pane_id).is_some(),
            "respawnable agent pane should stay attached after the agent process exits"
        );
        let terminal = app
            .state
            .terminals
            .get(&terminal_id)
            .expect("terminal should survive respawn");
        assert!(!terminal.respawn_shell_on_exit);
        assert!(terminal.persisted_agent_session.is_none());
        assert!(terminal.agent_name.is_none());

        assert!(app
            .event_hub
            .events_after(0)
            .iter()
            .all(|(_, event)| event.event != EventKind::LayoutUpdated));

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[test]
    fn terminal_delivery_does_not_refresh_existing_targeted_toast() {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.local_terminal_notifications = false;

        let mut workspace = crate::workspace::Workspace::test_new("stale");
        workspace.custom_name = None;
        workspace.identity_cwd = "/__zynk_original__".into();
        let root = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(root).cloned().unwrap();
        let workspace_id = workspace.id.clone();
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = "/__zynk_projects__".into();
        app.state.active = None;
        app.state.selected = 0;
        app.state.mode = Mode::Terminal;
        app.state.toast_config.delivery = crate::config::ToastDelivery::Terminal;

        app.handle_internal_event(AppEvent::StateChanged {
            pane_id: root,
            agent: Some(Agent::Codex),
            state: AgentState::Working,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: std::time::Instant::now(),
        });
        app.state.toast = Some(crate::app::state::ToastNotification {
            kind: ToastKind::Finished,
            title: "codex finished".into(),
            context: "__zynk_original__ · 1".into(),
            position: None,
            target: Some(crate::app::state::ToastTarget {
                workspace_id,
                pane_id: root,
            }),
        });

        app.handle_internal_event(AppEvent::StateChanged {
            pane_id: root,
            agent: Some(Agent::Codex),
            state: AgentState::Idle,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: std::time::Instant::now(),
        });

        assert_eq!(
            app.state.toast.as_ref().map(|toast| toast.context.as_str()),
            Some("__zynk_original__ · 1")
        );
    }
}
