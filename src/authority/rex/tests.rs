use super::*;
use crate::{
    adapters::rex::wire::{Epoch, Server},
    authority::principal::ProcessPrincipal,
    core::{message::SendCommand, protocol::SubmitParams},
    store::owner_pins::{OwnerPin, OwnerPins},
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, Notify};

const SESSION: &str = "aea251ef-45d9-4202-a780-f88fcb43a578";
const REPLACEMENT: &str = "561ce0ef-335a-4cea-aa36-388d96b2b107";

#[derive(Clone)]
struct Fake(Arc<Mutex<Facts>>);
struct Facts {
    server: LiveServer,
    root: Snapshot,
    owner: Snapshot,
    caller: Snapshot,
    routes: Vec<Route>,
    snapshots: Vec<Snapshot>,
    unproven_root: Option<u32>,
    fail_root_after: Option<usize>,
    pause_root: Option<(String, usize, Arc<Notify>, Arc<Notify>)>,
    inventory_reads: usize,
    inventory_failures: usize,
    pause_inventory: Option<(Arc<Notify>, Arc<Notify>)>,
    status_failures: usize,
    pause_after_status_error: Option<(Arc<Notify>, Arc<Notify>)>,
    next_server: Option<LiveServer>,
    statuses: VecDeque<Value>,
    resumes: VecDeque<Value>,
    events: Option<mpsc::Receiver<RexChange>>,
}
struct Changes(mpsc::Receiver<RexChange>);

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
impl ChangeStream for Changes {
    async fn next_change(&mut self) -> Result<RexChange, SendError> {
        self.0.recv().await.ok_or_else(unverified)
    }
    async fn close(self) -> Result<(), SendError> {
        Ok(())
    }
}
impl Observations for Fake {
    type Changes = Changes;
    fn changes(&self) -> Result<Self::Changes, SendError> {
        self.0
            .lock()
            .unwrap()
            .events
            .take()
            .map(Changes)
            .ok_or_else(unverified)
    }
    async fn observe_server(&self, _: Instant) -> Result<LiveServer, SendError> {
        let facts = self.0.lock().unwrap();
        Ok(facts.next_server.as_ref().unwrap_or(&facts.server).clone())
    }
    async fn inventory(&self, _: Instant) -> Result<(LiveServer, Catalog), SendError> {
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
        &self,
        route: &Route,
        _: &LiveServer,
        _: Instant,
    ) -> Result<RootObservation, SendError> {
        let (root, pause) = {
            let mut f = self.0.lock().unwrap();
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
            let root = match (route.block.as_str(), f.unproven_root) {
                ("block:other", Some(pid)) => RootObservation::Unproven(pid),
                _ => RootObservation::Proven(f.root),
            };
            (root, pause)
        };
        if let Some((_, _, entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
        Ok(root)
    }
    async fn program_status(&self, _: &Route, _: Instant) -> Result<Value, SendError> {
        let mut facts = self.0.lock().unwrap();
        if facts.status_failures > 0 {
            facts.status_failures -= 1;
            facts.pause_inventory = facts.pause_after_status_error.take();
            return Err(unverified());
        }
        Ok(value(&mut facts.statuses))
    }
    async fn resume_records(&self, _: &Route, _: Instant) -> Result<Value, SendError> {
        Ok(value(&mut self.0.lock().unwrap().resumes))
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
        let mut resumes = VecDeque::new();
        if let Some(agent) = agent {
            statuses
                .push_back(json!({"records":[{"app":agent,"owner":{"pid":30},"state":"idle"}]}));
            if agent == "claude" || agent == "pi" {
                resumes.push_back(json!({"records":[{"program":agent,"owner":{"pid":30},"command":[agent,if agent=="pi"{"--session"}else{"--resume"},SESSION]}]}));
            }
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
                fail_root_after: None,
                pause_root: None,
                inventory_reads: 0,
                inventory_failures: 0,
                pause_inventory: None,
                status_failures: 0,
                pause_after_status_error: None,
                next_server: None,
                statuses,
                resumes,
                events: None,
            }))),
            bindings: Bindings::default(),
            pins: PinStorage::fixture_without_writer(),
        }
    }
    async fn admit(&self, method: &Method) -> Result<VerifiedSender, SendError> {
        let caller = self.backend.0.lock().unwrap().caller;
        self.prove(caller, method, RexAdapter::deadline()).await
    }
    async fn start(&self) -> VerifiedSender {
        self.admit(&Method::CodexSessionStart {
            session_id: SESSION.into(),
        })
        .await
        .unwrap()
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
        hints: Default::default(),
    })
}

fn owner_pin_fixture(agent: &str, root: Snapshot, owner: Snapshot) -> IngressState<Fake> {
    let mut service = IngressState::fixture(Some(agent));
    service.pins = PinStorage::default();
    service.edit(|s| {
        s.root=root;
        s.owner=owner;
        s.caller=owner;
        s.snapshots=vec![s.server.native,root,owner];
        s.statuses=VecDeque::from([json!({"records":[{"app":agent,"owner":{"pid":owner.principal.pid},"state":"idle"}]})]);
        if agent!="codex" {
            s.resumes=VecDeque::from([json!({"records":[{"program":agent,"owner":{"pid":owner.principal.pid},"command":[agent,if agent=="pi"{"--session"}else{"--resume"},SESSION]}]})]);
        }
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
        s.resumes.clear();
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
        &service.backend,
        &service.pins,
        std::slice::from_ref(&route),
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap();
    assert_eq!(rows[0].identity_tier.as_deref(), Some("unverified"));
    assert_eq!(rows[0].agent, None);
    let target = observe_target(
        &service.backend,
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
        &service.backend,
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
    service.edit(|facts| facts.unproven_root = Some(1));
    assert!(observe_topology(
        &service.backend,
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
async fn g3e_e1_owner_pin_writer_failure_does_not_suspend_or_revoke_codex() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("codex", root, root);
    service.pins.attach(writer.clone()).unwrap();
    drop(service.start().await);
    let scope = pin_scope(&service);
    let witness = service.bindings.lookup(&scope, root).unwrap();
    // Drive the observer's storage-failure path after its memo entry is gone.
    writer.fixture_forget_confirmed_pins();
    writer
        .fixture_sql("ALTER TABLE v4_rex_owner_pins RENAME TO fixture_unavailable_pins")
        .await
        .unwrap();
    assert!(writer.owner_pins(&scope, OwnerPins::Lookup).await.is_err());
    for _ in 0..3 {
        service.reconcile_bindings(RexChange::Inventory).await;
        assert!(
            witness.current(),
            "storage failure invalidated a live binding"
        );
    }
    assert!(writer.owner_pins(&scope, OwnerPins::Lookup).await.is_err());
    assert_eq!(service.pins.pending_count(), 1);
    writer
        .fixture_sql("ALTER TABLE fixture_unavailable_pins RENAME TO v4_rex_owner_pins")
        .await
        .unwrap();
    let resumed = service.admit(&send()).await.unwrap();
    assert_eq!(
        resumed.party().agent_session.as_ref().unwrap()["value"],
        SESSION
    );
    drop(resumed);
    drop(service);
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
            s.resumes.clear();
        });
        service.pins.attach(writer.clone()).unwrap();
        assert_eq!(
            service.admit(&send()).await.unwrap_err().code,
            "sender_identity_unverified"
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
        &service.backend,
        &service.pins,
        &route,
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap();
    assert!(matches!(target.owner, Classification::Agent(_)));
    assert!(service
        .bindings
        .lookup(&pin_scope(&service), owner)
        .is_err());
    clear_program(&service);
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3d_d2_observer_pins_a_newly_observed_owner_even_without_a_binding() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let mut child = tokio::process::Command::new("/bin/sleep")
        .arg("20")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let new_owner = native::snapshot(child.id().unwrap()).unwrap();
    let service = owner_pin_fixture("codex", root, root);
    service.pins.attach(writer.clone()).unwrap();
    service.start().await;
    service.edit(|f| {
        f.snapshots.push(new_owner);
        f.caller = new_owner;
        f.statuses = VecDeque::from([json!({"records":[{"app":"pi","owner":{"pid":new_owner.principal.pid},"state":"idle"}]})]);
    });
    service.reconcile_bindings(RexChange::Inventory).await;
    clear_program(&service);
    assert!(writer
        .owner_pins(&pin_scope(&service), OwnerPins::Lookup)
        .await
        .unwrap()
        .contains(&OwnerPin::from_native(new_owner).unwrap()));
    assert_pinned_refusal(service.admit(&send()).await.unwrap_err());
    child.kill().await.unwrap();
    drop(service);
    drop(writer);
    join_pin_store(actor).await;
}

#[tokio::test]
async fn g3d_d3_unrelated_slow_proof_does_not_starve_a_new_codex_hook() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("codex", root, root);
    service.pins.attach(writer.clone()).unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut slow = owner_pin_fixture("pi", root, root);
    slow.pins = service.pins.clone();
    slow.edit(|f| {
        f.routes[0].block = "block:slow".into();
        f.pause_root = Some((
            f.routes[0].block.clone(),
            1,
            entered.clone(),
            release.clone(),
        ));
    });
    let mut prior = pin_scope(&slow);
    prior.generation = "closed-root".into();
    writer
        .owner_pins(
            &prior,
            OwnerPins::Remember(OwnerPin::from_native(root).unwrap()),
        )
        .await
        .unwrap();
    let checked = tokio::spawn(async move { slow.admit(&send()).await.map(drop) });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    let hook = service
        .prove(
            root,
            &Method::CodexSessionStart {
                session_id: SESSION.into(),
            },
            Instant::now() + crate::core::protocol::CODEX_HOOK_LIMIT,
        )
        .await;
    assert!(!checked.is_finished(), "unrelated proof was not still held");
    release.notify_one();
    drop(hook.unwrap());
    checked.await.unwrap().unwrap();
    assert!(writer
        .owner_pins(&prior, OwnerPins::Lookup)
        .await
        .unwrap()
        .is_empty());
    assert!(service
        .bindings
        .lookup(&pin_scope(&service), root)
        .unwrap()
        .current());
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
        &service.backend,
        &service.pins,
        &routes,
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].pane.as_deref(), Some("host/rex/block:a"));
    assert_eq!(rows[0].identity_tier.as_deref(), Some("unverified"));
    assert!(rows[0].agent.is_none());
    assert_eq!(rows[1].pane.as_deref(), Some("host/rex/block:sibling"));
    assert_eq!(rows[1].agent.as_deref(), Some("codex"));
    assert_eq!(
        observe_target(
            &service.backend,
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
async fn g3d_d4_failed_codex_pin_write_never_creates_a_binding() {
    let temp = crate::test_support::TestTempDir::new();
    let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
    let root = native::snapshot(std::process::id()).unwrap();
    let service = owner_pin_fixture("codex", root, root);
    let hook = Method::CodexSessionStart {
        session_id: SESSION.into(),
    };
    assert_eq!(
        service.admit(&hook).await.unwrap_err().code,
        "owner_pin_unavailable"
    );
    service.pins.attach(writer.clone()).unwrap();
    writer.fixture_sql("CREATE TEMP TRIGGER fail_pins BEFORE INSERT ON main.v4_rex_owner_pins BEGIN SELECT RAISE(ABORT,'owned pin write fault'); END").await.unwrap();
    assert_eq!(
        service.admit(&hook).await.unwrap_err().code,
        "owner_pin_unavailable"
    );
    assert!(service.bindings.lookup(&pin_scope(&service), root).is_err());
    writer.fixture_sql("DROP TRIGGER fail_pins").await.unwrap();
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
    service.start().await;
    assert!(service
        .bindings
        .lookup(&pin_scope(&service), root)
        .unwrap()
        .current());
    drop(service);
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
                hints: Default::default(),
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
            bindings: Bindings::default(),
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
        assert_eq!(
            plain.party().identity_tier.as_deref(),
            Some("endpoint_verified")
        );
        assert!(plain.party().agent.is_none());
        assert!(engine
            .writer
            .owner_pins(&scope, OwnerPins::Lookup)
            .await
            .unwrap()
            .is_empty());
        let submitted = engine.submit(submission(&engine, plain)).await.unwrap();
        assert_eq!(submitted["delivery_status"], "submitted");
        assert_eq!(submitted["from"]["identity_tier"], "endpoint_verified");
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
    let reports = second.backend.0.lock().unwrap().resumes.clone();
    let status = second.backend.0.lock().unwrap().statuses.clone();
    clear_program(&second);
    assert_pinned_refusal(second.admit(&send()).await.unwrap_err());
    second.edit(|facts| {
        facts.statuses = status;
        facts.resumes = reports;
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
async fn g2_m3_torn_inventory_recovers_the_same_hook_after_a_transient_read() {
    let service = IngressState::fixture(Some("codex"));
    let original = service.start().await;
    let witness = service
        .admit(&send())
        .await
        .unwrap()
        .rex_pin()
        .unwrap()
        .codex
        .clone()
        .unwrap();
    service.edit(|s| s.inventory_failures = 1);
    service.reconcile_bindings(RexChange::Inventory).await;
    let result = service.admit(&send()).await;
    assert!(
        result.is_ok(),
        "a transient read permanently revoked an unchanged hook"
    );
    assert_eq!(
        result.unwrap().party().agent_session,
        original.party().agent_session
    );
    assert!(witness.current());
}

#[tokio::test]
async fn g2_m3_unconfirmed_binding_is_suspended_and_retry_failure_revokes_it() {
    let service = Arc::new(IngressState::fixture(Some("codex")));
    service.start().await;
    let witness = service
        .admit(&send())
        .await
        .unwrap()
        .rex_pin()
        .unwrap()
        .codex
        .clone()
        .unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    service.edit(|s| {
        s.inventory_failures = 1;
        s.pause_inventory = Some((entered.clone(), release.clone()));
    });
    let reconcile = tokio::spawn({
        let service = service.clone();
        async move { service.reconcile_bindings(RexChange::Inventory).await }
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    assert!(!witness.current());
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
    release.notify_one();
    reconcile.await.unwrap();
    assert!(witness.current());
    service.edit(|s| s.inventory_failures = 3);
    service.reconcile_bindings(RexChange::Inventory).await;
    assert!(!witness.current());
    assert!(service.admit(&send()).await.is_err());
}

#[tokio::test]
async fn g2_delta_t2_positive_change_revokes_without_another_sweep() {
    let service = IngressState::fixture(Some("codex"));
    service.start().await;
    let reads_before = service.backend.0.lock().unwrap().inventory_reads;
    service.edit(|s| s.statuses = VecDeque::from([json!({"records":[]})]));
    service.reconcile_bindings(RexChange::Inventory).await;
    assert_eq!(
        service.backend.0.lock().unwrap().inventory_reads,
        reads_before + 1,
        "positive change must revoke on the first sweep"
    );
    assert!(
        service.bindings.active(None).is_empty(),
        "a revoked witness must not remain suspended for retry"
    );
}

#[tokio::test]
async fn g2_delta_t2_per_binding_read_failure_suspends_then_restores_or_revokes() {
    for failures in [1, 3] {
        let service = Arc::new(IngressState::fixture(Some("codex")));
        service.start().await;
        let witness = service.bindings.active(None).pop().unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        service.edit(|s| {
            s.status_failures = failures;
            s.pause_after_status_error = Some((entered.clone(), release.clone()));
        });
        let reconcile = tokio::spawn({
            let service = service.clone();
            async move { service.reconcile_bindings(RexChange::Inventory).await }
        });
        let retry = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await;
        let suspended = !witness.current() && service.bindings.active(None).len() == 1;
        release.notify_one();
        reconcile.await.unwrap();
        assert!(
            retry.is_ok() && suspended,
            "a per-binding read failure must suspend before retry"
        );
        assert_eq!(witness.current(), failures == 1);
        assert_eq!(
            service.bindings.active(None).len(),
            usize::from(failures == 1)
        );
    }
}

#[tokio::test]
async fn g2_m6_bound_agent_session_and_server_are_reread_before_proof() {
    let service = IngressState::fixture(Some("pi"));
    let original = service.admit(&send()).await.unwrap();
    service.edit(|s| {
        let mut switched = s.resumes[0].clone();
        switched["records"][0]["command"][2] = REPLACEMENT.into();
        s.resumes.push_back(switched);
    });
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
    let current = service.admit(&send()).await.unwrap();
    assert_ne!(
        original.party().agent_session,
        current.party().agent_session
    );
    service.edit(|s| {
        let mut new = s.server.clone();
        new.record.epoch.instance_id.push_str("-replaced");
        s.next_server = Some(new);
    });
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
}

#[tokio::test]
async fn g2_m6_positive_backend_changes_revoke_the_observed_witness() {
    for change in 0..7 {
        let service = IngressState::fixture(Some("codex"));
        service.start().await;
        let witness = service
            .admit(&send())
            .await
            .unwrap()
            .rex_pin()
            .unwrap()
            .codex
            .clone()
            .unwrap();
        service.edit(|s| match change {
            0 => s.server.record.epoch.host_id.push_str("-changed"),
            1 => s.server.record.epoch.instance_id.push_str("-changed"),
            2 => s.routes.clear(),
            3 => {
                s.root.principal.start_time += 1;
                s.snapshots[1] = s.root;
            }
            4 => {
                s.owner.principal.start_time += 1;
                s.snapshots[2] = s.owner;
            }
            5 => s.statuses = VecDeque::from([json!({"records":[]})]),
            _ => {
                s.resumes =
                    VecDeque::from([json!({"records":[{"program":"codex","owner":{"pid":30}}]})])
            }
        });
        service.reconcile_bindings(RexChange::Inventory).await;
        assert!(!witness.current(), "old witness survived change {change}");
    }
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

#[tokio::test]
async fn g2_m2_plain_shell_ignores_non_agent_resume_records_only() {
    let service = IngressState::fixture(None);
    service.edit(|f| {
        f.resumes.push_back(
            json!({"records":[{"program":"nvim","owner":{"pid":30},"command":["nvim"]}]}),
        )
    });
    let result = service.admit(&send()).await;
    assert!(
        result.is_ok(),
        "a non-agent record denied an otherwise proven shell"
    );
    assert!(result.unwrap().party().agent.is_none());
    service.edit(|f| {
        f.resumes = VecDeque::from([
            json!({"records":[{"program":"pi","owner":{"pid":30},"command":["pi"]}]}),
        ])
    });
    assert_eq!(
        service.admit(&send()).await.unwrap_err().code,
        "sender_identity_unverified"
    );
}

#[tokio::test]
async fn g2_m6_final_plain_resume_reread_cannot_miss_a_live_agent_record() {
    let service = IngressState::fixture(None);
    service.edit(|f| {
        f.resumes = VecDeque::from([
            json!({"records":[]}),
            json!({"records":[{"program":"pi","owner":{"pid":30},"command":["pi"]}]}),
        ])
    });
    assert!(
        service.admit(&send()).await.is_err(),
        "a late live agent resume record did not prevent a plain send"
    );
}

#[tokio::test]
async fn g2_m6_authoritative_owner_and_session_required_for_each_agent() {
    let shell = IngressState::fixture(None);
    assert_eq!(
        shell
            .admit(&send())
            .await
            .unwrap()
            .party()
            .identity_tier
            .as_deref(),
        Some("endpoint_verified")
    );
    for agent in ["claude", "pi", "codex"] {
        let service = IngressState::fixture(Some(agent));
        let before = if agent == "codex" {
            assert_eq!(
                service.admit(&send()).await.unwrap_err().code,
                "sender_identity_unverified"
            );
            Some(service.start().await)
        } else {
            None
        };
        let sender = service.admit(&send()).await.unwrap();
        assert_eq!(sender.party().agent.as_deref(), Some(agent));
        assert_eq!(
            sender.party().agent_session.as_ref().unwrap()["value"],
            SESSION
        );
        if let Some(before) = before {
            service
                .admit(&Method::CodexSessionStart {
                    session_id: SESSION.into(),
                })
                .await
                .unwrap();
            assert_eq!(before.party().agent_session, sender.party().agent_session);
        }
        service.edit(|f| {
            f.statuses = VecDeque::from([
                json!({"records":[{"app":agent,"owner":{"pid":20}}]}),
                json!({"records":[]}),
            ])
        });
        assert_eq!(
            service.admit(&send()).await.unwrap_err().code,
            "sender_identity_unverified"
        );
    }
}

#[tokio::test]
async fn g2_m6_watcher_revokes_on_event_and_on_disconnected_subscription() {
    let service = Arc::new(IngressState::fixture(Some("codex")));
    service.start().await;
    let witness = service
        .admit(&send())
        .await
        .unwrap()
        .rex_pin()
        .unwrap()
        .codex
        .clone()
        .unwrap();
    let (write, read) = mpsc::channel(2);
    service.edit(|facts| facts.events = Some(read));
    let (stop, rx) = watch::channel(false);
    let watch_task = tokio::spawn({
        let service = service.clone();
        async move { service.watch(rx).await }
    });
    write
        .send(RexChange::Block("block:a".into()))
        .await
        .unwrap();
    // A positive owner/application change invalidates even when the root and
    // original process still exist.
    service.edit(|f| {
        f.statuses = VecDeque::from([json!({"records":[{"app":"pi","owner":{"pid":30}}]})])
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while witness.current() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    service.edit(|f| {
        f.statuses = VecDeque::from([json!({"records":[{"app":"codex","owner":{"pid":30}}]})]);
        f.caller.principal.start_time += 1;
        f.snapshots[3] = f.caller;
    });
    service
        .admit(&Method::CodexSessionStart {
            session_id: REPLACEMENT.into(),
        })
        .await
        .unwrap();
    let next = service
        .admit(&send())
        .await
        .unwrap()
        .rex_pin()
        .unwrap()
        .codex
        .clone()
        .unwrap();
    drop(write);
    tokio::time::timeout(Duration::from_secs(1), async {
        while next.current() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    stop.send_replace(true);
    watch_task.await.unwrap();
}
