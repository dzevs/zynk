// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;

fn assert_state(screen: &str, expected: AgentState) -> DetectionExplain {
    let result = osc_explain(Agent::Codex, screen, "project", "");
    assert_eq!(result.state, expected, "{screen}: {result:#?}");
    result
}

#[test]
fn a2_codex_f457cff4_weak_blockers_exclude_the_current_composer() {
    assert_state("do you want to continue? [y/n]\n", AgentState::Blocked);
    assert_state("• Working (4s • esc to interrupt)\ndo you want to continue? [y/n]\n› Use /skills to list available skills\n", AgentState::Working);
    assert_state(
        "• The transcript shows [y/N] / esc.\n─ Worked for 4m 59s ─\n› Ask Codex to do anything\n",
        AgentState::Idle,
    );
    assert_state("› Explain why this prompt wraps before quoting confirmation\n  [y/N] / esc and whether the docs should include it\n\n  model · /work\n", AgentState::Idle);
}

#[test]
fn a2_codex_987651a7_startup_update_requires_the_complete_live_chooser() {
    for chooser in [
        "Update available! 0.153.0 -> 9.8.7\nRun npm install to update.\n› 1. Update now\n  2. Skip until next version\nPress enter to continue\n",
        "✨ Update available! 0.153.0\nRelease notes: https://example.com\n› 1. Update now (runs npm\n  install -g @openai/codex)\n  2. Skip\n  3. Skip until next\n  version\nPress enter to continue\n",
    ] {
        assert!(assert_state(chooser, AgentState::Blocked).visible_blocker);
        assert_state(&chooser.replace("Update now", "Install"), AgentState::Idle);
        assert_state(&format!("{chooser}› Ask Codex to do anything\n"), AgentState::Idle);
    }
}

#[test]
fn a2_codex_e3a46f4f_composer_sparkles_do_not_hide_live_responses() {
    for marker in ["› ", "›⠁", "›⠂", "›⠄", "›⠈", "›⠐", "›⠠", "›⡀", "›⢀"]
    {
        let draft = format!("Do you want to proceed? [y/n]\n{marker}unsent draft\n");
        assert_state(&draft, AgentState::Idle);
        assert_state(
            &format!(
                "Do you want to proceed? [y/n]\n• Working (4s • esc to interrupt)\n{marker}draft\n"
            ),
            AgentState::Working,
        );
        assert!(
            assert_state(
                &format!("{draft}Press enter to confirm or esc to cancel\n"),
                AgentState::Blocked
            )
            .visible_blocker
        );
        for response in ['•', '■', '✗', '✓'] {
            assert_state(
                &format!("{draft}{response} Do you want to proceed? [y/n]\n"),
                AgentState::Blocked,
            );
        }
    }
    for line in ["›text", "›⠋draft", "›⠀draft", " ›⠁draft", "quoted ›⠁draft"] {
        assert_state(
            &format!("Do you want to proceed? [y/n]\n{line}\n"),
            AgentState::Blocked,
        );
    }
}

#[test]
fn a2_codex_7e51b283_latest_activity_survives_queued_followups() {
    for prefix in ["", "• ", "◦ "] {
        for label in ["Working", "Fixing bug in queue region"] {
            for queue in [
                "",
                "• Queued follow-up inputs\n  ↳ Follow up after this turn\n    alt + ↑ edit last queued message\n",
                "• Messages to be submitted after next tool call\n  (press esc to interrupt and send immediately)\n  ↳ Keep waiting\n",
                "• Messages to be submitted after next tool call (press esc to interrupt\n  and send immediately)\n  ↳ Keep waiting\n",
                "• Messages to be submitted after next\n  tool call (press esc to interrupt and\n  send immediately)\n  ↳ Keep waiting\n",
                "• Messages to be submitted at end of turn\n  ↳ Follow up after this turn\n",
            ] {
                let screen = format!("{prefix}{label} (1m 16s • esc to interrupt) · 1 background terminal running\n{queue}› Ask Codex to do anything\n\n  model · /work\n");
                assert!(assert_state(&screen, AgentState::Working).visible_working);
            }
        }
    }
    assert_state("■ Conversation interrupted\n› Try again\nWorking (4s • esc to interrupt)\n› Ask Codex to do anything\n", AgentState::Working);
    for newer in [
        "• Finished the task",
        "■ Conversation interrupted",
        "─ Worked for 1m 16s ─",
    ] {
        assert_state(
            &format!("Working (1m 16s • esc to interrupt)\n{newer}\n› Ask Codex to do anything\n"),
            AgentState::Idle,
        );
    }
    assert_state(
        "› Explain this status:\n  Working (1m 16s • esc to interrupt)\n",
        AgentState::Idle,
    );
}

#[test]
fn a2_codex_29f9f405_live_timer_supports_remapped_or_unbound_interrupts() {
    for hint in ["", " • ctrl+c to interrupt", " • ctrl+alt+( to interrupt"] {
        let screen = format!("Working (5s{hint})\n› Ask Codex to do anything\n");
        assert!(assert_state(&screen, AgentState::Working).visible_working);
    }
    assert_state(
        "Reconnect failed — check the endpoint, then relaunch (5s)\n› Ask Codex to do anything\n",
        AgentState::Idle,
    );
}

#[test]
fn a2_codex_7237703d_mention_popup_requires_all_live_tabs() {
    let popup = "All Results   Filesystem Only   Plugins";
    assert!(assert_state(&format!("› @file\n{popup}\n"), AgentState::Blocked).visible_blocker);
    assert_state("› @file\nAll Results   Filesystem Only\n", AgentState::Idle);
    assert_state(
        &format!("{popup}\n› Ask Codex to do anything\n"),
        AgentState::Idle,
    );
}

#[test]
fn a2_codex_9c96f7dd_keeps_the_fork_known_agent_idle_policy() {
    with_manifest_dirs("a2-codex-fallback", || {
        write_local_codex(&local_manifest("working", "active-marker"));
        let result = explain(Agent::Codex, "ordinary unmatched output");
        assert_eq!(result.state, AgentState::Idle);
        assert!(!result.visible_idle && !result.visible_working && !result.visible_blocker);
        assert_eq!(
            result.fallback_reason.as_deref(),
            Some(DEFAULT_KNOWN_AGENT_IDLE_FALLBACK)
        );
    });
}

#[test]
fn a2_codex_07e3840b_trust_controls_keep_the_live_top_region() {
    for screen in [
        "> You are in /work\nDo you trust the contents of this directory?\n",
        "Folder access\n/work\nTrust this folder?\nCodex can read, edit, and run files here\nTrust and continue\n",
        "Folder access\n/work\nTrust this folder?\nCodex can read, edit, and run files here\nenter continue\n",
    ] {
        assert!(assert_state(screen, AgentState::Blocked).visible_blocker);
        assert_state(&format!("{}{}", "older output\n".repeat(21), screen), AgentState::Idle);
    }
    assert_state(
        "Folder access\nTrust this folder?\nenter continue\n",
        AgentState::Idle,
    );
}

#[test]
fn a2_codex_6d697e1e_new_startup_picker_requires_both_gates_and_the_final_footer() {
    let picker = "Update available · 0.159.0 -> 9.8.7\n› Update now\nenter continue · esc skip\n";
    assert!(assert_state(picker, AgentState::Blocked).visible_blocker);
    for screen in [
        picker.replace("Update available ·", "Version"),
        picker.replace("enter continue · esc skip", "press Enter"),
        format!("{picker}› Ask Codex to do anything\n"),
        "Update available · 0.159.0 -> 9.8.7\nNew release history notice\n".into(),
    ] {
        assert_state(&screen, AgentState::Idle);
    }
}
