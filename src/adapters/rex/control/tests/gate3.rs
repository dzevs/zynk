use super::*;
use crate::{
    adapters::{DeliveryBackend, InputPolicy},
    authority::{
        codex::fixture_control_binding,
        fixture_control_sender, fixture_prove_cleared_owner,
        rex_owner::{AgentKind, Owner},
        PinStorage, RexSenderPin,
    },
    core::{
        header_config::HeaderConfig,
        message::SendCommand,
        submission::{BoundSend, Submission},
    },
    service::Engine,
    store::{
        owner_pins::{OwnerPin, OwnerPins},
        writer::Writer,
        StoreIdentity,
    },
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::io::{AsyncBufReadExt, BufReader};

const SESSION: &str = "ae89dd4d-bc0a-47dd-8e31-5b1cff8f9401";
const CHANGED: &str = "524a2799-7664-4930-8045-23c958cf199c";

struct Scripted(LiveServer, Option<Writer>);

impl DeliveryBackend for Scripted {
    async fn revalidate(&self, _: &VerifiedSender, _: &ResolvedTarget) -> Result<(), SendError> {
        Ok(())
    }
    async fn attempt(
        &self,
        source: Option<&VerifiedSender>,
        target: &ResolvedTarget,
        text: String,
        policy: &impl InputPolicy,
        deadline: Instant,
    ) -> InputResult {
        let prepared =
            Attempt::prepare(self.0.clone(), source.unwrap(), target, deadline, policy).await;
        let (mut attempt, status) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return InputResult::BeforeInput(error),
        };
        let result = match policy.before_paste(status).await {
            Ok(effect) => {
                if let Some(writer) = &self.1 {
                    let source = source.unwrap();
                    let native = source.rex_pin().unwrap().caller;
                    writer
                        .owner_pins(
                            source.endpoint(),
                            OwnerPins::Remember(OwnerPin::from_native(native).unwrap()),
                        )
                        .await
                        .unwrap();
                }
                fence::complete(&mut attempt, text, &effect).await
            }
            Err(error) => InputResult::BeforeInput(error),
        };
        attempt.close().await;
        result
    }
}

struct Scenario {
    before: Option<&'static str>,
    after: Option<&'static str>,
    force: bool,
    fault: Option<&'static str>,
    expected: Option<&'static str>,
}

#[derive(Clone, Copy)]
struct Branch {
    owner: native::Snapshot,
    caller: native::Snapshot,
}

impl Branch {
    fn direct(fact: native::Snapshot) -> Self {
        Self {
            owner: fact,
            caller: fact,
        }
    }
}

async fn sibling_source_owners() -> (Child, native::Snapshot, [Branch; 2]) {
    // Each caller reads the same pipe. Closing stdin releases both callers;
    // their owners and the common root then reap their own children.
    let mut shell = Command::new("/bin/sh")
        .args([
            "-c",
            r#"
exec 3<&0
branch='
    /bin/sh -c "read -r end <&3 || :" &
    caller=$!
    printf "%s %s\n" "$$" "$caller"
    wait "$caller"
'
/bin/sh -c "$branch" &
/bin/sh -c "$branch" &
wait
"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(shell.stdout.take().unwrap()).lines();
    let rows = timeout(Duration::from_secs(2), async {
        [
            lines.next_line().await.unwrap().unwrap(),
            lines.next_line().await.unwrap().unwrap(),
        ]
    })
    .await
    .unwrap();
    let root = native::snapshot(shell.id().unwrap()).unwrap();
    let branches = rows.map(|line| {
        let (owner, caller) = line.split_once(' ').unwrap();
        let owner = native::snapshot(owner.parse().unwrap()).unwrap();
        let caller = native::snapshot(caller.parse().unwrap()).unwrap();
        assert_eq!(owner.parent, root.principal.pid);
        assert_eq!(caller.parent, owner.principal.pid);
        Branch { owner, caller }
    });
    let [a, b] = branches;
    assert_ne!(a.owner.principal.pid, b.owner.principal.pid);
    assert!(!is_native_descendant(a.caller, b.owner));
    assert!(!is_native_descendant(b.caller, a.owner));
    (shell, root, branches)
}

async fn scripted_check(case: Scenario) {
    let temp = TestTempDir::new();
    let socket = temp.path().join("owned-rex.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server_fact = native::snapshot(std::process::id()).unwrap();
    let live = LiveServer {
        record: wire::Server {
            epoch: wire::Epoch {
                host_id: "host".into(),
                instance_id: "rex-instance".into(),
            },
            pid: std::process::id(),
            socket: socket.clone(),
            session_count: 1,
        },
        native: server_fact,
    };
    let child = || {
        let owned = Command::new("/bin/sleep")
            .arg("20")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let fact = native::snapshot(owned.id().unwrap()).unwrap();
        (owned, fact)
    };
    let (mut source_child, source_fact, original, replacement) =
        if case.fault == Some("new-source-owner") {
            let (shell, root, [a, b]) = sibling_source_owners().await;
            (shell, root, a, Some(b))
        } else {
            let (shell, fact) = child();
            (shell, fact, Branch::direct(fact), None)
        };
    let (mut target_child, target_fact) = child();
    let agent = if case.fault == Some("session") {
        AgentKind::Pi
    } else {
        AgentKind::Codex
    };
    let route = |name| Route {
        session: "session:a".into(),
        block: format!("block:{name}"),
        label: name,
    };
    let source_route = route("source".to_owned());
    let target_route = route("target".to_owned());
    let plain = case.fault == Some("pin-at-effect");
    let new_target_owner = case.fault == Some("new-target-owner");
    let plain_churn_at = match case.fault {
        Some("plain-churn-before-enter") => Some(1),
        Some("plain-churn-after-ack") => Some(3),
        _ => None,
    };
    let db = temp.path().join("messages.db");
    let (writer, actor) = Writer::start(
        &db,
        StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "owned".into(),
        },
        "owned".into(),
    )
    .await
    .unwrap();
    let refusal_store = PinStorage::default();
    refusal_store.attach(writer.clone()).unwrap();
    let churn = plain_churn_at.map(|at| {
        let other = endpoint_key(&live.record.epoch, &route("unrelated".into()), source_fact);
        (at, writer.clone(), refusal_store.clone(), other)
    });
    let after_clear = replacement
        .map(|branch| (source_route.clone(), source_fact, branch))
        .or_else(|| {
            new_target_owner.then(|| {
                (
                    target_route.clone(),
                    target_fact,
                    Branch::direct(target_fact),
                )
            })
        })
        .map(|(route, root, branch)| {
            Arc::new(fixture_prove_cleared_owner(
                refusal_store.clone(),
                live.clone(),
                route,
                root,
                branch.owner,
                branch.caller,
            ))
        });
    let mut before_switch = replacement.and(after_clear.clone());
    let key = endpoint_key(&live.record.epoch, &source_route, source_fact);
    let (witness, alter) = fixture_control_binding(&key, original.owner, SESSION);
    let source = fixture_control_sender(
        key,
        (!plain).then_some((agent.label(), SESSION)),
        RexSenderPin {
            terminal: PinnedTerminal {
                route: source_route,
                root: source_fact,
                owner: if plain {
                    Classification::Plain
                } else {
                    Classification::Agent(Owner {
                        agent,
                        native: original.owner,
                    })
                },
            },
            caller: original.caller,
            codex: (!plain && agent == AgentKind::Codex).then_some(witness),
            refusal_store,
        },
    );
    let key = endpoint_key(&live.record.epoch, &target_route, target_fact);
    let target = ResolvedTarget::from_rex(crate::adapters::rex::RexTargetProof {
        party: key.party((!new_target_owner && churn.is_none()).then(|| "pi".into())),
        key,
        terminal: PinnedTerminal {
            route: target_route,
            root: target_fact,
            owner: if new_target_owner || churn.is_some() {
                Classification::Plain
            } else {
                Classification::Agent(Owner {
                    agent: AgentKind::Pi,
                    native: target_fact,
                })
            },
        },
    })
    .unwrap();
    let moved_session = Arc::new(AtomicBool::new(false));
    let moved = moved_session.clone();
    let control = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws=accept_hdr_async(stream, |_:&tokio_tungstenite::tungstenite::handshake::server::Request,mut response:tokio_tungstenite::tungstenite::handshake::server::Response| {
            response.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, PROTOCOL.parse().unwrap()); Ok(response)
        }).await.unwrap();
        assert!(matches!(ws.next().await, Some(Ok(Message::Text(_)))));
        let message = |data: Value| Message::Text(data.to_string().into());
        ws.send(message(json!({"type":"welcome","protocol":PROTOCOL,"api_revision":wire::API,"limits":{"max_message_bytes":1048576}}))).await.unwrap();
        let mut events = Vec::new();
        let mut reads = 0;
        let mut churned = false;
        while let Some(Ok(Message::Text(request))) = ws.next().await {
            let packet: Value = serde_json::from_str(&request).unwrap();
            let source = packet["payload"]["block_id"] == "block:source";
            let fact = if source { source_fact } else { target_fact };
            let reply = match packet["method"].as_str().unwrap() {
                "server.version" => {
                    json!({"rex_version":wire::VERSION,"dirty":false,"api_revision":wire::API,"commit":"fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0"})
                }
                "server.status" => {
                    json!({"host_id":"host","instance_id":"rex-instance","pid":server_fact.principal.pid,"session_count":1,"api_revision":wire::API,"listeners":[{"endpoint":format!("unix://{}",socket.display()),"transport":"unix","admission":"peer_credentials","primary":true,"addresses":[socket]}]})
                }
                "session.attach_all" => json!({}),
                "block.method" => match packet["payload"]["method"].as_str().unwrap() {
                    "process" => {
                        json!({"child":{"pid":fact.principal.pid,"user_id":fact.uid},"foreground":{"pid":fact.principal.pid,"user_id":fact.uid},"last_exit":null})
                    }
                    "program_status" if source && plain => json!({"records":[]}),
                    "program_status" if !source && churn.is_some() => {
                        let (at, writer, storage, other) = churn.as_ref().unwrap();
                        if events.len() == *at && !churned {
                            // An unrelated, live owner arrives while pin storage cannot be read.
                            // This must not interrupt the Plain target's post-paste Rex fence.
                            writer
                                .fixture_sql(
                                    "ALTER TABLE v4_rex_owner_pins RENAME TO fixture_held_pins",
                                )
                                .await
                                .unwrap();
                            let (_, observed) = storage.observe(other, source_fact, None,
                                &json!({"records":[{"app":"pi","owner":{"pid":source_fact.principal.pid}}]}), native::snapshot).unwrap();
                            drop(observed);
                            assert!(writer.owner_pins(other, OwnerPins::Lookup).await.is_err());
                            churned = true;
                        }
                        json!({"records":[]})
                    }
                    "program_status" if !source && new_target_owner && reads == 0 => {
                        reads += 1;
                        json!({"records":[]})
                    }
                    "program_status" => {
                        let owner = if source {
                            if moved.load(Ordering::Acquire) {
                                if let Some(fixture) = before_switch.take() {
                                    // The force barrier has released the writer, but Rex
                                    // has not reported the replacement owner yet.
                                    assert!(!fixture.has_owner_pin().await, "replacement B was already pinned before its status was reported");
                                }
                                replacement.unwrap_or(original).owner
                            } else {
                                original.owner
                            }
                        } else {
                            fact
                        };
                        let mut status = json!({"app":if source {agent.label()}else{"pi"},"owner":{"pid":owner.principal.pid},"state":"working"});
                        if !source {
                            let kind = if reads == 0 { case.before } else { case.after };
                            reads += 1;
                            if let Some(kind) = kind {
                                status["state"] = "blocked".into();
                                status["kind"] = kind.into();
                            }
                        }
                        json!({"records":[status]})
                    }
                    "program_resume_records" if source && agent == AgentKind::Pi => {
                        json!({"records":[{"program":"pi","owner":{"pid":original.owner.principal.pid},"command":["pi","--session",if moved.load(Ordering::Acquire){CHANGED}else{SESSION}]}]})
                    }
                    "program_resume_records"
                        if source
                            && case.fault == Some("source-transport")
                            && moved.load(Ordering::Acquire) =>
                    {
                        break
                    }
                    "program_resume_records" => json!({"records":[]}),
                    "modes" => {
                        json!({"modes":[{"name":"bracketed_paste","number":2004,"set":true}]})
                    }
                    other => panic!("unexpected owned block method {other}"),
                },
                "block.event" => {
                    events.push(packet["payload"]["event"]["type"].clone());
                    json!({})
                }
                other => panic!("unexpected owned control request {other}"),
            };
            ws.send(message(
                json!({"type":"response","id":packet["id"],"payload":reply}),
            ))
            .await
            .unwrap();
        }
        assert!(
            before_switch.is_none(),
            "the replacement status was never checked"
        );
        if let Some((_, writer, _, _)) = churn {
            assert!(churned, "the intended post-paste phase was never reached");
            writer
                .fixture_sql("ALTER TABLE fixture_held_pins RENAME TO v4_rex_owner_pins")
                .await
                .unwrap();
        }
        events
    });
    let barrier = case
        .fault
        .filter(|_| !plain && case.force)
        .map(|_| writer.fixture_hold_force_ack());
    let pin_at_effect = plain.then(|| writer.clone());
    let id = writer.epoch().issue().unwrap();
    let engine = Arc::new(Engine::new(
        writer,
        Arc::new(Scripted(live, pin_at_effect)),
        HeaderConfig::default(),
    ));
    let sent = tokio::spawn({
        let engine = engine.clone();
        let source = source.clone();
        let request_id = id.clone();
        async move {
            engine
                .submit(BoundSend {
                    source,
                    target,
                    input: Submission {
                        command: SendCommand::ZynkSend,
                        request_id,
                        body: "owned body".into(),
                        message_type: None,
                        trace: None,
                        force: case.force,
                        retry_only: false,
                        hints: Default::default(),
                    },
                })
                .await
                .unwrap()
        }
    });
    if let Some((committed, release)) = barrier {
        timeout(Duration::from_secs(2), committed)
            .await
            .unwrap()
            .unwrap();
        match case.fault {
            Some("revoked") => alter(false),
            Some("suspended") => alter(true),
            Some("session" | "source-transport" | "new-source-owner") => {
                moved_session.store(true, Ordering::Release)
            }
            _ => unreachable!(),
        }
        release.send(()).unwrap();
    }
    let outcome = timeout(Duration::from_secs(7), sent)
        .await
        .unwrap()
        .unwrap();
    let events = timeout(Duration::from_secs(2), control)
        .await
        .unwrap()
        .unwrap();
    if let Some(fixture) = after_clear {
        if replacement.is_some() {
            assert!(
                fixture.has_owner_pin().await,
                "the source refusal did not pin replacement B"
            );
        }
        let error = fixture.prove().await.unwrap_err();
        assert_eq!(error.code, "sender_identity_unverified");
        assert_eq!(
            error.context.unwrap()["reason"],
            "live_agent_owner_without_current_status"
        );
    }
    if replacement.is_some() {
        drop(source_child.stdin.take());
        assert!(timeout(Duration::from_secs(2), source_child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    } else {
        source_child.kill().await.unwrap();
    }
    target_child.kill().await.unwrap();
    let matching_row = engine.reconcile(source, id).await.unwrap();
    assert_eq!(outcome["attempt_id"], matching_row["attempt_id"]);
    if let Some(code) = case.expected {
        assert!(
            events.is_empty(),
            "a pre-input refusal sent paste or Enter ({events:?}): {outcome}"
        );
        assert_eq!(
            outcome["error"]["code"], code,
            "expected a failed row: {outcome}"
        );
        assert_eq!(outcome["error"]["context"]["effect"], "not_submitted");
        assert_eq!(matching_row["error"]["code"], code);
    } else {
        assert_eq!(
            outcome["delivery_status"], "submitted",
            "unchanged or nonblocked proof should submit: {outcome}"
        );
        assert_eq!(events, [json!("paste"), json!("key"), json!("key")]);
    }
    assert_eq!(
        outcome["status_override"]["kind"].as_str(),
        if case.force { case.before } else { None }
    );
    assert_eq!(outcome["status_override"], matching_row["status_override"]);
    drop(engine);
    actor.join().await.unwrap();
}

#[tokio::test]
async fn g3g_g1_plain_delivery_does_not_consult_pin_storage_before_enter() {
    scripted_check(Scenario {
        before: None,
        after: None,
        force: false,
        fault: Some("plain-churn-before-enter"),
        expected: None,
    })
    .await;
}

#[tokio::test]
async fn g3g_g1_plain_delivery_does_not_consult_pin_storage_after_ack() {
    scripted_check(Scenario {
        before: None,
        after: None,
        force: false,
        fault: Some("plain-churn-after-ack"),
        expected: None,
    })
    .await;
}

#[tokio::test]
async fn g3e_e2_changed_target_owner_is_pinned_on_the_paste_refusal_path() {
    scripted_check(Scenario {
        before: None,
        after: None,
        force: false,
        fault: Some("new-target-owner"),
        expected: Some("target_not_found"),
    })
    .await;
}

#[tokio::test]
async fn g3f_f1_source_owner_outside_old_callers_tree_is_pinned_before_refusal() {
    scripted_check(Scenario {
        before: Some("permission"),
        after: Some("permission"),
        force: true,
        fault: Some("new-source-owner"),
        expected: Some("sender_identity_unverified"),
    })
    .await;
}

#[tokio::test]
async fn g3d_d4_real_store_pin_seen_only_at_effect_refuses_plain_with_no_input() {
    scripted_check(Scenario {
        before: Some("permission"),
        after: Some("permission"),
        force: true,
        fault: Some("pin-at-effect"),
        expected: Some("sender_identity_unverified"),
    })
    .await;
}

#[tokio::test]
async fn g3d_d5_source_connection_loss_keeps_backend_unavailable() {
    scripted_check(Scenario {
        before: Some("permission"),
        after: Some("permission"),
        force: true,
        fault: Some("source-transport"),
        expected: Some("backend_unavailable"),
    })
    .await;
}

#[tokio::test]
async fn g3_r1_late_block_refuses_without_force() {
    scripted_check(Scenario {
        before: None,
        after: Some("permission"),
        force: false,
        fault: None,
        expected: Some("agent_blocked"),
    })
    .await;
}
#[tokio::test]
async fn g3_r1_late_block_refuses_with_no_committed_audit() {
    scripted_check(Scenario {
        before: None,
        after: Some("permission"),
        force: true,
        fault: None,
        expected: Some("agent_blocked"),
    })
    .await;
}
#[tokio::test]
async fn g3_r1_changed_block_kind_refuses_with_original_audit() {
    scripted_check(Scenario {
        before: Some("question"),
        after: Some("permission"),
        force: true,
        fault: None,
        expected: Some("agent_blocked"),
    })
    .await;
}
#[tokio::test]
async fn g3_r1_unchanged_kind_or_cleared_block_can_submit() {
    for (after, force) in [(Some("question"), true), (None, true), (None, false)] {
        scripted_check(Scenario {
            before: Some("question"),
            after,
            force,
            fault: None,
            expected: None,
        })
        .await;
    }
}
#[tokio::test]
async fn g3_r2_revoked_source_during_force_audit_refuses() {
    scripted_check(Scenario {
        before: Some("question"),
        after: Some("question"),
        force: true,
        fault: Some("revoked"),
        expected: Some("sender_identity_unverified"),
    })
    .await;
}
#[tokio::test]
async fn g3_r2_suspended_source_during_force_audit_refuses() {
    scripted_check(Scenario {
        before: Some("question"),
        after: Some("question"),
        force: true,
        fault: Some("suspended"),
        expected: Some("sender_identity_unverified"),
    })
    .await;
}
#[tokio::test]
async fn g3_r2_session_changes_during_force_audit_refuse() {
    scripted_check(Scenario {
        before: Some("question"),
        after: Some("question"),
        force: true,
        fault: Some("session"),
        expected: Some("sender_identity_unverified"),
    })
    .await;
}
