use super::*;
use crate::test_support::TestTempDir;
use std::{fs, path::Path};
use tokio::time::sleep;

const CRASH_CHILD: &str = "ZYNK_TEST_EVENT_READER_CRASH";
const RECORD_PIDS: &str = r#"
trap '' TERM
/bin/sleep 300 &
printf '%s\n' "$$" "$!" > "$1/pids.tmp"
/bin/mv "$1/pids.tmp" "$1/pids"
wait
"#;

fn stubborn_events(root: &Path) -> Events {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", GUARD, "zynk-rex-events"])
        .args(["/bin/sh", "-c", RECORD_PIDS, "stubborn-fixture"])
        .arg(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Events::spawn(command).unwrap()
}

async fn pinned_reader_processes(root: &Path) -> Vec<crate::authority::native::Snapshot> {
    let ids = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(record) = fs::read_to_string(root.join("pids")) {
                break record;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    ids.lines()
        .map(|pid| crate::authority::native::snapshot(pid.parse().unwrap()).unwrap())
        .collect()
}

async fn assert_gone(pins: Vec<crate::authority::native::Snapshot>) {
    timeout(Duration::from_secs(3), async {
        while pins.iter().any(|pin| {
            crate::authority::native::snapshot(pin.principal.pid)
                .is_some_and(|now| now.principal == pin.principal && now.uid == pin.uid)
        }) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the event reader or its owned descendant survived");
}

#[tokio::test]
async fn idle_events_stop_reaps_reader_group() {
    let root = TestTempDir::new();
    let events = stubborn_events(root.path());
    let mut pins = pinned_reader_processes(root.path()).await;
    pins.push(crate::authority::native::snapshot(events.guard.id().unwrap()).unwrap());
    events.stop().await;
    assert_gone(pins).await;
}

#[tokio::test]
async fn idle_events_daemon_sigkill_closes_reader_group() {
    if let Some(root) = std::env::var_os(CRASH_CHILD) {
        let mut events = stubborn_events(Path::new(&root));
        fs::write(
            Path::new(&root).join("guard"),
            events.guard.id().unwrap().to_string(),
        )
        .unwrap();
        let _ = events.next().await;
        return;
    }
    let root = TestTempDir::new();
    let mut daemon = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "adapters::rex::link::events::tests::idle_events_daemon_sigkill_closes_reader_group",
        ])
        .env(CRASH_CHILD, root.path())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut pins = pinned_reader_processes(root.path()).await;
    let guard: u32 = fs::read_to_string(root.path().join("guard"))
        .unwrap()
        .parse()
        .unwrap();
    pins.push(crate::authority::native::snapshot(guard).unwrap());
    daemon.kill().await.unwrap();
    assert_gone(pins).await;
}

#[test]
fn idle_events_parse_only_carrier_changes_and_gaps() {
    let parse = |line: &str| Event::parse(line.as_bytes());
    assert_eq!(
        parse(r#"{"type":"session_destroyed","payload":{"session_id":"owned"}}"#),
        Some(Event::Carrier {
            session: "owned".into(),
            block: None
        })
    );
    assert_eq!(
        parse(
            r#"{"type":"session_event","payload":{"session_id":"owned","event":{"type":"block_closed","payload":{"block_id":"dial"}}}}"#
        ),
        Some(Event::Carrier {
            session: "owned".into(),
            block: Some("dial".into())
        })
    );
    assert_eq!(
        parse(r#"{"type":"event_dropped","payload":{"event_type":"session_destroyed"}}"#),
        Some(Event::Gap)
    );
    for kind in ["hosts_changed", "client_left", "session_created"] {
        assert_eq!(
            parse(&format!(r#"{{"type":"{kind}"}}"#)),
            Some(Event::Unrelated)
        );
    }
    assert_eq!(
        parse(
            r#"{"type":"session_event","payload":{"session_id":"owned","event":{"type":"block_event"}}}"#
        ),
        Some(Event::Unrelated)
    );
}
