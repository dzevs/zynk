use super::*;
use crate::{
    adapters::rex::link::{fixture_pair, LinkReadback},
    bridge::wire::{Hello, Request, Response, Role, Scope},
    core::endpoint::EndpointKey,
};

const LOCAL: Duration = Duration::from_millis(120);
const LINKED: Duration = Duration::from_millis(450);
const CALL: Duration = Duration::from_secs(35);
const PEER_WINDOW: Duration = Duration::from_millis(4500);

#[derive(Clone)]
struct Read {
    linked: bool,
    op: String,
    started: Instant,
    cost: Duration,
}

struct Topology {
    root: TestTempDir,
    paths: PairPaths,
    carrier: Arc<Mutex<Option<crate::bridge::wire::CarrierIds>>>,
}

mod carrier_loss;
mod hello_publication;
mod roster_on_verify;

impl Topology {
    async fn bind_attached(&self, peer_instance: &str) -> (Arc<Runtime>, Context) {
        let side = Role::Attached;
        let (rex, _) = self.adapter(side, (Duration::ZERO, Duration::ZERO));
        let facts = self
            .inspect(&rex, side, RexAdapter::deadline())
            .await
            .unwrap();
        let mut context = context(&facts, side);
        context.peer_instance = peer_instance.into();
        let runtime = Runtime::bind(
            RexLinkConfig {
                role: RexLinkRole::Attached,
                label: None,
                peer_instance: peer_instance.into(),
                holder_dir: self.paths.reverse_target.parent().unwrap().into(),
                attached_dir: self.paths.dial_target.parent().unwrap().into(),
            },
            StoreIdentity {
                backend_host_id: context.local.host_id.clone(),
                zynk_instance_id: context.local.zynk_instance_id.clone(),
            },
            Arc::new(rex),
            &self.root.path().join("api.sock"),
            &self.root.path().join("store.db"),
            &self.root.path().join("state"),
        )
        .await
        .unwrap();
        (Arc::new(runtime), context)
    }
}

impl Runtime {
    pub(in crate::service) async fn fixture_history_attached(
        peer_instance: &str,
    ) -> (Arc<Self>, BoundSocket, TestTempDir) {
        use crate::bridge::wire::{self, ExpectedHello};
        let topology = Topology::new();
        let (runtime, context) = topology.bind_attached(peer_instance).await;
        let mut peer_scope = scope(Role::Holder);
        peer_scope.zynk_instance_id = peer_instance.into();
        let seen = wire::check_hello(
            Hello {
                from: peer_scope.clone(),
                to: context.local.clone(),
                role: Role::Holder,
                carrier: context.carrier.clone(),
            },
            ExpectedHello {
                local: &context.local,
                peer_instance: &context.peer_instance,
                independently_observed_rex: None,
                carrier: &context.carrier,
                role: Role::Holder,
            },
        )
        .unwrap();
        runtime
            .publish_inbound(runtime.observe_presentation(), &context.announcement(&seen))
            .unwrap();
        let outbound = BoundSocket::bind(&topology.paths.reverse_listen)
            .await
            .unwrap();
        (runtime, outbound, topology.root)
    }
}

#[tokio::test]
async fn history_named_g3_attached_refresh_survives_explicit_foreign_adoption() {
    use crate::{
        bridge::wire,
        core::{
            frame::{read_frame_async, write_frame_async},
            header_config::HeaderConfig,
            presentation::{PanePresentation, RosterPane},
        },
        service::Engine,
    };
    use sqlx::Connection;
    use std::future::{poll_fn, Future};
    use std::task::Poll;

    let topology = Topology::new();
    let holder = scope(Role::Holder);
    let (runtime, context) = topology.bind_attached(&holder.zynk_instance_id).await;
    let outbound = BoundSocket::bind(&topology.paths.reverse_listen)
        .await
        .unwrap();
    let path = topology.root.path().join("store.db");
    let mut foreign = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::query("CREATE TABLE unrelated (body TEXT)")
        .execute(&mut foreign)
        .await
        .unwrap();
    foreign.close().await.unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let (writer, actor) = Writer::start(&path, runtime.store.clone(), "foreign-attach".into())
        .await
        .unwrap();
    let epoch = writer.epoch().issue().unwrap();
    let (stop, receiver) = watch::channel(false);
    let mut maintenance = Box::pin(runtime.maintain(writer.clone(), receiver));
    let inspections = runtime.inspections.load(Ordering::Relaxed);
    let first_poll = poll_fn(|cx| Poll::Ready(maintenance.as_mut().poll(cx))).await;
    // The writer's FIFO readiness barrier observes the first check before adopt.
    assert_eq!(writer.ready().await.unwrap_err().code, "store_unavailable");
    let exited = first_poll.is_ready()
        || poll_fn(|cx| Poll::Ready(maintenance.as_mut().poll(cx)))
            .await
            .is_ready();
    assert_eq!(runtime.inspections.load(Ordering::Relaxed), inspections);
    assert!(poll_fn(|cx| Poll::Ready(outbound.listener.poll_accept(cx)))
        .await
        .is_pending());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    let adopted = writer.relocate().await.unwrap();
    assert!(writer.ready().await.is_ok());
    assert!(epoch.belongs_to(writer.epoch()));
    assert_eq!(adopted["imported"], false);
    let saved = Path::new(adopted["moved_to"].as_str().unwrap()).join("store.db");
    assert_eq!(std::fs::read(saved).unwrap(), bytes);

    let engine = Engine::new(writer.clone(), runtime.rex.clone(), HeaderConfig::default());
    let deadline = RexAdapter::deadline();
    let ((), ()) = tokio::join!(
        async {
            let (stream, _) = runtime.accept().await.unwrap();
            let observation = runtime.observe_presentation();
            let (context, socket) = runtime.ingress(stream, deadline).await.unwrap();
            Box::pin(
                engine.serve_peer_observed(socket, context, deadline, |announcement| {
                    runtime.publish_inbound(observation, announcement)
                }),
            )
            .await
            .unwrap();
        },
        async {
            let mut stream = UnixStream::connect(&topology.paths.dial_target)
                .await
                .unwrap();
            let hello = Request::Hello(Hello {
                from: holder.clone(),
                to: context.local.clone(),
                role: Role::Holder,
                carrier: context.carrier.clone(),
            });
            write_frame_async(
                &mut stream,
                &wire::encode(&hello, wire::REQUEST_LIMIT).unwrap(),
                wire::REQUEST_LIMIT,
            )
            .await
            .unwrap();
            let frame = read_frame_async(&mut stream, wire::REPLY_LIMIT)
                .await
                .unwrap();
            assert!(matches!(wire::decode(&frame, wire::REPLY_LIMIT).unwrap(),
                    Response::Hello(reply) if reply.carrier == context.carrier));
        },
    );
    assert!(runtime.history_peer().is_some());
    runtime.demand_presentation();
    assert!(
        !exited,
        "foreign readiness permanently stopped the attached worker before adopted history demand"
    );

    let before_refresh = runtime.inspections.load(Ordering::Relaxed);
    tokio::join!(maintenance.as_mut(), async {
        timeout_at(Instant::now() + Duration::from_secs(12), async {
            let (mut stream, _) = outbound.listener.accept().await.unwrap();
            let body = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
                .await
                .unwrap();
            let Request::Hello(hello) = wire::decode(&body, wire::REQUEST_LIMIT).unwrap() else {
                panic!("the refresh must check Hello");
            };
            assert_eq!(hello.carrier, context.carrier);
            let response = Response::Hello(Hello {
                from: hello.to,
                to: hello.from,
                carrier: hello.carrier,
                role: Role::Holder,
            });
            write_frame_async(
                &mut stream,
                &wire::encode(&response, wire::REPLY_LIMIT).unwrap(),
                wire::REPLY_LIMIT,
            )
            .await
            .unwrap();
            let body = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
                .await
                .unwrap();
            assert!(matches!(
                wire::decode(&body, wire::REQUEST_LIMIT).unwrap(),
                Request::Roster { blocks: None }
            ));
            let response = Response::Roster(Roster {
                panes: vec![RosterPane {
                    kind: "pi".into(),
                    pane: PanePresentation {
                        block: OTHER_DIAL.into(),
                        label: Some("after adopt".into()),
                        suffix: Some("000003".into()),
                    },
                }],
                unavailable: vec![],
            });
            write_frame_async(
                &mut stream,
                &wire::encode(&response, wire::ROSTER_REPLY_LIMIT).unwrap(),
                wire::ROSTER_REPLY_LIMIT,
            )
            .await
            .unwrap();
            while runtime.presentation(&holder.host_id, |view| view.hint(OTHER_DIAL).is_some())
                != Some(true)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("adopted maintenance must finish one bounded checked roster");
        assert_eq!(
            runtime.inspections.load(Ordering::Relaxed),
            before_refresh + 1
        );
        assert!(!runtime.attached_refresh_due());
        assert!(poll_fn(|cx| Poll::Ready(outbound.listener.poll_accept(cx)))
            .await
            .is_pending());
        stop.send_replace(true);
    });
    drop((maintenance, engine, writer));
    actor.join().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn history_named_h1_attached_refresh_has_demand_foreground_and_deadline_bounds() {
    use crate::{
        bridge::wire,
        core::frame::{read_frame_async, write_frame_async},
    };
    use tokio::io::AsyncReadExt;
    let (runtime, outbound, _owned) = Runtime::fixture_history_attached("holder-store").await;
    assert!(runtime.history_peer().is_some());
    let announced = runtime.announced.lock().unwrap().clone().unwrap();
    let initial = runtime
        .display
        .observe()
        .checked(announced.scope(), announced.carrier())
        .unwrap();
    assert!(initial.reserve_refresh());
    tokio::time::advance(Duration::from_secs(45)).await;
    let inspections = runtime.inspections.load(Ordering::Relaxed);
    runtime.probe_presentation(false, false).await;
    assert_eq!(runtime.inspections.load(Ordering::Relaxed), inspections);
    runtime.demand_presentation();
    runtime.foreground.send_replace(1);
    runtime.probe_presentation(false, false).await;
    assert_eq!(runtime.inspections.load(Ordering::Relaxed), inspections);
    runtime.foreground.send_replace(0);
    let start = Instant::now();
    tokio::join!(runtime.probe_presentation(false, false), async {
        let (mut stream, _) = outbound.listener.accept().await.unwrap();
        let hello = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
            .await
            .unwrap();
        let Request::Hello(hello) = wire::decode(&hello, wire::REQUEST_LIMIT).unwrap() else {
            panic!("authenticated Hello must precede the roster")
        };
        assert_eq!(hello.role, Role::Attached);
        let response = Response::Hello(Hello {
            from: hello.to,
            to: hello.from,
            role: Role::Holder,
            carrier: hello.carrier,
        });
        write_frame_async(
            &mut stream,
            &wire::encode(&response, wire::REPLY_LIMIT).unwrap(),
            wire::REPLY_LIMIT,
        )
        .await
        .unwrap();
        let roster = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
            .await
            .unwrap();
        assert!(matches!(
            wire::decode(&roster, wire::REQUEST_LIMIT).unwrap(),
            Request::Roster { blocks: None }
        ));
        tokio::time::advance(RexAdapter::deadline().saturating_duration_since(start)).await;
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
    });
    assert_eq!(runtime.inspections.load(Ordering::Relaxed), inspections + 1);
    runtime.probe_presentation(false, false).await;
    assert_eq!(runtime.inspections.load(Ordering::Relaxed), inspections + 1);
}

impl Topology {
    fn new() -> Self {
        let root = TestTempDir::new();
        let endpoint = |side, name| root.path().join(side).join(name);
        let paths = PairPaths {
            dial_listen: endpoint("holder", "peer-out.sock"),
            dial_target: endpoint("attached", "peer-in.sock"),
            reverse_listen: endpoint("attached", "peer-out.sock"),
            reverse_target: endpoint("holder", "peer-in.sock"),
        };
        Self {
            root,
            paths,
            carrier: Arc::new(Mutex::new(Some(crate::bridge::wire::CarrierIds {
                session: SESSION.into(),
                dial: DIAL.into(),
                listen: LISTEN.into(),
                owner: OWNER.into(),
            }))),
        }
    }

    fn adapter(
        &self,
        role: Role,
        costs: (Duration, Duration),
    ) -> (RexAdapter, Arc<Mutex<Vec<Read>>>) {
        let paths = self.paths.clone();
        let carrier = self.carrier.clone();
        let local = scope(role);
        let remote = scope(other(role));
        let socket = self.root.path().join("rex-server.sock");
        let read_log = Arc::new(Mutex::new(Vec::new()));
        let trace = read_log.clone();
        let adapter = RexAdapter::fixture_timed_reads(Arc::new(move |args, body| {
            let (routed, args) = if args.first() == Some(&"-S") {
                assert_eq!(args[1], LABEL);
                (true, &args[2..])
            } else {
                (false, args)
            };
            let linked = routed || args.starts_with(&["hosts", "check"]);
            let cost = if linked { costs.1 } else { costs.0 };
            let op = if args.starts_with(&["api", "call"]) {
                args[2].to_owned()
            } else {
                args[..2].join(" ")
            };
            trace.lock().unwrap().push(Read {
                linked,
                op,
                started: Instant::now(),
                cost,
            });
            let at = if routed { &remote } else { &local };
            let pair = carrier.lock().unwrap();
            let value = match args {
                ["api", "call", "server.status", "-"] => json!({
                    "host_id":at.host_id,"instance_id":at.rex_instance_id,"pid":std::process::id(),
                    "session_count":1,"api_revision":31,"listeners":[{"endpoint":format!("unix://{}",socket.display()),
                      "transport":"unix","admission":"peer_credentials","primary":true,"addresses":[socket]}]
                }),
                ["api", "call", "server.whoami", "-"] => json!({"principal":{
                    "kind":"peer","transport":"unix","uid":unsafe {libc::geteuid()}
                }}),
                ["api", "call", "server.version", "-"] => json!({
                    "rex_version":"1.0.1","api_revision":31,"dirty":false,"commit":"fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0"
                }),
                ["hosts", "list", "--json"] => {
                    json!({"warnings":[],"hosts":[{"host":{"label":LABEL},"held":false}]})
                }
                ["hosts", "check", LABEL, "--json"] => {
                    json!({"hosts":[{"label":LABEL,"status":"reachable"}]})
                }
                ["forward", "ls", "-A", "--json"] => match pair.as_ref() {
                    Some(ids) => json!({"forwards":[
                      {"session_id":ids.session,"block_id":ids.dial,"direction":"local","state":"active","client":ids.owner,
                        "listen":paths.dial_listen,"connect":paths.dial_target},
                      {"session_id":ids.session,"block_id":ids.listen,"direction":"remote","state":"active","client":ids.owner,
                        "listen":paths.reverse_listen,"connect":paths.reverse_target}
                    ]}),
                    None => json!({"forwards":[]}),
                },
                ["api", "call", "session.list", "-"] => {
                    json!({"sessions":[{"session_id":pair.as_ref().unwrap().session,"label":"carrier"}]})
                }
                ["api", "call", "session.list_blocks", "-"] => {
                    let ids = pair.as_ref().unwrap();
                    json!({"blocks":[
                      {"block_id":ids.dial,"creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.dial","owner":ids.owner,"label":"dial"},
                      {"block_id":ids.listen,"creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.listen","owner":ids.owner,"label":"listen"}
                    ]})
                }
                ["api", "call", "client.list", "-"] => {
                    json!({"clients":[{"client_id":pair.as_ref().unwrap().owner,"connection_state":"connected"}]})
                }
                ["api", "call", "com.superlogical.tunnel.info", "-"] => {
                    let params: serde_json::Value = serde_json::from_slice(body.unwrap()).unwrap();
                    let ids = pair.as_ref().unwrap();
                    let id = params["block_id"].as_str().unwrap();
                    if id == ids.dial {
                        json!({"flavor":"dial","target":paths.dial_target,"client_address":paths.dial_listen,"last_owner":ids.owner})
                    } else {
                        assert_eq!(id, ids.listen);
                        json!({"flavor":"listen","address":paths.reverse_listen,"client_target":paths.reverse_target,"last_owner":ids.owner})
                    }
                }
                _ => panic!("unexpected Rex read {args:?}"),
            };
            (cost, value)
        }));
        (adapter, read_log)
    }

    async fn inspect(
        &self,
        rex: &RexAdapter,
        role: Role,
        deadline: Instant,
    ) -> Result<LinkReadback, SendError> {
        let side = match role {
            Role::Holder => LinkSide::Holder {
                label: LABEL,
                owned_session: SESSION,
            },
            Role::Attached => LinkSide::Attached,
        };
        rex.inspect_link(side, &self.paths, deadline, None).await
    }
}

fn scope(role: Role) -> Scope {
    let name = match role {
        Role::Holder => "holder",
        Role::Attached => "attached",
    };
    Scope {
        host_id: format!("fixture-{name}"),
        rex_instance_id: format!("{name}-run"),
        zynk_instance_id: format!("{name}-store"),
    }
}

fn other(role: Role) -> Role {
    match role {
        Role::Holder => Role::Attached,
        Role::Attached => Role::Holder,
    }
}

fn context(facts: &LinkReadback, role: Role) -> Context {
    let local = scope(role);
    let peer = scope(other(role));
    Context::checked(
        facts,
        &StoreIdentity {
            backend_host_id: local.host_id,
            zynk_instance_id: local.zynk_instance_id,
        },
        &peer.zynk_instance_id,
    )
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn m3_d2_loaded_holder_readback_has_half_budget_and_brackets_the_middle() {
    let topology = Topology::new();
    let (rex, log) = topology.adapter(Role::Holder, (LOCAL, LINKED));
    let started = Instant::now();
    let deadline = RexAdapter::deadline();
    topology
        .inspect(&rex, Role::Holder, deadline)
        .await
        .unwrap();
    let elapsed = started.elapsed();
    eprintln!("loaded holder readback: {} ms", elapsed.as_millis());
    assert!(
        elapsed <= (deadline - started) / 2,
        "loaded readback {elapsed:?} exceeded half the budget"
    );
    let log = log.lock().unwrap();
    let linked: Vec<_> = log.iter().filter(|row| row.linked).collect();
    let status: Vec<_> = linked
        .iter()
        .copied()
        .filter(|row| row.op == "server.status")
        .collect();
    assert_eq!(status.len(), 2);
    assert_eq!(linked.len(), 10);
    let final_forward = *linked
        .iter()
        .rev()
        .find(|row| row.op == "forward ls")
        .unwrap();
    for middle in linked.iter().copied().filter(|row| {
        row.op != "server.status" && row.op != "hosts check" && !std::ptr::eq(*row, final_forward)
    }) {
        assert!(
            middle.started >= status[0].started + status[0].cost,
            "{} started before initial Status finished",
            middle.op
        );
        assert!(
            middle.started + middle.cost <= status[1].started,
            "{} not inside the Status bracket",
            middle.op
        );
    }
    let local_last = log
        .iter()
        .rfind(|row| !row.linked && row.op == "server.status")
        .unwrap();
    assert!(local_last.started + local_last.cost >= status[0].started);
    assert!(local_last.started <= status[1].started + status[1].cost);
    assert_local_bracket(&log, Role::Holder);
}

fn assert_local_bracket(log: &[Read], role: Role) {
    let statuses: Vec<_> = log
        .iter()
        .filter(|row| !row.linked && row.op == "server.status")
        .collect();
    let (auth_close, final_close) = match (role, statuses.as_slice()) {
        (Role::Holder, [first, auth_close, final_close]) => {
            assert_local_auth(log, first, auth_close);
            (auth_close, final_close)
        }
        (Role::Attached, [first, auth_close, pair_open, pair_close, final_close]) => {
            assert_local_auth(log, first, auth_close);
            assert!(auth_close.started + auth_close.cost <= pair_open.started);
            let first_pair_read = log.iter().find(|row| row.op == "forward ls").unwrap();
            assert!(pair_open.started + pair_open.cost <= first_pair_read.started);
            for middle in log.iter().filter(|row| {
                matches!(
                    row.op.as_str(),
                    "session.list_blocks" | "client.list" | "com.superlogical.tunnel.info"
                )
            }) {
                assert!(pair_open.started + pair_open.cost <= middle.started);
                assert!(middle.started + middle.cost <= pair_close.started);
            }
            (auth_close, final_close)
        }
        _ => panic!("unexpected local Status read count for {role:?}"),
    };
    assert!(auth_close.started + auth_close.cost <= final_close.started);
    for middle in log.iter().filter(|row| {
        matches!(
            row.op.as_str(),
            "session.list_blocks" | "client.list" | "com.superlogical.tunnel.info"
        )
    }) {
        assert!(
            middle.started + middle.cost <= final_close.started,
            "final local Status must enclose {}",
            middle.op
        );
    }
}

fn assert_local_auth(log: &[Read], first: &Read, close: &Read) {
    for operation in ["server.whoami", "server.version"] {
        let row = log
            .iter()
            .find(|row| !row.linked && row.op == operation)
            .unwrap();
        assert!(first.started + first.cost <= row.started);
        assert!(row.started + row.cost <= close.started);
    }
}

#[tokio::test(start_paused = true)]
async fn m3_n2_attached_checks_local_auth_and_encloses_the_carrier_pair() {
    let topology = Topology::new();
    let (rex, log) = topology.adapter(Role::Attached, (LOCAL, LINKED));
    topology
        .inspect(&rex, Role::Attached, RexAdapter::deadline())
        .await
        .unwrap();
    assert_local_bracket(&log.lock().unwrap(), Role::Attached);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Overrun {
    None,
    Inspect,
    Hello,
    Resolve,
    Outer,
}

async fn exercise(origin: Role, fault: Overrun) {
    let topology = Topology::new();
    // Bound failures separately from the loaded composition, so a failure
    // earlier in the exchange cannot satisfy a later phase's assertion.
    let costs = match fault {
        Overrun::None => (LOCAL, LINKED),
        Overrun::Inspect => (Duration::from_secs(5), LINKED),
        _ => (Duration::from_millis(5), Duration::from_millis(5)),
    };
    let (origin_rex, _) = topology.adapter(origin, costs);
    let (peer_rex, _) = topology.adapter(other(origin), costs);
    let carrier = crate::bridge::wire::CarrierIds {
        session: SESSION.into(),
        dial: DIAL.into(),
        listen: LISTEN.into(),
        owner: OWNER.into(),
    };
    let (_paths, sender, mut receiver) = fixture_pair(carrier.clone()).await;
    let (dialed, arrival) = tokio::sync::oneshot::channel();
    let hello_started = std::cell::Cell::new(None);
    let resolve_started = std::cell::Cell::new(None);
    let peer_checked = std::cell::Cell::new(false);
    let submit_frames = std::cell::Cell::new(0);
    let peer_scope = scope(other(origin));
    let target = EndpointKey {
        backend_host_id: peer_scope.host_id.clone(),
        backend_instance_id: peer_scope.rex_instance_id.clone(),
        backend: "rex".into(),
        endpoint_id: DIAL.into(),
        generation: "7:32".into(),
    };
    let started = Instant::now();
    let call_deadline = started
        + if fault == Overrun::Outer {
            Duration::from_secs(2)
        } else {
            CALL
        };
    let ((result, end), ()) = tokio::join!(
        async {
            let result = preflight(
                call_deadline,
                target.address(),
                async |deadline| {
                    let facts = topology.inspect(&origin_rex, origin, deadline).await?;
                    Ok(context(&facts, origin))
                },
                async |context: Context, deadline| {
                    hello_started.set(Some(Instant::now()));
                    let announcement = if origin == Role::Attached {
                        let incoming = Hello {
                            from: peer_scope.clone(),
                            to: context.local.clone(),
                            role: Role::Holder,
                            carrier: carrier.clone(),
                        };
                        let checked = context.observe_hello(&sender, incoming)?;
                        Some(context.announcement(&checked))
                    } else {
                        None
                    };
                    dialed.send(()).unwrap();
                    OriginExchange::open(sender, context, announcement.as_ref(), deadline).await
                },
            )
            .await
            .map(|exchange| exchange.destination().key().clone());
            let end = Instant::now();
            (result, end)
        },
        async {
            if arrival.await.is_err() {
                return;
            }
            let facts = topology
                .inspect(&peer_rex, other(origin), RexAdapter::deadline())
                .await
                .unwrap();
            peer_checked.set(true);
            let receiver_scope = context(&facts, other(origin));
            let limit = Instant::now() + CALL;
            let Ok(Request::Hello(hello)) = receiver.read_request(limit).await else {
                return;
            };
            let checked = receiver_scope.observe_hello(&receiver, hello).unwrap();
            if fault == Overrun::Hello || fault == Overrun::Outer {
                sleep(PEER_WINDOW + Duration::from_millis(40)).await;
            }
            if receiver
                .write_response(
                    &Response::Hello(receiver_scope.hello_to(checked.peer().clone())),
                    limit,
                )
                .await
                .is_err()
            {
                return;
            }
            let Ok(Request::Resolve { selector }) = receiver.read_request(limit).await else {
                return;
            };
            assert_eq!(selector, target.address());
            resolve_started.set(Some(Instant::now()));
            let work = if fault == Overrun::Resolve {
                PEER_WINDOW + Duration::from_millis(40)
            } else if fault == Overrun::None {
                Duration::from_millis(2150)
            } else {
                Duration::ZERO
            };
            sleep(work).await;
            if receiver
                .write_response(
                    &Response::Resolved {
                        key: target.clone(),
                        party: Box::new(target.party(None)),
                    },
                    limit,
                )
                .await
                .is_ok()
                && matches!(
                    receiver.read_request(limit).await,
                    Ok(Request::Submit { .. })
                )
            {
                submit_frames.set(1);
            }
        }
    );
    let elapsed = end - started;
    assert_eq!(
        submit_frames.get(),
        0,
        "preflight alone must never dispatch"
    );
    eprintln!(
        "{origin:?} {fault:?}: total={} ms, hello_at={:?}, resolve_at={:?}",
        elapsed.as_millis(),
        hello_started.get().map(|at| at - started),
        resolve_started.get().map(|at| at - started)
    );
    match fault {
        Overrun::None => {
            assert_eq!(result.unwrap(), target);
            assert!(peer_checked.get());
            assert!(
                elapsed > Duration::from_secs(4) && elapsed < Duration::from_secs(6),
                "unexpected composition {elapsed:?}"
            );
        }
        Overrun::Inspect => {
            assert_eq!(result.err().unwrap().code, "backend_unavailable");
            assert_eq!(elapsed, Duration::from_secs(4));
            assert!(hello_started.get().is_none() && !peer_checked.get());
        }
        Overrun::Hello | Overrun::Resolve | Overrun::Outer => {
            assert_eq!(result.err().unwrap().code, "peer_zynk_unavailable");
            let phase_start = if fault == Overrun::Resolve {
                resolve_started.get().unwrap()
            } else {
                hello_started.get().unwrap()
            };
            let until = if fault == Overrun::Outer {
                call_deadline
            } else {
                phase_start + PEER_WINDOW
            };
            assert!(
                end >= until && end <= until + Duration::from_millis(1),
                "{fault:?} used {:?}, expected {:?}",
                end - phase_start,
                until - phase_start
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn m3_d3_loaded_full_preflight_composes_holder_to_attached() {
    exercise(Role::Holder, Overrun::None).await;
}

#[tokio::test(start_paused = true)]
async fn m3_d3_loaded_full_preflight_composes_attached_to_holder() {
    exercise(Role::Attached, Overrun::None).await;
}

#[tokio::test(start_paused = true)]
async fn m3_d3_inspection_overrun_contacts_no_peer() {
    exercise(Role::Attached, Overrun::Inspect).await;
}

#[tokio::test(start_paused = true)]
async fn m3_d3_hello_overrun_is_bounded_before_resolve() {
    exercise(Role::Holder, Overrun::Hello).await;
}

#[tokio::test(start_paused = true)]
async fn m3_d3_resolve_overrun_is_bounded_before_submit() {
    exercise(Role::Attached, Overrun::Resolve).await;
}

#[tokio::test(start_paused = true)]
async fn m3_d3_outer_deadline_caps_a_peer_phase() {
    exercise(Role::Holder, Overrun::Outer).await;
}

#[tokio::test(start_paused = true)]
async fn pane_identity_pi08_one_second_linked_timeout_never_blames_local_reads() {
    let topology = Topology::new();
    // All local setup is immediate; only linked reads exceed the one-second
    // logical budget. No OS process or wall-clock setup races the deadline.
    let (rex, log) = topology.adapter(Role::Holder, (Duration::ZERO, Duration::from_secs(2)));
    let started = Instant::now();
    let error = topology
        .inspect(&rex, Role::Holder, started + Duration::from_secs(1))
        .await
        .err()
        .unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(1));
    assert!(log
        .lock()
        .unwrap()
        .iter()
        .any(|row| row.linked && row.op == "hosts check"));
    assert_eq!(error.code, "backend_host_unreachable");
    assert!(
        error.message.contains("hosts check")
            && error.message.contains(LABEL)
            && !error.message.contains("local"),
        "{error:?}"
    );
    let context = error.context.unwrap();
    assert_eq!(context["rex_operation"], "hosts check");
    assert_eq!(context["rex_scope"], "linked");
}
