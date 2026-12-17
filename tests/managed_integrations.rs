use serde_json::{json, Value};
use std::{
    fs,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{symlink, PermissionsExt},
        net::UnixListener,
    },
    process::{Command, Stdio},
    time::{Duration, Instant},
};

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self, file: &str) -> std::path::PathBuf {
        self.0.path().canonicalize().unwrap().join(file)
    }

    fn write(&self, file: &str, data: impl AsRef<[u8]>) {
        let path = self.path(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn binary() -> std::path::PathBuf {
        std::env::var_os("NEXTEST_BIN_EXE_zynk")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_zynk").into())
            .into()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(Self::binary());
        command
            .env("HOME", self.path(""))
            .env("ZYNK_CONFIG", self.path("config.toml"))
            .env("ZYNK_STATE", self.path("v4"))
            .env("ZYNK_SOCKET", self.path("v4/api.sock"))
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("PI_CODING_AGENT_DIR");
        command
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.command().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "managed CLI command should succeed: {args:?}: {} {}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.run(args).stdout).unwrap()
    }
}

#[test]
fn carrier_batch_paired_uninstall_is_discoverable_in_help() {
    let f = Fixture::new();
    for args in [&["--help"][..], &["integration", "uninstall", "--help"]] {
        let help = f.ok(args);
        assert!(
            help.lines()
                .any(|line| line.trim() == "integration uninstall codex pi"),
            "{args:?} is missing the paired uninstall"
        );
    }
}

#[test]
fn carrier_batch_stub_keeps_quoted_absolute_invocation_on_path() {
    let f = Fixture::new();
    let matching = f.path("matching");
    fs::create_dir(&matching).unwrap();
    symlink(Fixture::binary(), matching.join("zynk")).unwrap();
    let skill = f.path(".gemini/config/skills/zynk/SKILL.md");
    let install = |path: &std::path::Path| {
        let out = f
            .command()
            .env("PATH", path)
            .args(["skill", "install", "agy"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        fs::read_to_string(&skill).unwrap()
    };
    let matching_stub = install(&matching);
    assert!(
        matching_stub.contains("\n'/") && matching_stub.contains("' --skill\n"),
        "{matching_stub}"
    );
    let shadow = f.path("shadow");
    f.write("shadow/zynk", b"#!/bin/sh\nexit 0\n");
    fs::set_permissions(shadow.join("zynk"), fs::Permissions::from_mode(0o755)).unwrap();
    let absolute = install(&shadow);
    assert!(
        absolute.contains("\n'") && absolute.contains("' --skill\n"),
        "{absolute}"
    );
    assert_eq!(matching_stub, absolute);
    f.ok(&["integration", "uninstall", "agy"]);
    assert!(!skill.exists());
}

const SHARED_SKILL: &str = ".agents/skills/zynk/SKILL.md";
const LEGACY_PI_SKILL: &str = ".pi/agent/skills/zynk/SKILL.md";
const OLD_MANAGED_STUB: &str = "---\nname: zynk\ndescription: Send, reply to, and read Zynk v4 messages.\n---\n\nRun the installed binary's guide:\n\n\x60\x60\x60sh\n'/old/zynk' --skill\n\x60\x60\x60\n";

const CODEX_LEGACY_PROFILE: &str = "profile-codex";
const CODEX_LEGACY_SKILL: &str = "profile-codex/skills/zynk/SKILL.md";

fn codex_profile(f: &Fixture) -> Command {
    let mut command = f.command();
    command.env("CODEX_HOME", f.path(CODEX_LEGACY_PROFILE));
    command
}

#[test]
fn g3m_01_shared_install_retires_the_base_codex_profile_stub() {
    for agent in ["codex", "pi"] {
        let f = Fixture::new();
        // 41027404's quoted stub, pointing at the former binary.
        f.write(CODEX_LEGACY_SKILL, OLD_MANAGED_STUB);
        f.write("profile-codex/skills/zynk/notes.txt", "owned notes");
        let before = codex_profile(&f)
            .args(["integration", "status", "--json"])
            .output()
            .unwrap();
        assert!(before.status.success(), "{before:?}");
        let install = codex_profile(&f)
            .args(["skill", "install", agent])
            .output()
            .unwrap();
        assert!(install.status.success(), "{install:?}");
        assert!(f.path(SHARED_SKILL).is_file());
        assert!(
            !f.path(CODEX_LEGACY_SKILL).exists(),
            "legacy profile copy survives {agent} install"
        );
        let before: Value = serde_json::from_slice(&before.stdout).unwrap();
        assert_eq!(
            before["integrations"]["codex"]["legacy_skill"],
            json!({"path": f.path(CODEX_LEGACY_SKILL), "state": "managed"})
        );
        assert_eq!(
            fs::read(f.path("profile-codex/skills/zynk/notes.txt")).unwrap(),
            b"owned notes"
        );
    }
}

#[test]
fn g3m_01_paired_uninstall_retires_an_exact_active_codex_profile_copy() {
    let f = Fixture::new();
    f.ok(&["integration", "install", "codex"]);
    f.write(CODEX_LEGACY_SKILL, fs::read(f.path(SHARED_SKILL)).unwrap());
    f.write(LEGACY_PI_SKILL, OLD_MANAGED_STUB);
    let output = codex_profile(&f)
        .args(["integration", "uninstall", "codex", "pi"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    for path in [SHARED_SKILL, LEGACY_PI_SKILL, CODEX_LEGACY_SKILL] {
        assert!(
            !f.path(path).exists(),
            "uninstall succeeded with {path} still present"
        );
    }
}

#[test]
fn g3m_01_modified_codex_legacy_blocks_edit_and_is_reported() {
    for args in [
        &["integration", "install", "pi"][..],
        &["integration", "uninstall", "codex", "pi"],
    ] {
        let f = Fixture::new();
        f.ok(&["integration", "install", "pi"]);
        let shared = fs::read(f.path(SHARED_SKILL)).unwrap();
        let sentinel = format!("{OLD_MANAGED_STUB}\nLocal operator instructions\n");
        f.write(CODEX_LEGACY_SKILL, &sentinel);
        let edit = codex_profile(&f).args(args).output().unwrap();
        assert_eq!(edit.status.code(), Some(1), "{args:?}: {edit:?}");
        let report: Value = serde_json::from_slice(&edit.stdout).unwrap();
        assert_eq!(report["code"], "integration_conflict");
        assert!(report["message"]
            .as_str()
            .unwrap()
            .contains(f.path(CODEX_LEGACY_SKILL).to_str().unwrap()));
        assert_eq!(fs::read(f.path(SHARED_SKILL)).unwrap(), shared);
        assert_eq!(
            fs::read(f.path(CODEX_LEGACY_SKILL)).unwrap(),
            sentinel.as_bytes()
        );
        let status = codex_profile(&f)
            .args(["skill", "status", "--json"])
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(
            status["integrations"]["codex"]["legacy_skill"],
            json!({"path": f.path(CODEX_LEGACY_SKILL), "state": "modified"})
        );
    }
}

#[test]
fn g3m_01_codex_profile_alias_to_shared_is_not_a_legacy_copy() {
    let f = Fixture::new();
    let install = |profile: &str| {
        f.command()
            .env("CODEX_HOME", profile)
            .args(["integration", "install", "codex"])
            .output()
            .unwrap()
    };
    let first = install("~/.agents/.");
    assert!(first.status.success(), "{first:?}");
    let shared = f.path(SHARED_SKILL);
    assert!(
        shared.is_file(),
        "install retired the active file via the profile alias"
    );
    // Exercise the second spelling on case-insensitive filesystems.
    if f.path(".AGENTS/skills/zynk/SKILL.md").is_file() {
        let case_alias = install("~/.AGENTS");
        assert!(case_alias.status.success(), "{case_alias:?}");
        assert!(shared.is_file());
    }
    let caller = |args: &[&str]| {
        f.command()
            .env("CODEX_HOME", "~/.agents/.")
            .args(args)
            .output()
            .unwrap()
    };
    let status: Value =
        serde_json::from_slice(&caller(&["integration", "status", "--json"]).stdout).unwrap();
    assert!(status["integrations"]["codex"]
        .get("legacy_skill")
        .is_none());
    let result = caller(&["integration", "uninstall", "codex", "pi"]);
    assert!(result.status.success(), "{result:?}");
    assert!(!shared.exists());
}

#[test]
fn g3m_a1_paired_uninstall_reports_a_committed_removal_on_shared_failure() {
    let f = Fixture::new();
    f.ok(&["integration", "install", "pi"]);
    f.write(LEGACY_PI_SKILL, OLD_MANAGED_STUB);
    let shared = f.path(SHARED_SKILL);
    let legacy = f.path(LEGACY_PI_SKILL);
    let dir = shared.parent().unwrap();
    let original = fs::read(&shared).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
    let output = f.run(&["integration", "uninstall", "codex", "pi"]);
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(!legacy.exists());
    assert_eq!(fs::read(&shared).unwrap(), original);
    let outcome: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(outcome["code"], "integration_io");
    let message = outcome["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("{} removed", legacy.display())),
        "{message}"
    );
    assert!(
        message.contains(&format!(
            "shared skill at {} is installed",
            shared.display()
        )),
        "{message}"
    );
}

fn uninstall_args(agent: &str) -> Vec<&str> {
    if matches!(agent, "codex" | "pi") {
        vec!["integration", "uninstall", "codex", "pi"]
    } else {
        vec!["integration", "uninstall", agent]
    }
}

#[test]
fn b3_shared_install_retires_exact_legacy_pi_and_guards_uninstall() {
    for agent in ["codex", "pi"] {
        let f = Fixture::new();
        f.write(SHARED_SKILL, OLD_MANAGED_STUB);
        f.write(LEGACY_PI_SKILL, OLD_MANAGED_STUB);
        f.write(".pi/agent/skills/zynk/local-notes.txt", b"local notes");
        f.ok(&["skill", "install", agent]);
        assert!(
            !f.path(LEGACY_PI_SKILL).exists(),
            "legacy Pi duplicate remains"
        );
        assert!(!f.path(".codex/skills/zynk/SKILL.md").exists());
        assert_eq!(
            fs::read(f.path(".pi/agent/skills/zynk/local-notes.txt")).unwrap(),
            b"local notes"
        );
        let shared = f.path(SHARED_SKILL);
        let saved = fs::read(&shared).unwrap();
        let status = f.json(&["status", "--json"]);
        for (name, other) in [("codex", "pi"), ("pi", "codex")] {
            let row = &status["integrations"][name];
            assert_eq!(row["skill"], "installed");
            assert_eq!(row["skill_path"], json!(shared));
            assert_eq!(row["skill_shared_with"], other);
            let refusal = f.run(&["integration", "uninstall", name]);
            assert_eq!(refusal.status.code(), Some(1));
            let value: Value = serde_json::from_slice(&refusal.stdout).unwrap();
            assert_eq!(value["code"], "integration_conflict");
            let message = value["message"].as_str().unwrap();
            assert!(message.contains(shared.to_str().unwrap()), "{message}");
            assert!(
                message.contains("integration uninstall codex pi"),
                "{message}"
            );
            assert_eq!(fs::read(&shared).unwrap(), saved);
        }
        f.ok(&["integration", "uninstall", "pi", "codex"]);
        assert!(!shared.parent().unwrap().exists());
        let status = f.json(&["integration", "status", "--json"]);
        for name in ["codex", "pi"] {
            assert_eq!(status["integrations"][name]["skill"], "missing");
        }
        f.write(LEGACY_PI_SKILL, OLD_MANAGED_STUB);
        f.ok(&["integration", "uninstall", "pi"]);
        assert!(!f.path(LEGACY_PI_SKILL).exists());
        assert!(!shared.exists());
    }
}

#[test]
fn b3_modified_legacy_pi_and_private_codex_bytes_are_preserved() {
    let f = Fixture::new();
    let modified = format!("{OLD_MANAGED_STUB}\nLocal instructions\n");
    f.write(LEGACY_PI_SKILL, &modified);
    let legacy = f.path(LEGACY_PI_SKILL);
    for agent in ["codex", "pi"] {
        let output = f.run(&["integration", "install", agent]);
        assert_eq!(output.status.code(), Some(1));
        let refusal: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(refusal["code"], "integration_conflict");
        assert!(refusal["message"]
            .as_str()
            .unwrap()
            .contains(legacy.to_str().unwrap()));
        assert!(!f.path(SHARED_SKILL).exists());
    }
    let status = f.json(&["integration", "status", "--json"]);
    let row = &status["integrations"]["pi"];
    assert_eq!(row["skill_path"], json!(f.path(SHARED_SKILL)));
    assert_eq!(row["legacy_skill"]["path"], json!(legacy));
    assert_eq!(row["legacy_skill"]["state"], "modified");
    assert!(f
        .ok(&["integration", "status"])
        .contains("legacy Pi skill modified"));

    f.write(".codex/skills/zynk/SKILL.md", b"private Codex skill");
    f.write(SHARED_SKILL, OLD_MANAGED_STUB);
    let refusal = f.run(&["integration", "uninstall", "codex", "pi"]);
    assert_eq!(refusal.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&refusal.stdout).unwrap();
    assert_eq!(value["code"], "integration_conflict");
    assert_eq!(
        fs::read_to_string(f.path(SHARED_SKILL)).unwrap(),
        OLD_MANAGED_STUB
    );
    assert_eq!(fs::read_to_string(legacy).unwrap(), modified);
    assert_eq!(
        fs::read(f.path(".codex/skills/zynk/SKILL.md")).unwrap(),
        b"private Codex skill"
    );
}

#[test]
fn b3_pair_cannot_remove_a_modified_shared_skill_or_unrelated_target() {
    let f = Fixture::new();
    f.write(SHARED_SKILL, b"modified shared skill");
    f.write(".claude/skills/zynk/SKILL.md", OLD_MANAGED_STUB);
    let refusal = f.run(&["integration", "uninstall", "codex", "pi"]);
    assert_eq!(refusal.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&refusal.stdout).unwrap();
    assert_eq!(value["code"], "integration_conflict");
    for targets in [["codex", "claude"], ["pi", "pi"]] {
        let refusal = f.run(&["integration", "uninstall", targets[0], targets[1]]);
        assert!(!refusal.status.success());
    }
    assert_eq!(
        fs::read(f.path(SHARED_SKILL)).unwrap(),
        b"modified shared skill"
    );
    assert_eq!(
        fs::read_to_string(f.path(".claude/skills/zynk/SKILL.md")).unwrap(),
        OLD_MANAGED_STUB
    );
}

#[test]
fn pane_identity_integrations_are_skill_only_and_preserve_hooks() {
    let f = Fixture::new();
    let original = b"{\"hooks\": {\"SessionStart\": [\"legacy-v4\"]}, \"zynk\": \"v3\"}\n";
    f.write(".codex/hooks.json", original);
    for agent in ["claude", "codex", "pi", "agy"] {
        f.ok(&["integration", "install", agent]);
        let status = f.json(&["integration", "status", "--json"]);
        assert_eq!(status["integrations"][agent]["hook"], "not_required");
        assert_eq!(status["integrations"][agent]["skill"], "installed");
        f.ok(&uninstall_args(agent));
        assert_eq!(fs::read(f.path(".codex/hooks.json")).unwrap(), original);
    }
}

#[test]
fn pane_identity_legacy_hook_is_immediate_successful_noop() {
    let f = Fixture::new();
    let output = f.run(&["__internal", "codex-session-start"]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"{}\n");
    assert!(output.stderr.is_empty());
    assert!(!f.path("v4").exists());
}

#[test]
fn pane_identity_pi06_legacy_noop_never_connects_to_a_listening_service() {
    let f = Fixture::new();
    fs::create_dir_all(f.path("v4")).unwrap();
    fs::set_permissions(f.path("v4"), fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(f.path("v4/api.sock")).unwrap();
    fs::set_permissions(f.path("v4/api.sock"), fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = f
        .command()
        .args(["__internal", "codex-session-start"])
        .arg(f.path("v4/api.sock"))
        .arg("default")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep stdin open without any data: the legacy command must not read it.
    let stdin = child.stdin.take().unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(2) {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!("legacy command stalled: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output().unwrap();
    drop(stdin);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"{}\n");
    assert!(output.stderr.is_empty());
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "the no-op contacted the owned listening endpoint"
    );
}

#[test]
fn pane_identity_pi07_every_skill_operation_preserves_hook_bytes_and_absence() {
    for agent in ["agy", "codex"] {
        for profile in [None, Some(".codex"), Some("profiles/codex")] {
            for present in [false, true] {
                let f = Fixture::new();
                let paths = [
                    ".codex/hooks.json",
                    ".gemini/config/hooks.json",
                    "profiles/codex/hooks.json",
                ];
                let sentinel = b"{\"zynk\":\"v3\",\"legacy-v4\":true,\"user\": [1, 2]}\n";
                if present {
                    for path in paths {
                        f.write(path, sentinel);
                    }
                }
                for args in [
                    vec!["integration", "install", agent],
                    vec!["integration", "status", "--json"],
                    vec!["integration", "install", agent],
                    vec!["skill", "status", "--json"],
                    vec!["skill", "install", agent],
                    uninstall_args(agent),
                    vec!["integration", "status", "--json"],
                ] {
                    let mut command = f.command();
                    if let Some(profile) = profile {
                        command.env("CODEX_HOME", f.path(profile));
                    }
                    let output = command.args(&args).output().unwrap();
                    assert!(
                        output.status.success(),
                        "{agent} {profile:?} {args:?}: {output:?}"
                    );
                    for path in paths {
                        if present {
                            assert_eq!(
                                fs::read(f.path(path)).unwrap(),
                                sentinel,
                                "{args:?}: {path}"
                            );
                        } else {
                            assert!(!f.path(path).exists(), "{args:?} created {path}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn g2_m4_stale_assets_have_a_working_fix_and_user_edits_do_not() {
    let f = Fixture::new();
    let old = f.path("another binary's directory/zynk");
    fs::create_dir(old.parent().unwrap()).unwrap();
    fs::copy(f.command().get_program(), &old).unwrap();
    let old_install = f
        .command()
        .env("HOME", f.path(""))
        .get_envs()
        .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned())))
        .collect::<Vec<_>>();
    assert!(Command::new(&old)
        .envs(old_install)
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("PI_CODING_AGENT_DIR")
        .args(["integration", "install", "codex"])
        .output()
        .unwrap()
        .status
        .success());
    let stale = f.json(&["integration", "status", "--json"]);
    assert_eq!(
        stale["integrations"]["codex"]["skill"], "stale",
        "managed binary relocation is not a user edit"
    );
    assert_eq!(stale["integrations"]["codex"]["hook"], "not_required");
    f.ok(&["integration", "install", "codex"]);
    let installed = f.json(&["integration", "status", "--json"]);
    assert_eq!(installed["integrations"]["codex"]["skill"], "installed");
    assert_eq!(installed["integrations"]["codex"]["hook"], "not_required");
    let path = SHARED_SKILL;
    f.write(path, "user-owned adjustment");
    let changed = f.json(&["integration", "status", "--json"]);
    assert_eq!(changed["integrations"]["codex"]["skill"], "modified");
    assert!(!changed["integrations"]["codex"]["skill_fix"]
        .as_str()
        .unwrap()
        .contains("skill install"));
    assert_eq!(fs::read(f.path(path)).unwrap(), b"user-owned adjustment");
}

#[test]
fn g2_m8_explicit_profiles_use_the_supported_skill_roots() {
    let f = Fixture::new();
    let old_pi = "agents/pi/skills/zynk/SKILL.md";
    f.write(old_pi, OLD_MANAGED_STUB);
    let scoped = || {
        let mut command = f.command();
        command
            .env("CODEX_HOME", f.path("agents/codex"))
            .env("CLAUDE_CONFIG_DIR", f.path("agents/claude"))
            .env("PI_CODING_AGENT_DIR", f.path("agents/pi"));
        command
    };
    for name in ["codex", "claude", "pi"] {
        let result = scoped()
            .args(["integration", "install", name])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        let path = if name == "claude" {
            "agents/claude/skills/zynk/SKILL.md"
        } else {
            SHARED_SKILL
        };
        assert!(f.path(path).is_file(), "{path}");
    }
    let status = scoped()
        .args(["integration", "status", "--json"])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(!f.path("agents/codex/hooks.json").exists());
    assert!(!f.path(".codex").exists());
    assert!(!f.path("agents/codex/skills").exists());
    assert!(!f.path(old_pi).exists());
    assert_eq!(value["integrations"]["codex"]["hook"], "not_required");
    for name in ["codex", "pi"] {
        assert_eq!(value["integrations"][name]["skill"], "installed");
        assert_eq!(
            value["integrations"][name]["skill_path"],
            json!(f.path(SHARED_SKILL))
        );
    }
    let same_root = f
        .command()
        .env("PI_CODING_AGENT_DIR", f.path(".agents"))
        .args(["integration", "install", "pi"])
        .output()
        .unwrap();
    assert!(same_root.status.success(), "{same_root:?}");
    assert!(f.path(SHARED_SKILL).is_file());
}

#[test]
fn g2_m9_unsafe_parent_status_does_not_claim_the_daemon_is_absent() {
    let f = Fixture::new();
    let dir = f.path("v4");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let read = f.command().args(["status", "--json"]).output().unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let value: Value = serde_json::from_slice(&read.stdout).unwrap();
    assert_eq!(
        value["code"], "local_zynk_unavailable",
        "a known unsafe parent must fail socket custody"
    );
    assert!(value["running"].is_null());
    assert!(value["message"].as_str().unwrap().contains("0700"));
}

#[test]
fn g2_m11_uninstall_has_no_empty_managed_skill_or_session_start() {
    let f = Fixture::new();
    f.ok(&["integration", "install", "codex"]);
    f.ok(&["integration", "uninstall", "codex", "pi"]);
    assert!(
        !f.path(".agents/skills/zynk").exists(),
        "empty managed skill directory was left behind"
    );
    let hooks = f.path(".codex/hooks.json");
    if hooks.exists() {
        let value: Value = serde_json::from_slice(&fs::read(hooks).unwrap()).unwrap();
        assert!(value.pointer("/hooks/SessionStart").is_none());
    }
}

fn non_utf8_path(f: &Fixture) -> std::ffi::OsString {
    let mut bytes = f.path("").as_os_str().as_bytes().to_vec();
    bytes.extend_from_slice(b"/\xff");
    std::ffi::OsString::from_vec(bytes)
}

#[test]
fn g2_m12_non_utf8_home_returns_complete_status_error() {
    let f = Fixture::new();
    let result = f
        .command()
        .env("HOME", non_utf8_path(&f))
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1), "non-UTF-8 home panicked");
    let value: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["result"], "failed");
    assert_eq!(value["code"], "local_zynk_unavailable");
    assert_eq!(value["integration_error"]["code"], "integration_conflict");
}

#[test]
fn g2_delta_n3_bad_agent_profiles_do_not_hide_running_ready_status() {
    use zynk::core::{
        frame::{read_frame, write_frame},
        protocol::{Method, Request, Response, MAJOR, PROTOCOL},
        MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
    };
    let f = Fixture::new();
    let path = f.path("v4/api.sock");
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let profiles = [
        ("HOME", None),
        ("HOME", Some("relative".into())),
        ("CODEX_HOME", Some(non_utf8_path(&f))),
        ("CLAUDE_CONFIG_DIR", Some("relative".into())),
        ("PI_CODING_AGENT_DIR", Some(non_utf8_path(&f))),
    ];
    let n = profiles.len();
    let fixture = std::thread::spawn(move || {
        for _ in 0..n {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            for outcome in [
                json!({"result":"ok","command":"zynk protocol"}),
                json!({"result":"ok","command":"zynk status","running":true,"ready":true,"instance":"default"}),
            ] {
                let request: Request =
                    serde_json::from_slice(&read_frame(&mut stream, MAX_REQUEST_BYTES).unwrap())
                        .unwrap();
                assert!(matches!(request.method, Method::Hello | Method::Status));
                let reply = Response {
                    protocol: PROTOCOL.into(),
                    major: MAJOR,
                    namespace: request.namespace,
                    instance: request.instance,
                    data: outcome,
                };
                let reply = serde_json::to_vec(&reply).unwrap();
                write_frame(&mut stream, &reply, MAX_REPLY_BYTES).unwrap();
            }
        }
    });
    let results = profiles.map(|(key, path)| {
        let mut command = f.command();
        if let Some(path) = path {
            command.env(key, path);
        } else {
            command.env_remove(key);
        }
        command.args(["status", "--json"]).output().unwrap()
    });
    fixture.join().unwrap();
    for result in results {
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(
            result.status.code(),
            Some(0),
            "invalid profile hid healthy daemon status: {value}"
        );
        assert_eq!(value["result"], "ok");
        assert_eq!(value["running"], true);
        assert_eq!(value["ready"], true);
        assert_eq!(value["integration_error"]["code"], "integration_conflict");
    }
}

#[test]
fn g2_delta_n4_invalid_state_path_refuses_before_any_integration_write() {
    let f = Fixture::new();
    let path = ".codex/hooks.json";
    let before = b"{\"hooks\":{\"SessionStart\":[]},\"unrelated\":42}";
    f.write(path, before);
    for key in ["ZYNK_STATE", "XDG_STATE_HOME"] {
        let output = f
            .command()
            .env_remove("ZYNK_STATE")
            .env(key, non_utf8_path(&f))
            .args(["integration", "install", "codex"])
            .output()
            .unwrap();
        assert_eq!(
            fs::read(f.path(path)).unwrap(),
            before,
            "invalid state path changed hooks.json before refusing"
        );
        assert!(!f.path(".agents").exists());
        assert_eq!(output.status.code(), Some(1));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["result"], "failed");
        assert_eq!(value["command"], "zynk integration install");
        assert_eq!(
            value["code"], "integration_conflict",
            "invalid state path needs a typed refusal"
        );
    }
}

#[test]
fn m2_managed_skill_uses_pinned_directories_and_a_versioned_guide() {
    let f = Fixture::new();
    f.write(
        ".agents/skills/unrelated/SKILL.md",
        "unrelated skill sentinel",
    );
    let missing = f.ok(&["skill", "status", "--json"]);
    let missing: Value = serde_json::from_str(&missing).unwrap();
    assert_eq!(missing["integrations"]["codex"]["skill"], "missing");
    for (agent, dir) in [
        ("claude", ".claude/skills"),
        ("codex", ".agents/skills"),
        ("pi", ".agents/skills"),
        ("agy", ".gemini/config/skills"),
    ] {
        f.ok(&["skill", "install", agent]);
        f.ok(&["skill", "install", agent]);
        let path = f.path(&format!("{dir}/zynk/SKILL.md"));
        let stub = fs::read_to_string(&path).unwrap();
        assert!(stub.contains("name: zynk"));
        assert!(stub.contains(" --skill"));
        assert!(!stub.contains("send TARGET"));
        assert_eq!(
            f.json(&["skill", "status", "--json"])["integrations"][agent]["skill"],
            "installed",
        );
        f.ok(&uninstall_args(agent));
        assert!(!path.exists());
    }
    let guide = f.ok(&["--skill"]);
    assert!(guide.contains(env!("CARGO_PKG_VERSION")));
    assert!(guide.contains("zynk send"));
    for instruction in [
        "`zynk send TARGET [--type TYPE] [--trace ID|inherit] [--] TEXT`",
        "`zynk reply TARGET [--type TYPE] [--trace ID|inherit] [--] TEXT`",
        "Put send and reply options before the body.",
        "Unknown leading options are refused.",
        "Put `--` before text that starts with `-`.",
        "current PID, birth and UID",
        "no historical generation continuity",
        "codex --no-daemon",
        "daemon_auto_start = false",
        "incompatible feature settings",
        "Ctrl-Z followed by fg",
        "bracketed paste (2004)",
        "refuses multiline input",
        "target_bracketed_paste_required",
        "not_submitted, zero input",
        "restart agy",
        "Unix socket on Linux",
        "Mach lookup on macOS",
        "Keep the sandbox enabled",
    ] {
        assert!(
            guide.contains(instruction),
            "missing guide text: {instruction}"
        );
    }
    assert!(!guide.contains("report-time owner, verified"));
    assert!(!guide.contains("until agy is restarted"));
    assert!(!guide.contains("until you restart agy"));
    assert!(!f.path(".codex/hooks.json").exists());
    assert!(!f.path("v4/api.sock").exists());
    assert_eq!(
        fs::read_to_string(f.path(".agents/skills/unrelated/SKILL.md")).unwrap(),
        "unrelated skill sentinel",
    );
}

#[test]
fn m2_managed_removal_preserves_modified_skill_assets() {
    let f = Fixture::new();
    let path = ".codex/hooks.json";
    f.write(
        path,
        serde_json::to_vec(&json!({"hooks": {"SessionStart": [{"hooks":[{"type":"command","command":"/rex","timeout":10}]}]}})).unwrap(),
    );
    f.ok(&["integration", "install", "codex"]);
    f.ok(&["integration", "uninstall", "codex", "pi"]);
    f.ok(&["integration", "install", "codex"]);
    f.write(".agents/skills/zynk/SKILL.md", "user-edited");
    assert_eq!(
        f.json(&["integration", "status", "--json"])["integrations"]["codex"]["skill"],
        "modified",
    );
    assert!(!f.run(&["integration", "install", "codex"]).status.success());
    assert!(!f
        .run(&["integration", "uninstall", "codex", "pi"])
        .status
        .success());
    assert_eq!(
        fs::read(f.path(".agents/skills/zynk/SKILL.md")).unwrap(),
        b"user-edited"
    );

    let target = f.path("outside");
    fs::create_dir(&target).unwrap();
    symlink(&target, f.path(".claude")).unwrap();
    assert!(!f.run(&["skill", "install", "claude"]).status.success());
    assert!(!target.join("skills").exists());
}

#[test]
fn m2_managed_status_lists_integrations_even_when_the_daemon_is_down() {
    let f = Fixture::new();
    let value = f.json(&["status", "--json"]);
    assert_eq!(value["running"], false);
    assert_eq!(value["integrations"]["codex"]["skill"], "missing");
    assert_eq!(value["integrations"]["codex"]["hook"], "not_required");
    assert!(value["integrations"]["codex"].get("trust").is_none());
    assert_eq!(value["integrations"]["pi"]["hook"], "not_required");
    let output = f.run(&["status"]);
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("codex: skill missing, hook not required"));
    assert!(text.contains("claude: skill missing, hook not required"));
    assert!(!f.path("v4").exists());
}

#[test]
fn m2_codex_hook_absent_service_is_quiet_even_with_unreadable_stdin() {
    let f = Fixture::new();
    let mut child = f
        .command()
        .args(["__internal", "codex-session-start"])
        .arg(f.path("v4/api.sock"))
        .arg("default")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep the writer open until the helper exits. An absent endpoint must
    // not wait for its input at all.
    let stdin = child.stdin.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("absent service stalled the fail-open hook");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output().unwrap();
    drop(stdin);
    assert!(output.status.success(), "Codex hook should fail open");
    assert_eq!(output.stdout, b"{}\n");
    assert!(output.stderr.is_empty());
    assert!(!f.path("v4").exists());
}

#[test]
fn codex_guide_uses_bare_zynk_when_path_resolves_to_running_binary() {
    let f = Fixture::new();
    let binary = Fixture::binary().canonicalize().unwrap();
    let match_bin = f.path("match-bin");
    fs::create_dir_all(&match_bin).unwrap();
    symlink(&binary, match_bin.join("zynk")).unwrap();

    // Non-executable files and directories earlier on PATH do not shadow the
    // running binary.
    let non_exec = f.path("non-exec");
    f.write("non-exec/zynk", "#!/bin/sh\nexit 0\n");
    fs::set_permissions(non_exec.join("zynk"), fs::Permissions::from_mode(0o644)).unwrap();
    let dir_shadow = f.path("dir-shadow");
    fs::create_dir_all(dir_shadow.join("zynk")).unwrap();

    for path_env in [
        std::env::join_paths([&match_bin]).unwrap(),
        std::env::join_paths([&non_exec, &dir_shadow, &match_bin]).unwrap(),
    ] {
        let output = f
            .command()
            .env("PATH", &path_env)
            .args(["--skill"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let guide = String::from_utf8(output.stdout).unwrap();
        assert!(
            guide.contains("Use `zynk` directly for the commands below."),
            "expected bare zynk guidance for PATH={path_env:?}: {guide}"
        );
        assert!(
            !guide.contains(&binary.display().to_string()),
            "bare zynk guide must not print the absolute binary path: {guide}"
        );
        assert!(
            !guide.contains("not a v3 binary on PATH"),
            "retired v3-on-PATH wording should be removed: {guide}"
        );
        assert!(
            guide.contains(
                "`--force` types into a blocked target and its Enter can answer the dialog shown there; use it only deliberately."
            ),
            "missing Addendum 1 --force sentence: {guide}"
        );
    }
}

#[test]
fn codex_guide_prints_absolute_path_when_path_differs_or_is_absent() {
    let f = Fixture::new();
    let binary = Fixture::binary().canonicalize().unwrap();
    let match_bin = f.path("match-bin");
    fs::create_dir_all(&match_bin).unwrap();
    symlink(&binary, match_bin.join("zynk")).unwrap();

    let other_bin = f.path("other-bin");
    f.write("other-bin/zynk", "#!/bin/sh\nexit 0\n");
    fs::set_permissions(other_bin.join("zynk"), fs::Permissions::from_mode(0o755)).unwrap();

    let empty_bin = f.path("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();

    let expected = format!(
        "Use '{}' wherever `zynk` appears below.",
        binary.display().to_string().replace('\'', "'\"'\"'")
    );

    for path_env in [
        Some(std::env::join_paths([&other_bin, &match_bin]).unwrap()),
        Some(std::env::join_paths([&empty_bin]).unwrap()),
        None,
    ] {
        let mut command = f.command();
        match &path_env {
            Some(value) => {
                command.env("PATH", value);
            }
            None => {
                command.env_remove("PATH");
            }
        }
        let output = command.args(["--skill"]).output().unwrap();
        assert!(output.status.success());
        let guide = String::from_utf8(output.stdout).unwrap();
        assert!(
            guide.contains(&expected),
            "expected absolute path guidance ({expected}) for PATH={path_env:?}: {guide}"
        );
        assert!(
            !guide.contains("Use `zynk` directly"),
            "mismatched/absent PATH must not advise bare zynk: {guide}"
        );
        assert!(
            !guide.contains("not a v3 binary on PATH"),
            "retired v3-on-PATH wording should be removed: {guide}"
        );
        assert!(
            guide.contains(
                "`--force` types into a blocked target and its Enter can answer the dialog shown there; use it only deliberately."
            ),
            "missing Addendum 1 --force sentence: {guide}"
        );
    }
}
