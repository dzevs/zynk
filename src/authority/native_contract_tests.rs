use super::{
    fixture_classify as classify,
    native::{snapshot, Snapshot},
    placement::{pin_root, select_root, Candidate, ReportedRoot},
    principal::ProcessPrincipal,
    rex_owner::{reported_session, AgentKind, Classification},
};
use serde_json::json;

const UID: u32 = 501;

fn fact(pid: u32, parent: u32, birth: u64, uid: u32) -> Snapshot {
    Snapshot {
        principal: ProcessPrincipal {
            pid,
            start_time: birth,
        },
        parent,
        uid,
    }
}

#[test]
fn m2_native_process_facts_pin_the_live_self() {
    let pid = std::process::id();
    let current = snapshot(pid).unwrap();
    assert_eq!(current.principal.pid, pid);
    assert_ne!(current.principal.start_time, 0);
    assert_eq!(current.uid, unsafe { libc::geteuid() });
    assert_eq!(snapshot(0), None);
}

#[test]
fn m2_native_placement_checks_uid_ancestor_identity_and_unique_root() {
    let server = fact(9, 1, 10, UID);
    let root = fact(10, 9, 20, UID);
    let caller = fact(11, 10, 21, UID);
    let other = fact(20, 9, 30, UID);
    let inspect = |pid| {
        [server, root, caller, other]
            .into_iter()
            .find(|row| row.principal.pid == pid)
    };
    let a = Candidate {
        index: 0,
        fact: root,
    };
    let b = Candidate {
        index: 1,
        fact: other,
    };
    assert_eq!(select_root(caller, &[a, b], UID, inspect).unwrap(), 0);
    assert_eq!(select_root(caller, &[b, a], UID, inspect).unwrap(), 0);
    assert!(select_root(caller, &[b], UID, inspect).is_err());
    assert!(select_root(caller, &[a, a], UID, inspect).is_err());
    let changed = fact(10, 9, 22, UID);
    assert!(select_root(caller, &[a], UID, |pid| if pid == 10 {
        Some(changed)
    } else {
        inspect(pid)
    })
    .is_err());
    let foreign = fact(11, 10, 21, UID + 1);
    assert!(select_root(foreign, &[a], UID, inspect).is_err());

    let system = fact(10, 9, 20, 0);
    let inspect = |pid| {
        [server, system, caller]
            .into_iter()
            .find(|row| row.principal.pid == pid)
    };
    let reported = ReportedRoot {
        pid: 10,
        user_id: 0,
        path: Some("/reported/login".into()),
    };
    let image = |_| Some("/reported/login".to_owned());
    assert!(pin_root(&reported, server, UID, false, inspect, image).is_err());
    assert_eq!(
        pin_root(&reported, server, UID, true, inspect, image).unwrap(),
        system
    );
    assert!(pin_root(&reported, server, UID, true, inspect, |_| Some(
        "/wrong/login".into()
    ))
    .is_err());
    let unrelated_server = fact(12, 1, 30, UID);
    assert!(pin_root(&reported, unrelated_server, UID, true, inspect, image).is_err());
}

#[test]
fn m2_walk_refuses_a_changed_intermediate_parent_even_with_stable_endpoints() {
    let root = fact(10, 9, 20, UID);
    let parent = fact(11, 10, 21, UID);
    let caller = fact(12, 11, 22, UID);
    let mut seen = false;
    let changed = |pid| match pid {
        10 => Some(root),
        11 if !std::mem::replace(&mut seen, true) => Some(parent),
        11 => Some(fact(11, 1, 21, UID)),
        12 => Some(caller),
        _ => None,
    };
    let selected = select_root(
        caller,
        &[Candidate {
            index: 0,
            fact: root,
        }],
        UID,
        changed,
    );
    assert!(matches!(selected, Err(ref error) if error.code == "sender_identity_unverified"));
}

#[test]
fn m2_backend_owner_ignores_argv_and_never_downgrades_a_failed_agent() {
    let root = fact(10, 9, 20, UID);
    let owner = fact(11, 10, 21, UID);
    let caller = fact(12, 11, 22, UID);
    let outside_owner = fact(13, 10, 23, UID);
    let inspect = |pid| {
        [root, owner, caller, outside_owner]
            .into_iter()
            .find(|row| row.principal.pid == pid)
    };
    let mut status = json!({"records":[{"state":"idle", "app":"pi", "effective_app":"pi", "owner":{"pid":11}, "argv":["codex"]}]});
    let first = classify(Some(caller), root, UID, &status, inspect).unwrap();
    assert!(matches!(first, Classification::Agent(ref kind) if kind.agent == AgentKind::Pi));
    status["records"][0]["argv"] = json!(["claude", "--not-an-identity-input"]);
    assert_eq!(
        classify(Some(caller), root, UID, &status, inspect).unwrap(),
        first
    );
    assert!(classify(Some(outside_owner), root, UID, &status, inspect).is_err());
    status["records"][0]["owner"] = json!(null);
    assert!(classify(Some(caller), root, UID, &status, inspect).is_err());
    assert_eq!(
        classify(Some(caller), root, UID, &json!({"records":[]}), inspect).unwrap(),
        Classification::Plain
    );
    assert!(classify(Some(caller), root, UID, &json!({}), inspect).is_err());
}

#[test]
fn m2_pi_resume_is_owner_scoped_and_never_inferred_from_saved_intent() {
    let report = json!({"records":[{"program":"pi", "owner":{"pid":11}, "command":["pi","--session","/probe/thread.jsonl"]}]});
    assert!(reported_session(AgentKind::Pi, 11, &json!({"records":[]}))
        .unwrap()
        .is_none());
    let selected = reported_session(AgentKind::Pi, 11, &report)
        .unwrap()
        .unwrap();
    assert_eq!(selected.value, "/probe/thread.jsonl");
    assert_eq!(selected.kind, "path");
    assert!(reported_session(AgentKind::Pi, 12, &report)
        .unwrap()
        .is_none());
    let mut saved = report;
    saved["records"][0]["source"] = json!("detected");
    assert!(reported_session(AgentKind::Pi, 11, &saved)
        .unwrap()
        .is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn m2_linux_credentials_are_read_from_the_connected_socket() {
    let (local, _client) = tokio::net::UnixStream::pair().unwrap();
    let current = super::linux::kernel_peer(&local).unwrap();
    assert_eq!(current.principal.pid, std::process::id());
    assert_eq!(current, snapshot(std::process::id()).unwrap());
}
