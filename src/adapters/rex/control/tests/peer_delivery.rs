use super::*;
use crate::{
    authority::{fixture_control_sender, rex_owner::AgentKind, rex_owner::Owner, RexSenderPin},
    bridge::{
        AdmittedPeer, PeerClient, PeerDestination, PeerFailure, PeerFuture, PeerMessage,
        PeerReconciliation,
    },
    core::{
        endpoint::fixture_key, header_config::HeaderConfig, message::SendCommand,
        submission::Submission,
    },
    service::Engine,
    store::{
        owner_pins::{OwnerPin, OwnerPins},
        writer::{OriginAdmission, OriginDraft, Writer, WriterTask},
        StoreIdentity,
    },
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    SourceCurrent,
    SourceStale,
    SourceRevoked,
    DestinationCurrent,
    DestinationRetainedDone,
    DestinationStale,
    DestinationAgyBackground,
    DestinationBlocked,
    DestinationForceChangedKind,
    DestinationRevoked,
    DestinationAfterAckRevoked,
}

impl Scenario {
    fn is_source(self) -> bool {
        matches!(
            self,
            Self::SourceCurrent | Self::SourceStale | Self::SourceRevoked
        )
    }

    fn agent(self) -> AgentKind {
        match self {
            Self::SourceRevoked => AgentKind::Codex,
            Self::DestinationAgyBackground => AgentKind::Agy,
            _ => AgentKind::Pi,
        }
    }
}

struct Facts {
    live: LiveServer,
    root: native::Snapshot,
    route: Route,
}

type ControlLog = (Vec<String>, Vec<String>);

async fn fixture(
    temp: &TestTempDir,
    scenario: Scenario,
) -> (
    RexAdapter,
    Writer,
    WriterTask,
    Facts,
    Child,
    tokio::task::JoinHandle<ControlLog>,
) {
    let socket = temp.path().join("control.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = native::snapshot(std::process::id()).unwrap();
    let child = Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let root = native::snapshot(child.id().unwrap()).unwrap();
    // The fake Rex server is the ancestor of the agy root and cannot prove
    // agy's foreground job, even though it has the same uid.
    let foreground = if scenario == Scenario::DestinationAgyBackground {
        server
    } else {
        root
    };
    let app = if scenario.agent() == AgentKind::Agy {
        "antigravity"
    } else {
        scenario.agent().label()
    };
    let epoch = wire::Epoch {
        host_id: "host".into(),
        instance_id: "rex-instance".into(),
    };
    let route = Route {
        session: "session:fixture".into(),
        block: if scenario.is_source() {
            "block:source"
        } else {
            "block:target"
        }
        .into(),
        label: "owned".into(),
    };
    let status = json!({"host_id":epoch.host_id,"instance_id":epoch.instance_id,
        "pid":server.principal.pid,"session_count":1,"api_revision":wire::API,
        "listeners":[{"endpoint":format!("unix://{}",socket.display()),
            "transport":"unix","admission":"peer_credentials","primary":true,"addresses":[socket]}]});
    let version = json!({"rex_version":wire::VERSION,"dirty":false,"api_revision":wire::API,
        "commit":"fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0"});
    let who = json!({"principal":{"kind":"peer","transport":"unix","uid":server.uid}});
    let path = temp.path().join("read-rex");
    fs::write(
        &path,
        format!(
            r#"#!/bin/sh
shift 5
[ "$1" = api ] && [ "$2" = call ] && [ "$4" = - ] || exit 2
/bin/cat >/dev/null
case "$3" in
server.status) printf '%s\n' '{status}';;
server.whoami) printf '%s\n' '{who}';;
server.version) printf '%s\n' '{version}';;
*) exit 2;;
esac
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let adapter = RexAdapter::fixture_cli(path);
    let (writer, task) = Writer::start(
        &temp.path().join("messages.db"),
        StoreIdentity {
            backend_host_id: epoch.host_id.clone(),
            zynk_instance_id: "owned".into(),
        },
        "owned".into(),
    )
    .await
    .unwrap();
    adapter.pins.attach(writer.clone()).unwrap();
    let block = route.block.clone();
    let server_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(stream, |_: &tokio_tungstenite::tungstenite::handshake::server::Request,
            mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
            response.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, PROTOCOL.parse().unwrap());
            Ok(response)
        }).await.unwrap();
        let message = |value: Value| Message::Text(value.to_string().into());
        assert!(matches!(ws.next().await, Some(Ok(Message::Text(_)))));
        ws.send(message(
            json!({"type":"welcome","protocol":PROTOCOL,"api_revision":wire::API,
            "limits":{"max_message_bytes":1048576}}),
        ))
        .await
        .unwrap();
        let mut events = Vec::new();
        let mut reads = Vec::new();
        let mut modes_read = false;
        while let Some(Ok(Message::Text(frame))) = ws.next().await {
            let frame: Value = serde_json::from_str(&frame).unwrap();
            let payload = &frame["payload"];
            let reply = match frame["method"].as_str().unwrap() {
                "server.version" => version.clone(),
                "server.status" => status.clone(),
                "session.attach_all" => json!({}),
                "block.method" => {
                    assert_eq!(payload["block_id"], block, "validated a different terminal");
                    let method = payload["method"].as_str().unwrap();
                    reads.push(method.to_owned());
                    match method {
                        "process" => json!({"child":{"pid":root.principal.pid,"user_id":root.uid},
                            "foreground":{"pid":foreground.principal.pid,"user_id":foreground.uid},
                            "last_exit": if scenario == Scenario::DestinationStale { json!({"code":0}) } else { Value::Null }}),
                        "program_status" => {
                            if scenario == Scenario::SourceRevoked
                                || scenario == Scenario::DestinationRevoked && modes_read
                                || scenario == Scenario::DestinationAfterAckRevoked
                                    && events.len() == 3
                            {
                                json!({"records":[]})
                            } else {
                                let kind = match scenario {
                                    Scenario::DestinationBlocked if modes_read => {
                                        Some("permission")
                                    }
                                    Scenario::DestinationForceChangedKind if modes_read => {
                                        Some("auth")
                                    }
                                    Scenario::DestinationForceChangedKind => Some("permission"),
                                    _ => None,
                                };
                                json!({"records":[{"app":if scenario == Scenario::SourceStale {"claude"} else {app},"owner":{"pid":root.principal.pid},
                                    "state":if kind.is_some() {"blocked"} else if scenario == Scenario::DestinationRetainedDone {"done"} else {"working"},"kind":kind}]})
                            }
                        }
                        "modes" => {
                            modes_read = true;
                            json!({"modes":[{"name":"bracketed_paste","number":2004,"set":true}]})
                        }
                        _ => panic!("unexpected block read: {method}"),
                    }
                }
                "block.event" => {
                    assert_eq!(payload["block_id"], block);
                    events.push(payload["event"]["type"].as_str().unwrap().to_owned());
                    json!({})
                }
                method => panic!("unexpected request: {method}"),
            };
            ws.send(message(
                json!({"type":"response","id":frame["id"],"payload":reply}),
            ))
            .await
            .unwrap();
        }
        (reads, events)
    });
    let live = LiveServer {
        record: wire::Server {
            epoch,
            pid: server.principal.pid,
            socket,
            session_count: 1,
        },
        native: server,
    };
    (
        adapter,
        writer,
        task,
        Facts { live, root, route },
        child,
        server_task,
    )
}

#[derive(Default)]
struct SubmitCounter(AtomicUsize);

impl PeerClient for SubmitCounter {
    fn deliver(&self, _: PeerMessage, _: Instant, _: InputEffect) -> PeerFuture<'_> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Err(PeerFailure::BeforeDispatch(SendError {
                code: "peer_zynk_unavailable".into(),
                message: "owned Submit observation".into(),
                context: None,
            }))
        })
    }

    fn query(&self, _: PeerReconciliation) -> PeerFuture<'_> {
        panic!("new origin attempt cannot query")
    }
}

fn terminal(facts: &Facts, scenario: Scenario) -> PinnedTerminal {
    PinnedTerminal {
        route: facts.route.clone(),
        root: facts.root,
        owner: Classification::Agent(Owner {
            agent: scenario.agent(),
            native: facts.root,
        }),
    }
}

async fn source_case(scenario: Scenario, code: &str, dispatches: usize) {
    let temp = TestTempDir::new();
    let (adapter, writer, task, facts, mut child, native) = fixture(&temp, scenario).await;
    let key = endpoint_key(&facts.live.record.epoch, &facts.route, facts.root);
    let sender = fixture_control_sender(
        key,
        Some(scenario.agent().label()),
        RexSenderPin {
            terminal: terminal(&facts, scenario),
            caller: facts.root,
            refusal_store: adapter.pins.clone(),
        },
    );
    let mut remote = fixture_key("block:remote");
    remote.backend_host_id = "remote-host".into();
    let target = PeerDestination::checked(remote.clone(), remote.party(Some("pi".into()))).unwrap();
    let peer = Arc::new(SubmitCounter::default());
    let engine = Engine::new(writer.clone(), Arc::new(adapter), HeaderConfig::default())
        .with_peer(peer.clone());
    let request = writer.epoch().issue().unwrap();
    let OriginAdmission::New(prepared) = writer
        .prepare_origin(OriginDraft {
            source: sender,
            selector: target.key().address(),
            input: Submission {
                command: SendCommand::ZynkSend,
                request_id: request,
                body: "owned source".into(),
                message_type: None,
                trace: None,
                force: false,
                retry_only: false,
            },
        })
        .await
        .unwrap()
    else {
        panic!("fresh origin request deduplicated")
    };
    let value = engine.submit_prepared(prepared, target).await.unwrap();
    assert_eq!(peer.0.load(Ordering::SeqCst), dispatches, "{value}");
    assert_eq!(value["error"]["code"], code, "{value}");
    assert_eq!(value["error"]["context"]["effect"], "not_submitted");
    let (reads, events) = timeout(Duration::from_secs(1), native)
        .await
        .unwrap()
        .unwrap();
    assert!(!reads
        .iter()
        .any(|method| method == "program_resume_records"));
    assert!(events.is_empty());
    child.kill().await.unwrap();
    engine.shutdown().await.unwrap();
    drop(engine);
    drop(writer);
    task.join_until(Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
}

async fn destination_case(scenario: Scenario, code: Option<&str>, effects: &[&str]) {
    let temp = TestTempDir::new();
    let (adapter, writer, task, facts, mut child, native) = fixture(&temp, scenario).await;
    let key = endpoint_key(&facts.live.record.epoch, &facts.route, facts.root);
    let target = ResolvedTarget::from_rex(crate::adapters::rex::RexTargetProof {
        party: key.party(Some(scenario.agent().label().into())),
        key: key.clone(),
        terminal: terminal(&facts, scenario),
    })
    .unwrap();
    let mut message = crate::store::writer::peer::tests::message();
    message.target = key.clone();
    message.to = target.party().clone();
    message.force = scenario == Scenario::DestinationForceChangedKind;
    let mut copy = AdmittedPeer::fixture(message);
    copy.target = target;
    let engine = Engine::new(writer.clone(), Arc::new(adapter), HeaderConfig::default());
    let value = engine.receive_peer(copy).await.unwrap();
    if let Some(code) = code {
        assert_eq!(value["error"]["code"], code, "{value}");
        if effects.is_empty() {
            assert_eq!(value["error"]["context"]["effect"], "not_submitted");
        }
    } else {
        assert_eq!(
            value["proof"]["proof_source"], "rex.block.event+send-key",
            "{value}"
        );
        assert_eq!(value["delivery_status"], "submitted");
    }
    let (reads, events) = timeout(Duration::from_secs(1), native)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(events, effects, "{value}");
    assert!(!reads
        .iter()
        .any(|method| method == "program_resume_records"));
    if scenario != Scenario::DestinationStale {
        let pins = writer.owner_pins(&key, OwnerPins::Lookup).await.unwrap();
        assert!(
            pins.contains(&OwnerPin::from_native(facts.root).unwrap()),
            "native target owner was not pinned"
        );
        assert_eq!(
            reads.iter().any(|method| method == "modes"),
            scenario != Scenario::DestinationAgyBackground,
            "foreground refusal must precede mode reads"
        );
    }
    if scenario == Scenario::DestinationForceChangedKind {
        assert_eq!(value["status_override"]["kind"], "permission");
        assert_eq!(value["error"]["context"]["kind"], "auth");
    }
    child.kill().await.unwrap();
    engine.shutdown().await.unwrap();
    drop(engine);
    drop(writer);
    task.join_until(Instant::now() + Duration::from_secs(2))
        .await
        .unwrap();
}

#[tokio::test]
async fn m3_smoke_s1_changed_source_kind_has_zero_submit() {
    source_case(Scenario::SourceStale, "sender_identity_unverified", 0).await;
}

#[tokio::test]
async fn m3_smoke_s1_cleared_codex_status_has_zero_submit() {
    source_case(Scenario::SourceRevoked, "sender_identity_unverified", 0).await;
}

#[tokio::test]
async fn m3_smoke_s1_current_source_reaches_submit() {
    source_case(Scenario::SourceCurrent, "peer_zynk_unavailable", 1).await;
}

#[tokio::test]
async fn m3_smoke_s2_stale_target_has_zero_input() {
    destination_case(Scenario::DestinationStale, Some("target_not_found"), &[]).await;
}

#[tokio::test]
async fn agy_backend_destination_without_foreground_has_zero_input() {
    destination_case(
        Scenario::DestinationAgyBackground,
        Some("target_not_foreground"),
        &[],
    )
    .await;
}

#[tokio::test]
async fn m3_smoke_s2_final_read_block_has_zero_input() {
    destination_case(Scenario::DestinationBlocked, Some("agent_blocked"), &[]).await;
}

#[tokio::test]
async fn m3_smoke_s2_force_cannot_override_a_changed_kind() {
    destination_case(
        Scenario::DestinationForceChangedKind,
        Some("agent_blocked"),
        &[],
    )
    .await;
}

#[tokio::test]
async fn m3_smoke_s2_target_revoked_before_paste_has_zero_input() {
    destination_case(Scenario::DestinationRevoked, Some("target_not_found"), &[]).await;
}

#[tokio::test]
async fn m3_smoke_s2_target_revoked_after_ack_is_unknown() {
    destination_case(
        Scenario::DestinationAfterAckRevoked,
        Some("delivery_unknown"),
        &["paste", "key", "key"],
    )
    .await;
}

#[tokio::test]
async fn m3_smoke_s2_native_destination_submits_without_a_local_source() {
    destination_case(Scenario::DestinationCurrent, None, &["paste", "key", "key"]).await;
}

#[tokio::test]
async fn pane_identity_pi01_retained_done_under_a_live_foreground_wrapper_is_deliverable() {
    destination_case(
        Scenario::DestinationRetainedDone,
        None,
        &["paste", "key", "key"],
    )
    .await;
}
