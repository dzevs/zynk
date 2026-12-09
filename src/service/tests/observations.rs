//! Fake provided observations from V5 G03-G11 and the M0 invalidator inventory.
//! No real API parser, event cache, native walk or M0 implementation is carried.
use super::*;
use crate::authority::fixture_owner_observation;
use crate::core::endpoint::fixture_key;

#[derive(Clone)]
pub(super) struct Snapshot {
    sources: Vec<VerifiedSender>,
    targets: Vec<ResolvedTarget>,
}

impl Snapshot {
    fn reported(session: Option<&str>) -> Self {
        Self {
            sources: vec![fixture_owner_observation(
                fixture_key("a"),
                "pi",
                session,
                "owner-1",
            )],
            targets: vec![fixture_target("b")],
        }
    }

    pub(super) fn accepts(&self, source: &VerifiedSender, target: &ResolvedTarget) -> bool {
        let sources: Vec<_> = self
            .sources
            .iter()
            .filter(|entry| entry.endpoint().address() == source.endpoint().address())
            .collect();
        let targets: Vec<_> = self
            .targets
            .iter()
            .filter(|entry| entry.key().address() == target.key().address())
            .collect();
        sources.len() == 1
            && targets.len() == 1
            && sources[0].endpoint() == source.endpoint()
            && sources[0].identity() == source.identity()
            && targets[0].key() == target.key()
    }

    fn bind(&self, engine: &Engine<FakeAdapter>) -> BoundSend {
        let mut input = send(engine);
        input.source = self.sources[0].clone();
        input.target = self.targets[0].clone();
        input
    }
}

#[tokio::test]
async fn fake_observation_partial_ambiguous_rotated_and_changed_proofs_never_reach_input() {
    for change in [
        "missing-source",
        "duplicate-source",
        "root-reused",
        "backend-instance",
        "owner-change",
        "session-change",
        "restored-intent",
        "missing-target",
        "target-reused",
    ] {
        let (_temp, engine, adapter, task) = fixture().await;
        let before = Snapshot::reported(Some("S"));
        let captured = before.bind(&engine);
        let mut current = before.clone();
        match change {
            "missing-source" => current.sources.clear(),
            "duplicate-source" => current.sources.push(current.sources[0].clone()),
            "root-reused" | "backend-instance" => {
                let mut key = current.sources[0].endpoint().clone();
                if change == "root-reused" {
                    key.generation = "root-a-birth-2".into();
                } else {
                    key.backend_instance_id = "restarted-backend".into();
                }
                current.sources[0] = fixture_owner_observation(key, "pi", Some("S"), "owner-1");
            }
            "owner-change" => {
                current.sources[0] =
                    fixture_owner_observation(fixture_key("a"), "pi", Some("S"), "owner-2")
            }
            "session-change" => {
                current.sources[0] =
                    fixture_owner_observation(fixture_key("a"), "pi", Some("new-S"), "owner-1")
            }
            "restored-intent" => current.sources[0] = crate::authority::fixture_intent_sender("a"),
            "missing-target" => current.targets.clear(),
            "target-reused" => {
                let mut key = current.targets[0].key().clone();
                key.generation = "root-b-birth-2".into();
                current.targets[0] =
                    ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into())))
                        .unwrap();
            }
            _ => unreachable!(),
        }
        *adapter.observations.lock().unwrap() = Some(current);
        let result = engine.submit(captured).await.unwrap();
        assert_eq!(result["result"], "failed", "{change}");
        assert!(result.get("proof").is_none(), "{change}");
        assert!(adapter.writes.lock().unwrap().is_empty(), "{change}");
        drop(engine);
        task.join().await.unwrap();
    }
}

#[tokio::test]
async fn fake_observation_reordered_partial_inventory_keeps_only_its_proven_endpoint() {
    let (_temp, engine, adapter, task) = fixture().await;
    let before = Snapshot::reported(Some("S"));
    let mut partial = before.clone();
    partial.sources.push(fixture_owner_observation(
        fixture_key("foreign"),
        "pi",
        Some("other"),
        "other-owner",
    ));
    partial.targets.push(fixture_target("unrelated"));
    for reverse in [false, true] {
        if reverse {
            partial.sources.reverse();
            partial.targets.reverse();
        }
        *adapter.observations.lock().unwrap() = Some(partial.clone());
        let result = engine.submit(before.bind(&engine)).await.unwrap();
        assert_eq!(result["delivery_status"], "submitted");
        assert_eq!(result["from"]["endpoint"], "a");
        assert_eq!(result["to"]["endpoint"], "b");
    }
    assert_eq!(adapter.writes.lock().unwrap().len(), 2);
    // A delayed old observation cannot authorize the captured identity after
    // a replacement. The real adapter's event subscription remains M2.
    let mut replacement = before.clone();
    replacement.sources[0] =
        fixture_owner_observation(fixture_key("a"), "pi", Some("S"), "new-owner");
    *adapter.observations.lock().unwrap() = Some(replacement.clone());
    let old = engine.submit(before.bind(&engine)).await.unwrap();
    assert_eq!(old["result"], "failed");
    assert_eq!(adapter.writes.lock().unwrap().len(), 2);
    assert_eq!(
        engine.submit(replacement.bind(&engine)).await.unwrap()["delivery_status"],
        "submitted"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 3);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn fake_observation_owner_change_during_status_cannot_borrow_a_blocker_or_force_past_proof() {
    let (_temp, engine, adapter, task) = fixture().await;
    let before = Snapshot::reported(Some("S"));
    let mut replacement = before.clone();
    replacement.sources[0] =
        fixture_owner_observation(fixture_key("a"), "pi", Some("S"), "new-owner");
    *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
        state: "blocked".into(),
        kind: Some("question".into()),
        msg: Some("an old record must not confer authority".into()),
    }));
    for force in [false, true] {
        *adapter.observations.lock().unwrap() = Some(before.clone());
        *adapter.replace_on_status.lock().unwrap() = Some(replacement.clone());
        let mut input = before.bind(&engine);
        input.input.force = force;
        let result = engine.submit(input).await.unwrap();
        assert_eq!(result["error"]["code"], "sender_identity_unverified");
        assert!(adapter.writes.lock().unwrap().is_empty());
    }
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn fake_observation_pi_waits_for_the_first_reported_resume_record() {
    let (_temp, engine, adapter, task) = fixture().await;
    let early = Snapshot::reported(None);
    *adapter.observations.lock().unwrap() = Some(early.clone());
    assert_eq!(
        early.sources[0].party().identity_tier.as_deref(),
        Some("backend_owner_verified_only")
    );
    assert!(early.sources[0].party().agent_session.is_none());
    for state in ["idle", "working", "blocked", "done", "error"] {
        *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
            state: state.into(),
            kind: None,
            msg: None,
        }));
        let mut input = early.bind(&engine);
        input.input.force = true;
        assert_eq!(
            engine.submit(input).await.unwrap_err().code,
            "sender_identity_unverified"
        );
    }
    assert!(adapter.writes.lock().unwrap().is_empty());
    // M0: program_resume_changed follows the first prompt; a notification
    // alone is never a session. The next request obtains the current record.
    let reported = Snapshot::reported(Some("reported-after-first-prompt"));
    *adapter.observations.lock().unwrap() = Some(reported.clone());
    let result = engine.submit(reported.bind(&engine)).await.unwrap();
    assert_eq!(result["delivery_status"], "submitted");
    assert_eq!(
        result["from"]["agent_session"]["value"],
        "reported-after-first-prompt"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn fake_observation_restart_leaves_an_orphaned_tunnel_until_provided_takeover_is_live() {
    let (_temp, engine, adapter, task) = fixture().await;
    let before = Snapshot::reported(Some("S"));
    let mut current = before.clone();
    let mut source = fixture_key("a");
    source.backend_instance_id = "new-backend-instance".into();
    source.generation = "fresh-root-a".into();
    current.sources[0] = fixture_owner_observation(source, "pi", Some("new-S"), "fresh-owner");
    let mut target = fixture_key("b");
    target.backend_instance_id = "new-backend-instance".into();
    target.generation = "fresh-root-b".into();
    current.targets[0] =
        ResolvedTarget::from_backend(target.clone(), target.party(Some("pi".into()))).unwrap();
    *adapter.observations.lock().unwrap() = Some(current.clone());
    // Provided-operation observations only, not a transport or remote ledger.
    *adapter.forward.lock().unwrap() = Some(FakeForward {
        present: true,
        live: false,
    });
    let original = current.bind(&engine);
    let failed = engine.submit(original.clone()).await.unwrap();
    assert_eq!(failed["error"]["code"], "backend_host_unreachable");
    assert_eq!(failed["error"]["context"]["effect"], "not_submitted");
    assert!(adapter.writes.lock().unwrap().is_empty());
    // M0: re-running the same backend forward takes over its block. Readiness
    // changes only after that provided operation has actually succeeded.
    *adapter.forward.lock().unwrap() = Some(FakeForward {
        present: true,
        live: true,
    });
    assert_eq!(
        engine.submit(original).await.unwrap(),
        failed,
        "no offline replay after reconnection"
    );
    assert!(adapter.writes.lock().unwrap().is_empty());
    assert_eq!(
        engine.submit(before.bind(&engine)).await.unwrap()["result"],
        "failed"
    );
    assert!(adapter.writes.lock().unwrap().is_empty());
    assert_eq!(
        engine.submit(current.bind(&engine)).await.unwrap()["delivery_status"],
        "submitted"
    );
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}
