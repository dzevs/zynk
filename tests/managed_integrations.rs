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

    fn command(&self) -> Command {
        let binary = std::env::var_os("NEXTEST_BIN_EXE_zynk")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_zynk").into());
        let mut command = Command::new(binary);
        command
            .env("HOME", self.path(""))
            .env("ZYNK_V4_CONFIG", self.path("config.toml"))
            .env("ZYNK_V4_STATE", self.path("v4"))
            .env("ZYNK_V4_SOCKET", self.path("v4/api.sock"))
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

fn group(command: &str) -> Value {
    json!({"hooks": [{"type": "command", "command": command, "timeout": 10}]})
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
    assert_eq!(stale["integrations"]["codex"]["hook"], "stale");
    f.ok(&["integration", "install", "codex"]);
    let installed = f.json(&["integration", "status", "--json"]);
    assert_eq!(installed["integrations"]["codex"]["skill"], "installed");
    assert_eq!(installed["integrations"]["codex"]["hook"], "installed");
    let path = ".agents/skills/zynk-v4/SKILL.md";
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
fn g2_m8_agent_profile_overrides_are_used_by_status_and_install() {
    let f = Fixture::new();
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
        assert!(
            f.path(&format!("agents/{name}/skills/zynk-v4/SKILL.md"))
                .is_file(),
            "custom {name} profile was ignored"
        );
    }
    let status = scoped()
        .args(["integration", "status", "--json"])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(f.path("agents/codex/hooks.json").is_file());
    assert!(!f.path(".codex").exists() && !f.path(".agents").exists());
    assert_eq!(value["integrations"]["codex"]["hook"], "installed");
    assert_eq!(value["integrations"]["pi"]["skill"], "installed");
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
fn g2_m10_hook_edit_reports_documented_json_normalisation() {
    let f = Fixture::new();
    f.write(
        ".codex/hooks.json",
        b"{\"hooks\":{\"SessionStart\":[]},\"unknown\": 123}",
    );
    let result = f.json(&["integration", "install", "codex"]);
    assert_eq!(
        result["hook_change"]["json_format"], "normalized",
        "hook edit did not disclose normalization"
    );
    let value: Value =
        serde_json::from_slice(&fs::read(f.path(".codex/hooks.json")).unwrap()).unwrap();
    assert_eq!(value["unknown"], 123);
}

#[test]
fn g3_r6_lossy_numeric_values_refuse_before_writing() {
    for number in ["18446744073709551617", "0.12345678901234567890123456789"] {
        let f = Fixture::new();
        let before = format!("{{\"hooks\":{{\"SessionStart\":[]}},\"unrelated\":{number}}}");
        f.write(".codex/hooks.json", &before);
        let output = f.run(&["integration", "install", "codex"]);
        assert_eq!(
            fs::read(f.path(".codex/hooks.json")).unwrap(),
            before.as_bytes(),
            "precision-losing edit modified hooks.json for {number}"
        );
        assert!(!f.path("v4/integration-backups").exists());
        assert!(!f.path(".agents").exists());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(value["code"], "integration_conflict");
        assert!(value["message"].as_str().unwrap().contains("manual"));
    }
}

#[test]
fn g3_r6_safe_numbers_survive_normalization_and_duplicate_keys_refuse() {
    let f = Fixture::new();
    f.write(
        ".codex/hooks.json",
        br#"{"hooks":{},"keep":[18446744073709551615,1.25,"quoted: 1e50"]}"#,
    );
    f.ok(&["integration", "install", "codex"]);
    let got = fs::read_to_string(f.path(".codex/hooks.json")).unwrap();
    assert!(got.contains("18446744073709551615") && got.contains("1.25"));
    assert!(got.contains("quoted: 1e50"));
    let duplicate = br#"{"hooks":{},"nested":{"key":1,"key":2}}"#;
    f.write(".codex/hooks.json", duplicate);
    let output = f.run(&["integration", "install", "codex"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "duplicate keys would be lost by normalization"
    );
    assert_eq!(fs::read(f.path(".codex/hooks.json")).unwrap(), duplicate);
}

#[test]
fn g2_m11_uninstall_has_no_empty_managed_skill_or_session_start() {
    let f = Fixture::new();
    f.ok(&["integration", "install", "codex"]);
    f.ok(&["integration", "uninstall", "codex"]);
    assert!(
        !f.path(".agents/skills/zynk-v4").exists(),
        "empty managed skill directory was left behind"
    );
    let hooks = f.path(".codex/hooks.json");
    if hooks.exists() {
        let value: Value = serde_json::from_slice(&fs::read(hooks).unwrap()).unwrap();
        assert!(value.pointer("/hooks/SessionStart").is_none());
    }
}

#[test]
fn g2_m11_partial_install_discloses_the_committed_hook_and_preserves_the_failed_skill() {
    let f = Fixture::new();
    let dir = f.path(".agents/skills/zynk-v4");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let output = f.run(&["integration", "install", "codex"]);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(output.status.code(), Some(1));
    let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(failure["message"]
        .as_str()
        .unwrap()
        .contains("partial integration edit: Codex hook change committed"));
    assert!(f.path(".codex/hooks.json").exists());
    assert!(!dir.join("SKILL.md").exists());
    f.ok(&["integration", "uninstall", "codex"]);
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
    for key in ["ZYNK_V4_STATE", "XDG_STATE_HOME"] {
        let output = f
            .command()
            .env_remove("ZYNK_V4_STATE")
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
    f.write(".codex/skills/zynk-v4/SKILL.md", "legacy path sentinel");
    let missing = f.ok(&["skill", "status", "--json"]);
    let missing: Value = serde_json::from_str(&missing).unwrap();
    assert_eq!(missing["integrations"]["codex"]["skill"], "missing");
    for (agent, dir) in [
        ("claude", ".claude/skills"),
        ("codex", ".agents/skills"),
        ("pi", ".pi/agent/skills"),
    ] {
        f.ok(&["skill", "install", agent]);
        f.ok(&["skill", "install", agent]);
        let path = f.path(&format!("{dir}/zynk-v4/SKILL.md"));
        let stub = fs::read_to_string(&path).unwrap();
        assert!(stub.contains("name: zynk-v4"));
        assert!(stub.contains(" --skill"));
        assert!(!stub.contains("send TARGET"));
        assert_eq!(
            f.json(&["skill", "status", "--json"])["integrations"][agent]["skill"],
            "installed",
        );
        f.ok(&["integration", "uninstall", agent]);
        assert!(!path.exists());
    }
    let guide = f.ok(&["--skill"]);
    assert!(guide.contains(env!("CARGO_PKG_VERSION")));
    assert!(guide.contains("zynk send"));
    for instruction in [
        "codex --no-daemon",
        "daemon_auto_start = false",
        "Unix socket on Linux",
        "Mach lookup on macOS",
        "Keep the sandbox enabled",
    ] {
        assert!(
            guide.contains(instruction),
            "missing guide text: {instruction}"
        );
    }
    assert!(!f.path(".codex/hooks.json").exists());
    assert!(!f.path("v4/api.sock").exists());
    assert_eq!(
        fs::read_to_string(f.path(".codex/skills/zynk-v4/SKILL.md")).unwrap(),
        "legacy path sentinel",
    );
}

#[test]
fn m2_managed_hook_append_and_removal_preserve_neighbor_groups() {
    let f = Fixture::new();
    let path = ".codex/hooks.json";
    let before = json!({"hooks": {"SessionStart": [group("/v3"), group("/rex")],
        "Stop":[group("/existing-stop")]}, "extra": {"retain":true}});
    let original = serde_json::to_vec_pretty(&before).unwrap();
    f.write(path, &original);
    let trust_path = f.path(".codex/config.toml");
    symlink(f.path("unreadable-policy"), &trust_path).unwrap();
    f.ok(&["integration", "install", "codex"]);
    f.ok(&["integration", "install", "codex"]);
    let after: Value = serde_json::from_slice(&fs::read(f.path(path)).unwrap()).unwrap();
    let start = after["hooks"]["SessionStart"].as_array().unwrap();
    assert_eq!(start.len(), 3);
    assert_eq!(
        start[..2],
        *before["hooks"]["SessionStart"].as_array().unwrap()
    );
    assert_eq!(start[2]["hooks"][0]["timeout"], 10);
    let command = start[2]["hooks"][0]["command"].as_str().unwrap();
    assert!(command.contains("__internal codex-session-start"));
    assert!(command.contains(f.path("v4/api.sock").to_str().unwrap()));
    let installed = f.json(&["integration", "status", "--json"]);
    assert_eq!(installed["integrations"]["codex"]["hook"], "installed");
    assert_eq!(installed["integrations"]["codex"]["trust"], "unknown");
    assert!(installed["integrations"]["codex"]["trust_fix"]
        .as_str()
        .unwrap()
        .contains("/hooks"));
    assert_eq!(installed["integrations"]["pi"]["hook"], "not_required");
    assert_eq!(installed["integrations"]["claude"]["hook"], "not_required");
    let mut changed = after;
    changed["hooks"]["Stop"]
        .as_array_mut()
        .unwrap()
        .push(group("/new-stop"));
    f.write(path, serde_json::to_vec(&changed).unwrap());
    f.ok(&["integration", "uninstall", "codex"]);
    let remaining: Value = serde_json::from_slice(&fs::read(f.path(path)).unwrap()).unwrap();
    changed["hooks"]["SessionStart"]
        .as_array_mut()
        .unwrap()
        .pop();
    assert_eq!(remaining, changed);
    assert!(trust_path.is_symlink());
    assert!(!f.path("v4/api.sock").exists());
    assert!(fs::read_dir(f.path("v4/integration-backups"))
        .unwrap()
        .any(|file| { fs::read(file.unwrap().path()).unwrap() == original }));
}

#[test]
fn m2_managed_removal_refuses_modified_or_position_sensitive_assets() {
    let f = Fixture::new();
    let path = ".codex/hooks.json";
    f.write(
        path,
        serde_json::to_vec(&json!({"hooks": {"SessionStart": [group("/rex")]}})).unwrap(),
    );
    f.ok(&["integration", "install", "codex"]);
    let owned = fs::read(f.path(path)).unwrap();
    let mut other: Value = serde_json::from_slice(&owned).unwrap();
    other["hooks"]["SessionStart"]
        .as_array_mut()
        .unwrap()
        .push(group("/new-hook"));
    let changed = serde_json::to_vec(&other).unwrap();
    f.write(path, &changed);
    assert!(!f
        .run(&["integration", "uninstall", "codex"])
        .status
        .success());
    assert_eq!(fs::read(f.path(path)).unwrap(), changed);
    assert!(f.path(".agents/skills/zynk-v4/SKILL.md").is_file());
    f.write(path, owned);
    f.write(".agents/skills/zynk-v4/SKILL.md", "user-edited");
    assert_eq!(
        f.json(&["integration", "status", "--json"])["integrations"]["codex"]["skill"],
        "modified",
    );
    assert!(!f.run(&["integration", "install", "codex"]).status.success());
    assert!(!f
        .run(&["integration", "uninstall", "codex"])
        .status
        .success());
    assert_eq!(
        fs::read(f.path(".agents/skills/zynk-v4/SKILL.md")).unwrap(),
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
    assert_eq!(value["integrations"]["codex"]["hook"], "missing");
    assert_eq!(value["integrations"]["codex"]["trust"], "unknown");
    assert_eq!(value["integrations"]["pi"]["hook"], "not_required");
    let output = f.run(&["status"]);
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("codex: skill missing, hook missing, trust unknown"));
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
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(!f.path("v4").exists());
}
