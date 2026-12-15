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
        for command in ["adopt", "backup", "import"] {
            let output = cli(&locations, &["db", command, "--json"]).await;
            assert_eq!(output.code, 1);
            assert_eq!(value(&output)["code"], "db_native_refused");
        }
        assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
        tokio::time::timeout(TARGET_SLOT_LIMIT, task).await.unwrap().unwrap().unwrap();
        assert!(backend.writes.lock().unwrap().is_empty());
    }).await;
}

#[tokio::test]
async fn daemon_foreign_backup_and_import_are_explicit_relocation_not_content_import() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for command in ["backup", "import"] {
                let (_temp, options, locations, backend, ingress) = fixture();
                let before = seed_foreign(&options).await;
                let occupied = options.db.with_file_name("messages.db.wrapper-backup-0");
                std::fs::write(&occupied, b"old backup must not change").unwrap();
                let daemon = Daemon::open(options.clone(), backend, ingress)
                    .await
                    .unwrap();
                let task = tokio::task::spawn_local(daemon.run());
                let output = cli(&locations, &["db", command, "--json"]).await;
                assert_eq!(output.code, 0, "{}", output.stdout);
                let result = value(&output);
                assert_eq!(result["command"], format!("zynk db {command}"));
                assert_eq!(result["imported"], false);
                assert!(result["next"]
                    .as_str()
                    .unwrap()
                    .contains("foreign-content import is not implemented"));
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
            }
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
