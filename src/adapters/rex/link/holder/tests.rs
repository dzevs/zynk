use super::*;
use crate::test_support::TestTempDir;
use std::{fs, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::UnixListener,
    process::Command,
    time::timeout,
};

async fn stop_with_endpoint(leave_endpoint: bool, ignores_term: bool) {
    let temp = TestTempDir::new();
    let path = temp.path().join("peer-out.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let helper = temp.path().join("read-peer");
    let cleaned = temp.path().join("cleaned");
    fs::write(&helper, format!(r#"#!/bin/sh
shift 5
case "$*" in
  'hosts list --json') printf '%s\n' '{{"hosts":[{{"host":{{"label":"peer"}},"held":false}}],"warnings":[]}}' ;;
  'hosts check peer --json') printf '%s\n' '{{"hosts":[{{"label":"peer","status":"reachable"}}]}}' ;;
  '-S peer api call server.status -') /bin/cat >/dev/null; printf '%s\n' '{{"host_id":"peer-host","instance_id":"peer-instance","pid":62,"api_revision":31}}' ;;
  '-S peer api call server.version -') /bin/cat >/dev/null; printf '%s\n' '{{"rex_version":"1.0.1","api_revision":31,"dirty":false,"commit":"fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0"}}' ;;
  '-S peer api call session.list_blocks -') /bin/cat >/dev/null; printf '%s\n' '{{"blocks":[]}}' ;;
  '-S peer api call session.destroy -') /bin/cat >/dev/null; : > '{}'; printf '%s\n' '{{}}' ;;
  *) exit 2 ;;
esac
"#, cleaned.display())).unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let rex = RexAdapter::fixture_cli(helper);
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            r#"
if [ "$2" = ignore ]; then
  trap '' TERM
  printf 'ready\n'
  exec /bin/sleep 30
fi
trap 'if [ "$2" = remove ]; then /bin/rm "$1"; fi; exit 0' TERM
printf 'ready\n'
read -r stop
"#,
            "owned-forward",
        ])
        .arg(&path)
        .arg(if ignores_term {
            "ignore"
        } else if leave_endpoint {
            "preserve"
        } else {
            "remove"
        })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(
        timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .as_deref(),
        Some("ready")
    );
    let native = native::snapshot(child.id().unwrap()).unwrap();
    drop(listener);
    let held = HeldForward {
        label: "peer".into(),
        session: "session:00000000-0000-0000-0000-000000000001".into(),
        peer_host: "peer-host".into(),
        peer_rex_instance: "peer-instance".into(),
        paths: PairPaths {
            dial_listen: path.clone(),
            dial_target: temp.path().join("peer-in.sock"),
            reverse_listen: temp.path().join("remote-out.sock"),
            reverse_target: temp.path().join("remote-in.sock"),
        },
        child,
        native,
        observed: None,
        outbound: None,
        takeover: None,
    };
    let deadline = if ignores_term {
        Instant::now() + Duration::from_millis(200)
    } else {
        RexAdapter::deadline()
    };
    let result = held.close(&rex, deadline).await;
    assert!(
        cleaned.exists(),
        "session cleanup must run even after the TERM wait expires"
    );
    if leave_endpoint {
        let error = result.unwrap_err();
        assert!(error.message.contains("preserved"), "{}", error.message);
        assert!(path.exists(), "unproved endpoint must be preserved");
    } else {
        result.unwrap();
        assert!(
            !path.exists(),
            "graceful forward cleanup did not remove its endpoint"
        );
    }
    assert!(native::snapshot(native.principal.pid).is_none());
}

#[tokio::test]
async fn m3_smoke_s4_forward_stops_orderly_and_removes_its_path() {
    stop_with_endpoint(false, false).await;
}

#[tokio::test]
async fn m3_smoke_s4_unremoved_endpoint_is_an_explicit_preserved_conflict() {
    stop_with_endpoint(true, false).await;
}

#[tokio::test]
async fn m3_g2_l2_term_timeout_still_reaps_and_cleans_the_owned_session() {
    stop_with_endpoint(true, true).await;
}

#[tokio::test]
async fn m3_a6_prespawn_create_errors_do_not_report_a_possible_session() {
    let temp = TestTempDir::new();
    let cli_path = temp.path().join("rex-fixture");
    let touched = temp.path().join("spawned");
    fs::write(
        &cli_path,
        format!(
            "#!/bin/sh\n: > '{}'\n/bin/cat >/dev/null\nprintf 'no receipt\\n'\n",
            touched.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&cli_path, fs::Permissions::from_mode(0o700)).unwrap();
    let cli = Cli::fixture_at(cli_path);
    let registry: super::super::Registry = serde_json::from_value(serde_json::json!({
        "hosts":[{"host":{"label":"owned"},"held":false}],"warnings":[]
    }))
    .unwrap();
    let label = registry.exact("owned").unwrap();
    let expired = create_owned_session(&cli, &label, "owned", Instant::now())
        .await
        .unwrap_err();
    let permit = cli.fixture_full_requests();
    let full = create_owned_session(&cli, &label, "owned", RexAdapter::deadline())
        .await
        .unwrap_err();
    drop(permit);
    assert!(!touched.exists());
    let after_spawn = create_owned_session(&cli, &label, "owned", RexAdapter::deadline())
        .await
        .unwrap_err();
    assert!(touched.exists());
    assert_eq!(
        after_spawn.context.unwrap()["possible_owned_session"],
        "owned"
    );
    assert_eq!(
        [expired.code.as_str(), full.code.as_str()],
        ["backend_host_unreachable", "overloaded"]
    );
    for error in [expired, full] {
        assert!(
            !error
                .context
                .is_some_and(|ctx| ctx["possible_owned_session"].is_string()),
            "pre-spawn error invented a leaked session: {}",
            error.message
        );
    }
}
