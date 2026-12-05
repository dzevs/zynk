// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;

fn assert_state(
    agent: Agent,
    screen: &str,
    title: &str,
    progress: &str,
    expected: AgentState,
) -> DetectionExplain {
    let result = osc_explain(agent, screen, title, progress);
    assert_eq!(
        result.state, expected,
        "{agent:?}: {screen}, title={title}, progress={progress}: {result:#?}"
    );
    result
}

#[test]
fn a2_remaining_pi_7fe5a7cd_working_border_is_live_and_bounded() {
    for spinner in ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'] {
        let screen = format!("── {spinner} Working ─────────\n");
        assert!(assert_state(Agent::Pi, &screen, "", "", AgentState::Working).visible_working);
        let stale = format!("{screen}{}", "later output\n".repeat(13));
        assert_state(Agent::Pi, &stale, "", "", AgentState::Idle);
    }
    assert_state(
        Agent::Pi,
        "quoted ── ⠋ Working ─────\n",
        "",
        "",
        AgentState::Idle,
    );
}

#[test]
fn a2_remaining_pi_07e3840b_plain_spinner_keeps_the_literal_form() {
    for screen in ["Working...\n", "⠋ Working\n", "⠏ Working\n"] {
        assert!(assert_state(Agent::Pi, screen, "", "", AgentState::Working).visible_working);
    }
    assert_state(Agent::Pi, "⠋ Working directory\n", "", "", AgentState::Idle);
}

#[test]
fn a2_remaining_copilot_2290257a_waiting_agents_require_the_live_status_row() {
    let live = "◎ Waiting for background agents · 2 active\n";
    assert!(assert_state(Agent::GithubCopilot, live, "", "", AgentState::Working).visible_working);
    for screen in [
        format!("quoted {live}"),
        format!("{live}{}", "new output\n".repeat(7)),
    ] {
        assert_state(Agent::GithubCopilot, &screen, "", "", AgentState::Idle);
    }
}

#[test]
fn a2_remaining_cline_f3cbe03f_inline_controls_override_the_default() {
    for screen in [
        "Cline needs permission\nApprove tool call?\n[y] Approve\n[n] Deny\n",
        "Cline is asking a question\n> Pick one\n(Tab) next · Shift+Tab previous\n",
    ] {
        assert!(assert_state(Agent::Cline, screen, "", "", AgentState::Blocked).visible_blocker);
    }
    let idle = "────────────\n❯ draft\n────────────\n(Tab) next · Shift+Tab previous\n";
    assert!(assert_state(Agent::Cline, idle, "", "", AgentState::Idle).visible_idle);
    for screen in ["⠋ Thinking\n", "Thinking... (esc to cancel)\n"] {
        let result = assert_state(Agent::Cline, screen, "", "", AgentState::Working);
        assert_eq!(result.matched_rule.as_ref().unwrap().id, "active_turn");
    }
    let historical = format!(
        "Cline needs permission\nApprove tool call?\n[y] Approve\n[n] Deny\n{}",
        "later output\n".repeat(25)
    );
    assert_state(Agent::Cline, &historical, "", "", AgentState::Working);
    assert_state(
        Agent::Cline,
        "Cline needs permission\nApprove tool call?\n[y] Approve\n",
        "",
        "",
        AgentState::Working,
    );
}

#[test]
fn a2_remaining_kiro_a3a1c94e_live_controls_and_osc_are_distinct() {
    let working = "Kiro is working · type to steer · ctrl+s to queue\n";
    assert!(assert_state(Agent::Kiro, working, "", "", AgentState::Working).visible_working);
    assert_state(
        Agent::Kiro,
        "ordinary content\n",
        "◐ Kiro: project",
        "",
        AgentState::Working,
    );
    assert_state(
        Agent::Kiro,
        "ordinary content\n",
        "",
        "4;3;",
        AgentState::Working,
    );
    assert!(
        assert_state(
            Agent::Kiro,
            "> Ask a question or describe a task ↵\n",
            "◐ Kiro: project",
            "4;3;",
            AgentState::Idle
        )
        .visible_idle
    );
    for screen in [
        "Tool approval\n❯ Approve all pending\nConfigure individually (agent monitor)\nExit (cancel subagents)\n",
        "Choose a value\n↑/↓ to navigate · Enter to submit · Esc to cancel\n",
        "Requires approval\n❯ Allow\nAlways allow\nDeny\nAlways deny\nEsc to close · ↑/↓ to navigate · Enter to select\n",
        "────────────────\nTool requires approval · Modify request\n> edit command\n────────────────\nEsc to close\n",
    ] {
        assert!(assert_state(Agent::Kiro, screen, "", "", AgentState::Blocked).visible_blocker);
    }
    assert_state(
        Agent::Kiro,
        "old Kiro is working\n> Ask a question or describe a task\n",
        "",
        "",
        AgentState::Idle,
    );
    let stale = format!("{working}{}", "later output\n".repeat(9));
    assert_state(Agent::Kiro, &stale, "", "", AgentState::Idle);
}

#[test]
fn a2_remaining_grok_7df919d0_custom_titles_and_visible_activity_have_precedence() {
    let idle = "Shift+Tab:mode │ Ctrl+.:shortcuts\n";
    for (title, progress, state) in [
        ("project · session · id", "4;0;0", AgentState::Idle),
        ("project · session · id", "", AgentState::Idle),
        ("grok", "", AgentState::Idle),
        (
            "⠋ - Waiting for response… - project",
            "",
            AgentState::Working,
        ),
        ("project - ⠹ - session", "4;0;0", AgentState::Working),
        ("project · session · id", "4;1;-1", AgentState::Working),
        ("⚠ Action Required - project", "4;1;-1", AgentState::Blocked),
    ] {
        assert_state(Agent::Grok, idle, title, progress, state);
    }
    for screen in [
        "⠴ Sleep for 8 … 1.9s 5.0s ⇣19.5k [↓][stop]\n",
        "Shift+Tab:mode │ Ctrl+c:cancel │ Ctrl+.:shortcuts\n",
        "Shift+Tab:mode │ Esc:cancel │ Ctrl+.:shortcuts\n",
    ] {
        for progress in ["", "4;0;0"] {
            assert!(
                assert_state(Agent::Grok, screen, "grok", progress, AgentState::Working)
                    .visible_working
            );
        }
        assert_state(
            Agent::Grok,
            screen,
            "⚠ Action Required - grok",
            "4;1;-1",
            AgentState::Blocked,
        );
    }
}

#[test]
fn a2_remaining_fabcab10_background_grok_and_agy_counts_alone_are_idle() {
    for (agent, screen, title, progress) in [
        (Agent::Grok, "⸬ 2 │ grok 0.2.101\nWrote src/lib.rs\n", "", ""),
        (Agent::Grok, "◎ 2 commands · 1 subagent still running · send a message to interrupt\nShift+Tab:mode │ Ctrl+.:shortcuts\n", "project", "4;0;0"),
        (Agent::Antigravity, "Wrote src/lib.rs\n╭────╮\n│ > Ask Antigravity │\n╰────╯\ngemini-3-pro · 2 tasks · ctrl-c quit\n", "", ""),
    ] {
        let result = assert_state(agent, screen, title, progress, AgentState::Idle);
        assert!(!result.visible_working);
    }
}

#[test]
fn a2_remaining_fabcab10_agy_live_dialogs_and_turn_controls_are_current() {
    for screen in [
        "↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel\n",
        "↑/↓ Navigate · enter Select · esc Skip\nesc to cancel\n",
        "Do you trust the contents of this project?\nYes, I trust this folder\n↑/↓ Navigate · enter Confirm\n",
        "Requesting permission for:\nDo you want to proceed?\n",
    ] {
        assert!(assert_state(Agent::Antigravity, screen, "", "", AgentState::Blocked).visible_blocker);
    }
    for screen in ["❯\n──────── esc to cancel\n", "⠋ Plan the next change\n"] {
        assert!(
            assert_state(Agent::Antigravity, screen, "", "", AgentState::Working).visible_working
        );
    }
    assert_state(
        Agent::Antigravity,
        "↑/↓ Navigate · enter Select · tab Complete\n? for shortcuts\n",
        "",
        "",
        AgentState::Idle,
    );
    let stale = format!("⠋ Plan the next change\n{}", "later output\n".repeat(13));
    assert_state(Agent::Antigravity, &stale, "", "", AgentState::Idle);
}
