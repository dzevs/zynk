use super::*;
use crate::{
    adapters::{DeliveryBackend, InputProof, InputResult, ProgramStatus},
    authority::{fixture_sender, VerifiedSender},
    cli::execution::{run_with, Locations, Output},
    core::{
        endpoint::{fixture_target, ResolvedTarget},
        message::SendError,
        protocol::Method,
    },
    test_support::TestTempDir,
};
use sqlx::Connection;
use std::{
    os::unix::fs::PermissionsExt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};
mod history;
mod peer_wire;
mod rex_link;

#[test]
fn rex_capability_g3d2_diagnostic_child() {
    let Ok(mode) = std::env::var("ZYNK_TEST_DIAGNOSTIC_MODE") else {
        return;
    };
    init_foreground_diagnostics();
    let warn = tracing::event_enabled!(target: "zynk::rex_capabilities", tracing::Level::WARN);
    let debug = tracing::event_enabled!(target: "zynk::rex_cli", tracing::Level::DEBUG);
    assert_eq!(warn, mode != "off");
    assert_eq!(debug, mode == "debug");
    assert!(!tracing::event_enabled!(target: "tungstenite::protocol", tracing::Level::DEBUG));
    if mode == "fallback" {
        assert!(!tracing::event_enabled!(target: "tungstenite::protocol", tracing::Level::WARN));
    }
    tracing::warn!(target: "zynk::rex_capabilities", scope="local",
        "Rex help.all unusable (ambiguous); capability admission left to runtime checks");
    tracing::debug!(target: "tungstenite::protocol", "private dependency payload");
}

#[test]
fn rex_capability_g3d2_default_warning_sink_and_explicit_filters() {
    for (setting, mode) in [
        (None, "fallback"),
        (Some("[invalid"), "fallback"),
        (Some("off"), "off"),
        (Some("unrelated=info"), "off"),
        (Some("trace,zynk::rex_cli=debug"), "debug"),
    ] {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "service::daemon::tests::rex_capability_g3d2_diagnostic_child",
                "--nocapture",
            ])
            .env("ZYNK_TEST_DIAGNOSTIC_MODE", mode)
            .env_remove("RUST_LOG");
        if let Some(setting) = setting {
            command.env("RUST_LOG", setting);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{setting:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.contains("Rex help.all unusable (ambiguous)"),
            mode != "off"
        );
        assert!(!stderr.contains("private dependency payload"));
    }
}

#[test]
fn m3_g2_e3_dependency_trace_cannot_dump_peer_or_paste_frames() {
    let filter =
        tracing_subscriber::EnvFilter::new("trace,tungstenite::protocol=trace,zynk::rex_cli=debug");
    tracing::subscriber::with_default(diagnostic_subscriber(filter), || {
        assert!(tracing::event_enabled!(target: "zynk::rex_cli", tracing::Level::DEBUG));
        assert!(tracing::event_enabled!(target: "tungstenite::protocol", tracing::Level::WARN));
        assert!(!tracing::event_enabled!(target: "tungstenite::protocol", tracing::Level::TRACE));
        assert!(!tracing::event_enabled!(target: "tokio_tungstenite", tracing::Level::DEBUG));
    });
}

struct Backend {
    db: PathBuf,
    online: Arc<AtomicBool>,
    writes: Mutex<Vec<String>>,
    resolves: std::sync::atomic::AtomicUsize,
    effect_log: Mutex<Option<PathBuf>>,
    hold_after_effect: AtomicBool,
    lose_ack: AtomicBool,
    resolve_override: Mutex<Option<Result<ResolvedTarget, SendError>>>,
    literal: Mutex<Option<(String, Vec<String>)>>,
    fail_literal: AtomicBool,
    history_labels: Mutex<Option<std::collections::BTreeMap<String, String>>>,
    topology_bytes: std::sync::atomic::AtomicUsize,
    topology_calls: Semaphore,
}
struct Ingress {
    online: Arc<AtomicBool>,
    source: Mutex<Result<VerifiedSender, SendError>>,
}
fn error(code: &str) -> SendError {
    SendError {
        code: code.into(),
        message: code.into(),
        context: None,
    }
}
impl LocalIngress for Ingress {
    async fn caller(
        &self,
        _: &crate::authority::UnixCaller,
        _: &Method,
    ) -> Result<VerifiedSender, SendError> {
        if !self.online.load(Ordering::SeqCst) {
            return Err(error("backend_unavailable"));
        }
        self.source.lock().unwrap().clone()
    }
}
impl LocalBackend for Backend {
    async fn history_pane_labels(
        &self,
        _: bool,
        _: Instant,
    ) -> Option<crate::adapters::HistoryPaneLabels> {
        let by_block = self.history_labels.lock().unwrap().clone()?;
        let shadows = self
            .literal
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, addresses)| !addresses.is_empty())
            .map(|(label, _)| label.clone())
            .collect();
        Some(crate::adapters::HistoryPaneLabels { by_block, shadows })
    }
    async fn literal_addresses(&self, label: &str) -> Result<Vec<String>, SendError> {
        if self.fail_literal.load(Ordering::SeqCst) {
            return Err(error("backend_unavailable"));
        }
        Ok(self
            .literal
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(name, _)| name == label)
            .map(|(_, addresses)| addresses.clone())
            .unwrap_or_default())
    }
    async fn resolve(&self, target: &str) -> Result<ResolvedTarget, SendError> {
        self.resolves.fetch_add(1, Ordering::SeqCst);
        if let Some(result) = self.resolve_override.lock().unwrap().clone() {
            return result;
        }
        if !self.online.load(Ordering::SeqCst) {
            return Err(error("backend_unavailable"));
        }
        if target != "host/rex/b" {
            return Err(error("target_not_found"));
        }
        Ok(fixture_target("b"))
    }
    async fn topology(&self) -> Result<crate::adapters::Topology, SendError> {
        let mut party = fixture_target("b").party().clone();
        let bytes = self.topology_bytes.load(Ordering::SeqCst);
        if bytes > 0 {
            party.cwd = Some("x".repeat(bytes));
            self.topology_calls.add_permits(1);
        }
        Ok(crate::adapters::Topology {
            participants: vec![party],
            ..Default::default()
        })
    }
    async fn health(&self) -> Result<serde_json::Value, SendError> {
        if !self.online.load(Ordering::SeqCst) {
            return Err(error("backend_unavailable"));
        }
        Ok(
            serde_json::json!({"name":"fake","available":true,"backend_host_id":"host","backend_instance_id":"backend-run"}),
        )
    }
}
impl DeliveryBackend for Backend {
    async fn revalidate(&self, _: &VerifiedSender, _: &ResolvedTarget) -> Result<(), SendError> {
        if self.online.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(error("backend_unavailable"))
        }
    }
    async fn revalidate_target(&self, _: &ResolvedTarget) -> Result<(), SendError> {
        if self.online.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(error("backend_unavailable"))
        }
    }
    async fn status(&self, _: &ResolvedTarget) -> Result<Option<ProgramStatus>, SendError> {
        Ok(None)
    }
    async fn input(&self, _: &ResolvedTarget, text: String) -> InputResult {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&self.db)
            .read_only(true)
            .pragma("query_only", "ON");
        let mut conn = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM v4_attempts WHERE state='in_flight'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert!(count > 0, "IPC reached input before the writer committed");
        conn.close().await.unwrap();
        self.writes.lock().unwrap().push(text);
        let effect_log = self.effect_log.lock().unwrap().clone();
        if let Some(path) = effect_log {
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)
                .unwrap();
            file.write_all(b"effect\n").unwrap();
        }
        if self.hold_after_effect.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.lose_ack.load(Ordering::SeqCst) {
            InputResult::Unknown
        } else {
            InputResult::Accepted(InputProof::fake())
        }
    }
}
fn fixture() -> (
    TestTempDir,
    ServiceOptions,
    Locations,
    Arc<Backend>,
    Arc<Ingress>,
) {
    let temp = TestTempDir::new();
    let (options, locations, backend, ingress) = fixture_at(temp.path());
    (temp, options, locations, backend, ingress)
}

fn fixture_at(root: &std::path::Path) -> (ServiceOptions, Locations, Arc<Backend>, Arc<Ingress>) {
    let db = root.join("state/messages.db");
    let online = Arc::new(AtomicBool::new(true));
    let options = ServiceOptions {
        socket: root.join("run/api.sock"),
        db: db.clone(),
        config: Config::default(),
        identity: StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "default".into(),
        },
    };
    let locations = Locations {
        config: root.join("config.toml"),
        state: root.join("state"),
        socket: Ok(options.socket.clone()),
    };
    let backend = Arc::new(Backend {
        db,
        online: online.clone(),
        writes: Mutex::new(Vec::new()),
        resolves: std::sync::atomic::AtomicUsize::new(0),
        effect_log: Mutex::new(None),
        hold_after_effect: AtomicBool::new(false),
        lose_ack: AtomicBool::new(false),
        resolve_override: Mutex::new(None),
        literal: Mutex::new(None),
        fail_literal: AtomicBool::new(false),
        history_labels: Mutex::new(None),
        topology_bytes: 0.into(),
        topology_calls: Semaphore::new(0),
    });
    let ingress = Arc::new(Ingress {
        online,
        source: Mutex::new(Ok(fixture_sender("a", Some("pi")))),
    });
    (options, locations, backend, ingress)
}
async fn cli(locations: &Locations, args: &[&str]) -> Output {
    let locations = locations.clone();
    let args: Vec<String> = args.iter().map(|arg| (*arg).into()).collect();
    tokio::task::spawn_blocking(move || run_with(&args, &locations))
        .await
        .unwrap()
}
fn value(output: &Output) -> serde_json::Value {
    serde_json::from_str(&output.stdout).unwrap()
}

mod admin;
mod gate2;
mod gate3;
mod offline;
mod process;
mod wire;

#[tokio::test]
async fn daemon_overload_partial_hello_preserves_the_actual_refusal_without_dispatch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::core::{frame::encode_json, protocol::Request, MAX_REQUEST_BYTES};
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let held = daemon
                .service
                .connections
                .clone()
                .acquire_many_owned(MAX_CONNECTIONS as u32)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let mut stream = tokio::net::UnixStream::connect(&options.socket)
                .await
                .unwrap();
            let request = Request {
                protocol: PROTOCOL.into(),
                major: MAJOR,
                instance: "default".into(),
                namespace: options.socket.to_string_lossy().into_owned(),
                method: Method::Hello,
            };
            let mut bytes = encode_json(&request, MAX_REQUEST_BYTES).unwrap();
            // JSON whitespace keeps Hello valid while exceeding the socket's write buffer.
            bytes.resize(MAX_REQUEST_BYTES, b' ');
            let result = tokio::time::timeout(
                TARGET_SLOT_LIMIT,
                crate::cli::fixture_exchange_frame(&mut stream, &request, &bytes),
            )
            .await
            .unwrap();
            drop(stream);
            drop(held);
            let stop = cli(&locations, &["server", "stop"]).await;
            tokio::time::timeout(TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(stop.code, 0, "{stop:?}");
            assert_eq!(result.unwrap_err().code, "overloaded");
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            assert_eq!(attempts, 0);
            reader.close().await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn daemon_connection_capacity_is_loud_before_dispatch_and_releases_without_a_retry_loop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use crate::core::{
                frame::{encode_json, read_frame_async, write_frame_async},
                protocol::{Request, Response, MAJOR, PROTOCOL},
                MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
            };
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let permits = daemon.service.connections.clone();
            let task = tokio::task::spawn_local(daemon.run());
            let mut held = Vec::new();
            for _ in 0..MAX_CONNECTIONS {
                let mut stream = tokio::net::UnixStream::connect(&options.socket)
                    .await
                    .unwrap();
                let request = Request {
                    protocol: PROTOCOL.into(),
                    major: MAJOR,
                    instance: "default".into(),
                    namespace: options.socket.to_string_lossy().into_owned(),
                    method: Method::Hello,
                };
                write_frame_async(
                    &mut stream,
                    &encode_json(&request, MAX_REQUEST_BYTES).unwrap(),
                    MAX_REQUEST_BYTES,
                )
                .await
                .unwrap();
                let response: Response = serde_json::from_slice(
                    &read_frame_async(&mut stream, MAX_REPLY_BYTES)
                        .await
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(response.data["result"], "ok");
                held.push(stream);
            }
            assert_eq!(permits.available_permits(), 0);
            let output = cli(&locations, &["send", "host/rex/b", "must not be queued"]).await;
            drop(held);
            let all = tokio::time::timeout(
                crate::core::TARGET_SLOT_LIMIT,
                permits.acquire_many_owned(MAX_CONNECTIONS as u32),
            )
            .await
            .unwrap()
            .unwrap();
            drop(all);
            let status = cli(&locations, &["status", "--json"]).await;
            let stop = cli(&locations, &["server", "stop"]).await;
            tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(output.code, 1);
            assert_eq!(value(&output)["error"]["code"], "overloaded");
            assert_eq!(
                value(&output)["error"]["context"]["effect"],
                "not_submitted"
            );
            assert!(value(&output).get("proof").is_none());
            assert!(backend.writes.lock().unwrap().is_empty());
            assert_eq!(status.code, 0, "{status:?}");
            assert_eq!(stop.code, 0, "{stop:?}");
        })
        .await;
}

#[tokio::test]
async fn daemon_cli_roundtrip_one_writer_status_reads_reconcile_and_clean_stop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone())
                .await
                .unwrap();
            assert!(matches!(
                Daemon::open(options.clone(), backend.clone(), ingress).await,
                Err(DbError {
                    code: "namespace_busy",
                    ..
                })
            ));
            let task = tokio::task::spawn_local(daemon.run());
            let status = cli(&locations, &["status", "--json"]).await;
            assert_eq!(status.code, 0, "{status:?}");
            let status = value(&status);
            assert_eq!(status["running"], true);
            assert_eq!(status["instance"], "default");
            assert_eq!(status["db"]["journal_mode"], "wal");
            assert_eq!(status["db"]["synchronous"], "NORMAL");
            assert_eq!(status["model"]["provider"], "off");
            assert_eq!(status["adapter"]["name"], "fake");
            let sent = cli(
                &locations,
                &[
                    "send",
                    "host/rex/b",
                    "--trace",
                    "T",
                    "--",
                    "alpha café\nbody",
                ],
            )
            .await;
            assert_eq!(sent.code, 0, "{sent:?}");
            let sent = value(&sent);
            let id = sent["request_id"].as_str().unwrap();
            let message = sent["message_id"].as_str().unwrap();
            let duplicate = cli(
                &locations,
                &[
                    "send",
                    "host/rex/b",
                    "--request-id",
                    id,
                    "--trace",
                    "T",
                    "--",
                    "alpha café\nbody",
                ],
            )
            .await;
            assert_eq!(duplicate.code, 0, "{duplicate:?}");
            assert_eq!(value(&duplicate), sent);
            let retry = cli(&locations, &["send", "--retry-request", id]).await;
            assert_eq!(retry.code, 0, "{retry:?}");
            assert_eq!(value(&retry), sent);
            let conflict = cli(
                &locations,
                &["send", "host/rex/b", "--request-id", id, "--", "changed"],
            )
            .await;
            assert_eq!(value(&conflict)["error"]["code"], "request_conflict");
            let thread = cli(&locations, &["thread", message, "--json"]).await;
            assert_eq!(thread.code, 0, "{thread:?}");
            assert_eq!(value(&thread)["messages"][0]["body"], "alpha café\nbody");
            let query = cli(&locations, &["query", "alpha", "--json"]).await;
            assert_eq!(query.code, 0, "{query:?}");
            assert_eq!(value(&query)["provider"], "off");
            let backfill = cli(&locations, &["db", "backfill-embeddings", "--json"]).await;
            assert_eq!(backfill.code, 1);
            assert_eq!(value(&backfill)["code"], "embeddings_off");
            assert_eq!(backend.writes.lock().unwrap().len(), 1);
            let stop = cli(&locations, &["server", "stop"]).await;
            assert_eq!(stop.code, 0, "{stop:?}");
            tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(!options.socket.exists());
            let store = crate::store::Store::open(&options.db, &options.identity)
                .await
                .unwrap();
            store.close().await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn daemon_backend_outage_does_not_block_explicit_history_or_claim_the_daemon_is_absent() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let sent = cli(&locations, &["send", "host/rex/b", "body"]).await;
            assert_eq!(sent.code, 0, "{sent:?}");
            let message = value(&sent)["message_id"].as_str().unwrap().to_owned();
            backend.online.store(false, Ordering::SeqCst);
            let status = cli(&locations, &["status", "--json"]).await;
            assert_eq!(status.code, 1, "{status:?}");
            assert_eq!(value(&status)["running"], true);
            assert_eq!(value(&status)["ready"], false);
            assert_eq!(value(&status)["code"], "backend_unavailable");
            assert_eq!(value(&status)["db"]["ready"], true);
            assert_eq!(value(&status)["adapter"]["available"], false);
            for args in [
                vec!["thread", message.as_str(), "--json"],
                vec!["inbox", "--agent", "pi", "--json"],
                vec!["query", "body", "--json"],
            ] {
                let result = cli(&locations, &args).await;
                assert_eq!(result.code, 0, "{result:?}");
            }
            let implicit = cli(&locations, &["inbox", "--json"]).await;
            assert_eq!(implicit.code, 1);
            assert_eq!(value(&implicit)["code"], "backend_unavailable");
            let refused = cli(&locations, &["send", "host/rex/b", "later"]).await;
            assert_eq!(refused.code, 1);
            assert_eq!(value(&refused)["error"]["code"], "backend_unavailable");
            assert_eq!(backend.writes.lock().unwrap().len(), 1);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(crate::core::TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
}
