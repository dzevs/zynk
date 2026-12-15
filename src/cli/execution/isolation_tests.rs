use super::*;
use crate::test_support::TestTempDir;
use std::{
    os::unix::net::UnixListener,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const TEST_NAME: &str =
    "cli::execution::isolation_tests::cli_v4_ignores_legacy_selectors_in_its_owned_child";

struct OwnedChild(Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn child_probe(root: &Path, explicit: bool) {
    let locations = Locations::discover().unwrap();
    let (config, state, socket) = if explicit {
        (
            root.join("v4.toml"),
            root.join("v4-state"),
            root.join("v4.sock"),
        )
    } else {
        let socket = if cfg!(target_os = "macos") {
            root.join("tmp").join("zynk/api.sock")
        } else {
            root.join("run/zynk/api.sock")
        };
        (
            if std::env::var_os("M1_ISOLATION_HOME").is_some() {
                root.join("home/.config/zynk/config.toml")
            } else {
                root.join("cfg/zynk/config.toml")
            },
            if std::env::var_os("M1_ISOLATION_HOME").is_some() {
                root.join("home/.local/state/zynk")
            } else {
                root.join("state/zynk")
            },
            socket,
        )
    };
    assert_eq!(locations.config, config);
    assert_eq!(locations.state, state);
    assert_eq!(locations.socket, Ok(socket.clone()));
    let args = |words: &[&str]| {
        words
            .iter()
            .map(|word| (*word).into())
            .collect::<Vec<String>>()
    };
    assert_eq!(
        run(&args(&["config", "check"])).code,
        0,
        "v3 config is deliberately not TOML and must not be read"
    );
    for words in [
        vec!["status", "--json"],
        vec!["send", "wA:p1", "--", "never route to v3"],
        vec!["reply", "wA:p1", "--", "never route to v3"],
        vec!["request-id", "--json"],
        vec!["query", "sentinel", "--json"],
    ] {
        let output = run(&args(&words));
        assert_eq!(output.code, 1, "{output:?}");
        let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        let code = value
            .get("error")
            .and_then(|error| error.get("code"))
            .or_else(|| value.get("code"));
        assert_eq!(
            code.and_then(|code| code.as_str()),
            Some("local_zynk_unavailable"),
            "{output:?}"
        );
    }
    let server = run(&args(&["server", "run"]));
    assert_eq!(server.code, 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&server.stdout).unwrap()["code"],
        "backend_unavailable"
    );
    let removed = run(&args(&["pane", "list"]));
    assert_eq!(removed.code, 2);
    assert!(removed.stderr.contains("Usage:"));
    assert!(!state.exists());
    assert!(!socket.exists());
}

#[test]
fn cli_v4_ignores_legacy_selectors_in_its_owned_child() {
    if let Some(root) = std::env::var_os("M1_ISOLATION_CHILD") {
        child_probe(
            Path::new(&root),
            std::env::var_os("M1_ISOLATION_EXPLICIT").is_some(),
        );
        return;
    }
    owned_probe("xdg");
}

#[test]
fn final_names_home_defaults_ignore_legacy_selectors() {
    owned_probe("home");
}

#[test]
fn final_names_explicit_selectors_override_xdg_and_legacy_paths() {
    owned_probe("explicit");
}

fn owned_probe(selected_mode: &str) {
    let temp = TestTempDir::new();
    let root = temp.path();
    for name in ["home", "cfg", "run", "tmp"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    // These are byte sentinels, not an emulation of v3. The genuine baseline
    // v3 database refusal has its separate migration/classification test.
    let paths = [
        root.join("v3-config"),
        root.join("v3-db"),
        root.join("v3-binary"),
    ];
    for path in &paths {
        std::fs::write(
            path,
            format!(
                "existing v3 sentinel {}\n",
                path.file_name().unwrap().to_string_lossy()
            ),
        )
        .unwrap();
    }
    let hashes = || {
        paths
            .iter()
            .map(|path| crate::core::message::lowercase_hex_sha256(&std::fs::read(path).unwrap()))
            .collect::<Vec<_>>()
    };
    let before = hashes();
    let listener = UnixListener::bind(root.join("v3.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::write(
        root.join("v4.toml"),
        "instance='explicit'\n[backend]\nname='rex'\n",
    )
    .unwrap();
    let mode = selected_mode;
    let explicit = mode == "explicit";
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env_clear()
        .env("M1_ISOLATION_CHILD", root)
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("cfg"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("TMPDIR", root.join("tmp"))
        .env("ZYNK_SOCKET_PATH", root.join("v3.sock"))
        .env("ZYNK_CONFIG_PATH", &paths[0])
        .env("ZYNK_HOME", root)
        .env("ZYNK_SQLITE_HOME", root)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if mode == "home" {
        command
            .env("M1_ISOLATION_HOME", "1")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME");
    }
    if explicit {
        command
            .env("M1_ISOLATION_EXPLICIT", "1")
            .env("ZYNK_CONFIG", root.join("v4.toml"))
            .env("ZYNK_STATE", root.join("v4-state"))
            .env("ZYNK_SOCKET", root.join("v4.sock"));
    }
    let mut child = OwnedChild(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(exit) = child.0.try_wait().unwrap() {
            assert!(exit.success(), "isolated CLI child failed: {exit}");
            break;
        }
        assert!(Instant::now() < deadline, "owned CLI child exceeded 30s");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "no v3 connection, not merely no v3 effect"
    );
    assert_eq!(hashes(), before, "v3 DB/config/binary sentinels changed");
}
