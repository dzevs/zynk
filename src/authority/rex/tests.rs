use super::*;
use crate::{
    adapters::rex::wire::{Epoch, Server},
    authority::principal::ProcessPrincipal,
    core::{message::SendCommand, protocol::SubmitParams},
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, Notify};

const SESSION: &str = "aea251ef-45d9-4202-a780-f88fcb43a578";
const REPLACEMENT: &str = "561ce0ef-335a-4cea-aa36-388d96b2b107";

struct Fake(Arc<Mutex<Facts>>);
struct Facts {
    server: LiveServer,
    root: Snapshot,
    owner: Snapshot,
    caller: Snapshot,
    routes: Vec<Route>,
    snapshots: Vec<Snapshot>,
    unproven_root: Option<u32>,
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
        let f = self.0.lock().unwrap();
        if let (true, Some(pid)) = (route.block == "block:other", f.unproven_root) {
            Ok(RootObservation::Unproven(pid))
        } else {
            Ok(RootObservation::Proven(f.root))
        }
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
