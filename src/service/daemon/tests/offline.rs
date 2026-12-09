use super::*;
use std::path::Path;

#[tokio::test]
async fn m2_offline_daemon_keeps_explicit_history_and_refuses_caller_bound_commands() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone())
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let sent = cli(
                &locations,
                &[
                    "send",
                    "host/rex/b",
                    "--trace",
                    "offline-trace",
                    "visible history",
                ],
            )
            .await;
            assert_eq!(sent.code, 0, "{sent:?}");
            let sent_json = value(&sent);
            let id = sent_json["message_id"].as_str().unwrap();
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();

            backend.online.store(false, Ordering::SeqCst);
            let daemon = Daemon::open_previously_bound(
                options.socket.clone(),
                options.db.clone(),
                options.config.clone(),
                backend.clone(),
                ingress.clone(),
            )
            .await
            .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let offline = cli(&locations, &["status", "--json"]).await;
            assert_eq!(offline.code, 1, "{offline:?}");
            let v = value(&offline);
            assert_eq!(v["running"], true);
            assert_eq!(v["ready"], false);
            assert_eq!(v["code"], "backend_unavailable");
            assert_eq!(v["db"]["ready"], true);
            assert_eq!(v["db"]["backend_host_id"], "host");
            assert_eq!(v["adapter"]["available"], false);
            assert!(v["adapter"].get("instance_id").is_none());

            for args in [
                vec!["thread", id, "--json"],
                vec!["trace", "offline-trace", "--json"],
                vec!["inbox", "--agent", "pi", "--json"],
                vec!["query", "visible", "--mode", "fts", "--json"],
            ] {
                let output = cli(&locations, &args).await;
                assert_eq!(output.code, 0, "{args:?}: {output:?}");
                assert_eq!(value(&output)["count"], 1, "{args:?}: {output:?}");
            }
            for args in [
                vec!["whoami", "--json"],
                vec!["inbox", "--json"],
                vec!["send", "host/rex/b", "not delivered"],
                vec!["reply", "host/rex/b", "not delivered"],
            ] {
                let output = cli(&locations, &args).await;
                assert_eq!(output.code, 1, "{args:?}: {output:?}");
                let v = value(&output);
                assert_eq!(
                    v["error"]["code"].as_str().or(v["code"].as_str()),
                    Some("backend_unavailable"),
                    "{output:?}"
                );
            }
            assert_eq!(backend.writes.lock().unwrap().len(), 1);
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 1);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            assert_eq!(attempts, 1);
            reader.close().await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn m2_offline_daemon_never_creates_an_unbound_store_or_takes_over_another_host() {
    let (_temp, options, _, backend, ingress) = fixture();
    let error = Daemon::open_previously_bound(
        options.socket.clone(),
        options.db.clone(),
        options.config.clone(),
        backend.clone(),
        ingress.clone(),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.code, "backend_unavailable");
    assert!(options
        .db
        .parent()
        .is_some_and(|parent: &Path| !parent.exists()));
    assert!(!options.socket.exists());

    crate::store::Store::open(&options.db, &options.identity)
        .await
        .unwrap()
        .close()
        .await
        .unwrap();
    let mut wrong = options;
    wrong.identity.backend_host_id = "other-host".into();
    let error = Daemon::open(wrong.clone(), backend, ingress)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "db_identity_mismatch");
    assert!(!wrong.socket.exists());
}
