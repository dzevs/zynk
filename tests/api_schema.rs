mod support;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct OfflineCli {
    base: PathBuf,
}

impl OfflineCli {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = support::test_root().join(format!("schema-{}-{stamp}", std::process::id()));
        fs::create_dir(&base).unwrap();
        Self { base }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_zynk"))
            .args(args)
            .env_clear()
            .env("HOME", self.base.join("home"))
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .env("XDG_DATA_HOME", self.base.join("data"))
            .env("XDG_CACHE_HOME", self.base.join("cache"))
            .env("XDG_RUNTIME_DIR", self.base.join("runtime"))
            .env("ZYNK_HOME", self.base.join("db"))
            .env("ZYNK_SQLITE_HOME", self.base.join("sqlite"))
            .env("ZYNK_SOCKET_PATH", self.base.join("runtime/s.sock"))
            .env("ZYNK_CLIENT_SOCKET_PATH", self.base.join("runtime/c.sock"))
            .current_dir(&self.base)
            .output()
            .unwrap()
    }

    fn assert_no_runtime_created(&self) {
        for name in ["home", "config", "data", "cache", "runtime", "db", "sqlite"] {
            assert!(!self.base.join(name).exists(), "offline CLI created {name}");
        }
    }
}

impl Drop for OfflineCli {
    fn drop(&mut self) {
        support::cleanup_test_base(&self.base);
    }
}

#[test]
fn a2_cli_explain_file_read_errors_are_structured_and_offline() {
    let cli = OfflineCli::new();
    fs::write(cli.base.join("invalid-utf8.txt"), [0xff]).unwrap();
    fs::create_dir(cli.base.join("directory")).unwrap();
    for path in ["missing.txt", "invalid-utf8.txt", "directory"] {
        for format in ["--json", "--verbose"] {
            let output = cli.run(&[
                "agent", "explain", "--file", path, "--agent", "codex", format,
            ]);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(output.stdout.is_empty(), "{output:?}");
            let error: serde_json::Value = serde_json::from_slice(&output.stderr)
                .unwrap_or_else(|error| panic!("file error was not JSON: {error}; {output:?}"));
            assert_eq!(error["id"], "cli:agent:explain", "{error}");
            assert_eq!(
                error["error"]["code"], "agent_explain_file_read_failed",
                "{error}"
            );
            assert!(error["error"]["message"].as_str().unwrap().contains(path));
            cli.assert_no_runtime_created();
        }
    }
}

#[test]
fn a2_cli_plugin_options_before_repository_keep_consent_offline() {
    let cli = OfflineCli::new();
    for args in [
        vec!["plugin", "install", "owner/repo"],
        vec!["plugin", "install", "--ref", "topic", "owner/repo"],
        vec!["plugin", "install", "owner/repo", "--ref", "topic"],
        vec![
            "plugin",
            "install",
            "--ref",
            "old",
            "owner/repo",
            "--ref",
            "new",
        ],
        vec!["plugin", "install", "--ref", "--yes", "owner/repo"],
    ] {
        let output = cli.run(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim(),
            "remote plugin install requires --yes when stdin is not interactive",
            "{args:?}"
        );
        cli.assert_no_runtime_created();
    }
}

#[test]
fn a2_cli_report_syntax_errors_refuse_without_runtime_side_effects() {
    let cli = OfflineCli::new();
    for leaf in ["report-agent", "report-agent-session"] {
        for invalid in [
            vec!["w1:p2"],
            vec!["--source="],
            vec!["--unknown=1"],
            vec!["--seq"],
            vec!["--seq=not-a-number"],
        ] {
            let mut args = vec![
                "pane", leaf, "w1:p1", "--source", "zynk:pi", "--agent", "pi",
            ];
            if leaf == "report-agent" {
                args.extend(["--state", "idle"]);
            }
            args.extend(invalid);
            let output = cli.run(&args);
            assert!(
                !output.status.success(),
                "invalid report succeeded: {args:?}"
            );
            assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
            assert!(!output.stderr.is_empty(), "{args:?}: {output:?}");
            cli.assert_no_runtime_created();
        }
    }
}

#[test]
fn a2_cli_session_delete_checks_exact_directory_spelling_before_socket_probe() {
    let root = tempfile::Builder::new()
        .prefix("s-")
        .tempdir_in(support::test_root())
        .unwrap();
    let cli = OfflineCli {
        base: root.path().to_path_buf(),
    };
    let app = if cfg!(debug_assertions) {
        "zynk-dev"
    } else {
        "zynk"
    };
    let sessions = cli.base.join("config").join(app).join("sessions");
    let exact = sessions.join("Mixed");
    fs::create_dir_all(&exact).unwrap();
    fs::write(exact.join("session.json"), "last-good").unwrap();
    let listener = std::os::unix::net::UnixListener::bind(exact.join("zynk.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let insensitive = fs::symlink_metadata(sessions.join("mixed")).is_ok();
    let output = cli.run(&["session", "delete", "mixed", "--json"]);
    assert_eq!(
        fs::read_to_string(exact.join("session.json")).unwrap(),
        "last-good"
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "a non-exact name must not even probe the differently spelled socket"
    );
    if insensitive {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "session_delete_failed");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("exact session name"),
            "{error}"
        );
    } else {
        assert!(
            output.status.success(),
            "case-sensitive absence: {output:?}"
        );
    }
    drop(listener);
    fs::remove_file(exact.join("zynk.sock")).unwrap();
    let output = cli.run(&["session", "delete", "Mixed", "--json"]);
    assert!(output.status.success(), "exact name: {output:?}");
    assert!(!exact.exists());
    let absent = cli.run(&["session", "delete", "Mixed", "--json"]);
    assert!(
        absent.status.success(),
        "true absence stays idempotent: {absent:?}"
    );
    let default = cli.run(&["session", "delete", "default", "--json"]);
    assert_eq!(default.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&default.stderr).contains("default session"));
}

fn successful(output: &Output) {
    assert!(
        output.status.success(),
        "status {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn m814_api_help_distinguishes_live_snapshot_and_offline_schema() {
    let cli = OfflineCli::new();
    let help = cli.run(&["api", "--help"]);
    successful(&help);
    let text = String::from_utf8(help.stderr).unwrap();
    assert!(text.contains("zynk api snapshot"));
    assert!(text.contains("zynk api schema [--json | --output PATH]"));
    let root = cli.run(&["--help"]);
    successful(&root);
    let text = String::from_utf8(root.stdout).unwrap();
    assert!(text.contains("Inspect socket API metadata and live runtime state"));
    cli.assert_no_runtime_created();
}

#[test]
fn api_schema_json_is_deterministic_and_needs_no_runtime() {
    let cli = OfflineCli::new();
    let first = cli.run(&["api", "schema", "--json"]);
    successful(&first);
    let document: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(document["title"], "Zynk API");
    assert!(first.stdout.ends_with(b"\n"));
    let second = cli.run(&["api", "schema", "--json"]);
    successful(&second);
    assert_eq!(first.stdout, second.stdout);
    assert!(first.stderr.is_empty());
    assert!(second.stderr.is_empty());
    cli.assert_no_runtime_created();
}

#[test]
fn api_schema_output_file_matches_json_and_preserves_io_errors() {
    let cli = OfflineCli::new();
    let json = cli.run(&["api", "schema", "--json"]);
    successful(&json);
    let written = cli.run(&["api", "schema", "--output", "schema.json"]);
    successful(&written);
    assert_eq!(fs::read(cli.base.join("schema.json")).unwrap(), json.stdout);
    let failed = cli.run(&["api", "schema", "--output", "missing/schema.json"]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(!failed.stderr.is_empty());
    assert!(!cli.base.join("missing").exists());
    cli.assert_no_runtime_created();
}

#[test]
fn api_schema_help_summary_and_argument_errors_are_offline() {
    let cli = OfflineCli::new();
    for args in [
        vec!["api", "--help"],
        vec!["api", "schema", "--help"],
        vec!["--help"],
    ] {
        let help = cli.run(&args);
        successful(&help);
        let combined = [help.stdout, help.stderr].concat();
        assert!(String::from_utf8_lossy(&combined).contains("zynk api"));
    }
    let summary = cli.run(&["api", "schema"]);
    successful(&summary);
    let text = String::from_utf8(summary.stdout).unwrap();
    assert!(text.starts_with("Zynk API schema\n"));
    assert!(text.contains("Use `zynk api schema --json`"));
    assert!(text.len() < 400);
    for args in [
        vec!["api"],
        vec!["api", "unknown"],
        vec!["api", "schema", "--unknown"],
        vec!["api", "schema", "--output"],
        vec!["api", "schema", "--json", "--output", "bad.json"],
        vec!["api", "schema", "--output", "bad.json", "--json"],
        vec!["api", "schema", "extra"],
    ] {
        let output = cli.run(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    assert!(!cli.base.join("bad.json").exists());
    cli.assert_no_runtime_created();
}
