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
    fn reported() -> Self {
        Self {
            sources: vec![fixture_owner_observation(fixture_key("a"), "pi", "owner-1")],
            targets: vec![fixture_target("b")],
        }
    }

    pub(super) fn accepts(&self, source: &VerifiedSender, target: &ResolvedTarget) -> bool {
        self.accepts_source(source) && self.accepts_target(target)
    }

    pub(super) fn accepts_source(&self, source: &VerifiedSender) -> bool {
        let address = source.endpoint().address();
        let mut matches = self
            .sources
            .iter()
            .filter(|entry| entry.endpoint().address() == address);
        matches.next().is_some_and(|entry| {
            entry.endpoint() == source.endpoint() && entry.identity() == source.identity()
        }) && matches.next().is_none()
    }

    pub(super) fn accepts_target(&self, target: &ResolvedTarget) -> bool {
        let address = target.key().address();
        let mut matches = self
            .targets
            .iter()
            .filter(|entry| entry.key().address() == address);
        matches
            .next()
            .is_some_and(|entry| entry.key() == target.key())
            && matches.next().is_none()
    }

    fn bind(&self, engine: &Engine<FakeAdapter>) -> BoundSend {
        let mut input = send(engine);
        input.source = self.sources[0].clone();
        input.target = self.targets[0].clone();
        input
    }
}

#[tokio::test]
async fn gate3_03_origin_revalidates_source_owner_kind_and_root_before_contact() {
    use std::sync::atomic::Ordering;
    let (_ot, origin, adapter, ow) = fixture().await;
    let (_dt, destination, receiver, dw) = fixture_for("remote-host").await;
    let peer = Arc::new(super::peers::FakePeer::new(destination.clone()));
    let origin = Arc::new(
        Arc::try_unwrap(origin)
            .ok()
            .unwrap()
            .with_peer(peer.clone()),
    );
    let before = Snapshot::reported();
    let mut results = Vec::new();
    for (name, agent, owner, generation) in [
        ("owner", "pi", "owner-2", "root-a-birth-1"),
        ("kind", "codex", "owner-1", "root-a-birth-1"),
        ("root", "pi", "owner-1", "root-a-birth-2"),
        ("missing", "pi", "owner-1", "root-a-birth-1"),
        ("duplicate", "pi", "owner-1", "root-a-birth-1"),
        ("unchanged", "pi", "owner-1", "root-a-birth-1"),
    ] {
        let expected_contacts = if name == "unchanged" { 1 } else { 0 };
        let mut current = before.clone();
        let mut key = fixture_key("a");
        key.generation = generation.into();
        current.sources[0] = fixture_owner_observation(key, agent, owner);
        if name == "missing" {
            current.sources.clear();
        }
        if name == "duplicate" {
            current.sources.push(current.sources[0].clone());
        }
        *adapter.observations.lock().unwrap() = Some(current);
        let mut input = before.bind(&origin);
        let mut target = fixture_key("b");
        target.backend_host_id = "remote-host".into();
        input.target =
            ResolvedTarget::from_backend(target.clone(), target.party(Some("pi".into()))).unwrap();
        input.input.force = true;
        let result = origin.submit(input).await.unwrap();
        results.push((
            name,
            result,
            expected_contacts,
            peer.delivered.load(Ordering::SeqCst),
        ));
    }
    for (case, result, expected, count) in results {
        assert_eq!(count, expected, "{case}: {result}");
        if expected == 0 {
            assert_eq!(
                result["error"]["code"], "sender_identity_unverified",
                "{case}"
            );
        } else {
            assert_eq!(result["delivery_status"], "submitted");
        }
    }
    assert_eq!(receiver.writes.lock().unwrap().len(), 1);
    drop(origin);
    drop(peer);
    drop(destination);
    ow.join().await.unwrap();
    dw.join().await.unwrap();
}

#[tokio::test]
async fn gate3_03_destination_revalidates_generation_after_status_even_with_force() {
    let (_temp, engine, adapter, task) = fixture().await;
    let before = Snapshot::reported();
    let mut changed = before.clone();
    let mut key = fixture_key("b");
    key.generation = "new-generation".into();
    changed.targets[0] =
        ResolvedTarget::from_backend(key.clone(), key.party(Some("pi".into()))).unwrap();
    for force in [false, true] {
        *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
            state: if force { "blocked" } else { "working" }.into(),
            kind: Some("question".into()),
            msg: Some("fixture".into()),
        }));
        *adapter.observations.lock().unwrap() = Some(before.clone());
        *adapter.replace_on_status.lock().unwrap() = Some(changed.clone());
        let mut message = crate::store::writer::peer::tests::message();
        message.force = force;
        let result = engine
            .receive_peer(crate::bridge::AdmittedPeer::fixture(message))
            .await
            .unwrap();
        assert_eq!(result["error"]["code"], "target_identity_unverified");
        assert!(result.get("status_override").is_none());
        assert!(adapter.writes.lock().unwrap().is_empty());
    }
    *adapter.observations.lock().unwrap() = Some(before);
    let mut message = crate::store::writer::peer::tests::message();
    message.force = true;
    let result = engine
        .receive_peer(crate::bridge::AdmittedPeer::fixture(message))
        .await
        .unwrap();
    assert_eq!(result["delivery_status"], "submitted");
    assert_eq!(result["status_override"]["state"], "blocked");
    assert_eq!(adapter.writes.lock().unwrap().len(), 1);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn fake_observation_partial_ambiguous_rotated_and_changed_proofs_never_reach_input() {
    for change in [
        "missing-source",
        "duplicate-source",
        "root-reused",
        "backend-instance",
        "owner-change",
        "kind-change",
        "missing-target",
        "target-reused",
    ] {
        let (_temp, engine, adapter, task) = fixture().await;
        let before = Snapshot::reported();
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
                current.sources[0] = fixture_owner_observation(key, "pi", "owner-1");
            }
            "owner-change" => {
                current.sources[0] = fixture_owner_observation(fixture_key("a"), "pi", "owner-2")
            }
            "kind-change" => {
                current.sources[0] = fixture_owner_observation(fixture_key("a"), "codex", "owner-1")
            }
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
    let before = Snapshot::reported();
    let mut partial = before.clone();
    partial.sources.push(fixture_owner_observation(
        fixture_key("foreign"),
        "pi",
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
    replacement.sources[0] = fixture_owner_observation(fixture_key("a"), "pi", "new-owner");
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
    let before = Snapshot::reported();
    let mut replacement = before.clone();
    replacement.sources[0] = fixture_owner_observation(fixture_key("a"), "pi", "new-owner");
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
async fn pane_identity_observation_pi_before_first_prompt_can_send() {
    let (_temp, engine, adapter, task) = fixture().await;
    let early = Snapshot::reported();
    *adapter.observations.lock().unwrap() = Some(early.clone());
    assert!(early.sources[0].party().identity_tier.is_none());
    for state in ["idle", "working", "done"] {
        *adapter.state.lock().unwrap() = Ok(Some(ProgramStatus {
            state: state.into(),
            kind: None,
            msg: None,
        }));
        let result = engine.submit(early.bind(&engine)).await.unwrap();
        assert_eq!(result["delivery_status"], "submitted");
        assert_eq!(result["from"]["agent"], "pi");
        assert!(result["from"].get("agent_session").is_none());
    }
    assert_eq!(adapter.writes.lock().unwrap().len(), 3);
    drop(engine);
    task.join().await.unwrap();
}

#[tokio::test]
async fn fake_observation_restart_leaves_an_orphaned_tunnel_until_provided_takeover_is_live() {
    let (_temp, engine, adapter, task) = fixture().await;
    let before = Snapshot::reported();
    let mut current = before.clone();
    let mut source = fixture_key("a");
    source.backend_instance_id = "new-backend-instance".into();
    source.generation = "fresh-root-a".into();
    current.sources[0] = fixture_owner_observation(source, "pi", "fresh-owner");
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
