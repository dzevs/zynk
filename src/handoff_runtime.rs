use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HandoffRuntimeState {
    pub pane_id: u32,
    pub child_pid: u32,
    /// The start time of `child_pid`, so the receiving server keeps ADR 0014's
    /// pane-root principal instead of a bare pid. `0` from a server that
    /// predates the field; the importer re-reads it from the still-live child.
    #[serde(default)]
    pub child_start_time: u64,
    pub rows: u16,
    pub cols: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    #[serde(default)]
    pub keyboard_protocol_flags: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_protocol_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_state: Option<crate::pane::InputState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_history_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_state: Option<HandoffHookState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_anchor: Option<HandoffTerminalAnchor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HandoffTerminalAnchor {
    terminal_id: crate::terminal::TerminalId,
    root_pid: u32,
    root_start_time: u64,
}

impl HandoffTerminalAnchor {
    fn validated_terminal_id_with(
        &self,
        root: crate::platform::ProcessPrincipal,
        mut inspect: impl FnMut(u32) -> Option<crate::platform::ProcessInspection>,
    ) -> Option<crate::terminal::TerminalId> {
        if self.terminal_id.as_str().is_empty()
            || root.pid <= 1
            || root.start_time == 0
            || self.root_pid != root.pid
            || self.root_start_time != root.start_time
        {
            return None;
        }
        for _ in 0..2 {
            if inspect(root.pid)?.principal != root {
                return None;
            }
        }
        Some(self.terminal_id.clone())
    }

    pub(crate) fn restore(
        &self,
        terminal: &mut crate::terminal::TerminalState,
        imported_root: crate::platform::ProcessPrincipal,
    ) -> bool {
        let Some(id) =
            self.validated_terminal_id_with(imported_root, crate::platform::process_inspection)
        else {
            return false;
        };
        terminal.id = id;
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HandoffHookState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal_id: Option<crate::terminal::TerminalId>,
    owner_pid: u32,
    owner_start_time: u64,
    owner_parent_pid: u32,
    owner_argv_sha256: String,
    hook: crate::terminal::state::HandoffHookSnapshot,
}

fn argv_sha256(argv: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for value in argv {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

impl HandoffHookState {
    pub(crate) fn restore(
        &self,
        terminal: &mut crate::terminal::TerminalState,
        root: crate::platform::ProcessPrincipal,
    ) -> bool {
        let Some(selected) =
            crate::detect::foreground_agent_inspection(root.pid, &self.hook.agent_label)
        else {
            return false;
        };
        let restored = selected.principal.pid == self.owner_pid
            && selected.principal.start_time == self.owner_start_time
            && self.validates_with(root, crate::platform::process_inspection)
            && terminal.restore_handoff_hook(self.hook.clone(), std::time::Instant::now());
        if restored {
            if let Some(id) = self
                .terminal_id
                .as_ref()
                .filter(|id| !id.as_str().is_empty())
            {
                terminal.id = id.clone();
            }
        }
        restored
    }

    fn validates_with(
        &self,
        root: crate::platform::ProcessPrincipal,
        mut inspect: impl FnMut(u32) -> Option<crate::platform::ProcessInspection>,
    ) -> bool {
        let principal = crate::platform::ProcessPrincipal {
            pid: self.owner_pid,
            start_time: self.owner_start_time,
        };
        let matches = |process: &crate::platform::ProcessInspection| {
            process.principal == principal
                && process.parent_pid == self.owner_parent_pid
                && argv_sha256(&process.argv) == self.owner_argv_sha256
        };
        if root.pid <= 1
            || root.start_time == 0
            || principal.pid <= 1
            || principal.start_time == 0
            || !inspect(principal.pid).as_ref().is_some_and(&matches)
        {
            return false;
        }
        if crate::platform::place_process_in_tree(principal, root, |pid| {
            inspect(pid).map(|process| (process.parent_pid, process.principal.start_time))
        }) != crate::platform::TreePlacement::Inside
        {
            return false;
        }
        // The complete ancestry walk must not straddle an exec, reparent or reuse.
        inspect(principal.pid).as_ref().is_some_and(matches)
            && inspect(root.pid).is_some_and(|process| process.principal == root)
    }
}

impl HandoffRuntimeState {
    pub fn with_pane_id(mut self, pane_id: crate::layout::PaneId) -> Self {
        self.pane_id = pane_id.raw();
        self
    }

    pub(crate) fn capture_hook_state(&mut self, terminal: &crate::terminal::TerminalState) {
        // The imported PTY's existing root/custody binding does not require a hook.
        let anchor = HandoffTerminalAnchor {
            terminal_id: terminal.id.clone(),
            root_pid: self.child_pid,
            root_start_time: self.child_start_time,
        };
        self.terminal_anchor = anchor
            .validated_terminal_id_with(self.root_principal(), crate::platform::process_inspection)
            .map(|_| anchor);
        let Some(hook) = terminal.export_handoff_hook(std::time::Instant::now()) else {
            return;
        };
        let Some(owner) =
            crate::detect::foreground_agent_inspection(self.child_pid, &hook.agent_label)
        else {
            return;
        };
        let state = HandoffHookState {
            terminal_id: Some(terminal.id.clone()),
            owner_pid: owner.principal.pid,
            owner_start_time: owner.principal.start_time,
            owner_parent_pid: owner.parent_pid,
            owner_argv_sha256: argv_sha256(&owner.argv),
            hook,
        };
        if state.validates_with(self.root_principal(), crate::platform::process_inspection) {
            self.hook_state = Some(state);
        }
    }

    fn root_principal(&self) -> crate::platform::ProcessPrincipal {
        crate::platform::ProcessPrincipal {
            pid: self.child_pid,
            start_time: self.child_start_time,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ImportedHandoffRuntime {
    pub master_fd: std::os::fd::RawFd,
    pub state: HandoffRuntimeState,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook_state() -> HandoffHookState {
        HandoffHookState {
            terminal_id: None,
            owner_pid: 20,
            owner_start_time: 2,
            owner_parent_pid: 10,
            owner_argv_sha256: argv_sha256(&["pi".into()]),
            hook: crate::terminal::state::HandoffHookSnapshot {
                source: "zynk:pi".into(),
                agent_label: "pi".into(),
                state: crate::detect::AgentState::Blocked,
                message: Some("awaiting approval".into()),
                session_ref: None,
                session_ref_reported: false,
                sequence: None,
                reported_age_ms: 0,
                completion_work_started: false,
            },
        }
    }

    fn process(
        pid: u32,
        start_time: u64,
        parent_pid: u32,
        argv: &str,
    ) -> crate::platform::ProcessInspection {
        crate::platform::ProcessInspection {
            principal: crate::platform::ProcessPrincipal { pid, start_time },
            parent_pid,
            argv: vec![argv.into()],
        }
    }

    #[test]
    fn a2_handoff_hook_owner_generation_tree_and_exec_are_pinned() {
        let state = hook_state();
        let root = crate::platform::ProcessPrincipal {
            pid: 10,
            start_time: 1,
        };
        let good = || {
            std::collections::HashMap::from([
                (10, process(10, 1, 1, "shell")),
                (20, process(20, 2, 10, "pi")),
            ])
        };
        assert!(state.validates_with(root, |pid| good().get(&pid).cloned()));
        for altered in [
            None,
            Some(process(20, 3, 10, "pi")),
            Some(process(20, 2, 11, "pi")),
            Some(process(20, 2, 10, "other-image")),
        ] {
            let mut facts = good();
            facts.remove(&20);
            if let Some(process) = altered {
                facts.insert(20, process);
            }
            assert!(!state.validates_with(root, |pid| facts.get(&pid).cloned()));
        }
        for invalid in [
            crate::platform::ProcessPrincipal {
                pid: 10,
                start_time: 0,
            },
            crate::platform::ProcessPrincipal {
                pid: 10,
                start_time: 99,
            },
            crate::platform::ProcessPrincipal {
                pid: 99,
                start_time: 1,
            },
        ] {
            assert!(!state.validates_with(invalid, |pid| good().get(&pid).cloned()));
        }
        let mut reads = 0;
        assert!(
            !state.validates_with(root, |pid| {
                let mut found = good().get(&pid)?.clone();
                if pid == 20 {
                    reads += 1;
                    if reads > 1 {
                        found.parent_pid = 99;
                    }
                }
                Some(found)
            }),
            "a reparent during the walk must fail closed"
        );
    }

    #[test]
    fn a2_handoff_hook_payload_is_optional_typed_and_remaps_with_its_runtime() {
        let old = serde_json::json!({"pane_id":3, "child_pid":10, "child_start_time":1,
            "rows":24, "cols":80, "cell_width_px":8, "cell_height_px":16});
        for value in [None, Some(serde_json::Value::Null)] {
            let mut input = old.clone();
            if let Some(value) = value {
                input["hook_state"] = value;
            }
            let decoded: HandoffRuntimeState = serde_json::from_value(input).unwrap();
            assert!(decoded.hook_state.is_none());
        }
        let mut input = old.clone();
        input["hook_state"] = serde_json::to_value(hook_state()).unwrap();
        let decoded: HandoffRuntimeState = serde_json::from_value(input.clone()).unwrap();
        let remapped = decoded.with_pane_id(crate::layout::PaneId::from_raw(88));
        assert_eq!(remapped.pane_id, 88);
        assert_eq!(remapped.child_pid, 10);
        assert_eq!(
            serde_json::to_value(remapped.hook_state).unwrap(),
            input["hook_state"]
        );
        #[derive(Deserialize)]
        struct OldReader {
            pane_id: u32,
            child_pid: u32,
        }
        let old_reader: OldReader = serde_json::from_value(input.clone()).unwrap();
        assert_eq!((old_reader.pane_id, old_reader.child_pid), (3, 10));
        for invalid in [
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(7),
        ] {
            input["hook_state"] = invalid;
            assert!(serde_json::from_value::<HandoffRuntimeState>(input.clone()).is_err());
        }
        input["hook_state"] = serde_json::to_value(hook_state()).unwrap();
        input["hook_state"]["hook"]["state"] = serde_json::json!("unrecognized");
        assert!(serde_json::from_value::<HandoffRuntimeState>(input).is_err());
    }

    #[test]
    fn a2_handoff_terminal_anchor_is_optional_and_typed_inside_the_owner_proof() {
        let mut value = serde_json::to_value(hook_state()).unwrap();
        assert!(value.get("terminal_id").is_none());
        let anchor = crate::terminal::TerminalId::alloc();
        value["terminal_id"] = serde_json::to_value(&anchor).unwrap();
        let decoded: HandoffHookState = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded.terminal_id, Some(anchor));
        value["terminal_id"] = serde_json::json!({"invalid":true});
        assert!(serde_json::from_value::<HandoffHookState>(value).is_err());
    }

    #[test]
    fn m828c_handoff_title_defaults_round_trips_and_remaps() {
        let old = serde_json::json!({
            "pane_id": 3, "child_pid": 4242, "child_start_time": 900,
            "rows": 24, "cols": 80, "cell_width_px": 8, "cell_height_px": 16,
            "keyboard_protocol_flags": 5, "keyboard_protocol_ansi": "\u{1b}[>5u",
            "initial_history_ansi": "retained-history"
        });
        for title in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!("\u{25d0} compiling")),
        ] {
            let mut input = old.clone();
            let mut expected = old.clone();
            if let Some(title) = title {
                input["terminal_title"] = title.clone();
                if !title.is_null() {
                    expected["terminal_title"] = title;
                }
            }
            let decoded: HandoffRuntimeState = serde_json::from_value(input.clone()).unwrap();
            assert_eq!(serde_json::to_value(&decoded).unwrap(), expected, "{input}");
            let remapped = decoded.with_pane_id(crate::layout::PaneId::from_raw(88));
            expected["pane_id"] = serde_json::json!(88);
            assert_eq!(serde_json::to_value(remapped).unwrap(), expected);
        }
        for title in [
            serde_json::json!(true),
            serde_json::json!(7),
            serde_json::json!([]),
            serde_json::json!({}),
        ] {
            let mut input = old.clone();
            input["terminal_title"] = title;
            assert!(
                serde_json::from_value::<HandoffRuntimeState>(input.clone()).is_err(),
                "{input}"
            );
        }
    }

    #[test]
    fn a_handoff_from_a_server_without_the_start_time_field_still_parses() {
        // A live handoff replaces a RUNNING binary, so the exporting server can
        // predate `child_start_time`. It must still hand its panes over; the
        // importer re-reads the start time from the child, which is alive across
        // the handoff by construction (ADR 0014).
        let older: HandoffRuntimeState = serde_json::from_str(
            r#"{"pane_id":3,"child_pid":4242,"rows":24,"cols":80,
                "cell_width_px":8,"cell_height_px":16}"#,
        )
        .expect("an older server's pane state must still parse");
        assert_eq!(older.child_pid, 4242);
        assert!(older.terminal_anchor.is_none());
        assert_eq!(
            older.child_start_time, 0,
            "an absent start time is 'never captured', not a match for any pid"
        );
    }

    #[test]
    fn a_handoff_carries_the_pane_root_start_time() {
        let state = HandoffRuntimeState {
            pane_id: 3,
            child_pid: 4242,
            child_start_time: 900,
            rows: 24,
            cols: 80,
            cell_width_px: 8,
            cell_height_px: 16,
            keyboard_protocol_flags: 0,
            keyboard_protocol_ansi: None,
            input_state: None,
            terminal_title: None,
            initial_history_ansi: None,
            hook_state: None,
            terminal_anchor: None,
        };
        let round_tripped: HandoffRuntimeState =
            serde_json::from_str(&serde_json::to_string(&state).expect("serialize"))
                .expect("deserialize");
        assert_eq!(round_tripped.child_start_time, 900);
        assert_eq!(round_tripped.child_pid, 4242);
    }

    #[test]
    fn a2_r5_hookless_anchor_capture_requires_the_live_root_generation() {
        let pid = std::process::id();
        let start = crate::platform::process_start_time(pid).unwrap();
        let terminal = crate::terminal::TerminalState::new(
            crate::terminal::TerminalId::alloc(),
            std::env::current_dir().unwrap(),
        );
        let input = serde_json::json!({
            "pane_id":1, "child_pid":pid, "child_start_time":start,
            "rows":24, "cols":80, "cell_width_px":0, "cell_height_px":0
        });
        let mut state: HandoffRuntimeState = serde_json::from_value(input).unwrap();
        state.capture_hook_state(&terminal);
        let value = serde_json::to_value(&state).unwrap();
        assert_eq!(
            value["terminal_anchor"]["terminal_id"],
            terminal.id.to_string(),
            "a hookless live PTY needs an anchor independent of lifecycle reporting"
        );
        assert!(value.get("hook_state").is_none());
        for invalid_start in [0, start + 1] {
            state.child_start_time = invalid_start;
            state.capture_hook_state(&terminal);
            assert!(
                serde_json::to_value(&state)
                    .unwrap()
                    .get("terminal_anchor")
                    .is_none(),
                "an unknown or reused root generation cannot carry an anchor"
            );
        }
    }

    #[test]
    fn a2_r5_hookless_anchor_refuses_missing_reused_and_changing_roots() {
        let root = crate::platform::ProcessPrincipal {
            pid: 10,
            start_time: 1,
        };
        let anchor = HandoffTerminalAnchor {
            terminal_id: crate::terminal::TerminalId::alloc(),
            root_pid: 10,
            root_start_time: 1,
        };
        assert_eq!(
            anchor.validated_terminal_id_with(root, |_| Some(process(10, 1, 1, "shell"))),
            Some(anchor.terminal_id.clone())
        );
        for found in [
            None,
            Some(process(10, 2, 1, "shell")),
            Some(process(11, 1, 1, "shell")),
        ] {
            assert!(anchor
                .validated_terminal_id_with(root, |_| found.clone())
                .is_none());
        }
        for invalid in [
            crate::platform::ProcessPrincipal {
                pid: 10,
                start_time: 0,
            },
            crate::platform::ProcessPrincipal {
                pid: 10,
                start_time: 2,
            },
            crate::platform::ProcessPrincipal {
                pid: 11,
                start_time: 1,
            },
        ] {
            assert!(anchor
                .validated_terminal_id_with(invalid, |_| Some(process(10, 1, 1, "shell")))
                .is_none());
        }
        let mut reads = 0;
        assert!(
            anchor
                .validated_terminal_id_with(root, |_| {
                    reads += 1;
                    Some(process(10, if reads == 1 { 1 } else { 2 }, 1, "shell"))
                })
                .is_none(),
            "reuse during validation must not assign an old anchor"
        );
    }

    #[test]
    fn a2_r5_hookless_anchor_restore_changes_only_the_terminal_id() {
        let root = crate::platform::ProcessPrincipal {
            pid: std::process::id(),
            start_time: crate::platform::process_start_time(std::process::id()).unwrap(),
        };
        let mut anchor = HandoffTerminalAnchor {
            terminal_id: crate::terminal::TerminalId::alloc(),
            root_pid: root.pid,
            root_start_time: root.start_time,
        };
        let mut terminal = crate::terminal::TerminalState::new(
            crate::terminal::TerminalId::alloc(),
            std::env::current_dir().unwrap(),
        );
        let fresh = terminal.id.clone();
        anchor.root_start_time += 1;
        assert!(!anchor.restore(&mut terminal, root));
        assert_eq!(
            terminal.id, fresh,
            "failed root proof must keep the fresh anchor"
        );
        anchor.root_start_time = root.start_time;
        assert!(anchor.restore(&mut terminal, root));
        assert_eq!(terminal.id, anchor.terminal_id);
        assert!(terminal.hook_authority.is_none());
        assert!(terminal.hook_identity.is_none());
        assert!(terminal.persisted_agent_session.is_none());
        assert!(terminal.confirmed_hook_owner().is_none());
    }
}
