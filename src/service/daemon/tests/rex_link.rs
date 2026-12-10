use super::*;
use crate::core::config::{RexConfig, RexLinkConfig, RexLinkRole};
use std::os::unix::fs::MetadataExt;

async fn stop_with_real_link_writer(role: RexLinkRole) {
    let (temp, mut options, _, backend, ingress) = fixture();
    let holder_dir = temp.path().join("holder");
    let attached_dir = temp.path().join("attached");
    let holder = role == RexLinkRole::Holder;
    let inbound = (if holder { &holder_dir } else { &attached_dir }).join(RexLinkConfig::INBOUND);
    options.config.backend.rex = Some(RexConfig {
        link: Some(RexLinkConfig {
            role,
            label: holder.then(|| "owned-peer".into()),
            peer_instance: "peer-store".into(),
            holder_dir,
            attached_dir,
        }),
    });
    let mut daemon = Daemon::open(options.clone(), backend, ingress)
        .await
        .unwrap();
    let rex = RexAdapter::fixture_cli("/usr/bin/false".into());
    RexIngress::new(rex.clone())
        .attach_writer(daemon.service.engine.writer.clone())
        .unwrap();
    daemon.attach_rex_link(Arc::new(rex)).await.unwrap();
    assert!(inbound.exists());
    assert!(options.socket.exists());
    tokio::time::timeout(
        TARGET_SLOT_LIMIT * 2,
        daemon.run_until(std::future::ready(())),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!inbound.exists());
    assert!(!options.socket.exists());
}

#[tokio::test]
async fn m3_smoke_s3_holder_shutdown_releases_real_writer() {
    stop_with_real_link_writer(RexLinkRole::Holder).await;
}

#[tokio::test]
async fn m3_smoke_s3_attached_shutdown_releases_real_writer() {
    stop_with_real_link_writer(RexLinkRole::Attached).await;
}

#[tokio::test]
async fn m3_last_slice_cli_status_and_db_status_show_migration_11() {
    const CHECKSUM: &str = "e689e0110b476ccc738a1a041dc61dd45b6b49eccf19d20cc26943b5fa14001656a7fa82b54517abb41ca7c88e72cb86";
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let status = value(&cli(&locations, &["status", "--json"]).await);
            let db = value(&cli(&locations, &["db", "status", "--json"]).await);
            for reply in [status, db] {
                assert_eq!(reply["db"]["migration_version"], 11);
                assert_eq!(reply["db"]["migration_checksum"], CHECKSUM);
            }
            let ready = cli(&locations, &["status"]).await;
            backend.online.store(false, Ordering::SeqCst);
            let degraded = cli(&locations, &["status"]).await;
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(ready.code, 0);
            assert_eq!(degraded.code, 1);
            for output in [ready, degraded] {
                assert!(
                    output.stdout.contains("DB migration: 11"),
                    "{}",
                    output.stdout
                );
                assert!(output.stdout.contains(CHECKSUM), "{}", output.stdout);
            }
        })
        .await;
}

#[tokio::test]
async fn m3_g2_w4_w5_cli_literal_collision_precedes_qualified_refusal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let candidates = vec!["host/rex/live-a".to_string(), "host/rex/live-b".to_string()];
            let mut observed = Vec::new();
            for name in ["peer::owned", "invalid left::owned"] {
                *backend.literal.lock().unwrap() = Some((name.into(), candidates.clone()));
                let got = value(&cli(&locations, &["send", name, "not delivered"]).await);
                observed.push((
                    got["error"]["code"].clone(),
                    got["error"]["context"]["local_addresses"].clone(),
                ));
            }
            *backend.literal.lock().unwrap() = None;
            let invalid = value(
                &cli(
                    &locations,
                    &["send", "invalid left::owned", "not delivered"],
                )
                .await,
            );
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(
                observed,
                vec![("target_ambiguous".into(), serde_json::json!(candidates)); 2]
            );
            assert_eq!(invalid["error"]["code"], "invalid_params");
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
        })
        .await;
}

#[tokio::test]
async fn m3_a2_failed_literal_read_does_not_claim_a_recorded_id_never_submitted() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let first = value(&cli(&locations, &["send", "host/rex/b", "owned"]).await);
            assert_eq!(first["delivery_status"], "submitted");
            let id = first["request_id"].as_str().unwrap();
            backend.fail_literal.store(true, Ordering::SeqCst);
            let retry = value(
                &cli(
                    &locations,
                    &["send", "invalid left::owned", "--request-id", id, "owned"],
                )
                .await,
            );
            let new = value(&cli(&locations, &["send", "invalid left::owned", "owned"]).await);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(backend.writes.lock().unwrap().len(), 1);
            assert_eq!(retry["request_id"], id);
            assert_eq!(retry["error"]["code"], "backend_unavailable");
            assert_eq!(retry["error"]["context"]["effect"], "unknown");
            assert_eq!(new["error"]["code"], "backend_unavailable");
            assert_eq!(new["error"]["context"]["effect"], "not_submitted");
        })
        .await;
}

#[tokio::test]
async fn m3_g2_e4b_oversize_submit_wrapper_refuses_before_link_lookup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let body = "x".repeat(crate::core::MAX_REQUEST_BYTES - 1000);
            let got = value(&cli(&locations, &["send", "peer::owned", &body]).await);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(got["error"]["code"], "request_too_large");
            assert_eq!(got["error"]["context"]["effect"], "not_submitted");
            assert!(got.get("message_id").is_none());
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
        })
        .await;
}

#[tokio::test]
async fn m3_link_cli_no_pair_records_an_origin_refusal_without_local_resolution() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let writer = daemon.service.engine.writer.clone();
            let task = tokio::task::spawn_local(daemon.run());
            let issued = value(&cli(&locations, &["request-id", "--json"]).await);
            let id = issued["request_id"].as_str().unwrap();
            let args = ["send", "peer::pi", "--request-id", id, "not delivered"];
            let first = value(&cli(&locations, &args).await);
            assert_eq!(first["error"]["code"], "backend_host_unregistered");
            assert_eq!(first["error"]["context"]["effect"], "not_submitted");
            assert!(first["attempt_id"].is_string());
            assert!(first.get("message_id").is_none());
            assert_eq!(value(&cli(&locations, &args).await), first);
            let changed = value(
                &cli(
                    &locations,
                    &["send", "peer::pi", "--request-id", id, "changed"],
                )
                .await,
            );
            assert_eq!(changed["error"]["code"], "request_conflict");
            assert!(backend.writes.lock().unwrap().is_empty());
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            let recorded = writer
                .recorded_request(RequestId::parse(id).unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(recorded.value, first);
            drop(writer);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test]
async fn m3_link_cli_local_backend_outage_has_a_refusal_only_row_for_native_accounts() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let writer = daemon.service.engine.writer.clone();
            let task = tokio::task::spawn_local(daemon.run());
            let issued = value(&cli(&locations, &["request-id", "--json"]).await);
            let id = issued["request_id"].as_str().unwrap();
            backend.online.store(false, Ordering::SeqCst);
            let args = ["send", "peer::pi", "--request-id", id, "offline"];
            let first = value(&cli(&locations, &args).await);
            assert_eq!(first["error"]["code"], "backend_unavailable");
            assert!(first.get("message_id").is_none());
            let recorded = writer
                .recorded_request(RequestId::parse(id).unwrap())
                .await
                .unwrap();
            #[cfg(target_os = "linux")]
            {
                assert!(first["attempt_id"].is_string());
                let stored = recorded.unwrap();
                assert!(stored.is_offline_refusal());
                assert_eq!(stored.value, first);
                backend.online.store(true, Ordering::SeqCst);
                assert_eq!(value(&cli(&locations, &args).await), first);
            }
            #[cfg(target_os = "macos")]
            {
                // This is the ordinary Unix test path, not an audited Mach call.
                assert!(recorded.is_none());
                assert!(first.get("attempt_id").is_none());
            }
            assert!(backend.writes.lock().unwrap().is_empty());
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            drop(writer);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test]
async fn m3_link_daemon_refuses_peer_on_the_local_cli_socket_before_binding() {
    let (_temp, mut options, _, backend, ingress) = fixture();
    let parent = options.socket.parent().unwrap().to_owned();
    options.socket = parent.join(RexLinkConfig::INBOUND);
    options.config.backend.rex = Some(RexConfig {
        link: Some(RexLinkConfig {
            role: RexLinkRole::Attached,
            label: None,
            peer_instance: "peer-store".into(),
            holder_dir: parent.join("holder"),
            attached_dir: parent,
        }),
    });
    let result = Daemon::open(options.clone(), backend, ingress).await;
    assert!(matches!(result, Err(error) if error.code == "config_invalid"));
    assert!(!options.socket.exists());
    assert!(!options.db.exists());
}

#[tokio::test]
async fn m3_link_daemon_binds_only_the_opt_in_separate_listener() {
    let (temp, mut options, _, backend, ingress) = fixture();
    let parent = temp.path().join("peer");
    let path = parent.join(RexLinkConfig::INBOUND);
    options.config.backend.rex = Some(RexConfig {
        link: Some(RexLinkConfig {
            role: RexLinkRole::Attached,
            label: None,
            peer_instance: "peer-store".into(),
            holder_dir: parent.join("holder"),
            attached_dir: parent.clone(),
        }),
    });
    let mut daemon = Daemon::open(options.clone(), backend, ingress)
        .await
        .unwrap();
    assert!(!path.exists());
    daemon
        .attach_rex_link(Arc::new(RexAdapter::new()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::symlink_metadata(&path).unwrap().mode() & 0o7777,
        0o600
    );
    assert_eq!(
        std::fs::symlink_metadata(parent).unwrap().mode() & 0o7777,
        0o700
    );
    assert!(options.socket.exists());
    drop(daemon);
    assert!(!path.exists());
    assert!(!options.socket.exists());
}
