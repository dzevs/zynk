// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;

mod a2_claude;
mod a2_codex;

fn remote_manifest(version: &str, state: &str, contains: &str) -> String {
    format!(
        r#"
id = "codex"
version = "{version}"
min_engine_version = 1
updated_at = "2026-06-10T12:00:00Z"

[[rules]]
id = "test"
state = "{state}"
contains = ["{contains}"]
"#
    )
}

fn local_manifest(state: &str, contains: &str) -> String {
    format!(
        r#"
id = "codex"

[[rules]]
id = "test"
state = "{state}"
contains = ["{contains}"]
"#
    )
}

fn rules_manifest(rules: &str) -> String {
    format!(
        r#"
id = "codex"

{rules}
"#
    )
}

fn with_manifest_dirs<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let _guard = crate::config::test_config_env_lock().lock().unwrap();
    let old_config = std::env::var_os("XDG_CONFIG_HOME");
    let old_state = std::env::var_os("XDG_STATE_HOME");
    let base = std::env::temp_dir().join(format!(
        "zynk-manifest-loader-{name}-{}",
        std::process::id()
    ));
    let config_dir = base.join("config");
    let state_dir = base.join("state");
    let _ = std::fs::remove_dir_all(&base);
    std::env::set_var("XDG_CONFIG_HOME", &config_dir);
    std::env::set_var("XDG_STATE_HOME", &state_dir);
    reload_manifests();
    let result = f();
    match old_config {
        Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
        None => std::env::remove_var("XDG_CONFIG_HOME"),
    }
    match old_state {
        Some(value) => std::env::set_var("XDG_STATE_HOME", value),
        None => std::env::remove_var("XDG_STATE_HOME"),
    }
    reload_manifests();
    let _ = std::fs::remove_dir_all(&base);
    result
}

fn write_remote_codex(content: &str) {
    let path = crate::detect::manifest_update::remote_manifest_path(Agent::Codex);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    reload_manifests();
}

fn write_remote_codex_without_reload(content: &str) {
    let path = crate::detect::manifest_update::remote_manifest_path(Agent::Codex);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn write_local_codex(content: &str) {
    let path = override_path(Agent::Codex).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    reload_manifests();
}

#[test]
fn known_agent_no_match_defaults_to_idle_fallback() {
    let explain = explain(Agent::Codex, "ordinary prompt text");

    assert_eq!(explain.state, AgentState::Idle);
    assert!(!explain.visible_idle);
    assert_eq!(
        explain.fallback_reason.as_deref(),
        Some(DEFAULT_KNOWN_AGENT_IDLE_FALLBACK)
    );
}

#[test]
fn a2_compiled_rules_are_shared_until_the_selected_manifest_is_reloaded() {
    with_manifest_dirs("a2-rule-sharing", || {
        write_local_codex(&local_manifest("idle", "first generation"));
        let first = load_manifest(Agent::Codex).unwrap();
        let same = load_manifest(Agent::Codex).unwrap();
        assert_eq!(
            first.compiled_rules.as_ptr(),
            same.compiled_rules.as_ptr(),
            "polling must retain compiled Regex search caches instead of cloning them"
        );
        write_local_codex(&local_manifest("working", "second generation"));
        let replacement = load_manifest(Agent::Codex).unwrap();
        assert_ne!(
            first.compiled_rules.as_ptr(),
            replacement.compiled_rules.as_ptr()
        );
        let second = load_manifest(Agent::Codex).unwrap();
        assert_eq!(
            replacement.compiled_rules.as_ptr(),
            second.compiled_rules.as_ptr()
        );

        let readers = (0..4)
            .map(|_| {
                let retained = first.clone();
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        let result = evaluate_loaded_manifest(
                            Agent::Codex,
                            DetectionInput {
                                screen: "first generation",
                                unwrapped_tail: None,
                                osc_title: "",
                                osc_progress: "",
                            },
                            retained.clone(),
                            false,
                        );
                        assert_eq!(result.state, AgentState::Idle);
                        assert!(result.matched_rule.is_some());
                    }
                })
            })
            .collect::<Vec<_>>();
        let current = evaluate_loaded_manifest(
            Agent::Codex,
            DetectionInput {
                screen: "second generation",
                unwrapped_tail: None,
                osc_title: "",
                osc_progress: "",
            },
            replacement,
            false,
        );
        assert_eq!(current.state, AgentState::Working);
        for reader in readers {
            reader.join().unwrap();
        }
    });
}

#[test]
fn rule_semantics_apply_gates_priority_and_line_regex() {
    with_manifest_dirs("rule-semantics", || {
        write_local_codex(&rules_manifest(
            r#"
[[rules]]
id = "low_contains"
state = "idle"
priority = 1
contains = ["match"]

[[rules]]
id = "high_nested_gates"
state = "working"
priority = 10
contains = ["match"]
all = [
  { any = [{ regex = ["w[io]n"] }, { contains = ["fallback"] }] },
]
not = [
  { contains = ["blocked"] },
]

[[rules]]
id = "line_regex"
state = "blocked"
priority = 20
line_regex = ["^exact line$"]
"#,
        ));

        let high = explain(Agent::Codex, "match win");
        assert_eq!(high.state, AgentState::Working);
        assert_eq!(
            high.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("high_nested_gates")
        );

        let not_gate = explain(Agent::Codex, "match win blocked");
        assert_eq!(not_gate.state, AgentState::Idle);
        assert_eq!(
            not_gate.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("low_contains")
        );

        let line = explain(Agent::Codex, "before\nexact line\nafter");
        assert_eq!(line.state, AgentState::Blocked);
        assert_eq!(
            line.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("line_regex")
        );
    });
}

#[test]
fn remote_manifest_loads_between_local_override_and_bundled() {
    with_manifest_dirs("remote-source", || {
        write_remote_codex(&remote_manifest("9999.01.01.1", "blocked", "remote-ready"));

        let explain = explain(Agent::Codex, "remote-ready");

        assert_eq!(explain.state, AgentState::Blocked);
        assert!(matches!(
            explain.source,
            Some(ManifestSource::Remote { .. })
        ));
        assert_eq!(explain.manifest_version.as_deref(), Some("9999.01.01.1"));
        assert_eq!(
            explain.cached_remote_version.as_deref(),
            Some("9999.01.01.1")
        );
    });
}

#[test]
fn fallback_explain_preserves_active_manifest_version() {
    with_manifest_dirs("fallback-version", || {
        write_remote_codex(&remote_manifest("9999.01.01.1", "blocked", "remote-ready"));

        let explain = explain(Agent::Codex, "ordinary prompt text");

        assert_eq!(explain.state, AgentState::Idle);
        assert_eq!(
            explain.fallback_reason.as_deref(),
            Some(DEFAULT_KNOWN_AGENT_IDLE_FALLBACK)
        );
        assert_eq!(explain.manifest_version.as_deref(), Some("9999.01.01.1"));
        assert!(matches!(
            explain.source,
            Some(ManifestSource::Remote { .. })
        ));
    });
}

#[test]
fn older_cached_remote_manifest_does_not_shadow_newer_bundled_manifest() {
    with_manifest_dirs("older-remote-bundled-fallback", || {
        write_remote_codex(&remote_manifest("2026.06.10.0", "blocked", "remote-ready"));

        let explain = explain(Agent::Codex, "remote-ready");

        assert_eq!(explain.state, AgentState::Idle);
        assert!(matches!(explain.source, Some(ManifestSource::Bundled)));
        assert_eq!(
            explain.cached_remote_version.as_deref(),
            Some("2026.06.10.0")
        );
        assert!(explain
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("older than bundled")));
    });
}

#[test]
fn local_override_shadows_cached_remote_manifest() {
    with_manifest_dirs("local-shadows-remote", || {
        write_remote_codex(&remote_manifest("9999.01.01.1", "blocked", "remote-ready"));
        write_local_codex(&local_manifest("idle", "local-ready"));

        let explain = explain(Agent::Codex, "local-ready");

        assert_eq!(explain.state, AgentState::Idle);
        assert!(matches!(explain.source, Some(ManifestSource::Override(_))));
        assert!(explain.local_override_shadowing_remote);
        assert_eq!(
            explain.cached_remote_version.as_deref(),
            Some("9999.01.01.1")
        );
    });
}

#[test]
fn invalid_local_override_falls_back_to_cached_remote_manifest() {
    with_manifest_dirs("invalid-local-remote-fallback", || {
        write_remote_codex(&remote_manifest("9999.01.01.1", "blocked", "remote-ready"));
        write_local_codex("id = ");

        let explain = explain(Agent::Codex, "remote-ready");

        assert_eq!(explain.state, AgentState::Blocked);
        assert!(matches!(
            explain.source,
            Some(ManifestSource::Remote { .. })
        ));
        assert!(explain.warning.is_some());
    });
}

#[test]
fn detection_uses_cached_manifest_until_explicit_reload() {
    with_manifest_dirs("cache-boundary", || {
        write_remote_codex(&remote_manifest("9999.01.01.1", "blocked", "cached-ready"));

        let cached = explain(Agent::Codex, "cached-ready");
        assert_eq!(cached.state, AgentState::Blocked);
        assert!(matches!(cached.source, Some(ManifestSource::Remote { .. })));
        assert_eq!(
            cached.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("test")
        );

        write_remote_codex_without_reload(&remote_manifest("9999.01.01.2", "working", "new-ready"));

        let unchanged = explain(Agent::Codex, "new-ready");
        assert_eq!(unchanged.state, AgentState::Idle);
        assert_eq!(
            unchanged.fallback_reason.as_deref(),
            Some(DEFAULT_KNOWN_AGENT_IDLE_FALLBACK)
        );
        assert_eq!(
            unchanged.cached_remote_version.as_deref(),
            Some("9999.01.01.1")
        );

        reload_manifests();

        let reloaded = explain(Agent::Codex, "new-ready");
        assert_eq!(reloaded.state, AgentState::Working);
        assert_eq!(
            reloaded.cached_remote_version.as_deref(),
            Some("9999.01.01.2")
        );
        assert_eq!(
            reloaded.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("test")
        );
    });
}

#[test]
fn all_bundled_manifests_parse_and_validate() {
    // Iterate the constant, not a hand-listed array: an agent added to
    // SCREEN_MANIFEST_AGENTS without a bundled manifest must fail here rather
    // than land in the cache as a silent `(agent, None)` entry.
    for agent in Agent::SCREEN_MANIFEST_AGENTS {
        assert!(
            bundled_manifest(agent).is_some(),
            "missing bundled manifest for {}",
            agent_label(agent)
        );
    }

    let codex = bundled_manifest(Agent::Codex).expect("bundled codex manifest");
    assert_eq!(
        codex.version.as_ref().map(ToString::to_string).as_deref(),
        Some("2026.12.05.1")
    );
    assert_eq!(codex.min_engine_version, Some(3));
    assert!(codex.rules.iter().any(|rule| {
        rule.id == "trust_directory"
            && rule.priority == 950
            && rule.region == "top_non_empty_lines(20)"
            && rule.visible_blocker
    }));
}

#[test]
fn devin_manifest_detects_idle_working_and_blocked_states() {
    let idle = explain(
        Agent::Devin,
        "─────────────────────────────────────────────────────\n❭ Ask Devin to build features, fix bugs, or work on\n  your code\n─────────────────────────────────────────────────────\nSWE-1.6               Context: 16k / 200k tokens (7%)",
    );
    assert_eq!(idle.state, AgentState::Idle);
    assert!(idle.visible_idle);

    let live_footer_idle = explain(
        Agent::Devin,
        "Done.\n\n────────────────────────────────────────────────── (bypass permissions on) ─\n❭\n────────────────────────────────────────────────────────────────────────────\nClaude Opus 4.6 Thinking                                    Context: 38k / 200k tokens (18%)",
    );
    assert_eq!(live_footer_idle.state, AgentState::Idle);
    assert_eq!(
        live_footer_idle
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("live_prompt_footer")
    );
    assert!(live_footer_idle.visible_idle);

    let welcome_footer_idle = explain(
        Agent::Devin,
        "⠀⠀⠀⠀⠀⣴⣾⣶⡄⠀⠀⠀⠀\n⠀⣴⣾⣶⡾⠛⠿⠟⠃⣴⣾⣶⡄  Devin CLI\n⠀⠛⠿⠟⠃⣴⣾⣶⡾⠛⠿⠟⠃  v2026.5.26-8\n⠀⣤⣶⣦⡄⠻⢿⠿⢷⣤⣶⣦⡄\n⠀⠻⢿⠿⢷⣤⣶⣦⡄⠻⢿⠿⠃  Hybrid\n⠀⠀⠀⠀⠀⠻⢿⠿⠃⠀⠀⠀⠀\n\n───────────────────────────\n❭ Ask Devin to build\n  features, fix bugs, or\n  work on your code\n───────────────────────────\nClaude Opus Looking for\n4.6 Thinkingplan mode? /\n            plan",
    );
    assert_eq!(welcome_footer_idle.state, AgentState::Idle);
    assert_eq!(
        welcome_footer_idle
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("welcome_prompt_footer")
    );
    assert!(welcome_footer_idle.visible_idle);

    let working = explain(
        Agent::Devin,
        "◔ Reading shell 91b655\n  │ Timeout: 35s\n\n⠀⡆ Running tools · 27s (esc to interrupt)\n─────────────────────────────────────────────────────\n❭ Guide Devin while it works",
    );
    assert_eq!(working.state, AgentState::Working);
    assert!(working.visible_working);

    let trust_prompt = explain(
        Agent::Devin,
        "Do you trust the authors of this directory?\nFor security, devin should not be run in directories\nwith untrusted content.\n❭ 1 Yes, trust /private/tmp/devin-hook-probe\n· 2 No, exit",
    );
    assert_eq!(trust_prompt.state, AgentState::Blocked);
    assert!(trust_prompt.visible_blocker);

    let permission_prompt = explain(
        Agent::Devin,
        "⏺ Running command\n  └ $ sleep 30\n\n❭ 1 Yes  (Approve once)\n· 2 Yes, allow `sleep` commands\n· 3 Yes, always allow `sleep` commands\n· 4 No\n↑↓ select · ↵ confirm · esc cancel",
    );
    assert_eq!(permission_prompt.state, AgentState::Blocked);
    assert!(permission_prompt.visible_blocker);
}

#[test]
fn copilot_manifest_detects_ask_user_accept_prompt_and_ignores_bare_cancel_hint() {
    // ask_user accept prompt: an esc-cancel hint AND an enter-action hint must
    // both be present for the blocker. The new `enter accept` / `esc cancel`
    // phrasings (upstream #725) now resolve to Blocked.
    let accept_prompt = explain(
        Agent::GithubCopilot,
        "Allow Copilot to run this command?\n  $ rm tmp\n> Yes\n  No\nenter accept · esc cancel",
    );
    assert_eq!(accept_prompt.state, AgentState::Blocked);
    assert!(accept_prompt.visible_blocker);
    assert_eq!(
        accept_prompt
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("selection_blocker")
    );

    let select_prompt = explain(
        Agent::GithubCopilot,
        "Pick a file to edit\n> src/main.rs\n  src/lib.rs\nenter to select · esc to cancel",
    );
    assert_eq!(select_prompt.state, AgentState::Blocked);
    assert!(select_prompt.visible_blocker);

    // A bare cancel hint with no enter-action line is the working spinner, not a
    // selection blocker — the `all` gate must require the enter-family hint too.
    let working_cancel = explain(
        Agent::GithubCopilot,
        "Thinking about your request...\nesc to cancel",
    );
    assert_eq!(working_cancel.state, AgentState::Working);
    assert!(!working_cancel.visible_blocker);
}

#[test]
fn copilot_esc_interrupt_footer_is_working() {
    // Copilot CLI v1.0.69-2 replaced the interrupt footer with `esc interrupt`
    // (upstream #1119). It is not an `esc cancel` phrasing, so before the new
    // alternative a working pane matched nothing and fell through to idle.
    let working = explain(
        Agent::GithubCopilot,
        "\u{25cf} Working on your request\n\n  esc interrupt \u{b7} ctrl+c quit",
    );
    assert_eq!(working.state, AgentState::Working);
    assert!(working.visible_working);
    assert!(!working.visible_blocker);
    assert_eq!(
        working.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("working_cancel_hint")
    );

    // No interrupt hint at all is still the idle fallback, so the alternative
    // above is what carries the working verdict.
    let done = explain(Agent::GithubCopilot, "Done. Updated 2 files.\n\n> ");
    assert_eq!(done.state, AgentState::Idle);
    assert!(!done.visible_working);
    assert!(done.matched_rule.is_none());
}

#[test]
fn maki_manifest_detects_idle_working_and_blocked_states() {
    // Maki paints a persistent one-line status bar on the bottom row: the bare
    // mode label is idle, a leading braille spinner cell is working. It sets no
    // OSC title and no OSC 9;4 progress, so these screen rules are the only
    // evidence the manifest has.
    let idle = explain(
        Agent::Maki,
        "\u{23fa} Updated src/main.rs\n\n [BUILD] gpt-5.5 \u{b7} ready \u{b7} ctrl-c quit",
    );
    assert_eq!(idle.state, AgentState::Idle);
    assert!(idle.visible_idle);
    assert_eq!(
        idle.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("status_bar_idle")
    );

    let working = explain(
        Agent::Maki,
        "\u{23fa} Reading src/main.rs\n\n \u{2839} [BUILD] gpt-5.5 \u{b7} 42s \u{b7} ctrl-c stop",
    );
    assert_eq!(working.state, AgentState::Working);
    assert!(working.visible_working);
    assert_eq!(
        working.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("status_bar_spinner_working")
    );

    // The permission panel replaces the input box above a status bar that still
    // reads idle, so the blocker has to outrank `status_bar_idle`.
    let permission_prompt = explain(
        Agent::Maki,
        "Permission Required\n\n  Run: rm -rf build\n\n  y Allow   n Deny   esc Cancel\n\n [BASH] gpt-5.5 \u{b7} waiting",
    );
    assert_eq!(permission_prompt.state, AgentState::Blocked);
    assert!(permission_prompt.visible_blocker);
    assert_eq!(
        permission_prompt
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("permission_prompt")
    );

    let plan_complete = explain(
        Agent::Maki,
        "Plan complete\n\n  1. Add the parser\n  2. Wire the CLI\n\n  space toggle parallel \u{b7} enter confirm\n\n [PLAN] gpt-5.5 \u{b7} review",
    );
    assert_eq!(plan_complete.state, AgentState::Blocked);
    assert!(plan_complete.visible_blocker);
    assert_eq!(
        plan_complete
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("plan_complete_form")
    );

    // On a narrow pane the right side of the status bar overwrites the mode
    // label, so idle falls back to the prompt chevron.
    let narrow_idle = explain(
        Agent::Maki,
        "\u{23fa} Done.\n\n\u{276f} add a test\n ctx 12k \u{b7} gpt-5.5",
    );
    assert_eq!(narrow_idle.state, AgentState::Idle);
    assert!(narrow_idle.visible_idle);
    assert_eq!(
        narrow_idle
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("prompt_box_idle")
    );

    // The same narrow pane while streaming: the chevron is still there, so the
    // two `not` gates -- the queue placeholder and a spinner row -- are what
    // keep a working pane from reading as idle.
    let narrow_streaming = explain(
        Agent::Maki,
        "\u{276f} queue another prompt\n \u{280b} working",
    );
    assert!(!narrow_streaming.visible_idle);
    assert!(narrow_streaming.matched_rule.is_none());
}

#[test]
fn antigravity_background_task_chip_is_working_without_the_tasks_hint() {
    // The `/tasks` slash-command hint left the background-task status row
    // (upstream #755), so a rule anchored on that literal stopped matching and
    // a pane waiting on background work read as idle. The chip itself is the
    // anchor now.
    let waiting = explain(
        Agent::Antigravity,
        "Wrote src/lib.rs\n\n\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n\u{2502} > Ask Antigravity \u{2502}\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}\ngemini-3-pro \u{b7} 2 tasks \u{b7} ctrl-c quit",
    );
    assert_eq!(waiting.state, AgentState::Working);
    assert!(waiting.visible_working);
    assert_eq!(
        waiting.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("background_tasks_working")
    );

    // Same footer with no chip: nothing to wait on, so nothing matches.
    let no_chip = explain(
        Agent::Antigravity,
        "Wrote src/lib.rs\n\n\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n\u{2502} > Ask Antigravity \u{2502}\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}\ngemini-3-pro \u{b7} ctrl-c quit",
    );
    assert!(!no_chip.visible_working);
    assert!(no_chip.matched_rule.is_none());

    // The rule reads `bottom_non_empty_lines(5)`, so a chip left behind in
    // scrollback above five newer lines is stale evidence and must not match.
    let stale_chip = explain(
        Agent::Antigravity,
        "gemini-3-pro \u{b7} 2 tasks \u{b7} ctrl-c quit\nRead src/a.rs\nRead src/b.rs\n\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n\u{2502} > Ask Antigravity \u{2502}\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}",
    );
    assert!(!stale_chip.visible_working);
    assert!(stale_chip.matched_rule.is_none());
}

#[test]
fn cursor_run_everything_status_is_not_an_approval_control() {
    // The approval rule's catch-all matched any line opening with `run `, so
    // Cursor's `Run Everything` status row read as a blocked approval and an
    // idle pane looked stuck (upstream #1763). The alternative now requires a
    // literal `run ... (y)` control.
    let run_everything = explain(
        Agent::Cursor,
        "Done. Updated 3 files.\n\n\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n\u{2502} > Plan, search, build \u{2502}\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}\n  Run Everything    shift+tab",
    );
    assert_eq!(run_everything.state, AgentState::Idle);
    assert!(!run_everything.visible_blocker);
    assert!(run_everything.matched_rule.is_none());

    // The control the rule is actually for still blocks, with or without the
    // selection arrow the tightened pattern makes optional. Neither screen
    // carries another `any` alternative, so this rule is what answers.
    for screen in [
        "Cursor wants to run a command\n\n  $ npm test\n\n\u{2192} Run (y)\n  Reject (n)",
        "Cursor wants to run a command\n\n  $ npm test\n\n  Run (y)\n  Reject (n)",
    ] {
        let approval = explain(Agent::Cursor, screen);
        assert_eq!(approval.state, AgentState::Blocked);
        assert!(approval.visible_blocker);
        assert_eq!(
            approval.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("approval_prompt")
        );
    }
}

#[test]
fn kiro_prompt_placeholder_is_idle_and_yields_to_the_working_banner() {
    // Kiro carried only negative idle evidence, so an idle pane fell through to
    // the fallback (upstream discussion #982). The composer placeholder is
    // positive evidence now.
    let idle = explain(
        Agent::Kiro,
        "Updated src/main.rs\n\n\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n\u{2502} > Ask a question or describe a task \u{2502}\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}\nctrl-j newline \u{b7} /copy to clipboard",
    );
    assert_eq!(idle.state, AgentState::Idle);
    assert!(idle.visible_idle);
    assert_eq!(
        idle.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("prompt_idle")
    );

    // The composer keeps that placeholder while the agent works, and the idle
    // rule outranks the working banner 200 to 100 -- so the two `not` gates are
    // the only thing keeping a busy pane from reading as idle.
    let working = explain(
        Agent::Kiro,
        "\u{25d4} Kiro is working... (esc to cancel)\n\n\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n\u{2502} > Ask a question or describe a task \u{2502}\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}\nctrl-j newline \u{b7} /copy to clipboard",
    );
    assert_eq!(working.state, AgentState::Working);
    assert!(working.visible_working);
    assert!(!working.visible_idle);
    assert_eq!(
        working.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("kiro_working_marker")
    );
}

#[test]
fn manifest_validation_rejects_unknown_fields_empty_rules_invalid_regions_and_regexes() {
    assert!(parse_manifest(
        r#"
id = "codex"

[[rules]]
id = "typo"
state = "working"
contain = ["Working"]
"#
    )
    .is_err());

    assert!(parse_manifest(
        r#"
id = "codex"

[[rules]]
id = "empty"
state = "working"
"#
    )
    .is_err());

    assert!(parse_manifest(
        r#"
id = "codex"

[[rules]]
id = "bad_region"
state = "working"
region = "after_last_promt_marker"
contains = ["Working"]
"#
    )
    .is_err());

    assert!(parse_manifest(
        r#"
id = "codex"

[[rules]]
id = "bad_regex"
state = "working"
regex = ["["]
"#
    )
    .is_err());

    assert!(parse_manifest(
        r#"
id = "codex"

[[rules]]
id = "bad_nested_regex"
state = "working"
any = [{ line_regex = ["["] }]
"#
    )
    .is_err());
}

#[test]
fn manifest_validation_keeps_skip_rules_neutral() {
    assert!(parse_manifest(
        r#"
id = "codex"

[[rules]]
id = "bad_skip_state"
state = "idle"
skip_state_update = true
contains = ["menu"]
"#
    )
    .is_err());

    assert!(parse_manifest(
        r#"
id = "codex"

[[rules]]
id = "bad_skip_visible"
state = "unknown"
skip_state_update = true
visible_blocker = true
contains = ["menu"]
"#
    )
    .is_err());
}

#[test]
fn manifest_validation_rejects_excessive_rule_count() {
    let mut manifest = String::from(
        r#"
id = "codex"
"#,
    );
    for index in 0..129 {
        manifest.push_str(&format!(
            r#"
[[rules]]
id = "rule_{index}"
state = "idle"
contains = ["ready"]
"#
        ));
    }

    assert!(parse_manifest(&manifest).is_err());
}

#[test]
fn manifest_validation_rejects_excessive_gate_depth() {
    let manifest = r#"
id = "codex"

[[rules]]
id = "deep"
state = "idle"
contains = ["ready"]
all = [
  { contains = ["1"], all = [
    { contains = ["2"], all = [
      { contains = ["3"], all = [
        { contains = ["4"], all = [
          { contains = ["5"], all = [
            { contains = ["6"], all = [
              { contains = ["7"], all = [
                { contains = ["8"], all = [
                  { contains = ["9"] },
                ] },
              ] },
            ] },
          ] },
        ] },
      ] },
    ] },
  ] },
]
"#;

    assert!(parse_manifest(manifest).is_err());
}

#[test]
fn manifest_validation_rejects_excessive_matchers() {
    let matchers = (0..33)
        .map(|index| format!(r#""m{index}""#))
        .collect::<Vec<_>>()
        .join(", ");
    let manifest = format!(
        r#"
id = "codex"

[[rules]]
id = "many"
state = "idle"
contains = [{matchers}]
"#
    );

    assert!(parse_manifest(&manifest).is_err());
}

#[test]
fn bottom_non_empty_lines_uses_bottom_occurrence_for_repeated_text() {
    let content = "marker\nold\n\nmiddle\nmarker\nnew\n";

    assert_eq!(
        region(
            DetectionInput {
                screen: content,
                unwrapped_tail: None,
                osc_title: "",
                osc_progress: "",
            },
            "bottom_non_empty_lines(2)"
        ),
        "marker\nnew\n"
    );
}

#[test]
fn bottom_logical_non_empty_lines_reads_the_unwrapped_tail() {
    // Gate-3 ARB-18C-BOTTOM-WINDOW-001: the physical snapshot splits a footer the terminal
    // soft-wrapped; the logical region reads the same window with those wraps joined.
    let wrapped = "Do you want to proceed?\nEsc to cancel · Tab to amend · ctrl+e to\n explain\n";
    let unwrapped = "Do you want to proceed?\nEsc to cancel · Tab to amend · ctrl+e to explain";

    assert_eq!(
        region(
            DetectionInput {
                screen: wrapped,
                unwrapped_tail: Some(unwrapped),
                osc_title: "",
                osc_progress: "",
            },
            "bottom_logical_non_empty_lines(1)"
        ),
        "Esc to cancel · Tab to amend · ctrl+e to explain"
    );
}

#[test]
fn bottom_logical_non_empty_lines_falls_back_to_physical_rows_without_a_tail() {
    // A caller with no terminal to ask (a remote manifest evaluated from a plain string, a shim)
    // still gets a defined region: the physical bottom window, exactly as before engine 3.
    let wrapped = "Do you want to proceed?\nEsc to cancel · Tab to amend · ctrl+e to\n explain\n";

    assert_eq!(
        region(
            DetectionInput {
                screen: wrapped,
                unwrapped_tail: None,
                osc_title: "",
                osc_progress: "",
            },
            "bottom_logical_non_empty_lines(1)"
        ),
        " explain\n"
    );
}

#[test]
fn bottom_logical_non_empty_lines_requires_a_canonical_positive_bounded_count() {
    let name = "bottom_logical_non_empty_lines";
    assert!(validate_region_name(&format!("{name}(1)")).is_ok());
    assert!(validate_region_name(&format!("{name}({})", u16::MAX)).is_ok());
    for count in ["0", "01", "+1", "65536", "999999999999999999999999"] {
        assert!(
            validate_region_name(&format!("{name}({count})")).is_err(),
            "{name} accepted invalid count {count}"
        );
    }
}

#[test]
fn bottom_logical_non_empty_lines_requires_engine_three_when_declared() {
    let manifest = r#"
id = "claude"
version = "1"
min_engine_version = 2

[[rules]]
id = "footer"
state = "blocked"
region = " bottom_logical_non_empty_lines(1) "
contains = ["esc to cancel"]
"#;

    assert!(parse_manifest(manifest).is_err());
}

#[test]
fn top_non_empty_lines_uses_top_occurrence_for_repeated_text() {
    let content = "\nmarker\nold\n\nmiddle\nmarker\nnew\n";

    assert_eq!(
        region(
            DetectionInput {
                screen: content,
                unwrapped_tail: None,
                osc_title: "",
                osc_progress: "",
            },
            "top_non_empty_lines(2)"
        ),
        "\nmarker\nold\n"
    );
}

#[test]
fn top_non_empty_lines_requires_a_canonical_positive_bounded_count() {
    let name = "top_non_empty_lines";
    assert!(validate_region_name(&format!("{name}(1)")).is_ok());
    assert!(validate_region_name(&format!("{name}({})", u16::MAX)).is_ok());
    for count in ["0", "01", "+1", "65536", "999999999999999999999999"] {
        assert!(
            validate_region_name(&format!("{name}({count})")).is_err(),
            "{name} accepted invalid count {count}"
        );
    }
}

#[test]
fn top_non_empty_lines_requires_engine_three_when_declared() {
    let manifest = r#"
id = "grok"
version = "1"
min_engine_version = 2

[[rules]]
id = "background"
state = "working"
region = " top_non_empty_lines(1) "
contains = ["active"]
"#;

    assert!(parse_manifest(manifest).is_err());
}

// ---------------------------------------------------------------------------
// OSC rule tests — exercise the new osc_title / osc_progress regions against
// the bundled Claude and Codex manifests.
// ---------------------------------------------------------------------------

fn osc_explain(
    agent: Agent,
    screen: &str,
    osc_title: &str,
    osc_progress: &str,
) -> DetectionExplain {
    explain_with_input(
        agent,
        DetectionInput {
            screen,
            unwrapped_tail: None,
            osc_title,
            osc_progress,
        },
    )
}

/// A caller that carries the soft-wrap-joined twin of the same snapshot, the way the pane does.
fn osc_explain_with_tail(
    agent: Agent,
    screen: &str,
    unwrapped_tail: &str,
    osc_title: &str,
) -> DetectionExplain {
    explain_with_input(
        agent,
        DetectionInput {
            screen,
            unwrapped_tail: Some(unwrapped_tail),
            osc_title,
            osc_progress: "",
        },
    )
}

// --- Claude OSC rules ---

#[test]
fn claude_osc_title_braille_prefix_is_working() {
    // "⠂" is U+2802, in the braille block U+2800-U+28FF
    let result = osc_explain(Agent::Claude, "", "⠂ project", "");
    assert_eq!(result.state, AgentState::Working);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_working")
    );
    assert!(result.visible_working);
}

#[test]
fn claude_osc_title_half_circle_frames_are_working() {
    // Claude Code >= 2.1.228 spins with half-circle frames (U+25D0..U+25D3) instead of Braille; without this
    // rule a working Claude reads as idle.
    for frame in ['\u{25D0}', '\u{25D3}', '\u{25D1}', '\u{25D2}'] {
        let title = format!("{frame} Initial conversation with Claude");
        let result = osc_explain(Agent::Claude, "", &title, "");
        assert_eq!(result.state, AgentState::Working, "frame {frame}");
        assert_eq!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("osc_title_working"),
            "frame {frame}"
        );
        assert!(result.visible_working, "frame {frame}");
    }
}

const CLAUDE_BUSY_TITLES: [&str; 5] = [
    "\u{25D0} Initial conversation with Claude",
    "\u{25D3} Initial conversation with Claude",
    "\u{25D1} Reading files",
    "\u{25D2} Reading files",
    "\u{280B} Thinking",
];

// Current dialogs: their hint footer is the last (or second-to-last, under a box border) non-empty line.
const CLAUDE_BASH_APPROVAL: &str = "do you want to proceed?\n\
    bash command: rm -rf /tmp/test\n\
    ❯ 1. Yes\n   2. No\n\n\
    Esc to cancel · Tab to amend · ctrl+e to explain\n";
const CLAUDE_GENERIC_PERMISSION: &str =
    "──────────\nDo you want to proceed?\n  1. Yes\n  2. No\n\nEsc to cancel · Tab to amend\n";
const CLAUDE_SELECTION_FORM: &str =
    "──────────\n  1. Yes\n  2. No\n\nEnter to select · ↑/↓ to navigate · Esc to cancel\n";
const CLAUDE_DYNAMIC_PROMPT: &str =
    "Run a dynamic workflow?\n❯ 1. Yes\n  2. No\nEnter to select · Esc to cancel\n";
const CLAUDE_BOXED_APPROVAL: &str = "╭──────────╮\n│ Bash command: ls │\n│ Do you want to proceed? │\n\
    │ ❯ 1. Yes │\n│   2. No │\n│ Esc to cancel · Tab to amend · ctrl+e to explain │\n╰──────────╯\n";
const CLAUDE_PROMPT_BOX: &str = "──────────\n❯ Ask Claude\n──────────\n";

/// Each current dialog with the 990 rule that must claim it: an unboxed footer ends the logical
/// tail itself, a boxed one is admitted only under its proven closing border.
fn claude_current_dialogs() -> [(&'static str, &'static str, &'static str); 5] {
    [
        (
            "bash approval",
            CLAUDE_BASH_APPROVAL,
            "current_approval_footer",
        ),
        (
            "generic permission",
            CLAUDE_GENERIC_PERMISSION,
            "current_approval_footer",
        ),
        (
            "selection form",
            CLAUDE_SELECTION_FORM,
            "current_approval_footer",
        ),
        (
            "dynamic prompt",
            CLAUDE_DYNAMIC_PROMPT,
            "current_approval_footer",
        ),
        (
            "boxed approval",
            CLAUDE_BOXED_APPROVAL,
            "current_approval_boxed",
        ),
    ]
}

#[test]
fn claude_current_dialog_outranks_a_retained_busy_title() {
    // Gate-3 ARB-4FDA-OSC-PRECEDENCE-001 / ARB-EE13-OSC-FRESHNESS-001: Claude keeps its busy spinner title
    // while an approval, permission or selection dialog waits for the user (upstream issue #3467). A dialog
    // that is CURRENT — its hint footer is at the bottom of the buffer — must win over that title.
    for (label, screen, expected_rule) in claude_current_dialogs() {
        for title in CLAUDE_BUSY_TITLES {
            let result = osc_explain(Agent::Claude, screen, title, "");
            assert_eq!(result.state, AgentState::Blocked, "{label} / {title}");
            assert_eq!(
                result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
                Some(expected_rule),
                "{label} / {title}"
            );
            assert!(result.visible_blocker, "{label} / {title}");
            assert!(!result.visible_working, "{label} / {title}");
        }
        // Control: with a static title the same dialog is Blocked too.
        let result = osc_explain(Agent::Claude, screen, "\u{2733} Claude", "");
        assert_eq!(result.state, AgentState::Blocked, "{label} static");
        assert!(result.visible_blocker, "{label} static");
    }
}

#[test]
fn claude_answered_dialog_followed_by_work_is_working() {
    // The inverse failure: once the dialog was answered and work continued below it, the same text must no
    // longer block an active spinner (freshness, not just priority).
    for (label, screen, _) in claude_current_dialogs() {
        // No later divider or prompt box on purpose: only freshness (the footer is no longer at the bottom)
        // may release the blocker; a suffix selector such as after_last_horizontal_rule still sees the footer.
        let answered = format!("{screen}Selected: yes\nReading src/main.rs\n");
        for title in ["\u{25D0} Reading files", "\u{280B} Reading files"] {
            let result = osc_explain(Agent::Claude, &answered, title, "");
            assert_eq!(result.state, AgentState::Working, "{label} / {title}");
            assert_eq!(
                result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
                Some("osc_title_working"),
                "{label} / {title}"
            );
            assert!(result.visible_working, "{label} / {title}");
            assert!(!result.visible_blocker, "{label} / {title}");
        }
    }
}

#[test]
fn claude_answered_dialog_followed_by_one_work_row_is_working() {
    // Gate-3 ARB-18C-BOTTOM-WINDOW-001, direction 1: an unconditional two-row physical suffix keeps an
    // ANSWERED footer inside the window when exactly one row of work follows it, so the dialog kept
    // reporting Blocked after the user answered it.
    for (label, screen, _) in claude_current_dialogs() {
        let answered = format!("{screen}Reading src/main.rs\n");
        for title in CLAUDE_BUSY_TITLES {
            let result = osc_explain(Agent::Claude, &answered, title, "");
            assert_eq!(result.state, AgentState::Working, "{label} / {title}");
            assert_eq!(
                result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
                Some("osc_title_working"),
                "{label} / {title}"
            );
            assert!(result.visible_working, "{label} / {title}");
            assert!(!result.visible_blocker, "{label} / {title}");
        }
    }
}

#[test]
fn claude_wrapped_current_footer_is_blocked_from_the_logical_tail() {
    // The pane hands the engine both snapshots of one window. The physical one splits the footer in
    // a narrow pane — only the logical one proves the dialog is still current.
    let wrapped_unboxed = "Do you want to proceed?\n❯ 1. Yes\n  2. No\n\
        Esc to cancel · Tab to amend · ctrl+e to\n explain\n";
    let logical_unboxed = "Do you want to proceed?\n❯ 1. Yes\n  2. No\n\
        Esc to cancel · Tab to amend · ctrl+e to explain";
    let wrapped_boxed = "│ Do you want to proceed? │\n│ ❯ 1. Yes │\n\
        │ Esc to cancel · Tab to amend · ctrl+e\nto explain │\n╰──────────────\n────────╯\n";
    let logical_boxed = "│ Do you want to proceed? │\n│ ❯ 1. Yes │\n\
        │ Esc to cancel · Tab to amend · ctrl+e to explain │\n╰──────────────────────╯";

    for (label, wrapped, logical, expected_rule) in [
        (
            "unboxed",
            wrapped_unboxed,
            logical_unboxed,
            "current_approval_footer",
        ),
        (
            "boxed",
            wrapped_boxed,
            logical_boxed,
            "current_approval_boxed",
        ),
    ] {
        for title in CLAUDE_BUSY_TITLES {
            let result = osc_explain_with_tail(Agent::Claude, wrapped, logical, title);
            assert_eq!(result.state, AgentState::Blocked, "{label} / {title}");
            assert_eq!(
                result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
                Some(expected_rule),
                "{label} / {title}"
            );
            assert!(result.visible_blocker, "{label} / {title}");
        }

        // Answered: one work row below the same wrapped dialog releases the blocker.
        let answered_logical = format!("{logical}\nReading src/main.rs");
        let answered_wrapped = format!("{wrapped}Reading src/main.rs\n");
        let result = osc_explain_with_tail(
            Agent::Claude,
            &answered_wrapped,
            &answered_logical,
            CLAUDE_BUSY_TITLES[0],
        );
        assert_eq!(result.state, AgentState::Working, "{label} answered");
        assert_eq!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("osc_title_working"),
            "{label} answered"
        );
    }
}

#[test]
fn claude_boxed_approval_needs_the_footer_row_inside_the_box() {
    // Gate-3 ARB-18C structural variant (msg_ff224e77924eac1e / msg_805b00322058ccfa): this rule
    // admits the second-to-last logical line, so it must prove BOTH rows are the box — the footer
    // row carries the side borders and the closing border ends the region. A hint paired with any
    // border-SHAPED last line, or a half-drawn row with one border only, is not a boxed dialog.
    let bar = "\u{2500}".repeat(10);
    let unboxed_footer = format!("Esc to cancel \u{B7} Tab to amend\n\u{2570}{bar}\u{256F}");
    let boxed_footer =
        format!("\u{2502} Esc to cancel \u{B7} Tab to amend \u{2502}\n\u{2570}{bar}\u{256F}");
    let half_drawn_footer =
        format!("\u{2502} Esc to cancel \u{B7} Tab to amend\n\u{2570}{bar}\u{256F}");
    let wrapped_boxed_logical = "\u{2502} Do you want to proceed? \u{2502}\n\u{2502} \u{276F} 1. Yes \u{2502}\n\
        \u{2502} Esc to cancel \u{B7} Tab to amend \u{B7} ctrl+e to explain \u{2502}\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256F}";

    for (label, screen, expected_state, expected_rule) in [
        (
            "unboxed footer above a border-shaped row",
            unboxed_footer.as_str(),
            AgentState::Working,
            "osc_title_working",
        ),
        (
            "footer row inside the box",
            boxed_footer.as_str(),
            AgentState::Blocked,
            "current_approval_boxed",
        ),
        (
            "footer row with a left border only",
            half_drawn_footer.as_str(),
            AgentState::Working,
            "osc_title_working",
        ),
        (
            "wrapped boxed dialog, logical form",
            wrapped_boxed_logical,
            AgentState::Blocked,
            "current_approval_boxed",
        ),
    ] {
        for title in CLAUDE_BUSY_TITLES {
            let result = osc_explain(Agent::Claude, screen, title, "");
            assert_eq!(result.state, expected_state, "{label} / {title}");
            assert_eq!(
                result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
                Some(expected_rule),
                "{label} / {title}"
            );
            if expected_state == AgentState::Blocked {
                assert!(result.visible_blocker, "{label} / {title}");
                assert!(!result.visible_working, "{label} / {title}");
            } else {
                assert!(result.visible_working, "{label} / {title}");
                assert!(!result.visible_blocker, "{label} / {title}");
            }
        }
    }
}

#[test]
fn claude_historical_dialog_above_a_later_divider_is_working() {
    for (label, screen, _) in claude_current_dialogs() {
        let historical = format!("{screen}\n──────────\nReading src/main.rs\n{CLAUDE_PROMPT_BOX}");
        let result = osc_explain(Agent::Claude, &historical, "\u{25D0} Reading files", "");
        assert_eq!(result.state, AgentState::Working, "{label}");
        assert_eq!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("osc_title_working"),
            "{label}"
        );
    }
}

#[test]
fn claude_btw_overlay_is_working_under_a_static_title() {
    // upstream a47bc3e0 (refs #1366): Claude stops spinning its title while the /btw overlay is open, so the
    // pane read the retained static title as idle even though the turn was still running. The overlay itself
    // is the evidence, so it must beat that title.
    let overlay = "/btw the tests are flaky on CI\n\
        Claude will see this after the current turn\n\n\
        Esc to close\n";
    for title in ["", "\u{2733} Claude"] {
        let result = osc_explain(Agent::Claude, overlay, title, "");
        assert_eq!(result.state, AgentState::Working, "title {title:?}");
        assert_eq!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("btw_overlay_working"),
            "title {title:?}"
        );
        assert!(result.visible_working, "title {title:?}");
    }

    // Both line patterns are load-bearing: neither half of the overlay claims the pane on its own.
    for (label, partial) in [
        (
            "no footer",
            "/btw the tests are flaky on CI\nClaude will see this after the current turn\n",
        ),
        (
            "no command",
            "Claude will see this after the current turn\n\nEsc to close\n",
        ),
    ] {
        let result = osc_explain(Agent::Claude, partial, "\u{2733} Claude", "");
        assert_eq!(result.state, AgentState::Idle, "{label}");
        assert_ne!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("btw_overlay_working"),
            "{label}"
        );
    }
}

#[test]
fn claude_confirmation_after_a_rule_is_blocked_through_both_grammar_branches() {
    // upstream 4473e391 (refs #2268): the newer confirmation prints "Enter to confirm" with no option list and
    // no navigate hint, so a mandatory "Enter to select" left a blocked Claude reading as idle. Both branches
    // must claim a footer that has scrolled out of the current-dialog window but is still the last thing
    // printed after the divider.
    let trailing = "  ⏵⏵ accept edits on (shift+tab to cycle)\n";
    for (label, dialog) in [
        (
            "option list",
            "──────\nWhich file should I edit?\n\
             ❯ 1. src/main.rs\n  2. src/lib.rs\n\n\
             Enter to select · ↑/↓ to navigate · Esc to cancel\n",
        ),
        (
            "bare confirmation",
            "──────\nContinue with the plan?\n\
             Enter to confirm · Esc to cancel\n",
        ),
    ] {
        let screen = format!("{dialog}{trailing}");
        let result = osc_explain(Agent::Claude, &screen, "", "");
        assert_eq!(result.state, AgentState::Blocked, "{label}");
        assert_eq!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("live_blocked_form"),
            "{label}"
        );
        assert!(result.visible_blocker, "{label}");
    }
}

#[test]
fn claude_selection_hint_without_a_navigate_hint_is_not_a_blocked_form() {
    // Loosening the mandatory gate to "Esc to cancel" alone must not turn every remnant into a blocker: the
    // option-list branch still requires an explicit navigate hint, because after_last_horizontal_rule is a
    // suffix selector that matches stale scrollback as readily as a live form.
    let stale = "──────\nSelected: 1. Yes\n\
        Enter to select · Esc to cancel\nReading src/main.rs\n";
    let result = osc_explain(Agent::Claude, stale, "", "");
    assert_ne!(
        result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("live_blocked_form")
    );
    assert_ne!(result.state, AgentState::Blocked);
    assert!(!result.visible_blocker);

    // Control: the same remnant with a navigate hint restored is a live form again.
    let live = "──────\nSelected: 1. Yes\n\
        Enter to select · ↑/↓ to navigate · Esc to cancel\nReading src/main.rs\n";
    let result = osc_explain(Agent::Claude, live, "", "");
    assert_eq!(result.state, AgentState::Blocked);
    assert_eq!(
        result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("live_blocked_form")
    );
    assert!(result.visible_blocker);
}

#[test]
fn claude_btw_overlay_loses_to_a_blocked_form_and_beats_the_prompt_box() {
    // 955 re-seats upstream's 975 inside the fork's compressed band, so both upstream relations have to hold
    // here: a genuinely blocked form (960) still wins, and the idle prompt box (950) still loses.
    let blocked = "──────\n/btw the tests are flaky on CI\n\
        Enter to confirm · Esc to cancel\nEsc to close\n";
    let result = osc_explain(Agent::Claude, blocked, "", "");
    assert!(
        result
            .evaluated_rules
            .iter()
            .any(|rule| rule.id == "btw_overlay_working" && rule.matched),
        "the fixture must exercise btw_overlay_working: {:?}",
        result
            .evaluated_rules
            .iter()
            .map(|rule| (rule.id.as_str(), rule.matched))
            .collect::<Vec<_>>()
    );
    assert_eq!(result.state, AgentState::Blocked);
    assert_eq!(
        result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("live_blocked_form")
    );
    assert!(result.visible_blocker && !result.visible_working);

    let idle_box = format!("/btw the tests are flaky on CI\nEsc to close\n{CLAUDE_PROMPT_BOX}");
    let result = osc_explain(Agent::Claude, &idle_box, "", "");
    assert!(
        result
            .evaluated_rules
            .iter()
            .any(|rule| rule.id == "live_prompt_box" && rule.matched),
        "the fixture must exercise live_prompt_box: {:?}",
        result
            .evaluated_rules
            .iter()
            .map(|rule| (rule.id.as_str(), rule.matched))
            .collect::<Vec<_>>()
    );
    assert_eq!(result.state, AgentState::Working);
    assert_eq!(
        result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("btw_overlay_working")
    );
    assert!(result.visible_working && !result.visible_idle);
}

#[test]
fn claude_busy_title_outranks_a_matched_idle_prompt_box() {
    // Gate-3 ARB-EE13-PROMPT-TEST-001: a REAL two-border prompt box must match live_prompt_box (proved from
    // evaluated_rules) and still lose to the busy title; with a static title the same box is Idle.
    let busy = osc_explain(
        Agent::Claude,
        CLAUDE_PROMPT_BOX,
        "\u{25D0} Reading files",
        "",
    );
    assert!(
        busy.evaluated_rules
            .iter()
            .any(|rule| rule.id == "live_prompt_box" && rule.matched),
        "the fixture must exercise live_prompt_box: {:?}",
        busy.evaluated_rules
            .iter()
            .map(|rule| (rule.id.as_str(), rule.matched))
            .collect::<Vec<_>>()
    );
    assert_eq!(busy.state, AgentState::Working);
    assert_eq!(
        busy.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("osc_title_working")
    );
    assert!(busy.visible_working && !busy.visible_idle);
    let idle = osc_explain(Agent::Claude, CLAUDE_PROMPT_BOX, "\u{2733} Claude", "");
    assert_eq!(idle.state, AgentState::Idle);
    assert_eq!(
        idle.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("live_prompt_box")
    );
    assert!(idle.visible_idle);
}

#[test]
fn claude_stale_dynamic_workflow_text_does_not_override_a_busy_title() {
    // Codex Gate-2 on 7b5639f: `dynamic_workflow_prompt` matches the whole recent screen, so a historical
    // "Run a dynamic workflow?" left in scrollback must stay below an active spinner, while a dynamic
    // workflow prompt without a busy title is still Blocked through that broad fallback.
    let stale = "Earlier prompt: Run a dynamic workflow?\nEsc to cancel\n\nSelected: yes\n\n\
        ──────────\nReading src/main.rs\n──────────\n❯ Ask Claude\n──────────\n";
    let result = osc_explain(Agent::Claude, stale, "\u{25D0} Reading files", "");
    assert_eq!(result.state, AgentState::Working);
    assert_eq!(
        result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("osc_title_working")
    );
    // A bare "Esc to cancel" footer without a second hint is not a current dialog for the bounded rule;
    // the broad fallback still classifies the prompt as Blocked when no busy title is present.
    let current = "Run a dynamic workflow?\n  1. Yes\n  2. No\nEsc to cancel\n";
    let result = osc_explain(Agent::Claude, current, "", "");
    assert_eq!(result.state, AgentState::Blocked);
    assert_eq!(
        result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("dynamic_workflow_prompt")
    );
    assert!(result.visible_blocker);
}

#[test]
fn claude_osc_title_adjacent_code_points_are_not_busy_frames() {
    // The frame class is exactly U+25D0..U+25D3 followed by a space.
    for title in ["\u{25CF} Claude", "\u{25D4} Claude", "\u{25D0}Claude"] {
        let result = osc_explain(Agent::Claude, "", title, "");
        assert_ne!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("osc_title_working"),
            "title {title}"
        );
        assert!(!result.visible_working, "title {title}");
    }
}

#[test]
fn claude_osc_title_static_prefix_is_idle() {
    // "✳" is U+2733, static prefix when Claude is not working
    let result = osc_explain(Agent::Claude, "", "✳ Claude Code", "");
    assert_eq!(result.state, AgentState::Idle);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_idle")
    );
    assert!(result.visible_idle);
}

#[test]
fn claude_osc_progress_4_3_alone_does_not_force_working() {
    // Claude leaves progress stuck at 4;3 while waiting for permission, so
    // 4;3 must not be a working signal on its own. With no other evidence it
    // falls back to idle; blocked screen rules can win when present.
    let result = osc_explain(Agent::Claude, "", "", "4;3;");
    assert_eq!(result.state, AgentState::Idle);
    assert_eq!(
        result.fallback_reason.as_deref(),
        Some(DEFAULT_KNOWN_AGENT_IDLE_FALLBACK)
    );
    assert!(!result.visible_working);
}

#[test]
fn claude_blocker_screen_outranks_stale_osc_progress() {
    // Regression: progress 4;3 persists during permission prompts. The
    // blocked form on screen must win because no rule treats 4;3 as working.
    let blocker_screen =
        "──────────\n  1. Yes\n  2. No\n\nEnter to select · ↑/↓ to navigate · Esc to cancel\n";
    let result = osc_explain(Agent::Claude, blocker_screen, "✳ Task title", "4;3;");
    assert_eq!(result.state, AgentState::Blocked);
    assert!(result.visible_blocker);
}

#[test]
fn claude_osc_progress_4_0_is_idle() {
    let result = osc_explain(Agent::Claude, "", "", "4;0;");
    assert_eq!(result.state, AgentState::Idle);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_progress_idle")
    );
}

#[test]
fn claude_blocker_screen_outranks_osc_idle_title() {
    // When the OSC title shows ✳ (idle) but the screen has a bash permission
    // prompt, the blocked rule at priority 850 beats osc_title_idle at 250.
    let blocker_screen = "do you want to proceed?\n\
        bash command: rm -rf /tmp/test\n\
        ❯ 1. Yes\n   2. No\n\n\
        Esc to cancel · Tab to amend · ctrl+e to explain\n";
    let result = osc_explain(Agent::Claude, blocker_screen, "✳ Claude Code", "");
    assert_eq!(result.state, AgentState::Blocked);
    assert!(result.visible_blocker);
}

#[test]
fn claude_empty_osc_empty_screen_is_idle_fallback() {
    // No OSC data, no matching screen rule → fallback idle (unchanged V3 behavior)
    let result = osc_explain(Agent::Claude, "", "", "");
    assert_eq!(result.state, AgentState::Idle);
    assert_eq!(
        result.fallback_reason.as_deref(),
        Some(DEFAULT_KNOWN_AGENT_IDLE_FALLBACK)
    );
    assert!(!result.visible_idle);
}

// --- Codex OSC rules ---

#[test]
fn codex_osc_title_braille_spinner_is_working() {
    // "⠋" is U+280B, in the braille block
    let result = osc_explain(Agent::Codex, "", "⠋ llm-proxy", "");
    assert_eq!(result.state, AgentState::Working);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_working")
    );
    assert!(result.visible_working);
}

#[test]
fn codex_osc_title_spinner_away_from_the_title_start_is_working() {
    // Fork-only. Upstream `4800ff54` unanchored the spinner class because Codex
    // moved the braille cell off the front of the title, but shipped no test for
    // it. Under the old `^[\x{2800}-\x{28FF}] ` regex neither the working rule
    // nor `osc_title_idle`'s `not` gate matched these titles, so a working pane
    // reported Idle.
    for title in ["llm-proxy \u{2838}", "codex \u{2839} llm-proxy"] {
        let result = osc_explain(Agent::Codex, "", title, "");
        assert_eq!(result.state, AgentState::Working, "title {title:?}");
        assert_eq!(
            result.matched_rule.as_ref().map(|r| r.id.as_str()),
            Some("osc_title_working"),
            "title {title:?}"
        );
        assert!(result.visible_working, "title {title:?}");
    }

    // The class is an explicit frame list, not the whole braille block, and it
    // still needs a space or an edge on both sides: a braille cell welded into a
    // word is not a spinner.
    let not_a_spinner = osc_explain(Agent::Codex, "", "llm\u{280b}proxy", "");
    assert_eq!(not_a_spinner.state, AgentState::Idle);
    assert_eq!(
        not_a_spinner.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_idle")
    );
}

#[test]
fn codex_osc_title_action_required_is_blocked() {
    let result = osc_explain(Agent::Codex, "", "[ . ] Action Required | llm-proxy", "");
    assert_eq!(result.state, AgentState::Blocked);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_blocked")
    );
    assert!(result.visible_blocker);
}

#[test]
fn codex_osc_title_plain_is_idle() {
    let result = osc_explain(Agent::Codex, "", "llm-proxy", "");
    assert_eq!(result.state, AgentState::Idle);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_idle")
    );
    assert!(result.visible_idle);
}

#[test]
fn codex_trust_directory_is_a_bounded_visible_blocker() {
    let prompt = "> You are in /tmp/project\n\nDo you trust the contents of this directory?\n";
    let blocked = osc_explain(Agent::Codex, prompt, "project", "");
    assert_eq!(blocked.state, AgentState::Blocked);
    assert_eq!(
        blocked.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("trust_directory")
    );
    assert!(blocked.visible_blocker);

    for near_miss in [
        "You are in /tmp/project\nDo you trust the contents of this directory?\n",
        "> You are in /tmp/project\nDo you trust this directory?\n",
    ] {
        let result = osc_explain(Agent::Codex, near_miss, "project", "");
        assert_ne!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("trust_directory"),
            "near miss matched: {near_miss:?}"
        );
    }

    let mut outside_window = String::new();
    for line in 0..20 {
        outside_window.push_str(&format!("line {line}\n"));
    }
    outside_window.push_str(prompt);
    let outside = osc_explain(Agent::Codex, &outside_window, "project", "");
    assert_ne!(
        outside.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("trust_directory")
    );

    let working = osc_explain(Agent::Codex, prompt, "⠸ project", "");
    assert_eq!(working.state, AgentState::Working);
    assert_eq!(
        working.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("osc_title_working")
    );
}

#[test]
fn codex_background_terminal_screen_does_not_override_osc_idle() {
    // Background terminal tasks can be long-lived helpers such as dev servers.
    // They should not make Codex look busy once the foreground turn is idle.
    let screen = "background terminal running · /ps to view · /stop to close\n";
    let result = osc_explain(Agent::Codex, screen, "llm-proxy", "");
    assert_eq!(result.state, AgentState::Idle);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_idle")
    );
    assert!(result.visible_idle);
}

#[test]
fn codex_screen_working_fallback_handles_static_osc_title() {
    let screen = "• I’ll run it and wait for completion.\n\n\
        ◦ Working (1m 16s • esc to interrupt) · 1 background…\n\n\
        › Use /skills to list available skills\n\n\
        gpt-5.6-sol default · /work\n";
    let result = osc_explain(Agent::Codex, screen, "project", "");

    assert_eq!(result.state, AgentState::Working);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("screen_working_fallback")
    );
    assert!(result.visible_working);
}

#[test]
fn codex_osc_working_remains_preferred_over_screen_fallback() {
    let screen = "• Working (4s • esc to interrupt)\n\n\
        › Use /skills to list available skills\n\n\
        gpt-5.6-sol default · /work\n";
    let result = osc_explain(Agent::Codex, screen, "⠸ project", "");

    assert_eq!(result.state, AgentState::Working);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_working")
    );
    assert!(result.visible_working);
}

#[test]
fn codex_screen_blocker_outranks_working_fallback() {
    let screen = "• Working (4s • esc to interrupt)\n\
        › 1. Yes, proceed\n\
        Press enter to confirm or esc to cancel\n";
    let result = osc_explain(Agent::Codex, screen, "project", "");

    assert_eq!(result.state, AgentState::Blocked);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("live_strong_blocker")
    );
    assert!(result.visible_blocker);
    assert!(!result.visible_working);
}

#[test]
fn codex_current_prompt_keeps_weak_text_from_overriding_working_fallback() {
    let screen = "• Working (4s • esc to interrupt)\n\
        do you want to continue? [y/n]\n\
        › Use /skills to list available skills\n";
    let result = osc_explain(Agent::Codex, screen, "project", "");

    assert_eq!(result.state, AgentState::Working);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("screen_working_fallback")
    );
    assert!(result.visible_working);
}

#[test]
fn codex_transcript_viewer_outranks_working_fallback() {
    let screen = "• Working (4s • esc to interrupt)\n\
        › transcript\n\
        ↑/↓ to scroll · pgup/pgdn to move · home/end to jump · q to quit · esc to edit prev\n";
    let result = osc_explain(Agent::Codex, screen, "project", "");

    assert_eq!(result.state, AgentState::Unknown);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("transcript_viewer")
    );
    assert!(result.skip_state_update);
    assert!(!result.visible_working);
}

#[test]
fn codex_screen_working_fallback_ignores_stale_and_prompt_text() {
    let screens = [
        "◦ Working (1m 16s • esc to interrupt)\n\
         ■ Conversation interrupted\n\
         › Use /skills to list available skills\n\
         gpt-5.6-sol default · /work\n",
        "› Explain the text ◦ Working (1m 16s • esc to interrupt)\n\
         gpt-5.6-sol default · /work\n",
        "  ◦ Working (1m 16s • esc to interrupt)\n\
         › Use /skills to list available skills\n\
         gpt-5.6-sol default · /work\n",
    ];

    for screen in screens {
        let result = osc_explain(Agent::Codex, screen, "project", "");
        assert_eq!(result.state, AgentState::Idle);
        assert_eq!(
            result.matched_rule.as_ref().map(|r| r.id.as_str()),
            Some("osc_title_idle")
        );
        assert!(result.visible_idle);
        assert!(!result.visible_working);
    }
}

#[test]
fn codex_screen_working_fallback_ignores_interrupted_short_terminal() {
    let screen = "◦ Working (1m 16s • esc to interrupt)\n\
        ■ Conversation interrupted\n\
        ›\n";
    let result = osc_explain(Agent::Codex, screen, "project", "");

    assert_eq!(result.state, AgentState::Idle);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_idle")
    );
    assert!(result.visible_idle);
    assert!(!result.visible_working);
}

#[test]
fn codex_osc_working_beats_weak_blocker_screen() {
    // A stale [y/n] on screen triggers weak_blocker at priority 600, but an
    // active braille spinner in the OSC title is priority 1050 — OSC wins.
    let screen = "do you want to continue? [y/n]\n";
    let result = osc_explain(Agent::Codex, screen, "⠋ llm-proxy", "");
    assert_eq!(result.state, AgentState::Working);
    assert_eq!(
        result.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_working")
    );
}

// --- Amp OSC + status-footer rules ---

#[test]
fn amp_manifest_detects_osc_states_and_the_status_footer() {
    // Fork-only. Upstream `b03f033d` added all four rules below without a test.
    // Amp's title carries the turn state, and its status footer is the only
    // evidence when the title is static.
    let blocked = osc_explain(
        Agent::Amp,
        "",
        "Plugin confirmation needed - amp - zynk",
        "",
    );
    assert_eq!(blocked.state, AgentState::Blocked);
    assert_eq!(
        blocked.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_plugin_confirmation_blocked")
    );
    assert!(blocked.visible_blocker);
    assert!(!blocked.visible_idle);

    // A braille spinner outranks the idle title, and the idle rule's `not` gate
    // keeps it quiet even though the title still carries " - amp - ".
    let working_title = osc_explain(Agent::Amp, "", "\u{2802} - amp - zynk", "");
    assert_eq!(working_title.state, AgentState::Working);
    assert_eq!(
        working_title.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_working")
    );
    assert!(working_title.visible_working);

    // Static title, working footer: `status_footer_working` (200) is the only
    // working evidence and it must beat `osc_title_idle` (50).
    for verb in ["thinking", "streaming", "running tools", "waiting"] {
        let screen = format!("  \u{2570} \u{2838} {verb} \u{2500}\u{2500}\u{2500}\n");
        let result = osc_explain(Agent::Amp, &screen, " - amp - zynk", "");
        assert_eq!(result.state, AgentState::Working, "verb {verb:?}");
        assert_eq!(
            result.matched_rule.as_ref().map(|r| r.id.as_str()),
            Some("status_footer_working"),
            "verb {verb:?}"
        );
        assert!(result.visible_working, "verb {verb:?}");
    }

    // Static title, no footer: idle.
    let idle = osc_explain(Agent::Amp, "ready\n", " - amp - zynk", "");
    assert_eq!(idle.state, AgentState::Idle);
    assert_eq!(
        idle.matched_rule.as_ref().map(|r| r.id.as_str()),
        Some("osc_title_idle")
    );
    assert!(idle.visible_idle);

    // The footer is bounded to the bottom five non-empty lines, so a footer
    // stranded above newer output is stale scrollback, not a live turn.
    let stale = osc_explain(
        Agent::Amp,
        "  \u{2570} \u{2838} thinking \u{2500}\u{2500}\u{2500}\none\ntwo\nthree\nfour\nfive\n",
        " - amp - zynk",
        "",
    );
    assert_eq!(stale.state, AgentState::Idle);
    assert!(!stale.visible_working);
}

// --- Grok OSC + screen chrome rules ---

#[test]
fn grok_option_dialog_and_footer_hints_are_blocked() {
    // Fork-only. Upstream `b04c6496` and `b42c6e66` rebuilt Grok detection
    // without tests. The gutter option list is the strongest screen blocker;
    // the two footer-hint rules are what answer when it is not drawn.
    let dialog = explain(
        Agent::Grok,
        "Grok wants to run npm test\n\n\u{2503}  1 (\u{25cf}) Yes, proceed\n\u{2503}  2 (\u{25cb}) No, reject\n\n1/3:select \u{2502} Ctrl+o:yolo \u{2502} Ctrl+c:cancel",
    );
    assert_eq!(dialog.state, AgentState::Blocked);
    assert_eq!(
        dialog.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("option_dialog_blocked")
    );
    assert!(dialog.visible_blocker);

    // Without the gutter list the permission footer is the only evidence, and
    // it carries the blocker on its own.
    let permission_footer = explain(
        Agent::Grok,
        "Grok wants to run npm test\n\n1/3:select \u{2502} Ctrl+o:yolo \u{2502} Ctrl+c:cancel",
    );
    assert_eq!(permission_footer.state, AgentState::Blocked);
    assert_eq!(
        permission_footer
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("permission_hints_blocked")
    );
    assert!(permission_footer.visible_blocker);

    // The ask-user-question dialog swaps the footer for its own hints. Note
    // `Esc:unselect` does not contain the `:select` needle above, so the two
    // footer rules cannot answer for each other.
    let question_footer = explain(
        Agent::Grok,
        "Which module should I edit?\n\nEsc:unselect \u{2502} Tab:scrollback \u{2502} Shift+x:dismiss",
    );
    assert_eq!(question_footer.state, AgentState::Blocked);
    assert_eq!(
        question_footer
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("question_dialog_hints_blocked")
    );
    assert!(question_footer.visible_blocker);

    // Both footer rules read `bottom_non_empty_lines(2)`, so a footer left
    // behind above newer output is stale scrollback, not a live prompt.
    let stale = explain(
        Agent::Grok,
        "1/3:select \u{2502} Ctrl+o:yolo \u{2502} Ctrl+c:cancel\nApproved.\nWrote src/lib.rs",
    );
    assert!(!stale.visible_blocker);
    assert!(stale.matched_rule.is_none());
}

#[test]
fn grok_spinner_status_and_cancel_hints_are_working() {
    // The live status line is anchored on the trailing `[stop]` chip, not on a
    // bare spinner glyph.
    let status_line = explain(
        Agent::Grok,
        "\u{2827} Waiting on subagent\u{2026} 2.8s   13s \u{21e3}29.7k [stop]",
    );
    assert_eq!(status_line.state, AgentState::Working);
    assert_eq!(
        status_line
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("spinner_status_working")
    );
    assert!(status_line.visible_working);

    // Grok keeps the shortcuts hint in the footer through a whole turn and
    // only adds `Esc:cancel`, so this rule and `prompt_hints_idle`'s `not`
    // gate are the same boundary read from both sides.
    let cancel_footer = explain(
        Agent::Grok,
        "Thinking\u{2026}\n\nEsc:cancel \u{2502} Ctrl+.:shortcuts",
    );
    assert_eq!(cancel_footer.state, AgentState::Working);
    assert_eq!(
        cancel_footer
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("esc_cancel_hints_working")
    );
    assert!(cancel_footer.visible_working);
    assert!(!cancel_footer.visible_idle);

    // `b04c6496` narrowed the braille class to U+2801-U+28FF. The blank cell
    // U+2800 that the startup splash paints its logo with is no longer a
    // spinner frame, so a splash row cannot read as a running tool.
    let live_tool = explain(Agent::Grok, "\u{2839} Read src/lib.rs");
    assert_eq!(live_tool.state, AgentState::Working);
    assert_eq!(
        live_tool.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("waiting_tool_working")
    );
    assert!(live_tool.visible_working);

    let blank_braille = explain(Agent::Grok, "\u{2800} Read src/lib.rs");
    assert!(!blank_braille.visible_working);
    assert!(blank_braille.matched_rule.is_none());
}

#[test]
fn grok_prompt_hints_are_idle_only_without_a_cancel_hint() {
    let idle = explain(Agent::Grok, "Done. Updated 2 files.\n\nCtrl+.:shortcuts");
    assert_eq!(idle.state, AgentState::Idle);
    assert_eq!(
        idle.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("prompt_hints_idle")
    );
    assert!(idle.visible_idle);

    // The same shortcuts hint next to a cancel hint is a running turn. The
    // `not` gate is the only thing keeping it out of the idle verdict.
    let cancelable = explain(
        Agent::Grok,
        "Running npm test\n\nCtrl+c:cancel \u{2502} Ctrl+.:shortcuts",
    );
    assert!(!cancelable.visible_idle);
    assert!(cancelable.matched_rule.is_none());
}

#[test]
fn grok_osc_title_and_progress_carry_the_turn_state() {
    // `b42c6e66`: Grok Build 0.2.101 emits OSC 0 titles and OSC 9;4 progress.
    for title in ["grok", "zynk - grok"] {
        let idle = osc_explain(Agent::Grok, "", title, "");
        assert_eq!(idle.state, AgentState::Idle, "title {title:?}");
        assert_eq!(
            idle.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("osc_title_idle"),
            "title {title:?}"
        );
        assert!(idle.visible_idle, "title {title:?}");
    }

    // A spinner in the title drops `osc_title_idle` through its braille `not`
    // gate, and the catch-all below it answers instead.
    let working_title = osc_explain(Agent::Grok, "", "\u{2827} zynk - grok", "");
    assert_eq!(working_title.state, AgentState::Working);
    assert_eq!(
        working_title
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("osc_title_working")
    );
    assert!(working_title.visible_working);

    // The `Action Required` prefix blinks while the terminal is unfocused, and
    // the blink-on title still ends in ` - grok`. Only the 1300 seat keeps the
    // idle title rule from answering for a permission prompt.
    let blocked_title = osc_explain(Agent::Grok, "", "\u{26a0} Action Required - grok", "");
    assert_eq!(blocked_title.state, AgentState::Blocked);
    assert_eq!(
        blocked_title
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("osc_title_blocked")
    );
    assert!(blocked_title.visible_blocker);

    let busy_progress = osc_explain(Agent::Grok, "", "", "4;1;-1");
    assert_eq!(busy_progress.state, AgentState::Working);
    assert_eq!(
        busy_progress
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("osc_progress_working")
    );
    assert!(busy_progress.visible_working);

    let done_progress = osc_explain(Agent::Grok, "", "", "4;0;0");
    assert_eq!(done_progress.state, AgentState::Idle);
    assert_eq!(
        done_progress
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("osc_progress_idle")
    );
    assert!(done_progress.visible_idle);

    // Both progress rules are fully anchored, so any other payload is not
    // evidence either way.
    let other_progress = osc_explain(Agent::Grok, "", "", "4;3;50");
    assert!(other_progress.matched_rule.is_none());
    assert!(!other_progress.visible_working);
    assert!(!other_progress.visible_idle);
}

#[test]
fn grok_screen_blockers_outrank_the_generic_non_idle_title() {
    // `b42c6e66` re-seated every screen blocker into the 1180-1200 band
    // because its new `osc_title_working` (1000) matches any title that is not
    // a known idle one. At the old priorities -- 320, 310, 305 and 300 -- a
    // permission prompt under a custom title would have reported working.
    for (screen, rule_id) in [
        (
            "\u{2503}  1 (\u{25cf}) Yes, proceed\n\u{2503}  2 (\u{25cb}) No, reject",
            "option_dialog_blocked",
        ),
        (
            "Grok wants to run npm test\n\n1/3:select \u{2502} Ctrl+o:yolo \u{2502} Ctrl+c:cancel",
            "permission_hints_blocked",
        ),
        (
            "Which module should I edit?\n\nEsc:unselect \u{2502} Tab:scrollback \u{2502} Shift+x:dismiss",
            "question_dialog_hints_blocked",
        ),
        // Pre-0.2.x scope selector, kept for older Grok Build releases.
        (
            "Yes, proceed\nNo, reject\n\n\u{2190}/\u{2192}:scope",
            "permission_scope_selector",
        ),
    ] {
        let result = osc_explain(Agent::Grok, screen, "running npm test", "");
        assert_eq!(result.state, AgentState::Blocked, "rule {rule_id}");
        assert_eq!(
            result.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some(rule_id),
            "rule {rule_id}"
        );
        assert!(result.visible_blocker, "rule {rule_id}");
        assert!(!result.visible_working, "rule {rule_id}");
    }
}

#[test]
fn grok_background_work_chip_is_working_from_the_pinned_top_row() {
    // `99760f77`: Grok clears both OSC signals while background work runs, so
    // the animated task-count chip in the first non-empty row of pinned
    // chrome is the only remaining evidence -- which is what the engine-3
    // `top_non_empty_lines(1)` region exists to address.
    let running = explain(
        Agent::Grok,
        "\u{2e2c} 2 \u{2502} grok 0.2.101\n\nWrote src/lib.rs\n",
    );
    assert_eq!(running.state, AgentState::Working);
    assert_eq!(
        running.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("background_work_chip_working")
    );
    assert!(running.visible_working);

    // The count is the chip: zero running tasks is not background work.
    let zero = explain(
        Agent::Grok,
        "\u{2e2c} 0 \u{2502} grok 0.2.101\n\nWrote src/lib.rs\n",
    );
    assert!(!zero.visible_working);
    assert!(zero.matched_rule.is_none());

    // The region is the first non-empty row only, so the same chip one row
    // lower is ordinary output rather than pinned chrome.
    let below = explain(
        Agent::Grok,
        "grok 0.2.101\n\u{2e2c} 2 \u{2502} background\n",
    );
    assert!(!below.visible_working);
    assert!(below.matched_rule.is_none());
}

// --- Qwen OSC title + localized screen rules ---

#[test]
fn qwen_osc_title_states_outrank_the_always_visible_composer() {
    // Qwen keeps its composer on screen while it answers, so `composer_idle`
    // matches during a turn too. The status-prefixed titles are the primary
    // signal precisely because they are locale-independent and outrank it.
    const COMPOSER: &str = "Wrote src/main.rs\n\n> Type your message or @path/to/file";

    let idle = explain(Agent::Qwen, COMPOSER);
    assert_eq!(idle.state, AgentState::Idle);
    assert!(idle.visible_idle);
    assert_eq!(
        idle.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("composer_idle")
    );

    // U+25D0 is the working prefix, U+2733 the blocked one; both tolerate the
    // text-presentation selector U+FE0E that some terminals append.
    let working = osc_explain(Agent::Qwen, COMPOSER, "\u{25d0} qwen \u{2013} zynk", "");
    assert_eq!(working.state, AgentState::Working);
    assert!(working.visible_working);
    assert_eq!(
        working.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("osc_title_working")
    );

    let blocked = osc_explain(
        Agent::Qwen,
        COMPOSER,
        "\u{2733}\u{fe0e} qwen \u{2013} zynk",
        "",
    );
    assert_eq!(blocked.state, AgentState::Blocked);
    assert!(blocked.visible_blocker);
    assert_eq!(
        blocked.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("osc_title_blocked")
    );
}

#[test]
fn qwen_confirmation_wait_is_blocked_in_every_shipped_locale() {
    // `ui.showStatusInTitle` is off by default, so the screen fallback still
    // has to carry the confirmation wait. Qwen localizes that phrase, so the
    // spinner row is the structural anchor and the phrase list is the gate.
    for phrase in [
        "Waiting for user confirmation...",
        "\u{7b49}\u{5f85}\u{7528}\u{6237}\u{786e}\u{8ba4}...",
        "\u{30e6}\u{30fc}\u{30b6}\u{30fc}\u{306e}\u{78ba}\u{8a8d}\u{3092}\u{5f85}\u{3063}\u{3066}\u{3044}\u{307e}\u{3059}...",
    ] {
        let screen = [
            "Applying the patch\n\n  \u{280f} ",
            phrase,
            "\n\n> Type your message",
        ]
        .concat();
        let waiting = explain(Agent::Qwen, &screen);
        assert_eq!(waiting.state, AgentState::Blocked, "phrase {phrase:?}");
        assert!(waiting.visible_blocker);
        assert_eq!(
            waiting.matched_rule.as_ref().map(|rule| rule.id.as_str()),
            Some("waiting_for_confirmation")
        );
    }

    // The spinner row alone is any streaming status line, not a confirmation.
    let streaming = explain(
        Agent::Qwen,
        "Applying the patch\n\n  \u{280f} Reading src/main.rs...\n\n> Type your message",
    );
    assert!(!streaming.visible_blocker);
    assert_eq!(
        streaming.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("composer_idle")
    );
}

#[test]
fn qwen_option_list_with_a_navigation_hint_is_blocked() {
    // Both rows are required: a checkbox-or-plain numbered option under the
    // cursor, and the arrow-key hint that says the list is awaiting a choice.
    let dialog = explain(
        Agent::Qwen,
        "Apply this change?\n\n  \u{276f} [\u{2713}] 1. Yes\n    [ ] 2. No\n\n  \u{2191}/\u{2193} : navigate  Enter : select",
    );
    assert_eq!(dialog.state, AgentState::Blocked);
    assert!(dialog.visible_blocker);
    assert_eq!(
        dialog.matched_rule.as_ref().map(|rule| rule.id.as_str()),
        Some("question_dialog")
    );

    // A numbered list with no navigation hint is ordinary transcript text.
    let listing = explain(
        Agent::Qwen,
        "Plan\n\n  \u{276f} 1. Add the parser\n  2. Wire the CLI\n",
    );
    assert!(!listing.visible_blocker);
    assert!(listing.matched_rule.is_none());
}

#[test]
fn qwen_working_footer_requires_the_elapsed_time() {
    // The footer reads `(<elapsed> <middle dot> esc to cancel)`. Anchoring on
    // the elapsed time keeps a bare cancel hint -- which Qwen also paints on
    // dialogs -- from reading as an active turn.
    let spinner_footer = explain(
        Agent::Qwen,
        "Reading src/main.rs\n\n\u{280b} Thinking (12s \u{b7} esc to cancel)\n",
    );
    assert_eq!(spinner_footer.state, AgentState::Working);
    assert!(spinner_footer.visible_working);
    assert_eq!(
        spinner_footer
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("cancel_hint_working")
    );

    // On a narrow pane the spinner and the label are dropped and only the
    // timer row survives.
    let narrow_footer = explain(
        Agent::Qwen,
        "Reading src/main.rs\n\n(1m 20s \u{b7} esc to cancel)\n",
    );
    assert_eq!(narrow_footer.state, AgentState::Working);
    assert!(narrow_footer.visible_working);
    assert_eq!(
        narrow_footer
            .matched_rule
            .as_ref()
            .map(|rule| rule.id.as_str()),
        Some("narrow_cancel_hint_working")
    );

    let bare_hint = explain(Agent::Qwen, "Reading src/main.rs\n\n(esc to cancel)\n");
    assert!(!bare_hint.visible_working);
    assert!(bare_hint.matched_rule.is_none());
}
