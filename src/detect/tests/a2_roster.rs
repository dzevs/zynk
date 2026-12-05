// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use super::*;

fn known(label: &str) -> Agent {
    parse_agent_label(label).unwrap_or_else(|| panic!("missing approved agent {label}"))
}

#[test]
fn a2_roster_muse_aliases_preserve_the_selected_process_argv() {
    let muse = known("muse");
    for name in [
        "muse",
        "muse-code",
        "muse-cli",
        "muse-bin-0.1.0-R708.1",
        "/opt/muse/muse-bin-0.2.1-R1215.1",
    ] {
        assert_eq!(identify_agent(name), Some(muse), "{name}");
        let mut leader = foreground_process(123, name, &[name, "--profile", "leader"]);
        leader.argv0 = Some(name.into());
        let argv = leader.argv.clone();
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![
                foreground_process(124, "muse", &["muse", "--unsafe"]),
                leader,
            ],
        };
        assert_eq!(
            identify_agent_in_job(&job).map(|(agent, _)| agent),
            Some(muse)
        );
        assert_eq!(foreground_agent_argv_from_job(&job, "muse"), argv);
    }
    for name in [
        "museum",
        "musescore",
        "muser",
        "muse-helper",
        "muse-bin",
        "muse-bin-",
        "muse-binary",
    ] {
        assert_eq!(identify_agent(name), None, "{name}");
    }
}

#[test]
fn a2_roster_letta_interactive_entrypoints_keep_the_selected_argv() {
    let letta = known("letta");
    for (name, argv) in [
        ("letta", vec!["letta", "--backend", "local"]),
        (
            "MainThread",
            vec![
                "node",
                "/opt/project/node_modules/.bin/letta",
                "--conversation",
                "conversation-1",
            ],
        ),
        (
            "node",
            vec![
                "node",
                "--no-warnings",
                "/opt/npm/node_modules/@letta-ai/letta-code/letta.js",
                "--agent",
                "agent-1",
            ],
        ),
        (
            "bun",
            vec!["bun", "/opt/npm/node_modules/@letta-ai/letta-code/letta.js"],
        ),
    ] {
        let leader = foreground_process(123, name, &argv);
        let expected = leader.argv.clone();
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![
                foreground_process(124, "letta", &["letta", "--unsafe"]),
                leader,
            ],
        };
        assert_eq!(
            identify_agent_in_job(&job).map(|(agent, _)| agent),
            Some(letta),
            "{argv:?}"
        );
        assert_eq!(foreground_agent_argv_from_job(&job, "letta"), expected);
    }
    assert_eq!(parse_agent_label("Letta Code"), Some(letta));
    assert_eq!(parse_agent_label("letta-code"), Some(letta));
}

#[test]
fn a2_roster_letta_batch_commands_and_incidental_names_stay_unknown() {
    for args in [
        vec!["--prompt", "hello"],
        vec!["-p", "hello"],
        vec!["--output-format", "json"],
        vec!["--input-format=stream-json"],
        vec!["--ephemeral"],
        vec!["--max-turns=1"],
        vec!["server"],
        vec!["--backend", "local", "server"],
        vec!["agents", "list"],
        vec!["version"],
        vec!["--version"],
        vec!["--help"],
        vec!["fix this bug"],
    ] {
        for (name, prefix) in [
            ("letta", vec!["letta"]),
            (
                "MainThread",
                vec!["node", "/opt/project/node_modules/.bin/letta"],
            ),
        ] {
            let mut argv = prefix;
            argv.extend(args.iter().copied());
            let job = crate::platform::ForegroundJob {
                process_group_id: 123,
                processes: vec![foreground_process(123, name, &argv)],
            };
            assert_eq!(identify_agent_in_job(&job), None, "{argv:?}");
            assert_eq!(foreground_agent_argv_from_job(&job, "letta"), None);
        }
    }
    for argv in [
        vec!["node", "/opt/server.js", "letta"],
        vec!["node", "-e", "letta"],
        vec!["node", "/opt/letta-code/letta/build.js"],
        vec!["letta-helper"],
    ] {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(123, "node", &argv)],
        };
        assert_eq!(identify_agent_in_job(&job), None, "{argv:?}");
    }
}

#[test]
fn a2_roster_muse_screen_controls_need_the_complete_live_pair() {
    let muse = known("muse");
    for (screen, state, skip) in [
        ("◆ Working (0s · esc to interrupt)\n────────\n⟩\n────────\ngpt-5.4 · minimal · /workspace", AgentState::Working, false),
        ("Any question\n› 1. Alpha\n2. Beta\nEnter to select · ↑/↓ to move · Tab for an optional note · Esc to interrupt\n────────\n⟩\n────────\ngpt-5.4 · minimal · /workspace", AgentState::Blocked, false),
        ("› 1. Allow this stage once\n2. Always allow in this workspace\n3. Abort\n────────\ngpt-5.4 · minimal · /workspace", AgentState::Blocked, false),
        ("› 1. Yes, proceed\n2. Yes, don't ask again this session\n3. No\n────────\ngpt-5.4 · minimal · /workspace", AgentState::Blocked, false),
        ("Do you trust this workspace?\nTrust and continue", AgentState::Blocked, false),
        ("Theme\n⟩ Default\nDynamic\n↑↓ move · enter save · esc go back", AgentState::Unknown, true),
        ("⟩ say the phrase\n◆ Yes, proceed\n────────\n⟩\n────────\ngpt-5.4 · minimal · /workspace", AgentState::Idle, false),
    ] {
        let result = manifest::explain(muse, screen);
        assert_eq!(result.state, state, "{screen}: {result:?}");
        assert_eq!(result.skip_state_update, skip, "{screen}");
    }
    let stale = format!(
        "Allow this stage once\nAlways allow in this workspace\n{}",
        "later output\n".repeat(13)
    );
    assert_eq!(manifest::explain(muse, &stale).state, AgentState::Idle);
}

#[test]
fn a2_roster_letta_screen_and_osc_ignore_completed_transcript_spinners() {
    let letta = known("letta");
    for (screen, state) in [
        ("", AgentState::Unknown),
        (
            "✻ Thinking…\nTutor is reflecting… (esc to interrupt · 2m 3s)",
            AgentState::Working,
        ),
        ("Tutor is calibrating… (interrupting)", AgentState::Working),
        ("• Run Compile\n└ Running... (1s)", AgentState::Working),
        (
            "────────\n› Try \"debug this error\"\n────────\nTutor · No model selected",
            AgentState::Idle,
        ),
        (
            "────────\n› explain this code\n────────\nTutor · No model selected",
            AgentState::Unknown,
        ),
        (
            "Run this command?\n❯ 1. Yes\n2. No\nEnter to select · Esc to cancel",
            AgentState::Blocked,
        ),
        (
            "The user asked: Run this command?\n›\n────\nTutor · No model selected",
            AgentState::Idle,
        ),
        ("✻ Thinking…\ncompleted output", AgentState::Unknown),
    ] {
        assert_eq!(manifest::explain(letta, screen).state, state, "{screen}");
    }
    for (title, progress, state) in [
        ("⠋ Tutor", "", AgentState::Working),
        ("project | ⠏ Tutor", "", AgentState::Working),
        ("[ ! ] Action Required | Tutor", "", AgentState::Blocked),
        ("[ . ] Action Required | Tutor", "", AgentState::Blocked),
        ("Tutor", "4;3;0", AgentState::Blocked),
    ] {
        assert_eq!(
            detect_agent_with_osc(Some(letta), "›", None, title, progress).state,
            state
        );
    }
    let stale = format!("Running... (1s)\n{}", "later output\n".repeat(10));
    assert_eq!(manifest::explain(letta, &stale).state, AgentState::Unknown);
}

#[test]
fn a2_roster_new_names_and_sound_settings_grant_no_hook_authority() {
    let config: crate::config::Config =
        toml::from_str("[ui.sound.agents]\nmuse = 'off'\nletta = 'off'\n").unwrap();
    for label in ["muse", "letta"] {
        let agent = known(label);
        assert_eq!(agent_label(agent), label);
        assert_eq!(interactive_agent_executable(agent), label);
        assert!(!config.ui.sound.allows(Some(agent)));
        assert!(!full_lifecycle_hook_authority(
            &format!("zynk:{label}"),
            label
        ));
        assert!(!session_identity_only_integration(
            &format!("zynk:{label}"),
            label
        ));
        assert!(Agent::ALL.contains(&agent));
        assert!(Agent::SCREEN_MANIFEST_AGENTS.contains(&agent));
    }
}
