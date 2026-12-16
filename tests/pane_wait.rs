use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;

const BLOCK_CLAUDE: &str = "block:01a27a24-f2b7-7010-a98c-f23916301fae";
const BLOCK_SHELL: &str = "block:01a27a25-5f0e-7e51-8c95-1a333297a588";
const BLOCK_AGY: &str = "block:01a27a25-5f0e-7e51-8c95-1a3332aa1111";
const BLOCK_DUP_A: &str = "block:01a27a25-5f0e-7e51-8c95-1a3332abcdef";
const BLOCK_DUP_B: &str = "block:01a27a25-5f0e-7e51-8c95-1a3333abcdef";
const BLOCK_NEW: &str = "block:01a27a25-5f0e-7e51-8c95-1a3332999999";

struct FakeRex {
    dir: TempDir,
    log_path: PathBuf,
}

impl FakeRex {
    fn new(script: &str) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let log_path = dir.path().join("rex.log");
        let rex_path = dir.path().join("rex");
        let full = format!("#!/bin/sh\nset -eu\n{script}\n");
        fs::write(&rex_path, full).expect("write fake rex");
        let mut perms = fs::metadata(&rex_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&rex_path, perms).expect("chmod");
        Self { dir, log_path }
    }

    fn standard() -> Self {
        Self::new(&format!(
            r#"
LOG="{log_env}"
printf '%s\n' "$*" >> "$LOG"
cmd="${{1:-}}"
shift || true
case "$cmd" in
  whoami)
    echo '{{"host_id":"host-local-1","rex_version":"1.0.1","api_revision":31}}'
    ;;
  ls)
    cat <<'JSON'
{{"sessions":[{{"session_id":"session:s1","label":"alpha"}},{{"session_id":"session:s2","label":"beta"}}]}}
JSON
    ;;
  window)
    sub="${{1:-}}"; shift || true
    sess=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -s|--session) sess="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    if [ "$sess" = "session:s1" ]; then
      cat <<'JSON'
{{"session_id":"session:s1","label":"alpha","active_window_id":"window:w1","windows":[{{"window_id":"window:w1","label":"Main","focused_block_id":"{BLOCK_CLAUDE}"}}]}}
JSON
    else
      cat <<'JSON'
{{"session_id":"session:s2","label":"beta","active_window_id":"window:w2","windows":[{{"window_id":"window:w2","label":"Agents","focused_block_id":"{BLOCK_AGY}"}}]}}
JSON
    fi
    ;;
  block)
    sub="${{1:-}}"; shift || true
    case "$sub" in
      ls)
        sess=""
        while [ $# -gt 0 ]; do
          case "$1" in
            -s|--session) sess="$2"; shift 2 ;;
            *) shift ;;
          esac
        done
        if [ "$sess" = "session:s1" ]; then
          cat <<'JSON'
{{"blocks":[
  {{"block_id":"{BLOCK_CLAUDE}","label":"lead","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell","host_id":"host-local-1","window_id":"window:w1"}},
  {{"block_id":"{BLOCK_SHELL}","label":"shell","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell","host_id":"host-local-1","window_id":"window:w1"}},
  {{"block_id":"block:01a27a25-5f0e-7e51-8c95-1a3332ee0001","label":"lead","creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.tcp","host_id":"host-local-1","window_id":"window:w1"}}
]}}
JSON
        else
          cat <<'JSON'
{{"blocks":[
  {{"block_id":"{BLOCK_AGY}","label":"helper","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell","host_id":"host-local-1","window_id":"window:w2"}},
  {{"block_id":"block:01a27a25-5f0e-7e51-8c95-1a3332ee0002","label":"helper","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell","host_id":"host-remote-2","window_id":"window:w2"}},
  {{"block_id":"{BLOCK_DUP_A}","label":"dup-a","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell","host_id":"host-local-1","window_id":"window:w2"}},
  {{"block_id":"{BLOCK_DUP_B}","label":"dup-b","creator_name":"com.superlogical.terminal","flavor":"com.superlogical.terminal.shell","host_id":"host-local-1","window_id":"window:w2"}}
]}}
JSON
        fi
        ;;
      call)
        sess=""
        blk=""
        method=""
        while [ $# -gt 0 ]; do
          case "$1" in
            -s|--session) sess="$2"; shift 2 ;;
            -b|--block) blk="$2"; shift 2 ;;
            *)
              if [ -z "$method" ]; then method="$1"; fi
              shift
              ;;
          esac
        done
        if [ -z "$sess" ]; then
          echo "Error: missing -s" >&2
          exit 1
        fi
        case "$method" in
          process)
            case "$blk" in
              "{BLOCK_CLAUDE}")
                if [ -n "${{FAKE_CLAUDE_PROCESS:-}}" ]; then
                  printf '%s\n' "$FAKE_CLAUDE_PROCESS"
                else
                  echo '{{"last_exit":null,"child":{{"pid":10,"user_id":1000,"name":"zsh","cwd":"/home/user/repo"}},"foreground":{{"pid":11,"user_id":1000,"name":"claude","cwd":"/home/user/repo/sub"}}}}'
                fi
                ;;
              "{BLOCK_SHELL}")
                echo '{{"last_exit":null,"child":{{"pid":20,"user_id":1000,"name":"zsh","cwd":"/tmp/shell"}},"foreground":{{"pid":20,"user_id":1000,"name":"zsh","cwd":"/tmp/shell"}}}}'
                ;;
              "{BLOCK_AGY}")
                echo '{{"last_exit":null,"child":{{"pid":30,"user_id":1000,"name":"zsh","cwd":"/tmp/agy"}},"foreground":{{"pid":31,"user_id":1000,"name":"agy","cwd":"/tmp/agy"}}}}'
                ;;
              *)
                echo '{{"last_exit":null,"child":{{"pid":40,"user_id":1000,"name":"zsh","cwd":"/tmp/dup"}}}}'
                ;;
            esac
            ;;
          program_status)
            case "$blk" in
              "{BLOCK_CLAUDE}")
                echo '{{"records":[{{"state":"done","app":"claude-code","effective_app":"claude-code","updated_at":"2026-12-16T00:00:00Z"}},{{"id":"bg1","state":"working","app":"claude-code","effective_app":"claude-code","updated_at":"2026-12-16T00:00:00Z"}}]}}'
                ;;
              "{BLOCK_SHELL}")
                echo '{{"records":[]}}'
                ;;
              "{BLOCK_AGY}")
                if [ -f "${{FAKE_STATE_FILE:-}}" ]; then
                  count=$(cat "$FAKE_STATE_FILE")
                  count=$((count + 1))
                  echo "$count" > "$FAKE_STATE_FILE"
                  if [ "$count" -ge 2 ]; then
                    if [ -n "${{FAKE_NEXT_STATUS:-}}" ]; then
                      echo "$FAKE_NEXT_STATUS"
                    else
                      echo '{{"records":[{{"state":"idle","app":"antigravity","effective_app":"antigravity","updated_at":"2026-12-16T00:00:00Z"}}]}}'
                    fi
                  else
                    echo '{{"records":[{{"state":"working","app":"antigravity","effective_app":"antigravity","updated_at":"2026-12-16T00:00:00Z"}}]}}'
                  fi
                else
                  echo '{{"records":[{{"state":"working","app":"antigravity","effective_app":"antigravity","updated_at":"2026-12-16T00:00:00Z"}}]}}'
                fi
                ;;
              "{BLOCK_DUP_A}")
                echo '{{"records":[{{"state":"error","app":"codex","effective_app":"codex","updated_at":"2026-12-16T00:00:00Z"}}]}}'
                ;;
              "{BLOCK_DUP_B}")
                echo '{{"records":[{{"state":"idle","app":"pi","effective_app":"pi","updated_at":"2026-12-16T00:00:00Z"}},{{"id":"perm","state":"blocked","app":"pi","effective_app":"pi","updated_at":"2026-12-16T00:00:00Z"}}]}}'
                ;;
              *)
                echo '{{"records":[]}}'
                ;;
            esac
            ;;
          size)
            echo '{{"columns":80,"rows":3}}'
            ;;
          *)
            echo "unknown method $method" >&2
            exit 1
            ;;
        esac
        ;;
      close)
        echo "closed"
        ;;
      *)
        echo "unknown block subcommand $sub" >&2
        exit 1
        ;;
    esac
    ;;
  capture)
    sess=""
    blk=""
    fmt="text"
    unwrap="0"
    while [ $# -gt 0 ]; do
      case "$1" in
        -s|--session) sess="$2"; shift 2 ;;
        -b|--block) blk="$2"; shift 2 ;;
        --format) fmt="$2"; shift 2 ;;
        --format=*) fmt="${{1#--format=}}"; shift ;;
        --unwrap) unwrap="1"; shift ;;
        *) shift ;;
      esac
    done
    if [ -z "$sess" ] || [ -z "$blk" ]; then
      echo "Error: rex capture requires -s and -b" >&2
      exit 1
    fi
    if [ -f "${{FAKE_CAPTURE_FILE:-}}" ]; then
      count=$(cat "$FAKE_CAPTURE_FILE")
      count=$((count + 1))
      echo "$count" > "$FAKE_CAPTURE_FILE"
      if [ "$count" -ge 2 ]; then
        printf 'line-1\nready: token-42\n-err: fatal\n'
      else
        printf 'booting\n'
      fi
    elif [ "$fmt" = "vt" ]; then
      printf '\033[32mgreen-line\033[0m\n'
    elif [ "$unwrap" = "1" ]; then
      printf 'unwrapped-1\nunwrapped-2\nunwrapped-3\nunwrapped-4\nunwrapped-5\n'
    else
      printf 'scroll-1\nscroll-2\nvis-1\nvis-2\nvis-3\n'
    fi
    ;;
  send)
    exit 0
    ;;
  send-key)
    for arg in "$@"; do
      if [ "$arg" = "boguskey" ]; then
        printf 'Error: invalid key "boguskey": unknown key "boguskey"\n\nUsage:\n  rex send-key KEY... [flags]\n' >&2
        exit 1
      fi
    done
    if [ -n "${{FAKE_DELIVERED_KEYS_LOG:-}}" ]; then
      printf '%s\n' "$*" >> "$FAKE_DELIVERED_KEYS_LOG"
    fi
    exit 0
    ;;
  split)
    echo '{{"anchor_id":"{BLOCK_CLAUDE}","block_ids":["{BLOCK_NEW}"],"split_ids":["split:sp1"],"revision":2}}'
    ;;
  *)
    echo "unknown command $cmd" >&2
    exit 1
    ;;
esac
"#,
            log_env = "${FAKE_REX_LOG}"
        ))
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let path_env = format!(
            "{}:{}",
            self.dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let binary = std::env::var_os("NEXTEST_BIN_EXE_zynk")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_zynk").into());
        let mut cmd = Command::new(binary);
        cmd.args(args)
            .env("PATH", path_env)
            .env("FAKE_REX_LOG", &self.log_path);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("run zynk")
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }
}

fn parse_json(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid json ({e}): {text}"))
}

#[cfg(target_os = "linux")]
#[test]
fn reaudit_f2_pane_list_and_get_use_first_foreground_child_cwd() {
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Stdio},
    };

    struct SleeperParent(Child);
    impl Drop for SleeperParent {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }

    let rex = FakeRex::standard();
    let first_cwd = rex.path().join("first");
    let later_cwd = rex.path().join("later");
    fs::create_dir(&first_cwd).unwrap();
    fs::create_dir(&later_cwd).unwrap();
    // The shell owns both sleepers, separate from libtest's other children.
    // Its stdin keeps the fixture alive until the two pane reads finish.
    let mut parent = SleeperParent(
        Command::new("/bin/sh")
            .args([
                "-c",
                r#"set -eu
first_cwd=$1
later_cwd=$2
set --
trap 'for pid in "$@"; do kill "$pid" 2>/dev/null || :; done
      for pid in "$@"; do wait "$pid" 2>/dev/null || :; done' EXIT
cd "$first_cwd"
/bin/sleep 60 &
set -- "$!"
cd "$later_cwd"
/bin/sleep 60 &
set -- "$@" "$!"
printf '%s %s\n' "$1" "$2"
read -r _ || :"#,
                "owned-sleeper-parent",
            ])
            .args([&first_cwd, &later_cwd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut child_ids = String::new();
    BufReader::new(parent.0.stdout.take().unwrap())
        .read_line(&mut child_ids)
        .unwrap();
    let pids: Vec<u32> = child_ids
        .split_ascii_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    let [first, later] = pids.as_slice() else {
        panic!("expected the two sleeper PIDs: {child_ids:?}");
    };
    let parent_pid = parent.0.id();
    let process = serde_json::json!({
        "last_exit": null,
        "child": {"pid": parent_pid, "cwd": null},
        "foreground": {"pid": parent_pid, "cwd": null},
    })
    .to_string();
    let env = [("FAKE_CLAUDE_PROCESS", process.as_str())];
    let list = rex.run(&["pane", "list", "--json"], &env);
    let get = rex.run(&["pane", "get", BLOCK_CLAUDE, "--json"], &env);
    drop(parent.0.stdin.take());
    assert!(parent.0.wait().unwrap().success());
    let expected = if first < later { first_cwd } else { later_cwd };
    assert_eq!((list.status.code(), get.status.code()), (Some(0), Some(0)));
    let list = parse_json(&list.stdout);
    let get = parse_json(&get.stdout);
    let listed = list["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["id"] == BLOCK_CLAUDE)
        .unwrap();
    assert_eq!(
        (listed["cwd"].as_str(), get["pane"]["cwd"].as_str()),
        (expected.to_str(), expected.to_str()),
        "{get}"
    );
}

#[test]
fn pane_list_json_and_human_translate_rex_blocks_across_sessions() {
    let rex = FakeRex::standard();
    let out = rex.run(&["pane", "list", "--json"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let body = parse_json(&out.stdout);
    assert_eq!(body["result"], "ok");
    let panes = body["panes"].as_array().expect("panes array");
    assert_eq!(panes.len(), 5);

    let claude = panes
        .iter()
        .find(|p| p["id"] == BLOCK_CLAUDE)
        .expect("claude pane");
    assert_eq!(claude["pane_id"], BLOCK_CLAUDE);
    assert_eq!(claude["short_id"], "301fae");
    assert_eq!(claude["workspace_id"], "alpha");
    assert_eq!(claude["tab_id"], "Main");
    assert_eq!(claude["label"], "lead");
    assert_eq!(claude["focused"], true);
    assert_eq!(claude["cwd"], "/home/user/repo");
    assert_eq!(claude["foreground_cwd"], "/home/user/repo/sub");
    assert_eq!(claude["agent"], "claude");
    assert_eq!(claude["agent_status"], "done");

    let shell = panes
        .iter()
        .find(|p| p["id"] == BLOCK_SHELL)
        .expect("shell pane");
    assert_eq!(shell["short_id"], "97a588");
    assert!(shell.get("agent").is_none() || shell["agent"].is_null());
    assert_eq!(shell["agent_status"], "unknown");

    let agy = panes
        .iter()
        .find(|p| p["id"] == BLOCK_AGY)
        .expect("agy pane");
    assert_eq!(agy["agent"], "agy");
    assert_eq!(agy["agent_status"], "working");

    let codex = panes
        .iter()
        .find(|p| p["id"] == BLOCK_DUP_A)
        .expect("codex pane");
    assert_eq!(codex["agent"], "codex");
    assert_eq!(codex["agent_status"], "done");

    let pi = panes
        .iter()
        .find(|p| p["id"] == BLOCK_DUP_B)
        .expect("pi pane");
    assert_eq!(pi["agent"], "pi");
    assert_eq!(pi["agent_status"], "blocked");

    let human = rex.run(&["pane", "list"], &[]);
    assert_eq!(human.status.code(), Some(0));
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("301fae"), "{text}");
    assert!(text.contains("alpha"), "{text}");
    assert!(text.contains("Main"), "{text}");
    assert!(text.contains("claude"), "{text}");
    assert!(text.contains("agy"), "{text}");
}

#[test]
fn presentation_workspace_miss_points_to_the_linked_roster() {
    let rex = FakeRex::standard();
    let text = rex.run(&["pane", "list", "--workspace", "unmatched-peer"], &[]);
    assert!(text.status.success());
    assert_eq!(
        String::from_utf8(text.stdout).unwrap(),
        "No panes.\nUse zynk who --linked to list linked panes.\n"
    );
    let json = rex.run(
        &["pane", "list", "--workspace", "unmatched-peer", "--json"],
        &[],
    );
    assert!(json.status.success());
    assert_eq!(parse_json(&json.stdout)["panes"], serde_json::json!([]));
}

#[test]
fn pane_get_resolves_full_id_bare_uuid_label_and_unique_short_suffix() {
    let rex = FakeRex::standard();
    for target in [
        BLOCK_CLAUDE,
        "block:01A27A24-F2B7-7010-A98C-F23916301FAE",
        "01a27a24-f2b7-7010-a98c-f23916301fae",
        "a98cf23916301fae",
        "lead",
        "301fae",
        "301FAE",
    ] {
        let out = rex.run(&["pane", "get", target], &[]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "target={target} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let body = parse_json(&out.stdout);
        assert_eq!(body["result"], "ok");
        assert_eq!(body["pane"]["id"], BLOCK_CLAUDE);
        assert_eq!(body["pane"]["short_id"], "301fae");
        assert_eq!(body["pane"]["label"], "lead");
        assert_eq!(body["pane"]["agent"], "claude");
    }
}

#[test]
fn pane_targets_reject_v3_ids_short_hex_sessions_missing_and_ambiguous_before_input() {
    let rex = FakeRex::standard();

    let v3 = rex.run(&["pane", "get", "w4:p10"], &[]);
    assert_eq!(v3.status.code(), Some(1));
    let v3_text = format!(
        "{}{}",
        String::from_utf8_lossy(&v3.stdout),
        String::from_utf8_lossy(&v3.stderr)
    );
    assert!(
        v3_text.contains("v3 pane ids no longer exist")
            && v3_text.contains("zynk pane list")
            && v3_text.contains("labels"),
        "expected v3 id error: {v3_text}"
    );

    // Fewer than 6 hex chars is not a valid short suffix
    let too_short = rex.run(&["pane", "get", "01fae"], &[]);
    assert_eq!(too_short.status.code(), Some(1));
    assert_eq!(parse_json(&too_short.stdout)["code"], "pane_not_found");

    // Session names are never a selector
    let sess_name = rex.run(&["pane", "get", "alpha"], &[]);
    assert_eq!(sess_name.status.code(), Some(1));
    assert_eq!(parse_json(&sess_name.stdout)["code"], "pane_not_found");

    let missing = rex.run(&["pane", "get", "deadbe"], &[]);
    assert_eq!(missing.status.code(), Some(1));
    let missing_body = parse_json(&missing.stdout);
    assert_eq!(missing_body["result"], "failed");
    assert_eq!(missing_body["code"], "pane_not_found");

    // Ambiguous suffix refused BEFORE any input, listing {id, label, session}
    let rex_ambig = FakeRex::standard();
    let ambig = rex_ambig.run(&["pane", "send-text", "abcdef", "must-not-send"], &[]);
    assert_eq!(ambig.status.code(), Some(1));
    let ambig_body = parse_json(&ambig.stdout);
    assert_eq!(ambig_body["result"], "failed");
    assert_eq!(ambig_body["code"], "pane_ambiguous");
    let candidates = ambig_body["candidates"].as_array().expect("candidates");
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["id"], BLOCK_DUP_A);
    assert_eq!(candidates[0]["label"], "dup-a");
    assert_eq!(candidates[0]["session"], "beta");
    assert!(candidates[0].get("session_label").is_none());
    assert!(
        !rex_ambig.log().contains("send "),
        "ambiguous target must refuse before sending input:\n{}",
        rex_ambig.log()
    );
}

#[test]
fn pane_read_maps_sources_lines_format_and_passes_session_flag() {
    let rex = FakeRex::standard();

    // Default (recent) includes scrollback
    let recent = rex.run(&["pane", "read", "301fae"], &[]);
    assert_eq!(
        recent.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&recent.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&recent.stdout),
        "scroll-1\nscroll-2\nvis-1\nvis-2\nvis-3\n"
    );
    let log = rex.log();
    assert!(
        log.contains(&format!("capture -s {BLOCK_CLAUDE} -b {BLOCK_CLAUDE}")),
        "log={log}"
    );

    // visible and detection both slice to screen rows (3)
    for source in ["visible", "detection"] {
        let out = rex.run(&["pane", "read", "301fae", "--source", source], &[]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "vis-1\nvis-2\nvis-3\n",
            "source={source}"
        );
    }

    // recent-unwrapped passes --unwrap and --lines keeps last N lines
    let unwrapped = rex.run(
        &[
            "pane",
            "read",
            "301fae",
            "--source",
            "recent-unwrapped",
            "--lines",
            "2",
        ],
        &[],
    );
    assert_eq!(unwrapped.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&unwrapped.stdout),
        "unwrapped-4\nunwrapped-5\n"
    );
    assert!(rex.log().contains("--unwrap"), "log={}", rex.log());

    // --format ansi maps to --format vt
    let ansi = rex.run(&["pane", "read", "301fae", "--format", "ansi"], &[]);
    assert_eq!(ansi.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&ansi.stdout),
        "\x1b[32mgreen-line\x1b[0m\n"
    );
    assert!(rex.log().contains("--format vt"), "log={}", rex.log());
}

#[test]
fn pane_run_send_text_send_keys_split_and_close_translate_to_rex() {
    let rex = FakeRex::standard();

    let run_out = rex.run(&["pane", "run", "301fae", "echo", "-n", "hi"], &[]);
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let log = rex.log();
    let send_pos = log
        .find(&format!(
            "send -s {BLOCK_CLAUDE} -b {BLOCK_CLAUDE} -- echo -n hi"
        ))
        .unwrap_or_else(|| panic!("missing rex send in log:\n{log}"));
    let key_pos = log
        .find(&format!(
            "send-key -s {BLOCK_CLAUDE} -b {BLOCK_CLAUDE} enter"
        ))
        .or_else(|| {
            log.find(&format!(
                "send-key -s {BLOCK_CLAUDE} -b {BLOCK_CLAUDE} -- enter"
            ))
        })
        .unwrap_or_else(|| panic!("missing rex send-key enter in log:\n{log}"));
    assert!(send_pos < key_pos, "send must precede enter:\n{log}");

    let rex2 = FakeRex::standard();
    let text_out = rex2.run(&["pane", "send-text", "301fae", "hello draft"], &[]);
    assert_eq!(text_out.status.code(), Some(0));
    let log2 = rex2.log();
    assert!(
        log2.contains(&format!(
            "send -s {BLOCK_CLAUDE} -b {BLOCK_CLAUDE} -- hello draft"
        )),
        "log={log2}"
    );
    assert!(
        !log2.contains("send-key"),
        "send-text must not press enter:\n{log2}"
    );

    let rex3 = FakeRex::standard();
    let keys_out = rex3.run(
        &[
            "pane",
            "send-keys",
            "301fae",
            "C-c",
            "c-c",
            "+",
            "[KeyQ]",
            "enter",
        ],
        &[],
    );
    assert_eq!(
        keys_out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&keys_out.stdout),
        String::from_utf8_lossy(&keys_out.stderr)
    );
    let log3 = rex3.log();
    assert!(
        log3.contains(&format!("send-key -s {BLOCK_CLAUDE} -b {BLOCK_CLAUDE}"))
            && log3.contains("ctrl+c ctrl+c + [KeyQ] enter"),
        "expected C-c/c-c aliased to ctrl+c and other keys passed through in one call, log={log3}"
    );
    assert_eq!(
        log3.lines()
            .filter(|line| line.starts_with("send-key "))
            .count(),
        1,
        "must send all keys in a single rex send-key call"
    );

    let rex_bad_key = FakeRex::standard();
    let delivered_log = rex_bad_key.path().join("delivered-keys.log");
    let bad_key = rex_bad_key.run(
        &["pane", "send-keys", "301fae", "enter", "boguskey"],
        &[("FAKE_DELIVERED_KEYS_LOG", delivered_log.to_str().unwrap())],
    );
    assert_eq!(bad_key.status.code(), Some(1));
    let bad_key_body = parse_json(&bad_key.stdout);
    assert_eq!(bad_key_body["result"], "failed");
    assert_eq!(bad_key_body["code"], "invalid_key");
    let msg = bad_key_body["message"].as_str().unwrap_or("");
    assert_eq!(msg, "invalid key 'boguskey'");
    assert!(!msg.contains("Usage:") && !msg.contains("rex send-key"));
    assert!(
        !delivered_log.exists(),
        "fake rex refused the whole call; zero keys may be delivered"
    );
    assert_eq!(
        rex_bad_key
            .log()
            .lines()
            .filter(|line| line.starts_with("send-key "))
            .count(),
        1,
        "all keys must be sent in one atomic rex send-key call"
    );

    let rex4 = FakeRex::standard();
    let split_out = rex4.run(
        &[
            "pane",
            "split",
            "301fae",
            "--direction",
            "down",
            "--cwd",
            "/tmp/work",
            "--",
            "sh",
            "-c",
            "echo ok",
        ],
        &[],
    );
    assert_eq!(
        split_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&split_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&split_out.stdout).trim(), BLOCK_NEW);
    let log4 = rex4.log();
    assert!(
        log4.contains(&format!("split -s {BLOCK_CLAUDE} -b {BLOCK_CLAUDE}"))
            && log4.contains("--split below")
            && log4.contains("--cwd /tmp/work")
            && log4.contains("-- sh -c echo ok"),
        "log={log4}"
    );

    let rex5 = FakeRex::standard();
    let close_out = rex5.run(&["pane", "close", "301fae"], &[]);
    assert_eq!(close_out.status.code(), Some(0));
    let log5 = rex5.log();
    assert!(
        log5.contains(&format!("block close -s {BLOCK_CLAUDE} {BLOCK_CLAUDE}")),
        "log={log5}"
    );
}

#[test]
fn wait_output_polls_match_regex_and_returns_json_error_on_timeout() {
    let rex = FakeRex::standard();
    let counter = rex.path().join("capture-count");
    fs::write(&counter, "0").unwrap();

    let matched = rex.run(
        &[
            "wait",
            "output",
            "301fae",
            "--match",
            "ready:",
            "--timeout",
            "3000",
        ],
        &[("FAKE_CAPTURE_FILE", counter.to_str().unwrap())],
    );
    assert_eq!(
        matched.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&matched.stdout),
        String::from_utf8_lossy(&matched.stderr)
    );
    let body = parse_json(&matched.stdout);
    assert_eq!(body["result"], "ok");
    assert_eq!(body["matched_line"], "ready: token-42");

    // Gate-1 --regex PATTERN form
    fs::write(&counter, "0").unwrap();
    let regex_matched = rex.run(
        &[
            "wait",
            "output",
            "301fae",
            "--regex",
            "token-[0-9]+",
            "--timeout",
            "3000",
        ],
        &[("FAKE_CAPTURE_FILE", counter.to_str().unwrap())],
    );
    assert_eq!(regex_matched.status.code(), Some(0));
    let body = parse_json(&regex_matched.stdout);
    assert_eq!(body["matched_line"], "ready: token-42");

    // v3 --match PATTERN --regex form
    fs::write(&counter, "0").unwrap();
    let v3_regex = rex.run(
        &[
            "wait",
            "output",
            "301fae",
            "--match",
            "token-[0-9]+",
            "--regex",
            "--timeout",
            "3000",
        ],
        &[("FAKE_CAPTURE_FILE", counter.to_str().unwrap())],
    );
    assert_eq!(v3_regex.status.code(), Some(0));
    assert_eq!(
        parse_json(&v3_regex.stdout)["matched_line"],
        "ready: token-42"
    );

    // SF-6: --regex before <id>, leading-'-' pattern, and duplicate --regex refusal
    fs::write(&counter, "0").unwrap();
    let regex_before_id = rex.run(
        &[
            "wait",
            "output",
            "--regex",
            "token-[0-9]+",
            "301fae",
            "--timeout",
            "3000",
        ],
        &[("FAKE_CAPTURE_FILE", counter.to_str().unwrap())],
    );
    assert_eq!(
        regex_before_id.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&regex_before_id.stdout),
        String::from_utf8_lossy(&regex_before_id.stderr)
    );
    assert_eq!(
        parse_json(&regex_before_id.stdout)["matched_line"],
        "ready: token-42"
    );

    fs::write(&counter, "0").unwrap();
    let regex_leading_dash = rex.run(
        &[
            "wait",
            "output",
            "301fae",
            "--regex",
            "-err: [a-z]+",
            "--timeout",
            "3000",
        ],
        &[("FAKE_CAPTURE_FILE", counter.to_str().unwrap())],
    );
    assert_eq!(
        regex_leading_dash.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&regex_leading_dash.stdout),
        String::from_utf8_lossy(&regex_leading_dash.stderr)
    );
    assert_eq!(
        parse_json(&regex_leading_dash.stdout)["matched_line"],
        "-err: fatal"
    );

    let dup_regex = rex.run(
        &["wait", "output", "301fae", "--regex", "a", "--regex", "b"],
        &[],
    );
    assert_eq!(dup_regex.status.code(), Some(2));

    // SF-5: --raw wires to ANSI (--format vt)
    let raw_out = rex.run(
        &[
            "wait",
            "output",
            "301fae",
            "--match",
            "\x1b[32mgreen-line",
            "--raw",
            "--timeout",
            "1000",
        ],
        &[],
    );
    assert_eq!(
        raw_out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&raw_out.stdout),
        String::from_utf8_lossy(&raw_out.stderr)
    );
    assert_eq!(
        parse_json(&raw_out.stdout)["matched_line"],
        "\x1b[32mgreen-line\x1b[0m"
    );

    // Invalid regex fails immediately with invalid_regex
    let bad_re = rex.run(
        &[
            "wait",
            "output",
            "301fae",
            "--regex",
            "[unclosed",
            "--timeout",
            "3000",
        ],
        &[],
    );
    assert_eq!(bad_re.status.code(), Some(1));
    let bad_err = parse_json(&bad_re.stdout);
    assert_eq!(bad_err["code"], "invalid_regex");

    // Timeout produces non-zero exit + JSON error
    let timed_out = rex.run(
        &[
            "wait",
            "output",
            "301fae",
            "--match",
            "never-appears",
            "--timeout",
            "150",
        ],
        &[],
    );
    assert_eq!(timed_out.status.code(), Some(1));
    let err = parse_json(&timed_out.stdout);
    assert_eq!(err["result"], "failed");
    assert_eq!(err["code"], "timeout");
    assert_eq!(err["error"]["code"], "timeout");
}

#[test]
fn wait_agent_status_polls_maps_states_and_times_out() {
    let rex = FakeRex::standard();
    let counter = rex.path().join("status-count");
    fs::write(&counter, "0").unwrap();

    let ok = rex.run(
        &[
            "wait",
            "agent-status",
            "aa1111",
            "--status",
            "idle",
            "--timeout",
            "3000",
        ],
        &[("FAKE_STATE_FILE", counter.to_str().unwrap())],
    );
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let body = parse_json(&ok.stdout);
    assert_eq!(body["result"], "ok");
    assert_eq!(body["agent"], "agy");
    assert_eq!(body["agent_status"], "idle");

    // Rex "error" maps to v3 "done"
    fs::write(&counter, "0").unwrap();
    let done = rex.run(
        &[
            "wait",
            "agent-status",
            "helper",
            "--status",
            "done",
            "--timeout",
            "3000",
        ],
        &[
            ("FAKE_STATE_FILE", counter.to_str().unwrap()),
            (
                "FAKE_NEXT_STATUS",
                r#"{"records":[{"state":"error","app":"antigravity","effective_app":"antigravity","updated_at":"2026-12-16T00:00:00Z"}]}"#,
            ),
        ],
    );
    assert_eq!(done.status.code(), Some(0));
    let done_body = parse_json(&done.stdout);
    assert_eq!(done_body["agent_status"], "done");
    assert_eq!(done_body["rex_state"], "error");

    let timed_out = rex.run(
        &[
            "wait",
            "agent-status",
            "aa1111",
            "--status",
            "blocked",
            "--timeout",
            "150",
        ],
        &[],
    );
    assert_eq!(timed_out.status.code(), Some(1));
    let err = parse_json(&timed_out.stdout);
    assert_eq!(err["result"], "failed");
    assert_eq!(err["code"], "timeout");
    assert_eq!(err["error"]["code"], "timeout");
}

#[test]
fn out_of_scope_pane_and_multiplexer_commands_stay_rejected() {
    let rex = FakeRex::standard();
    for args in [
        &["tab", "list"][..],
        &["workspace", "list"][..],
        &["pane", "move", "301fae"][..],
        &["pane", "focus", "301fae"][..],
    ] {
        let out = rex.run(args, &[]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected usage error for {args:?}, got stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn help_and_skill_guide_document_pane_and_wait() {
    let rex = FakeRex::standard();
    let help = rex.run(&["--help"], &[]);
    assert_eq!(help.status.code(), Some(0));
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("pane list"), "{help_text}");
    assert!(help_text.contains("wait output"), "{help_text}");
    assert!(help_text.contains("[--raw]"), "{help_text}");
    assert!(help_text.contains("wait agent-status"), "{help_text}");

    let skill = rex.run(&["--skill"], &[]);
    assert_eq!(skill.status.code(), Some(0));
    let skill_text = String::from_utf8_lossy(&skill.stdout);
    assert!(skill_text.contains("zynk pane"), "{skill_text}");
    assert!(skill_text.contains("zynk wait"), "{skill_text}");
    assert!(skill_text.contains("detection"), "{skill_text}");
    assert!(skill_text.contains("[--workspace SESSION]"), "{skill_text}");
    assert!(skill_text.contains("[--lines N]"), "{skill_text}");
    assert!(skill_text.contains("[--raw]"), "{skill_text}");
    assert!(skill_text.contains("{id, label, session}"), "{skill_text}");
    assert!(!skill_text.contains("session_label"), "{skill_text}");
}
