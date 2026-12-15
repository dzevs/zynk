use super::*;
use crate::{
    authority::{LocalIngress, UnixCaller, VerifiedSender},
    core::{
        config::Config,
        frame::{read_frame_async, write_frame_async},
        message::SendCommand,
        protocol::{Method, Request, Response, SubmitParams, MAJOR, PROTOCOL},
        MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
    },
    service::daemon::{Daemon, ServiceOptions},
    store::{db::DbError, writer::Writer, StoreIdentity},
};

// Supply only OS caller capture from an owned child. Placement, ReadScope,
// owner pin persistence, Service dispatch, input and the writer are real.
struct ReadIngress {
    adapter: RexAdapter,
    caller: Snapshot,
    after_source: Arc<Mutex<Option<&'static str>>>,
    mode: Arc<Mutex<&'static str>>,
}
impl LocalIngress for ReadIngress {
    async fn caller(&self, _: &UnixCaller, _: &Method) -> Result<VerifiedSender, SendError> {
        let source = fixture_read_sender(self.adapter.clone(), self.caller).await?;
        if let Some(fault) = *self.after_source.lock().unwrap() {
            *self.mode.lock().unwrap() = fault;
        }
        Ok(source)
    }
}
struct ServiceRun {
    held: tokio::sync::watch::Sender<bool>,
    deadline: tokio::sync::watch::Receiver<Option<Instant>>,
    completed: tokio::sync::watch::Receiver<Option<&'static str>>,
    active: Arc<Mutex<std::collections::HashSet<String>>>,
    options: ServiceOptions,
    writer: Writer,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), DbError>>,
    after_source: Arc<Mutex<Option<&'static str>>>,
}
impl ServiceRun {
    async fn start(fixture: &mut Fixture) -> Self {
        fixture.adapter.pins = PinStorage::default();
        let after_source = Arc::new(Mutex::new(None));
        let ingress = Arc::new(ReadIngress {
            adapter: fixture.adapter.clone(),
            caller: fixture.roots[0],
            after_source: after_source.clone(),
            mode: fixture.mode.clone(),
        });
        let options = ServiceOptions {
            socket: fixture.temp.path().join("service.sock"),
            db: fixture.temp.path().join("messages.db"),
            config: Config::default(),
            identity: StoreIdentity {
                backend_host_id: "host".into(),
                zynk_instance_id: "default".into(),
            },
        };
        let daemon = Daemon::open(options.clone(), Arc::new(fixture.adapter.clone()), ingress)
            .await
            .unwrap();
        let writer = daemon.fixture_writer();
        let polls = daemon.fixture_effect_polls();
        fixture.adapter.pins.attach(writer.clone()).unwrap();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::task::spawn_local(daemon.run_until(async {
            let _ = stopped.await;
        }));
        Self {
            held: polls.held,
            deadline: polls.deadline,
            active: polls.active,
            completed: polls.completed,
            options,
            writer,
            stop,
            task,
            after_source,
        }
    }
    fn submit(&self) -> Method {
        Method::Submit(SubmitParams {
            command: SendCommand::ZynkSend,
            target: "block:00000000-0000-0000-0000-000000000011".into(),
            body: "service-owned read-boundary control".into(),
            request_id: Some(self.writer.epoch().issue().unwrap().as_str().into()),
            message_type: None,
            trace: None,
            force: false,
        })
    }
    async fn call(&self, method: Method) -> Value {
        let mut stream = tokio::net::UnixStream::connect(&self.options.socket)
            .await
            .unwrap();
        for method in [Method::Hello, method] {
            let request = Request {
                protocol: PROTOCOL.into(),
                major: MAJOR,
                instance: "default".into(),
                namespace: self.options.socket.to_string_lossy().into_owned(),
                method,
            };
            write_frame_async(
                &mut stream,
                &serde_json::to_vec(&request).unwrap(),
                MAX_REQUEST_BYTES,
            )
            .await
            .unwrap();
            let bytes = read_frame_async(&mut stream, MAX_REPLY_BYTES)
                .await
                .unwrap();
            let response: Response = serde_json::from_slice(&bytes).unwrap();
            if !matches!(request.method, Method::Hello) {
                return response.data;
            }
            assert_eq!(response.data["result"], "ok");
        }
        unreachable!()
    }
    async fn close(self, fixture: &mut Fixture) {
        let Self {
            writer, stop, task, ..
        } = self;
        // Production drops the adapter with Service. This fixture retains a
        // separate adapter to inspect RPCs, so release its pin-writer clone too.
        fixture.adapter.pins = PinStorage::fixture_without_writer();
        drop(writer);
        stop.send(()).unwrap();
        timeout_at(Instant::now() + crate::core::TARGET_SLOT_LIMIT, task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

mod owner_chain;
mod receipts;
mod silent_paste;

async fn counts(fixture: &Fixture) -> (i64, i64, i64) {
    let mut conn =
        crate::store::db::open_query_readonly_at(&fixture.temp.path().join("messages.db"))
            .await
            .unwrap();
    let result = sqlx::query_as("SELECT (SELECT count(*) FROM messages),(SELECT count(*) FROM v4_attempts),(SELECT count(*) FROM v4_origin_intents)")
        .fetch_one(&mut conn).await.unwrap();
    use sqlx::Connection;
    conn.close().await.unwrap();
    result
}
fn events(fixture: &Fixture) -> usize {
    fixture
        .frames
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f["method"] == "block.event")
        .count()
}

async fn failed_admission(target: bool) {
    let mut fixture = Fixture::configured(2, "host", true).await;
    let service = ServiceRun::start(&mut fixture).await;
    let method = service.submit();
    if target {
        *service.after_source.lock().unwrap() = Some("closed");
    } else {
        *fixture.mode.lock().unwrap() = "closed";
    }
    let result = service.call(method).await;
    assert_eq!(result["error"]["code"], "backend_unavailable", "{result}");
    assert_eq!(
        result["error"]["context"]["effect"], "not_submitted",
        "{result}"
    );
    assert_eq!(counts(&fixture).await, (0, 0, 0));
    assert_eq!(events(&fixture), 0);
    service.close(&mut fixture).await;
    fixture.close().await;
}
#[tokio::test]
async fn rrc_d06_service_source_scope_failure_has_no_attempt_or_input() {
    tokio::task::LocalSet::new()
        .run_until(failed_admission(false))
        .await;
}
#[tokio::test]
async fn rrc_d06_service_target_scope_failure_has_no_attempt_or_input() {
    tokio::task::LocalSet::new()
        .run_until(failed_admission(true))
        .await;
}

async fn persisted_owner_changed(kind: bool) {
    let mut fixture = Fixture::configured(2, "host", true).await;
    let service = ServiceRun::start(&mut fixture).await;
    let (entered, release) = service.writer.fixture_hold_owner_pin();
    let mut call = Box::pin(service.call(service.submit()));
    tokio::select! {
        reached=entered=>reached.unwrap(),
        result=&mut call=>panic!("Submit did not reach the real pin write: {result}"),
    }
    let source = "block:00000000-0000-0000-0000-000000000010";
    if kind {
        fixture.model.lock().unwrap()["statuses"][source]["records"][0]["app"] =
            "antigravity".into();
    } else {
        fixture.model.lock().unwrap()["statuses"][source]["records"][0]["owner"]["pid"] =
            fixture.roots[1].principal.pid.into();
    }
    fixture.publish_model();
    release.send(()).unwrap();
    let result = call.as_mut().await;
    drop(call);
    assert_eq!(
        result["error"]["code"], "sender_identity_unverified",
        "{result}"
    );
    assert_eq!(
        result["error"]["context"]["effect"], "not_submitted",
        "{result}"
    );
    assert_eq!(counts(&fixture).await, (0, 0, 0));
    assert_eq!(events(&fixture), 0);
    let mut conn = crate::store::db::open_query_readonly_at(&service.options.db)
        .await
        .unwrap();
    let pinned: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_rex_owner_pins")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert!(pinned > 0, "the held pin write never committed");
    use sqlx::Connection;
    conn.close().await.unwrap();
    service.close(&mut fixture).await;
    fixture.close().await;
}
#[tokio::test]
async fn rrc_d06_service_rereads_kind_after_real_pin_persistence() {
    tokio::task::LocalSet::new()
        .run_until(persisted_owner_changed(true))
        .await;
}
#[tokio::test]
async fn rrc_d06_service_rereads_owner_after_real_pin_persistence() {
    tokio::task::LocalSet::new()
        .run_until(persisted_owner_changed(false))
        .await;
}

#[tokio::test]
async fn rrc_d06_service_recorded_id_reconciles_after_read_failure_without_replay() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut fixture = Fixture::configured(2, "host", true).await;
            let service = ServiceRun::start(&mut fixture).await;
            let method = service.submit();
            let Method::Submit(params) = &method else {
                unreachable!()
            };
            let id = params.request_id.clone().unwrap();
            let original = service.call(method).await;
            assert_eq!(original["delivery_status"], "submitted", "{original}");
            assert!(original["message_id"].as_str().is_some(), "{original}");
            assert_eq!(original["request_id"], id);
            let before = counts(&fixture).await;
            let effects = events(&fixture);
            assert_eq!(before, (1, 1, 0));
            assert_eq!(effects, 3);
            let reconcile = Method::Reconcile {
                command: SendCommand::ZynkSend,
                request_id: id.clone(),
            };
            *fixture.mode.lock().unwrap() = "closed";
            let failed = service.call(reconcile.clone()).await;
            assert_eq!(failed["error"]["code"], "backend_unavailable", "{failed}");
            assert_eq!(failed["error"]["context"]["effect"], "unknown", "{failed}");
            *fixture.mode.lock().unwrap() = "";
            let recovered = service.call(reconcile).await;
            assert_eq!(recovered["request_id"], id);
            assert_eq!(recovered["delivery_status"], "submitted", "{recovered}");
            assert_eq!(recovered["message_id"], original["message_id"]);
            assert_eq!(counts(&fixture).await, before);
            assert_eq!(events(&fixture), effects);
            service.close(&mut fixture).await;
            fixture.close().await;
        })
        .await;
}
