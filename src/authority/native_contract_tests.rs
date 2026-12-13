use super::{
    fixture_classify as classify,
    native::{snapshot, Snapshot},
    placement::{pin_root, select_root, Candidate, ReportedRoot},
    principal::ProcessPrincipal,
    rex_owner::{AgentKind, Classification},
};
use serde_json::json;

const UID: u32 = 501;

#[test]
fn pane_identity_pi02_status_records_require_an_array_at_both_gates() {
    let root = fact(10, 9, 20, UID);
    let caller = fact(11, 10, 21, UID);
    let inspect = |pid| {
        [root, caller]
            .into_iter()
            .find(|row| row.principal.pid == pid)
    };
    for source in [Some(caller), None] {
        assert_eq!(
            classify(source, root, UID, &json!({"records": []}), inspect).unwrap(),
            Classification::Plain
        );
        for status in [json!({"records": null}), json!({}), json!({"records": {}})] {
            let error = classify(source, root, UID, &status, inspect)
                .expect_err("API31 absence is an empty array, never null or a missing field");
            assert_eq!(error.code, "sender_identity_unverified");
        }
    }
}

#[test]
fn pane_identity_agy_uses_the_exact_status_app_and_label() {
    assert_eq!(AgentKind::reported("antigravity"), Some(AgentKind::Agy));
    assert_eq!(AgentKind::Agy.label(), "agy");
    for other in ["agy", "Antigravity", "antigravity_cli"] {
        assert_eq!(AgentKind::reported(other), None);
    }
}

#[test]
fn pane_identity_unattributable_caller_has_an_actionable_refusal() {
    let caller = fact(11, 1, 21, UID);
    let error = select_root(caller, &[], UID, |pid| (pid == 11).then_some(caller)).unwrap_err();
    assert_eq!(error.code, "caller_outside_backend");
    assert!(error.message.contains("shared Codex daemon"));
    assert!(error.message.contains("--no-daemon"));
}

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

#[cfg(target_os = "linux")]
#[tokio::test]
async fn m2_linux_credentials_are_read_from_the_connected_socket() {
    let (local, _client) = tokio::net::UnixStream::pair().unwrap();
    let current = super::linux::kernel_peer(&local).unwrap();
    assert_eq!(current.principal.pid, std::process::id());
    assert_eq!(current, snapshot(std::process::id()).unwrap());
}
