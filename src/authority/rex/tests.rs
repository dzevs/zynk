use super::*;
use crate::{
    adapters::rex::wire::{Epoch, Server},
    authority::principal::ProcessPrincipal,
    core::{message::SendCommand, protocol::SubmitParams},
    store::owner_pins::{OwnerPin, OwnerPins},
};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

#[test]
fn rex_read_cost_future_sizes_of_source_read_phases_are_bounded() {
    let ingress = RexIngress::new(RexAdapter::new());
    let caller = native::snapshot(std::process::id()).unwrap();
    let whoami = Method::Whoami;
    let submit = send();
    let deadline = RexAdapter::deadline();
    let sizes = [
        (
            "whoami",
            std::mem::size_of_val(&ingress.prove(caller, &whoami, deadline)),
        ),
        (
            "submit_source",
            std::mem::size_of_val(&ingress.prove(caller, &submit, deadline)),
        ),
    ];
    eprintln!("source read future sizes (bytes): {sizes:?}");
    for (name, bytes) in sizes {
        assert!(bytes <= 32 * 1024, "{name} future is {bytes} bytes");
    }
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Facts>>);
#[derive(Clone, Copy)]
enum RootFixture {
    Proven(Snapshot),
    NoChild,
    Unproven(u32),
}

struct Facts {
    server: LiveServer,
    root: Snapshot,
    owner: Snapshot,
    caller: Snapshot,
    routes: Vec<Route>,
    snapshots: Vec<Snapshot>,
    unproven_root: Option<u32>,
    roots: HashMap<String, VecDeque<RootFixture>>,
    root_fault: Option<(String, usize, SendError)>,
    status_fault: Option<(String, SendError)>,
    fail_root_after: Option<usize>,
    pause_root: Option<(String, usize, Arc<Notify>, Arc<Notify>)>,
    inventory_reads: usize,
    inventory_failures: usize,
    pause_inventory: Option<(Arc<Notify>, Arc<Notify>)>,
    status_failures: usize,
    pause_after_status_error: Option<(Arc<Notify>, Arc<Notify>)>,
    next_server: Option<LiveServer>,
    statuses: VecDeque<Value>,
}

fn record(pid: u32, birth: u64, parent: u32) -> Snapshot {
    Snapshot {
        principal: ProcessPrincipal {
            pid,
            start_time: birth,
        },
        parent,
        uid: unsafe { libc::geteuid() },
    }
}
fn value(queue: &mut VecDeque<Value>) -> Value {
    if queue.len() > 1 {
        queue.pop_front().unwrap()
    } else {
        queue
            .front()
            .cloned()
            .unwrap_or_else(|| json!({"records":[]}))
    }
}
impl Observations for Fake {
    async fn observe_server(&mut self, _: Instant) -> Result<LiveServer, SendError> {
        let facts = self.0.lock().unwrap();
        Ok(facts.next_server.as_ref().unwrap_or(&facts.server).clone())
    }
    async fn inventory(&mut self, _: Instant) -> Result<(LiveServer, Catalog), SendError> {
        let (server, catalog, pause) = {
            let mut facts = self.0.lock().unwrap();
            facts.inventory_reads += 1;
            if facts.inventory_failures > 0 {
                facts.inventory_failures -= 1;
                return Err(unverified());
            }
            (
                facts.server.clone(),
                Catalog::fixture(facts.server.record.clone(), facts.routes.clone()),
                facts.pause_inventory.take(),
            )
        };
        if let Some((entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
        Ok((server, catalog))
    }
    async fn root(
        &mut self,
        route: &Route,
        _: &LiveServer,
        _: Instant,
    ) -> Result<RootObservation, SendError> {
        let (root, pause) = {
            let mut f = self.0.lock().unwrap();
            if let Some((block, remaining, _)) = &mut f.root_fault {
                if *block == route.block {
                    if *remaining == 0 {
                        return Err(f.root_fault.take().unwrap().2);
                    }
                    *remaining -= 1;
                }
            }
            if let Some(remaining) = &mut f.fail_root_after {
                if *remaining == 0 {
                    f.fail_root_after = None;
                    return Err(unverified());
                }
                *remaining -= 1;
            }
            let pause = match &mut f.pause_root {
                Some((block, reads, _, _)) if *block == route.block => {
                    if *reads == 0 {
                        f.pause_root.take()
                    } else {
                        *reads -= 1;
                        None
                    }
                }
                _ => None,
            };
            let root = if let Some(queue) = f.roots.get_mut(&route.block) {
                let response = if queue.len() > 1 {
                    queue.pop_front().unwrap()
                } else {
                    *queue.front().unwrap()
                };
                match response {
                    RootFixture::Proven(root) => RootObservation::Proven(root),
                    RootFixture::NoChild => RootObservation::NoChild,
                    RootFixture::Unproven(pid) => RootObservation::Unproven(pid),
                }
            } else {
                match (route.block.as_str(), f.unproven_root) {
                    ("block:other", Some(pid)) => RootObservation::Unproven(pid),
                    _ => RootObservation::Proven(f.root),
                }
            };
            (root, pause)
        };
        if let Some((_, _, entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
        Ok(root)
    }
    async fn program_status(&mut self, route: &Route, _: Instant) -> Result<Value, SendError> {
        let mut facts = self.0.lock().unwrap();
        if facts
            .status_fault
            .as_ref()
            .is_some_and(|(block, _)| *block == route.block)
        {
            return Err(facts.status_fault.take().unwrap().1);
        }
        if facts.status_failures > 0 {
            facts.status_failures -= 1;
            facts.pause_inventory = facts.pause_after_status_error.take();
            return Err(unverified());
        }
        Ok(value(&mut facts.statuses))
    }
    fn native(&self, pid: u32) -> Option<Snapshot> {
        self.0
            .lock()
            .unwrap()
            .snapshots
            .iter()
            .find(|row| row.principal.pid == pid)
            .copied()
    }
}
impl IngressState<Fake> {
    fn fixture(agent: Option<&str>) -> Self {
        let server = record(10, 1, 1);
        let root = record(20, 2, 10);
        let owner = record(30, 3, 20);
        let caller = record(40, 4, 30);
        let mut statuses = VecDeque::new();
        if let Some(agent) = agent {
            statuses
                .push_back(json!({"records":[{"app":agent,"owner":{"pid":30},"state":"idle"}]}));
        }
        Self {
            backend: Fake(Arc::new(Mutex::new(Facts {
                server: LiveServer {
                    record: Server {
                        epoch: Epoch {
                            host_id: "host".into(),
                            instance_id: "instance".into(),
                        },
                        pid: 10,
                        socket: PathBuf::from("/owned/rex.sock"),
                        session_count: 1,
                    },
                    native: server,
                },
                root,
                owner,
                caller,
                routes: vec![Route {
                    session: "session:a".into(),
                    block: "block:a".into(),
                    label: "a".into(),
                }],
                snapshots: vec![server, root, owner, caller],
                unproven_root: None,
                roots: HashMap::new(),
                root_fault: None,
                status_fault: None,
                fail_root_after: None,
                pause_root: None,
                inventory_reads: 0,
                inventory_failures: 0,
                pause_inventory: None,
                status_failures: 0,
                pause_after_status_error: None,
                next_server: None,
                statuses,
            }))),
            pins: PinStorage::fixture_without_writer(),
        }
    }
    async fn admit(&self, method: &Method) -> Result<VerifiedSender, SendError> {
        let caller = self.backend.0.lock().unwrap().caller;
        self.prove(caller, method, RexAdapter::deadline()).await
    }
    async fn start(&self) -> VerifiedSender {
        self.admit(&send()).await.unwrap()
    }
    fn edit(&self, f: impl FnOnce(&mut Facts)) {
        f(&mut self.backend.0.lock().unwrap());
    }
}

fn send() -> Method {
    Method::Submit(SubmitParams {
        command: SendCommand::ZynkSend,
        target: "target".into(),
        body: "owned".into(),
        message_type: None,
        trace: None,
        request_id: None,
        force: false,
    })
}

async fn pane_identity_agent_without_resume(app: &str, label: &str) {
    let service = IngressState::fixture(Some(app));
    let sender = service.admit(&send()).await.unwrap();
    assert_eq!(sender.party().agent.as_deref(), Some(label));
    assert!(sender.party().agent_session.is_none());
    assert!(sender.party().identity_tier.is_none());
    assert!(sender.party().session_provenance.is_none());
    for field in ["session", "tier", "provenance"] {
        assert!(sender.identity().get(field).is_none(), "{field}");
    }
}

#[tokio::test]
async fn pane_identity_claude_status_without_resume() {
    pane_identity_agent_without_resume("claude", "claude").await;
}

#[tokio::test]
async fn pane_identity_codex_status_without_hook() {
    pane_identity_agent_without_resume("codex", "codex").await;
}

#[tokio::test]
async fn pane_identity_pi_status_without_resume() {
    pane_identity_agent_without_resume("pi", "pi").await;
}

#[tokio::test]
async fn pane_identity_agy_status_without_reporter() {
    pane_identity_agent_without_resume("antigravity", "agy").await;
}

#[tokio::test]
async fn pane_identity_pi01_surviving_wrapper_keeps_the_pane_reported_label() {
    let service = IngressState::fixture(Some("codex"));
    service.edit(|facts| {
        // Rex attributed the exited reporter's status to its foreground wrapper.
        // A separate live tool branch is still beneath that same wrapper.
        let reporter = record(35, 5, facts.owner.principal.pid);
        facts.snapshots.push(reporter);
        facts.snapshots.retain(|row| *row != reporter);
        assert_ne!(facts.caller.parent, reporter.principal.pid);
        assert_eq!(facts.caller.parent, facts.owner.principal.pid);
        facts.statuses = VecDeque::from([json!({"records":[{
            "app":"codex", "owner":{"pid":facts.owner.principal.pid}, "state":"done"
        }]})]);
    });
    let sender = service.admit(&send()).await.unwrap();
    assert_eq!(sender.party().agent.as_deref(), Some("codex"));
    // This deliberately pins the documented out-of-boundary wrapper behavior.
    assert_eq!(sender.party().pane.as_deref(), Some("host/rex/block:a"));
}

#[tokio::test]
async fn pane_identity_whoami_has_the_live_kind_and_inbox_only_needs_scope() {
    let service = IngressState::fixture(Some("antigravity"));
    let sender = service.admit(&Method::Whoami).await.unwrap();
    assert_eq!(sender.party().agent.as_deref(), Some("agy"));
    service.edit(|facts| facts.status_failures = 1);
    let scope = service
        .admit(&Method::Inbox {
            agent: None,
            limit: 20,
        })
        .await
        .unwrap();
    assert_eq!(scope.endpoint(), sender.endpoint());
    assert!(scope.party().agent.is_none());
}

#[tokio::test]
async fn pane_identity_kind_change_during_admission_refuses() {
    let service = IngressState::fixture(Some("pi"));
    service.edit(|facts| {
        facts
            .statuses
            .push_back(json!({"records":[{"app":"codex","owner":{"pid":30},"state":"idle"}]}));
    });
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
}

#[tokio::test]
async fn pane_identity_plain_does_not_depend_on_resume_reports() {
    let service = IngressState::fixture(None);
    let sender = service.admit(&send()).await.unwrap();
    assert!(sender.party().agent.is_none());
    assert!(sender.party().agent_session.is_none());
    assert!(sender.party().identity_tier.is_none());
}

fn owner_pin_fixture(agent: &str, root: Snapshot, owner: Snapshot) -> IngressState<Fake> {
    let mut service = IngressState::fixture(Some(agent));
    service.pins = PinStorage::default();
    service.edit(|s| {
        s.root = root;
        s.owner = owner;
        s.caller = owner;
        s.snapshots = vec![s.server.native, root, owner];
        s.statuses = VecDeque::from([
            json!({"records":[{"app":agent,"owner":{"pid":owner.principal.pid},"state":"idle"}]}),
        ]);
        if agent != "codex" {}
    });
    service
}

async fn pin_store(path: &std::path::Path) -> (Writer, crate::store::writer::WriterTask) {
    Writer::start(
        path,
        crate::store::StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "owned".into(),
        },
        "owned".into(),
    )
    .await
    .unwrap()
}

fn pin_scope(service: &IngressState<Fake>) -> EndpointKey {
    let facts = service.backend.0.lock().unwrap();
    endpoint_key(&facts.server.record.epoch, &facts.routes[0], facts.root)
}

fn clear_program(service: &IngressState<Fake>) {
    service.edit(|s| {
        s.statuses.clear();
    });
}

pub(crate) struct ClearedOwnerFixture(IngressState<Fake>, OwnerPin);

impl ClearedOwnerFixture {
    pub(crate) async fn has_owner_pin(&self) -> bool {
        let mut found = false;
        self.0
            .pins
            .check_plain(&pin_scope(&self.0), None, RexAdapter::deadline(), |pins| {
                found |= pins.contains(&self.1);
                Ok(())
            })
            .await
            .unwrap();
        found
    }

    pub(crate) async fn prove(&self) -> Result<VerifiedSender, SendError> {
        self.0.admit(&send()).await
    }
}

pub(crate) fn fixture_prove_cleared_owner(
    pins: PinStorage,
    server: LiveServer,
    route: Route,
    root: Snapshot,
    owner: Snapshot,
    caller: Snapshot,
) -> ClearedOwnerFixture {
    let mut service = IngressState::fixture(None);
    service.pins = pins;
    service.edit(|facts| {
        facts.root = root;
        facts.caller = caller;
        facts.snapshots = vec![server.native, root, owner, caller];
        facts.server = server;
        facts.routes = vec![route];
    });
    ClearedOwnerFixture(service, OwnerPin::from_native(owner).unwrap())
}

async fn join_pin_store(actor: crate::store::writer::WriterTask) {
    actor
        .join_until(Instant::now() + Duration::from_secs(3))
        .await
        .unwrap();
}

fn assert_pinned_refusal(error: SendError) {
    assert_eq!(error.code, "sender_identity_unverified");
    assert_eq!(
        error.context.unwrap()["reason"],
        "live_agent_owner_without_current_status"
    );
}

#[tokio::test]
async fn g3g_g2_pending_full_then_clear_refuses_only_the_affected_scope() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", root, root);
    service.pins.attach(writer.clone()).unwrap();
    let lost = pin_scope(&service);
    writer.fixture_sql("CREATE TEMP TRIGGER fixture_pin_fail BEFORE INSERT ON main.v4_rex_owner_pins BEGIN SELECT RAISE(ABORT,'owned pin fault'); END").await.unwrap();
    service.pins.fixture_fill_pending(lost.clone(), root);
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "owner_pin_limit"
    );
    clear_program(&service);
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "owner_pin_limit"
    );
    service.edit(|facts| facts.routes[0].block = "block:other".into());
    assert_eq!(service.admit(&send()).await.unwrap().party().agent, None);

    // Inventory finds a retirement candidate, but the recheck disagrees.
    service.edit(|facts| {
        facts.routes[0].block = lost.endpoint_id.clone();
        facts.server.record.epoch.instance_id = "retirement-candidate".into();
        let mut future = facts.server.clone();
        future.record.epoch.instance_id = "during-recheck".into();
        facts.next_server = Some(future);
    });
    assert_eq!(
        service
            .pins
            .lost_retirement_candidates(&pin_scope(&service))
            .as_slice(),
        std::slice::from_ref(&lost)
    );
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
    service.edit(|facts| {
        facts.server.record.epoch.instance_id = lost.backend_instance_id.clone();
        facts.next_server = None;
    });
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "owner_pin_limit"
    );

    // Both reads now establish a distinct Rex instance, retiring the exact old key.
    service.edit(|facts| facts.server.record.epoch.instance_id = "proven-new".into());
    assert_eq!(service.admit(&send()).await.unwrap().party().agent, None);
    service
        .pins
        .check_plain(&lost, None, RexAdapter::deadline(), |_| Ok(()))
        .await
        .unwrap();
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3g_g3_retiring_a_durable_scope_invalidates_its_confirmed_pin() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let owner = OwnerPin::from_native(root).unwrap();
    let service = owner_pin_fixture("pi", root, root);
    service.pins.attach(writer.clone()).unwrap();
    let old = pin_scope(&service);
    assert!(service.admit(&send()).await.is_ok());
    assert!(writer.owner_pin_confirmed(&old, owner));

    service.edit(|facts| facts.server.record.epoch.instance_id = "proven-new".into());
    assert!(service.admit(&send()).await.is_ok());
    assert!(writer.owner_pin_confirmed(&pin_scope(&service), owner));
    assert!(!writer.owner_pin_confirmed(&old, owner));
    assert!(writer
        .owner_pins(&old, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3g_g4_cancelled_prove_keeps_the_observed_owner_pending() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = Arc::new(owner_pin_fixture("pi", root, root));
    service.pins.attach(writer.clone()).unwrap();
    let key = pin_scope(&service);
    let mut old = key.clone();
    old.backend_instance_id = "retired".into();
    writer
        .owner_pins(
            &old,
            OwnerPins::Remember(OwnerPin::from_native(root).unwrap()),
        )
        .await
        .unwrap();
    writer.fixture_sql("CREATE TEMP TRIGGER fixture_pin_fail BEFORE INSERT ON main.v4_rex_owner_pins BEGIN SELECT RAISE(ABORT,'owned pin fault'); END").await.unwrap();
    let entered = Arc::new(Notify::new());
    service.edit(|facts| {
        facts.pause_root = Some((
            key.endpoint_id.clone(),
            1,
            entered.clone(),
            Arc::new(Notify::new()),
        ));
    });
    let task = tokio::spawn({
        let service = service.clone();
        async move { service.admit(&send()).await }
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    assert_eq!(service.pins.pending_count(), 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(writer
        .owner_pins(&key, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(service.pins.pending_count(), 1);
    clear_program(&service);
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3f_f1_sql_failure_then_status_clear_refuses_without_a_durable_row() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", root, root);
    service.pins.attach(writer.clone()).unwrap();
    writer.fixture_sql("CREATE TEMP TRIGGER fixture_pin_fail BEFORE INSERT ON main.v4_rex_owner_pins BEGIN SELECT RAISE(ABORT,'owned pin fault'); END").await.unwrap();
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "owner_pin_unavailable"
    );
    clear_program(&service);
    let scope = pin_scope(&service);
    assert!(writer
        .owner_pins(&scope, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    let (server, route) = {
        let facts = service.backend.0.lock().unwrap();
        (facts.server.clone(), facts.routes[0].clone())
    };
    let rows = observe_topology(
        &mut service.backend.clone(),
        &service.pins,
        std::slice::from_ref(&route),
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap();
    let rows = rows.participants;
    assert_eq!(rows[0].identity_verification.as_deref(), Some("unverified"));
    assert_eq!(rows[0].agent, None);
    let target = observe_target(
        &mut service.backend.clone(),
        &service.pins,
        &route,
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap_err();
    assert_eq!(target.code, "target_not_found");
    assert_eq!(
        target.context.unwrap()["reason"],
        "live_agent_owner_without_current_status"
    );
    assert_eq!(service.pins.pending_count(), 1);
    writer
        .fixture_sql("DROP TRIGGER fixture_pin_fail")
        .await
        .unwrap();
    service.pins.retry_pending();
    assert_eq!(
        writer.owner_pins(&scope, OwnerPins::Lookup).await.unwrap(),
        [OwnerPin::from_native(root).unwrap()]
    );
    assert_eq!(service.pins.pending_count(), 0);
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3f_f1_unprovable_report_cannot_pin_a_genuine_shell() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", root, root);
    service.pins.attach(writer.clone()).unwrap();
    service.edit(|facts| {
        facts.statuses = VecDeque::from([json!({"records":[{
            "app":"pi", "owner":{"pid":u32::MAX}, "state":"idle"
        }]})]);
    });
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
    assert_eq!(service.pins.pending_count(), 0);
    let scope = pin_scope(&service);
    assert!(writer
        .owner_pins(&scope, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    clear_program(&service);
    let plain = service.admit(&send()).await.unwrap();
    assert_eq!(plain.party().agent, None);
    drop(plain);
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3f_f1_retry_prunes_an_owner_only_after_native_death() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let mut child = tokio::process::Command::new("/bin/sleep")
        .arg("20")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let owner = native::snapshot(child.id().unwrap()).unwrap();
    let service = owner_pin_fixture("pi", root, owner);
    service.pins.attach(writer.clone()).unwrap();
    writer.fixture_sql("CREATE TEMP TRIGGER fixture_pin_fail BEFORE INSERT ON main.v4_rex_owner_pins BEGIN SELECT RAISE(ABORT,'owned pin fault'); END").await.unwrap();
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "owner_pin_unavailable"
    );
    let scope = pin_scope(&service);
    service.pins.retry_pending();
    assert!(writer
        .owner_pins(&scope, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(service.pins.pending_count(), 1);
    child.kill().await.unwrap();
    assert!(OwnerPin::from_native(owner).unwrap().dead());
    service.pins.retry_pending();
    assert_eq!(service.pins.pending_count(), 0);
    clear_program(&service);
    service.edit(|facts| {
        facts.caller = root;
        facts.snapshots.retain(|fact| *fact != owner);
    });
    let plain = service.admit(&send()).await.unwrap();
    assert_eq!(plain.party().agent, None);
    drop(plain);
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3f_f1_target_recheck_error_keeps_the_already_verified_owner() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", root, root);
    service.pins.attach(writer.clone()).unwrap();
    let (server, route) = {
        let facts = service.backend.0.lock().unwrap();
        (facts.server.clone(), facts.routes[0].clone())
    };
    service.edit(|facts| facts.fail_root_after = Some(1));
    assert!(observe_target(
        &mut service.backend.clone(),
        &service.pins,
        &route,
        &server,
        RexAdapter::deadline()
    )
    .await
    .is_err());
    clear_program(&service);
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3f_f1_topology_abort_keeps_a_prior_routes_verified_owner() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", root, root);
    service.pins.attach(writer.clone()).unwrap();
    let (server, routes) = {
        let facts = service.backend.0.lock().unwrap();
        let mut other = facts.routes[0].clone();
        other.block = "block:other".into();
        (facts.server.clone(), [facts.routes[0].clone(), other])
    };
    service.edit(|facts| facts.fail_root_after = Some(2));
    assert!(observe_topology(
        &mut service.backend.clone(),
        &service.pins,
        &routes,
        &server,
        RexAdapter::deadline()
    )
    .await
    .is_err());
    clear_program(&service);
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3f_f2_duplicate_pin_never_attempts_retirement_even_with_a_plan() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", root, root);
    let current = pin_scope(&service);
    let mut prior = current.clone();
    prior.backend_instance_id = "prior".into();
    let pin = OwnerPin::from_native(root).unwrap();
    for scope in [&prior, &current] {
        writer
            .owner_pins(scope, OwnerPins::Remember(pin))
            .await
            .unwrap();
    }
    let plan = writer.owner_pin_retirement(&current).await.unwrap();
    assert!(!plan.is_empty());
    writer.fixture_sql("CREATE TEMP TRIGGER fixture_retirement_fail BEFORE DELETE ON main.v4_rex_owner_pins BEGIN SELECT RAISE(ABORT,'owned retirement fault'); END").await.unwrap();
    writer
        .owner_pins_with_retirement(&current, OwnerPins::Remember(pin), plan)
        .await
        .unwrap();
    assert_eq!(
        writer.owner_pins(&prior, OwnerPins::Lookup).await.unwrap(),
        [pin]
    );
    assert_eq!(
        writer
            .owner_pins(&current, OwnerPins::Lookup)
            .await
            .unwrap(),
        [pin]
    );
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3e_e4_outside_owner_caller_fails_but_still_records_the_observed_owner() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let mut child = tokio::process::Command::new("/bin/sleep")
        .arg("20")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let owner = native::snapshot(child.id().unwrap()).unwrap();
    let service = owner_pin_fixture("codex", root, owner);
    service.pins.attach(writer.clone()).unwrap();
    service.edit(|facts| facts.caller = root);
    let error = service.admit(&send()).await.unwrap_err();
    assert_eq!(error.code, "sender_identity_unverified");
    assert!(
        error.context.is_none(),
        "the refusal must be about placement, not a prior clear"
    );
    service.edit(|facts| facts.caller = owner);
    clear_program(&service);
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    child.kill().await.unwrap();
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3e_e4_retirement_recheck_refusal_pins_only_the_observed_scope() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", root, root);
    service.pins.attach(writer.clone()).unwrap();
    let scope = pin_scope(&service);
    let mut prior = scope.clone();
    prior.backend_instance_id = "prior".into();
    let pin = OwnerPin::from_native(root).unwrap();
    writer
        .owner_pins(&prior, OwnerPins::Remember(pin))
        .await
        .unwrap();
    service.edit(|facts| {
        let mut new = facts.server.clone();
        new.record.epoch.instance_id = "during-recheck".into();
        facts.next_server = Some(new);
    });
    let error = service.admit(&send()).await.unwrap_err();
    assert_eq!(error.code, "sender_identity_unverified");
    assert_eq!(
        writer.owner_pins(&prior, OwnerPins::Lookup).await.unwrap(),
        [pin]
    );
    service.edit(|facts| facts.next_server = None);
    clear_program(&service);
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3d_d2_unbound_agent_beneath_intermediate_shell_never_downgrades() {
    for agent in ["codex", "claude", "pi"] {
        let temp = crate::test_support::TestTempDir::new();
        let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
        let root = native::snapshot(std::process::id()).unwrap();
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("20")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let owner = native::snapshot(child.id().unwrap()).unwrap();
        assert_ne!(root.principal.pid, owner.principal.pid);
        let service = owner_pin_fixture(agent, root, owner);
        service.edit(|s| {
            let shell = record(41, owner.principal.start_time + 1, owner.principal.pid);
            let caller = record(42, owner.principal.start_time + 2, shell.principal.pid);
            s.caller = caller;
            s.snapshots.extend([shell, caller]);
        });
        service.pins.attach(writer.clone()).unwrap();
        assert_eq!(
            service
                .admit(&send())
                .await
                .unwrap()
                .party()
                .agent
                .as_deref(),
            Some(agent)
        );
        let scope = pin_scope(&service);
        let pins = writer.owner_pins(&scope, OwnerPins::Lookup).await.unwrap();
        clear_program(&service);
        assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
        assert_eq!(pins, [OwnerPin::from_native(owner).unwrap()]);
        child.kill().await.unwrap();
        drop(service);
        drop(writer);
        join_pin_store(actor).await;
    }
}

#[tokio::test]
async fn g3d_d2_target_only_observed_owner_is_pinned_before_any_sender_proof() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let owner = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("codex", owner, owner);
    service.pins.attach(writer.clone()).unwrap();
    let (server, route) = {
        let facts = service.backend.0.lock().unwrap();
        (facts.server.clone(), facts.routes[0].clone())
    };
    let target = observe_target(
        &mut service.backend.clone(),
        &service.pins,
        &route,
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap();
    assert!(matches!(target.owner, Classification::Agent(_)));
    clear_program(&service);
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3e_e3_topology_degrades_only_the_route_with_a_failed_pin() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("codex", root, root);
    service.pins.attach(writer.clone()).unwrap();
    writer.fixture_sql("CREATE TEMP TRIGGER refuse_route BEFORE INSERT ON main.v4_rex_owner_pins WHEN NEW.endpoint_id='block:a' BEGIN SELECT RAISE(ABORT,'owned route pin fault'); END").await.unwrap();
    let (server, routes) = {
        let facts = service.backend.0.lock().unwrap();
        let mut sibling = facts.routes[0].clone();
        sibling.block = "block:sibling".into();
        (facts.server.clone(), [facts.routes[0].clone(), sibling])
    };
    let rows = observe_topology(
        &mut service.backend.clone(),
        &service.pins,
        &routes,
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap();
    let rows = rows.participants;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].pane.as_deref(), Some("host/rex/block:a"));
    assert_eq!(rows[0].identity_verification.as_deref(), Some("unverified"));
    assert!(rows[0].agent.is_none());
    assert_eq!(rows[1].pane.as_deref(), Some("host/rex/block:sibling"));
    assert_eq!(rows[1].agent.as_deref(), Some("codex"));
    assert_eq!(
        observe_target(
            &mut service.backend.clone(),
            &service.pins,
            &routes[0],
            &server,
            RexAdapter::deadline()
        )
        .await
        .unwrap_err()
        .code,
        "owner_pin_unavailable"
    );
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3d_d3_delayed_retirement_does_not_remove_a_later_scope() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("codex", root, root);
    let earlier = pin_scope(&service);
    let mut current = earlier.clone();
    current.backend_instance_id = "current".into();
    let mut later = current.clone();
    later.backend_instance_id = "later".into();
    let pin = OwnerPin::from_native(root).unwrap();
    writer
        .owner_pins(&earlier, OwnerPins::Remember(pin))
        .await
        .unwrap();
    let checked = writer.owner_pin_retirement(&current).await.unwrap();
    writer
        .owner_pins(&later, OwnerPins::Remember(pin))
        .await
        .unwrap();
    writer
        .owner_pins_with_retirement(&current, OwnerPins::Remember(pin), checked)
        .await
        .unwrap();
    assert!(writer
        .owner_pins(&earlier, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        writer.owner_pins(&later, OwnerPins::Lookup).await.unwrap(),
        [pin]
    );
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3_r3_status_clear_never_downgrades_existing_owner_after_daemon_restart() {
    use crate::{
        adapters::{DeliveryBackend, InputResult},
        core::{
            endpoint::{fixture_target, ResolvedTarget},
            header_config::HeaderConfig,
            submission::{BoundSend, Submission},
        },
        service::Engine,
        test_support::TestTempDir,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Default)]
    struct Input(AtomicUsize);
    impl DeliveryBackend for Input {
        async fn revalidate(
            &self,
            _: &VerifiedSender,
            _: &ResolvedTarget,
        ) -> Result<(), SendError> {
            Ok(())
        }
        async fn input(&self, _: &ResolvedTarget, _: String) -> InputResult {
            self.0.fetch_add(1, Ordering::Relaxed);
            InputResult::Accepted(crate::adapters::InputProof::fake())
        }
    }
    fn submission(engine: &Engine<Input>, source: VerifiedSender) -> BoundSend {
        BoundSend {
            source,
            target: fixture_target("different"),
            input: Submission {
                command: SendCommand::ZynkSend,
                request_id: engine.writer.epoch().issue().unwrap(),
                body: "owned R3 test".into(),
                message_type: None,
                trace: None,
                force: false,
                retry_only: false,
            },
        }
    }
    for agent in ["codex", "claude", "pi"] {
        let temp = TestTempDir::new();
        let path = temp.path().join("messages.db");
        let (writer, actor) = pin_store(&path).await;
        let root = native::snapshot(std::process::id()).unwrap();
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("20")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let owner = native::snapshot(child.id().unwrap()).unwrap();
        let first = owner_pin_fixture(agent, root, owner);
        first.pins.attach(writer.clone()).unwrap();
        if agent == "codex" {
            first.start().await;
        }
        assert_eq!(
            first.admit(&send()).await.unwrap().party().agent.as_deref(),
            Some(agent)
        );
        let scope = pin_scope(&first);
        clear_program(&first);
        let facts = first.backend.clone();
        let before = first.admit(&send()).await.map(drop);
        drop(first);
        drop(writer);
        join_pin_store(actor).await;
        let (writer, actor) = pin_store(&path).await;
        let next = IngressState {
            backend: facts,
            pins: PinStorage::default(),
        };
        next.pins.attach(writer.clone()).unwrap();
        let after = next.admit(&send()).await;
        let input = Arc::new(Input::default());
        let engine = Engine::new(writer, input.clone(), HeaderConfig::default());
        if let Ok(source) = &after {
            engine
                .submit(submission(&engine, source.clone()))
                .await
                .unwrap();
        }
        assert_eq!(
            input.0.load(Ordering::Relaxed),
            0,
            "cleared live {agent} acquired a non-agent input path after restart"
        );
        for result in [before, after.map(drop)] {
            assert_eq!(result.unwrap_err().code, "sender_identity_unverified");
        }
        child.kill().await.unwrap();
        next.edit(|s| {
            s.caller = root;
            s.snapshots.retain(|fact| *fact != owner);
        });
        let plain = next.admit(&send()).await.unwrap();
        assert!(plain.party().identity_tier.is_none());
        assert!(plain.party().agent.is_none());
        assert!(engine
            .writer
            .owner_pins(&scope, OwnerPins::Lookup)
            .await
            .unwrap()
            .is_empty());
        let submitted = engine.submit(submission(&engine, plain)).await.unwrap();
        assert_eq!(submitted["delivery_status"], "submitted");
        assert!(submitted["from"].get("identity_tier").is_none());
        assert_eq!(input.0.load(Ordering::Relaxed), 1);
        drop(next);
        drop(engine);
        join_pin_store(actor).await;
    }
}

#[tokio::test]
async fn g3_r3_old_birth_and_retired_scopes_cannot_poison_a_current_shell() {
    let tmp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&tmp.path().join("messages.db")).await;
    let current = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", current, current);
    service.pins.attach(writer.clone()).unwrap();
    clear_program(&service);
    let old = pin_scope(&service);
    let reused = Snapshot {
        principal: ProcessPrincipal {
            start_time: current.principal.start_time - 1,
            ..current.principal
        },
        ..current
    };
    for (scope, fact) in [(&old, reused), (&old, current)] {
        writer
            .owner_pins(
                scope,
                OwnerPins::Remember(OwnerPin::from_native(fact).unwrap()),
            )
            .await
            .unwrap();
        if fact == reused {
            assert!(service
                .admit(&send())
                .await
                .unwrap()
                .party()
                .agent
                .is_none());
            assert!(writer
                .owner_pins(scope, OwnerPins::Lookup)
                .await
                .unwrap()
                .is_empty());
        } else {
            assert_eq!(
                service.admit(&send()).await.unwrap_err().code,
                "sender_identity_unverified"
            );
        }
    }
    service.edit(|s| s.server.record.epoch.instance_id = "after-restart".into());
    assert!(service
        .admit(&send())
        .await
        .unwrap()
        .party()
        .agent
        .is_none());
    assert!(writer
        .owner_pins(&old, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());

    let mut retired_root = pin_scope(&service);
    retired_root.generation = "another-root".into();
    writer
        .owner_pins(
            &retired_root,
            OwnerPins::Remember(OwnerPin::from_native(current).unwrap()),
        )
        .await
        .unwrap();
    assert!(service
        .admit(&send())
        .await
        .unwrap()
        .party()
        .agent
        .is_none());
    assert!(writer
        .owner_pins(&retired_root, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3_r3_full_live_pin_bound_refuses_then_dead_rows_make_room() {
    let tmp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&tmp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let mut child = tokio::process::Command::new("/bin/sleep")
        .arg("20")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let owner = native::snapshot(child.id().unwrap()).unwrap();
    let first = owner_pin_fixture("pi", root, owner);
    first.pins.attach(writer.clone()).unwrap();
    assert_eq!(
        first.admit(&send()).await.unwrap().party().agent.as_deref(),
        Some("pi")
    );
    let first_scope = pin_scope(&first);
    writer
        .fixture_sql(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1023)
        INSERT INTO v4_rex_owner_pins SELECT backend_host_id,backend_instance_id,
          'fixture:'||i,root_generation,owner_pid,owner_birth,owner_uid,created_at
          FROM v4_rex_owner_pins CROSS JOIN n WHERE endpoint_id='block:a'",
        )
        .await
        .unwrap();
    let second = owner_pin_fixture("claude", root, root);
    second.edit(|s| s.routes[0].block = "block:different".into());
    second.pins.attach(writer.clone()).unwrap();
    assert_eq!(
        second.admit(&send()).await.unwrap_err().code,
        "owner_pin_limit"
    );
    assert_eq!(
        writer
            .owner_pins(&first_scope, OwnerPins::Lookup)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(writer
        .owner_pins(&pin_scope(&second), OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    let status = second.backend.0.lock().unwrap().statuses.clone();
    clear_program(&second);
    assert_pinned_refusal(second.admit(&send()).await.unwrap_err());
    second.edit(|facts| {
        facts.statuses = status;
    });
    child.kill().await.unwrap();
    assert_eq!(
        second
            .admit(&send())
            .await
            .unwrap()
            .party()
            .agent
            .as_deref(),
        Some("claude")
    );
    assert!(writer
        .owner_pins(&first_scope, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        writer
            .owner_pins(&pin_scope(&second), OwnerPins::Lookup)
            .await
            .unwrap()
            .len(),
        1
    );
    drop(first);
    drop(second);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3_r3_pin_write_and_read_fail_closed() {
    let tmp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&tmp.path().join("messages.db")).await;
    let current = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("pi", current, current);
    service.pins.attach(writer.clone()).unwrap();
    writer.fixture_sql("CREATE TEMP TRIGGER fail_pins BEFORE INSERT ON main.v4_rex_owner_pins BEGIN SELECT RAISE(ABORT,'owned pin write fault'); END")
        .await.unwrap();
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "owner_pin_unavailable"
    );
    assert!(writer
        .owner_pins(&pin_scope(&service), OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    writer.fixture_sql("DROP TRIGGER fail_pins").await.unwrap();
    assert_eq!(
        service
            .admit(&send())
            .await
            .unwrap()
            .party()
            .agent
            .as_deref(),
        Some("pi")
    );
    clear_program(&service);
    writer
        .fixture_sql("DROP TABLE v4_rex_owner_pins")
        .await
        .unwrap();
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "owner_pin_unavailable"
    );
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g2_m1_unreadable_unrelated_block_does_not_refuse_a_proven_caller() {
    let service = IngressState::fixture(None);
    service.edit(|f| {
        f.routes.push(Route {
            session: "session:a".into(),
            block: "block:other".into(),
            label: "unreadable".into(),
        });
        f.unproven_root = Some(90);
    });
    let result = service.admit(&send()).await;
    assert!(
        result.is_ok(),
        "an unrelated unreadable block denied a proven caller"
    );
    assert_eq!(result.unwrap().endpoint().endpoint_id, "block:a");
    service.edit(|f| f.unproven_root = Some(f.owner.principal.pid));
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
}

mod topology;
