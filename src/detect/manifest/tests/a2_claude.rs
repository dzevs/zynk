// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;

const PROMPT: &str = "────────────────────────\n❯\n────────────────────────\n";

#[test]
fn a2_claude_live_turn_ignores_composer_continuation_text() {
    for composed in ["  * refactor…", "  ✻ Thinking… (2s · esc to interrupt)"] {
        let screen = format!(
            "────────────────────────\n❯ keep this literal\n{composed}\n────────────────────────\n"
        );
        let result = osc_explain(Agent::Claude, &screen, "✳ project", "");
        assert_eq!(result.state, AgentState::Idle, "{screen}: {result:#?}");
        assert!(!result.visible_working);
    }
    assert_eq!(
        osc_explain(
            Agent::Claude,
            &format!("* Thinking…\n{PROMPT}"),
            "✳ project",
            ""
        )
        .state,
        AgentState::Working
    );
}

#[test]
fn a2_claude_ffc4e263_live_turn_and_waiting_agents_are_working() {
    for screen in [
        format!("{PROMPT}  ⏵⏵ auto mode on · esc to interrupt\n"),
        format!("✻ Waiting for 2 background agents to finish\n{PROMPT}"),
        "✻ Thinking… (2s · esc to interrupt)\n".into(),
    ] {
        let result = osc_explain(Agent::Claude, &screen, "✳ project", "");
        assert_eq!(result.state, AgentState::Working, "{screen}: {result:#?}");
        assert!(result.visible_working);
    }
}

#[test]
fn a2_claude_f72a5ef9_live_mcp_summary_excludes_prompt_text_and_zero_counts() {
    for screen in [
        "✻ Thinking… · 2 MCP tasks still running\n",
        "* Waiting for results\n  · 1 MCP task still running\n",
        "· Waiting for results\n  · 2\n  MCP tasks still running\n",
    ] {
        let result = osc_explain(Agent::Claude, screen, "✳ project", "");
        assert_eq!(result.state, AgentState::Working, "{screen}: {result:#?}");
        assert!(result.visible_working);
    }
    for screen in [
        "❯ Please print * Thinking… · 2 MCP tasks still running\n",
        "  * Thinking… · 2 MCP tasks still running\n",
        "* Waiting for results · 0 MCP tasks still running\n",
    ] {
        let result = osc_explain(Agent::Claude, screen, "✳ project", "");
        assert_eq!(result.state, AgentState::Idle, "{screen}: {result:#?}");
        assert!(!result.visible_working);
    }
    let historical = format!(
        "* Waiting for results · 2 MCP tasks still running\n{}",
        "later output\n".repeat(13)
    );
    assert_eq!(
        osc_explain(Agent::Claude, &historical, "✳ project", "").state,
        AgentState::Idle
    );
}

#[test]
fn a2_claude_f807b697_current_mcp_dialogs_keep_fork_freshness_priority() {
    for quotes in [("“", "”"), ("\"", "\"")] {
        let dialog = format!(
            "MCP server {}my-server{} requests your input\n\nGrant temporary demo access?\n\n❯ Accept    Decline\n\nEsc to cancel · ↑/↓ to navigate\n",
            quotes.0, quotes.1
        );
        for title in ["✳ Claude Code", "◐ working"] {
            let result = osc_explain(Agent::Claude, &dialog, title, "");
            assert_eq!(result.state, AgentState::Blocked, "{result:#?}");
            assert!(result.visible_blocker);
        }
        let historical = format!("{dialog}new result\n");
        assert_eq!(
            osc_explain(Agent::Claude, &historical, "◐ working", "").state,
            AgentState::Working
        );
    }
}

#[test]
fn a2_claude_987b070f_background_shells_alone_stay_idle() {
    for screen in [
        format!("✻ Sautéed for 10s · 1 shell still running\n\n{PROMPT}  ⏵⏵ auto mode on · 1 shell · ← for agents\n"),
        "  ⏵⏵ auto mode on · 1 shell · ← for agents\n".into(),
    ] {
        let result = osc_explain(Agent::Claude, &screen, "", "");
        assert_eq!(result.state, AgentState::Idle, "{result:#?}");
        assert!(!result.visible_working);
    }
    let active = format!("{PROMPT}  ⏵⏵ auto mode on · 1 shell · esc to interrupt\n");
    assert_eq!(
        osc_explain(Agent::Claude, &active, "", "").state,
        AgentState::Working
    );
}

#[test]
fn a2_claude_4b5e9bda_bash_options_match_every_cursor_position() {
    for options in [
        vec!["1. Yes", "2. No"],
        vec!["1. Yes", "2. Yes, and don't ask again for: curl *", "3. No"],
    ] {
        for selected in 0..options.len() {
            let lines = options
                .iter()
                .enumerate()
                .map(|(index, option)| {
                    format!(" {} {option}", if index == selected { "❯" } else { " " })
                })
                .collect::<Vec<_>>()
                .join("\n");
            let screen = format!("────────────────────────\nBash command\ncurl https://example.com\nDo you want to proceed?\n{lines}\nEsc to cancel · Tab to amend · ctrl+e to explain\n");
            let result = osc_explain(Agent::Claude, &screen, "", "");
            assert_eq!(result.state, AgentState::Blocked);
            assert!(result.visible_blocker);
            // The fork's fresher footer rule may win; the Bash grammar must still match.
            assert!(
                result
                    .evaluated_rules
                    .iter()
                    .any(|rule| { rule.id == "bash_permission_prompt" && rule.matched }),
                "selected={selected}, options={options:?}: {result:#?}"
            );
        }
    }
}

#[test]
fn a2_claude_c0e89d6b_named_dialog_accepts_only_a_structured_auxiliary_tail() {
    for controls in [
        "Enter to confirm · Esc to cancel",
        "Enter to select · ↑/↓ to navigate · Esc to cancel",
        "Enter\nto select · ↑/↓\nto navigate · Esc to cancel",
    ] {
        for tail in [
            "──────────────────────── named-session",
            "──────────────────────── named-session\n  2 tasks (1 done, 1 open)\n  ✔ completed\n  ◻ pending",
            "──────────────────────── named-session\n  5 tasks (1 done, 2 in progress, 2 open)\n  ◼ active\n  ◻ pending\n  ✔ completed\n  … +3 pending",
        ] {
            let dialog = format!("Question\n{controls}\n{tail}\n");
            let result = osc_explain(Agent::Claude, &dialog, "◐ working", "");
            assert_eq!(result.state, AgentState::Blocked, "{dialog}: {result:#?}");
            assert!(result.visible_blocker);
            for newer in ["new output", "❯ continue", "✻ Working…", "… +2 arbitrary words"] {
                let historical = format!("{dialog}{newer}\n");
                let result = osc_explain(Agent::Claude, &historical, "◐ working", "");
                assert_eq!(result.state, AgentState::Working, "{historical}: {result:#?}");
                assert!(!result.visible_blocker);
            }
        }
    }
}
