use super::*;

async fn seed_foreign(options: &ServiceOptions) -> Vec<u8> {
    std::fs::create_dir(options.db.parent().unwrap()).unwrap();
    std::fs::set_permissions(
        options.db.parent().unwrap(),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let connect = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&options.db)
        .create_if_missing(true);
    let mut connection = sqlx::SqliteConnection::connect_with(&connect)
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TABLE unrelated (body TEXT); INSERT INTO unrelated VALUES ('keep every original byte')")
        .execute(&mut connection).await.unwrap();
    connection.close().await.unwrap();
    std::fs::read(&options.db).unwrap()
}

#[tokio::test]
async fn daemon_foreign_store_is_administrative_unchanged_and_relocates_only_on_explicit_adopt() {
    tokio::task::LocalSet::new().run_until(async {
        let (_temp, options, locations, backend, ingress) = fixture();
        let before = seed_foreign(&options).await;
        let old = crate::core::request_id::Epoch::random().unwrap().issue().unwrap();
        for _ in 0..2 {
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone()).await
                .expect("a classified foreign store needs a leased administrative daemon, not an unreachable adopt command");
            let mut other = options.clone();
            other.socket = options.socket.with_file_name("second.sock");
            assert!(matches!(Daemon::open(other, backend.clone(), ingress.clone()).await,
                Err(DbError {code:"db_writer_busy",..})), "the administrative actor must keep the DB lease");
            let task = tokio::task::spawn_local(daemon.run());
            let status = cli(&locations, &["status", "--json"]).await;
            assert_eq!(status.code, 1);
            let status = value(&status);
            assert_eq!(status["running"], true);
            assert_eq!(status["ready"], false);
            assert_eq!(status["db"]["state"], "foreign");
            assert!(status["db"]["next"].as_str().unwrap().contains("Archive"));
            assert_eq!(status["db"]["path"], options.db.to_str().unwrap());
            assert!(status["next"].as_str().unwrap().contains("zynk db adopt"));
            let human = cli(&locations, &["status"]).await;
            assert_eq!(human.code, 1);
            assert!(human.stdout.contains("foreign"));
            assert!(human.stdout.contains("zynk db adopt"));
            let db_status = cli(&locations, &["db", "status", "--json"]).await;
            assert_eq!(db_status.code, 0);
            assert_eq!(value(&db_status)["db"]["ready"], false);
            for args in [
                vec!["send", "host/rex/b", "must not type"],
                vec!["reply", "host/rex/b", "must not type"],
                vec!["send", "--retry-request", old.as_str()],
                vec!["thread", "conv_missing", "--json"],
                vec!["inbox", "--json"],
                vec!["inbox", "--agent", "pi", "--json"],
                vec!["trace", "test", "--json"],
                vec!["query", "keep", "--json"],
                vec!["who", "--json"], vec!["whoami", "--json"],
                vec!["request-id", "--json"],
                vec!["db", "backfill-embeddings", "--json"],
            ] {
                let output = cli(&locations, &args).await;
                assert_eq!(output.code, 1, "{args:?}");
                let result = value(&output);
                assert!(result["code"] == "store_unavailable" || result["error"]["code"] == "store_unavailable", "{args:?}: {result}");
                assert!(output.stdout.contains("zynk db adopt"));
                assert!(output.stdout.contains("Archive"));
                assert_eq!(std::fs::read(&options.db).unwrap(), before);
            }
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(TARGET_SLOT_LIMIT, task).await.unwrap().unwrap().unwrap();
            assert_eq!(std::fs::read(&options.db).unwrap(), before);
        }
        let daemon = Daemon::open(options.clone(), backend.clone(), ingress).await.unwrap();
        let task = tokio::task::spawn_local(daemon.run());
        let output = cli(&locations, &["db", "adopt", "--json"]).await;
        assert_eq!(output.code, 0, "{}", output.stdout);
        let result = value(&output);
        let moved = std::path::Path::new(result["moved_to"].as_str().unwrap());
        assert_eq!(std::fs::read(moved.join("messages.db")).unwrap(), before);
        assert_eq!(value(&cli(&locations, &["status", "--json"]).await)["ready"], true);
        assert!(matches!(crate::store::db::classify_db_at(&options.db).await.unwrap(), crate::store::db::DbClassification::Native));
        let output = cli(&locations, &["db", "adopt", "--json"]).await;
        assert_eq!(output.code, 1);
        assert_eq!(value(&output)["code"], "db_native_refused");
        assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
        tokio::time::timeout(TARGET_SLOT_LIMIT, task).await.unwrap().unwrap().unwrap();
        assert!(backend.writes.lock().unwrap().is_empty());
    }).await;
}

#[tokio::test]
async fn daemon_foreign_backup_and_import_are_refused_without_relocating() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let before = seed_foreign(&options).await;
            let daemon = Daemon::open(options.clone(), backend, ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            let backup = cli(&locations, &["db", "backup", "--json"]).await;
            assert_eq!(backup.code, 1, "{}", backup.stdout);
            let backup_val = value(&backup);
            assert_eq!(backup_val["code"], "store_unavailable");
            assert!(
                backup_val["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("zynk db adopt"),
                "backup refusal must guide to zynk db adopt: {backup_val}"
            );
            assert_eq!(std::fs::read(&options.db).unwrap(), before);
            assert!(!options.db.parent().unwrap().join("backups").exists());

            let import = cli(&locations, &["db", "import", "--json"]).await;
            assert_eq!(import.code, 2, "stdout={} stderr={}", import.stdout, import.stderr);
            assert!(
                import.stderr.contains(
                    "v4 has no history import command; adopt moves a foreign file aside and starts an empty store"
                ),
                "stderr={}",
                import.stderr
            );
            assert_eq!(std::fs::read(&options.db).unwrap(), before);

            // Explicit adopt still relocates foreign bundle non-destructively and starts empty store.
            let occupied = options.db.with_file_name("messages.db.wrapper-backup-0");
            std::fs::write(&occupied, b"old backup must not change").unwrap();
            let adopt = cli(&locations, &["db", "adopt", "--json"]).await;
            assert_eq!(adopt.code, 0, "{}", adopt.stdout);
            let result = value(&adopt);
            assert_eq!(result["command"], "zynk db adopt");
            assert_eq!(result["imported"], false);
            assert_eq!(
                std::fs::read(&occupied).unwrap(),
                b"old backup must not change"
            );
            assert_eq!(
                std::fs::read(
                    std::path::Path::new(result["moved_to"].as_str().unwrap())
                        .join("messages.db")
                )
                .unwrap(),
                before
            );
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            let imported: i64 =
                sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name='unrelated'")
                    .fetch_one(&mut reader)
                    .await
                    .unwrap();
            assert_eq!(imported, 0);
            reader.close().await.unwrap();

            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
}

#[tokio::test]
async fn daemon_native_backup_snapshots_online_without_blocking_delivery_and_preserves_vec() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use sha2::{Digest, Sha256};
            use std::os::unix::fs::MetadataExt;
            use std::time::{Duration, Instant};

            let (_temp, options, locations, backend, ingress) = fixture();
            // Seed a valid v4 store with a registered vec0 table before starting the daemon.
            {
                crate::store::embed::vec::register_sqlite_vec();
                let mut store = crate::store::Store::open(&options.db, &options.identity)
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) \
                     VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','2026-12-15T00:00:00Z')",
                )
                .execute(&mut store.connection)
                .await
                .unwrap();
                crate::store::embed::vec::ensure_vec0_table(
                    &mut store.connection,
                    "message_vec_fake_1",
                    4,
                )
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO message_vec_fake_1(message_rowid,embedding) VALUES (1,'[1,0,0,0]')",
                )
                .execute(&mut store.connection)
                .await
                .unwrap();
                store.close().await.unwrap();
            }

            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            for idx in 0..20 {
                let body = format!("seed message {idx}");
                let out = cli(&locations, &["send", "host/rex/b", "--", &body]).await;
                assert_eq!(out.code, 0, "seed {idx}: {}", out.stdout);
            }

            // Run online backup concurrently with live message sends; delivery must stay fast.
            let backup_fut = cli(&locations, &["db", "backup", "--json"]);
            let concurrent_sends = async {
                let mut max_send = Duration::ZERO;
                for idx in 0..5 {
                    let started = Instant::now();
                    let body = format!("concurrent during backup {idx}");
                    let out = cli(&locations, &["send", "host/rex/b", "--", &body]).await;
                    let elapsed = started.elapsed();
                    assert_eq!(out.code, 0, "concurrent send {idx}: {}", out.stdout);
                    if elapsed > max_send {
                        max_send = elapsed;
                    }
                }
                max_send
            };
            let (backup_out, max_send) = tokio::join!(backup_fut, concurrent_sends);
            assert!(
                max_send < Duration::from_secs(5),
                "message delivery stalled during backup: {max_send:?}"
            );
            assert_eq!(
                backup_out.code, 0,
                "backup failed: stdout={} stderr={}",
                backup_out.stdout, backup_out.stderr
            );

            let res = value(&backup_out);
            assert_eq!(res["result"], "ok");
            assert_eq!(res["command"], "zynk db backup");
            assert_eq!(res["quick_check"], "ok");
            assert!(res["duration_ms"].as_u64().is_some());

            let snapshot = std::path::PathBuf::from(res["path"].as_str().unwrap());
            let backups_dir = options.db.parent().unwrap().join("backups");
            assert_eq!(snapshot.parent().unwrap(), backups_dir);
            let file_name = snapshot.file_name().unwrap().to_str().unwrap();
            assert!(
                file_name.starts_with("messages-") && file_name.ends_with("Z.db"),
                "unexpected backup filename: {file_name}"
            );

            // Check permissions: dir 0700, file 0600.
            let dir_mode = std::fs::metadata(&backups_dir).unwrap().permissions().mode() & 0o777;
            let file_meta = std::fs::metadata(&snapshot).unwrap();
            let file_mode = file_meta.permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "backups dir must be 0700");
            assert_eq!(file_mode, 0o600, "backup file must be 0600");
            assert_eq!(res["size_bytes"].as_u64().unwrap(), file_meta.len());

            // Check sha256 matches file contents on disk.
            let bytes = std::fs::read(&snapshot).unwrap();
            let actual_sha = format!("{:x}", Sha256::digest(&bytes));
            assert_eq!(res["sha256"].as_str().unwrap(), actual_sha);

            // Snapshot must open as a valid native v4 store with identical counts and vec0 rows.
            assert_eq!(
                crate::store::db::classify_db_at(&snapshot).await.unwrap(),
                crate::store::db::DbClassification::Native
            );
            let mut reader = crate::store::db::open_query_readonly_at(&snapshot)
                .await
                .unwrap();
            let qc: String = sqlx::query_scalar("PRAGMA quick_check")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            assert_eq!(qc, "ok");
            let msg_count: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            let conv_count: i64 = sqlx::query_scalar("SELECT count(*) FROM conversations")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            assert_eq!(res["message_count"].as_i64().unwrap(), msg_count);
            assert_eq!(res["conversation_count"].as_i64().unwrap(), conv_count);
            assert!(msg_count >= 20, "expected >=20 messages, got {msg_count}");
            assert!(conv_count >= 1, "expected >=1 conversation, got {conv_count}");

            let vec_count: i64 = sqlx::query_scalar("SELECT count(*) FROM message_vec_fake_1")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            assert_eq!(vec_count, 1, "vec0 virtual table rows must survive backup");
            let knn_rowid: i64 = sqlx::query_scalar(
                "SELECT message_rowid FROM message_vec_fake_1 WHERE embedding MATCH '[1,0,0,0]' AND k = 1",
            )
            .fetch_one(&mut reader)
            .await
            .unwrap();
            assert_eq!(knn_rowid, 1, "vec0 KNN query must work on snapshot");
            reader.close().await.unwrap();

            // A second backup immediately must never overwrite the first file.
            let first_ino = file_meta.ino();
            let second_out = cli(&locations, &["db", "backup", "--json"]).await;
            assert_eq!(second_out.code, 0, "{}", second_out.stdout);
            let second_path = std::path::PathBuf::from(value(&second_out)["path"].as_str().unwrap());
            assert_ne!(second_path, snapshot, "second backup must not overwrite first");
            assert_eq!(std::fs::metadata(&snapshot).unwrap().ino(), first_ino);
            assert_eq!(std::fs::read(&snapshot).unwrap(), bytes);

            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
}

#[tokio::test]
async fn daemon_native_backup_failure_leaves_no_partial_file_and_delivery_unaffected() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            // Pre-create <state>/backups with unsafe permissions (0755) to trigger custody refusal.
            let backups_dir = options.db.parent().unwrap().join("backups");
            std::fs::create_dir(&backups_dir).unwrap();
            std::fs::set_permissions(&backups_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

            let failed = cli(&locations, &["db", "backup", "--json"]).await;
            assert_eq!(failed.code, 1, "{}", failed.stdout);
            assert_eq!(
                value(&failed)["code"],
                "db_custody_error",
                "expected custody refusal, got: {}",
                failed.stdout
            );
            assert_eq!(
                std::fs::read_dir(&backups_dir).unwrap().count(),
                0,
                "failed backup must leave no partial files"
            );

            // Live store and message delivery remain completely unaffected.
            let send = cli(
                &locations,
                &["send", "host/rex/b", "--", "after failed backup"],
            )
            .await;
            assert_eq!(send.code, 0, "{}", send.stdout);

            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
}

#[tokio::test]
async fn daemon_timed_out_backup_keeps_gate_held_and_preserves_active_staging_dir() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use std::sync::mpsc;
            use std::time::Duration;

            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let service = daemon.service.clone();
            let task = tokio::task::spawn_local(daemon.run());

            // Pause the first backup worker right after snapshotting while its
            // private `.backup-*` staging dir is live on disk.
            let (entered_tx, entered_rx) = mpsc::channel::<std::path::PathBuf>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let (survived_tx, survived_rx) = mpsc::channel::<bool>();
            crate::store::backup::set_test_after_snapshot_hook(options.db.clone(), move |staged| {
                entered_tx.send(staged.to_path_buf()).unwrap();
                let _ = release_rx.recv();
                let survived =
                    staged.exists() && staged.parent().is_some_and(std::path::Path::exists);
                let _ = survived_tx.send(survived);
                Ok(())
            });

            // Dispatch the first backup with a short deadline so `timeout_at` fires
            // while the OS worker thread is still paused inside the staging dir.
            let (_client, server) = UnixStream::pair().unwrap();
            let peer = crate::authority::UnixCaller::capture(&server);
            let first = tokio::task::spawn_local({
                let service = service.clone();
                async move {
                    let short_deadline = Instant::now() + Duration::from_millis(150);
                    service
                        .dispatch(
                            &Method::Backup,
                            super::super::Ingress::Unix(&peer),
                            short_deadline,
                        )
                        .await
                }
            });

            let staged_path = tokio::task::spawn_blocking(move || {
                entered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("first backup worker should enter staging hook")
            })
            .await
            .unwrap();
            assert!(
                staged_path.exists(),
                "staged snapshot must exist while worker is paused"
            );

            // Wait for the async dispatch deadline to expire while worker stays running.
            let first_reply = first.await.unwrap();
            drop(service);
            assert_eq!(first_reply["result"], "failed", "{first_reply}");
            assert_eq!(first_reply["code"], "deadline_exceeded", "{first_reply}");

            // While the first worker thread is still running, a second backup MUST
            // refuse with `backup_in_progress` and NEVER delete the active staging dir.
            let second = cli(&locations, &["db", "backup", "--json"]).await;
            assert_eq!(
                second.code, 1,
                "second backup must refuse while first worker thread still runs: {}",
                second.stdout
            );
            assert_eq!(
                value(&second)["code"],
                "backup_in_progress",
                "expected backup_in_progress, got: {}",
                second.stdout
            );
            assert!(
                staged_path.exists(),
                "second backup must never delete the first worker's active staging dir"
            );

            // Release the first worker thread and verify its staging dir survived.
            release_tx.send(()).unwrap();
            let survived = tokio::task::spawn_blocking(move || {
                survived_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("first backup worker should finish after release")
            })
            .await
            .unwrap();
            assert!(
                survived,
                "active staging dir must survive until first worker finishes"
            );

            // Once the worker thread finishes and drops the permit, a new backup succeeds
            // and its snapshot reads back journal_mode == "delete" with no sidecars.
            let mut third_ok = false;
            for _ in 0..50 {
                let out = cli(&locations, &["db", "backup", "--json"]).await;
                if out.code == 0 {
                    let val = value(&out);
                    assert_eq!(val["quick_check"], "ok");
                    let snapshot = std::path::PathBuf::from(val["path"].as_str().unwrap());
                    let mut reader = crate::store::db::open_query_readonly_at(&snapshot)
                        .await
                        .unwrap();
                    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
                        .fetch_one(&mut reader)
                        .await
                        .unwrap();
                    assert_eq!(mode.to_ascii_lowercase(), "delete");
                    reader.close().await.unwrap();
                    assert!(!snapshot
                        .with_file_name(format!(
                            "{}-wal",
                            snapshot.file_name().unwrap().to_string_lossy()
                        ))
                        .exists());
                    third_ok = true;
                    break;
                }
                assert_eq!(value(&out)["code"], "backup_in_progress", "{}", out.stdout);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                third_ok,
                "backup_gate must release once the first worker thread finishes"
            );

            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            tokio::time::timeout(TARGET_SLOT_LIMIT, task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;
}

#[tokio::test]
async fn daemon_administrative_mode_never_repairs_unsafe_db_custody() {
    for kind in ["symlink", "hardlink", "directory"] {
        let (temp, options, _locations, backend, ingress) = fixture();
        std::fs::create_dir(options.db.parent().unwrap()).unwrap();
        std::fs::set_permissions(
            options.db.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let sentinel = temp.path().join("sentinel");
        std::fs::write(&sentinel, b"untouched").unwrap();
        match kind {
            "symlink" => std::os::unix::fs::symlink(&sentinel, &options.db).unwrap(),
            "hardlink" => std::fs::hard_link(&sentinel, &options.db).unwrap(),
            _ => std::fs::create_dir(&options.db).unwrap(),
        }
        assert!(
            matches!(
                Daemon::open(options.clone(), backend, ingress).await,
                Err(DbError {
                    code: "db_custody_error",
                    ..
                })
            ),
            "{kind}"
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"untouched");
        assert!(std::fs::symlink_metadata(&options.db).is_ok());
        assert!(!options.socket.exists());
    }
}
