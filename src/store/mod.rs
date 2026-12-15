pub mod backup;
pub(crate) mod cutover;
pub mod db;
pub mod embed;
mod force_audit;
pub mod history;
pub mod indexing;
mod lease;
pub(crate) mod owner_pins;
pub mod persistence;
pub mod retrieval;
pub mod writer;

use std::path::Path;

use db::DbError;
use sqlx::SqliteConnection;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreIdentity {
    pub backend_host_id: String,
    pub zynk_instance_id: String,
}

pub struct Store {
    pub(crate) connection: SqliteConnection,
    _lease: lease::WriterLease,
}

impl Store {
    pub async fn close(self) -> Result<(), DbError> {
        use sqlx::Connection;
        self.connection.close().await?;
        Ok(())
    }
    pub async fn open(path: &Path, identity: &StoreIdentity) -> Result<Self, DbError> {
        let lease = lease::WriterLease::acquire(path)?;
        let connection = db::open_migrated_at_without_recovery(lease.path(), identity).await?;
        Ok(Self {
            connection,
            _lease: lease,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestTempDir;
    use sqlx::{Connection, Executor};

    mod origin_migration;

    fn private_temp() -> TestTempDir {
        TestTempDir::new()
    }

    fn identity() -> StoreIdentity {
        StoreIdentity {
            backend_host_id: "test-host".into(),
            zynk_instance_id: "test-zynk-instance".into(),
        }
    }

    async fn bare(path: &Path) -> SqliteConnection {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        SqliteConnection::connect_with(&options).await.unwrap()
    }

    async fn bootstrap(path: &Path, id: &StoreIdentity) {
        let mut connection = bare(path).await;
        let mut tx = connection.begin().await.unwrap();
        sqlx::raw_sql(include_str!("bootstrap.sql"))
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO v4_store_identity VALUES (1,'zynk-message-v4',4,?,?, '2026-12-09T00:00:00Z')")
            .bind(&id.backend_host_id)
            .bind(&id.zynk_instance_id)
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        connection.close().await.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn m3_n1_writable_store_openers_configure_checkpoint_fullfsync() {
        let temp = private_temp();
        let path = temp.path().join("checkpoint.db");
        let expected = identity();
        let mut fresh = Store::open(&path, &expected).await.unwrap();
        let initial: i64 = sqlx::query_scalar("PRAGMA checkpoint_fullfsync")
            .fetch_one(&mut fresh.connection)
            .await
            .unwrap();
        fresh.close().await.unwrap();
        let wal = path.with_extension("db-wal");
        let snapshot = || (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
        let before_reader = snapshot();
        let mut reader = db::open_query_readonly_at(&path).await.unwrap();
        {
            let mut handle = reader.lock_handle().await.unwrap();
            // SAFETY: the guard owns the live connection while SQLite checks main.
            let readonly = unsafe {
                libsqlite3_sys::sqlite3_db_readonly(
                    handle.as_raw_handle().as_ptr(),
                    c"main".as_ptr(),
                )
            };
            assert_eq!(readonly, 1);
        }
        let _: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_store_identity")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        reader.close().await.unwrap();
        assert!(
            snapshot() == before_reader,
            "read-only open and close changed DB or WAL bytes"
        );

        let (mut reopened, actual) =
            db::open_bound_at_without_recovery(&path, &expected.zynk_instance_id)
                .await
                .unwrap();
        let bound: i64 = sqlx::query_scalar("PRAGMA checkpoint_fullfsync")
            .fetch_one(&mut reopened)
            .await
            .unwrap();
        assert_eq!(actual, expected);
        reopened.close().await.unwrap();
        assert_eq!([initial, bound], [1, 1], "native writable openers");
    }

    #[tokio::test]
    async fn lazy_registered_vec_index_survives_reopen_with_embedding_off() {
        embed::vec::register_sqlite_vec();
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        let mut store = Store::open(&path, &identity()).await.unwrap();
        sqlx::query("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','2026-12-09T00:00:00Z')")
            .execute(&mut store.connection).await.unwrap();
        embed::vec::ensure_vec0_table(&mut store.connection, "message_vec_fake_1", 4)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO message_vec_fake_1(message_rowid,embedding) VALUES (1,'[1,0,0,0]')",
        )
        .execute(&mut store.connection)
        .await
        .unwrap();
        store.close().await.unwrap();
        let mut reopened = Store::open(&path, &identity())
            .await
            .expect("an owned lazy index is native even when embedding is off");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM message_vec_fake_1")
            .fetch_one(&mut reopened.connection)
            .await
            .unwrap();
        assert_eq!(count, 1, "off/reopen must not delete existing vectors");
        reopened.close().await.unwrap();
        let mut reader = db::open_query_readonly_at(&path).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM message_vec_fake_1")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(count, 1);
        reader.close().await.unwrap();
    }

    #[tokio::test]
    async fn lazy_unregistered_or_mismatched_vec_schema_remains_foreign_and_unchanged() {
        embed::vec::register_sqlite_vec();
        for registered in [false, true] {
            let temp = private_temp();
            let path = temp.path().join("messages.db");
            let mut store = Store::open(&path, &identity()).await.unwrap();
            if registered {
                sqlx::query("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','2026-12-09T00:00:00Z')")
                    .execute(&mut store.connection).await.unwrap();
            }
            embed::vec::ensure_vec0_table(&mut store.connection, "message_vec_fake_1", 8)
                .await
                .unwrap();
            store.close().await.unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(
                matches!(
                    Store::open(&path, &identity()).await,
                    Err(db::DbError {
                        code: "db_foreign_conflict",
                        ..
                    })
                ),
                "an unregistered table or wrong dimension must not be accepted"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn lazy_model_catalog_cannot_alias_base_tables_or_another_indexes_shadow_tables() {
        for bad_table in ["messages", "MESSAGE_VEC_A", "message_vec_a_chunks"] {
            let temp = private_temp();
            let path = temp.path().join("messages.db");
            let mut store = Store::open(&path, &identity()).await.unwrap();
            sqlx::query("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('a','fake','a',4,1,'message_vec_a','now')").execute(&mut store.connection).await.unwrap();
            embed::vec::ensure_vec0_table(&mut store.connection, "message_vec_a", 4)
                .await
                .unwrap();
            sqlx::query("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('b','fake','b',4,1,?,'now')").bind(bad_table).execute(&mut store.connection).await.unwrap();
            store.close().await.unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(matches!(
                Store::open(&path, &identity()).await,
                Err(db::DbError {
                    code: "db_foreign_conflict",
                    ..
                })
            ));
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn lazy_model_metadata_without_an_index_is_native_but_does_not_create_one() {
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        let mut store = Store::open(&path, &identity()).await.unwrap();
        sqlx::query("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('a','fastembed','a',384,1,'message_vec_a','now')").execute(&mut store.connection).await.unwrap();
        store.close().await.unwrap();
        let mut store = Store::open(&path, &identity()).await.unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name='message_vec_a'")
                .fetch_one(&mut store.connection)
                .await
                .unwrap();
        assert_eq!(count, 0);
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn new_store_is_marked_before_baseline_and_has_reviewed_v4_tables() {
        let temp = private_temp();
        let mut store = Store::open(&temp.path().join("messages.db"), &identity())
            .await
            .unwrap();
        let app: i64 = sqlx::query_scalar("PRAGMA application_id")
            .fetch_one(&mut store.connection)
            .await
            .unwrap();
        assert_eq!(app, 0x5a594e34, "new v4 DB must never look like v3");
        for table in [
            "v4_store_identity",
            "v4_recovery_epochs",
            "v4_endpoint_anchors",
            "v4_attempts",
            "v4_external_parents",
        ] {
            let present: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?",
            )
            .bind(table)
            .fetch_one(&mut store.connection)
            .await
            .unwrap();
            assert_eq!(present, 1, "missing reviewed table {table}");
        }
        for (pragma, expected) in [
            ("journal_mode", "wal"),
            ("synchronous", "1"),
            ("foreign_keys", "1"),
        ] {
            let value = sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA {pragma}")))
                .fetch_one(&mut store.connection)
                .await
                .unwrap();
            use sqlx::Row;
            let actual = value
                .try_get::<String, _>(0)
                .unwrap_or_else(|_| value.get::<i64, _>(0).to_string());
            assert_eq!(actual, expected);
        }
    }

    #[tokio::test]
    async fn v3_database_is_foreign_and_its_bytes_do_not_change() {
        let temp = private_temp();
        let path = temp.path().join("v3.db");
        let mut connection = bare(&path).await;
        use sqlx::migrate::Migrate;
        connection
            .ensure_migrations_table("_sqlx_migrations")
            .await
            .unwrap();
        for migration in sqlx::migrate!("migrations/zynk")
            .iter()
            .filter(|m| m.version <= 5)
        {
            connection
                .apply("_sqlx_migrations", migration)
                .await
                .unwrap();
        }
        connection.close().await.unwrap();
        let before = std::fs::read(&path).unwrap();
        let result = Store::open(&path, &identity()).await;
        assert!(
            matches!(
                &result,
                Err(DbError {
                    code: "db_foreign_conflict",
                    ..
                })
            ),
            "v3 must be refused, not migrated"
        );
        let error = result.err().unwrap();
        assert!(error.message.contains("Archive"), "{}", error.message);
        assert!(error.message.contains("v3"), "{}", error.message);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn arbitrary_foreign_schema_is_never_modified() {
        let temp = private_temp();
        let path = temp.path().join("foreign.db");
        let mut connection = bare(&path).await;
        connection
            .execute("CREATE TABLE unrelated (value TEXT)")
            .await
            .unwrap();
        connection.close().await.unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(Store::open(&path, &identity()).await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn crash_after_canonical_bootstrap_can_resume_but_never_look_like_v3() {
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        bootstrap(&path, &identity()).await;
        let mut store = Store::open(&path, &identity())
            .await
            .expect("the committed canonical v4 bootstrap must resume");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
            .fetch_one(&mut store.connection)
            .await
            .unwrap();
        assert_eq!(count, 11);
    }

    #[tokio::test]
    async fn bootstrap_with_an_extra_object_is_not_a_resumable_prefix() {
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        bootstrap(&path, &identity()).await;
        let mut connection = bare(&path).await;
        connection
            .execute("CREATE VIEW unexpected AS SELECT 1")
            .await
            .unwrap();
        connection.close().await.unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(Store::open(&path, &identity()).await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn g3_r3_0010_keeps_its_recorded_version_and_raw_checksum() {
        use sqlx::migrate::Migrate;
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        bootstrap(&path, &identity()).await;
        let mut prior = bare(&path).await;
        prior
            .ensure_migrations_table("_sqlx_migrations")
            .await
            .unwrap();
        for migration in sqlx::migrate!("migrations/zynk").iter().take(9) {
            prior.apply("_sqlx_migrations", migration).await.unwrap();
        }
        let migrations = || {
            sqlx::query_as::<_, (i64, Vec<u8>)>(
                "SELECT version,checksum FROM _sqlx_migrations ORDER BY version",
            )
        };
        let before = migrations().fetch_all(&mut prior).await.unwrap();
        prior.close().await.unwrap();
        let (writer, task) = writer::Writer::start(&path, identity(), "scope".into())
            .await
            .unwrap();
        let mut reader = db::open_query_readonly_at(&path).await.unwrap();
        let after = migrations().fetch_all(&mut reader).await.unwrap();
        assert_eq!(
            &after[..9],
            before.as_slice(),
            "0010 cannot alter existing recorded checksums"
        );
        assert_eq!(
            after[9].0, 10,
            "the refusal-only migration was not appended"
        );
        let expected="750d8f0115ae51cca8c8af2a49895ba666df8a75e6a17531ac70dff9888aa779dce0f15a4e2353e4b43c04bc87790d8d";
        let actual: String = after[9]
            .1
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM v4_rex_owner_pins")
                .fetch_one(&mut reader)
                .await
                .unwrap(),
            0
        );
        drop(reader);
        drop(writer);
        task.join().await.unwrap();
    }

    #[tokio::test]
    async fn m2_0009_preserves_prior_rows_and_accepts_only_the_measured_rex_proof() {
        use sqlx::migrate::Migrate;
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        bootstrap(&path, &identity()).await;
        let mut prior = bare(&path).await;
        prior
            .ensure_migrations_table("_sqlx_migrations")
            .await
            .unwrap();
        for migration in sqlx::migrate!("migrations/zynk").iter().take(8) {
            prior.apply("_sqlx_migrations", migration).await.unwrap();
        }
        sqlx::raw_sql(
            "INSERT INTO conversations(id,runtime_session_id,socket_namespace,workspace_id,tab_id,created_at,last_message_at) VALUES('c','i','sock','ws','tab','a','a');\n\
             INSERT INTO conversation_participants(id,conversation_id,agent_label,participant_key,joined_at) VALUES('p','c','claude','k','a');\n\
             INSERT INTO messages(id,conversation_id,conversation_seq,runtime_session_id,socket_namespace,created_at,target_arg,from_participant_id,to_participant_id,body,body_hash,workspace_id,tab_id) VALUES('m','c',1,'i','sock','a','t','p','p','hello','digest','ws','tab');\n\
             INSERT INTO delivery_events(id,message_id,event_type,proof_source,zynk_event_id,seq,timestamp,payload_json) VALUES('original','m','failed','engine.refused',NULL,1,'one','{\"previous\":true}');",
        ).execute(&mut prior).await.unwrap();
        let write = |proof: &'static str| {
            sqlx::query("INSERT INTO delivery_events(id,message_id,event_type,proof_source,seq,timestamp) VALUES('new','m','submitted',?,2,'two')").bind(proof)
        };
        let rejected = write("rex.block.event+send-key")
            .execute(&mut prior)
            .await
            .unwrap_err();
        assert!(rejected.to_string().contains("CHECK"));
        prior.close().await.unwrap();

        let mut upgraded = Store::open(&path, &identity()).await.unwrap();
        write("rex.block.event+send-key")
            .execute(&mut upgraded.connection)
            .await
            .expect("0009 must admit only the measured Rex submission proof");
        let original: (String, String, String, Option<String>, i64, String, String) = sqlx::query_as(
            "SELECT message_id,event_type,proof_source,zynk_event_id,seq,timestamp,payload_json FROM delivery_events WHERE id='original'",
        ).fetch_one(&mut upgraded.connection).await.unwrap();
        assert_eq!(
            original,
            (
                "m".into(),
                "failed".into(),
                "engine.refused".into(),
                None,
                1,
                "one".into(),
                "{\"previous\":true}".into()
            )
        );
        let rejected =
            sqlx::query("UPDATE delivery_events SET proof_source='rex.unmeasured' WHERE id='new'")
                .execute(&mut upgraded.connection)
                .await
                .unwrap_err();
        assert!(rejected.to_string().contains("CHECK"));
        assert!(crate::adapters::InputProof::accepts_operation(
            "rex.block.event+send-key"
        ));
        assert!(!crate::adapters::InputProof::accepts_operation(
            "rex.unmeasured"
        ));
    }

    #[tokio::test]
    async fn m2_offline_open_recovers_only_an_already_bound_native_store() {
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        let instance = identity().zynk_instance_id;
        assert!(matches!(
            db::open_bound_at_without_recovery(&path, &instance).await,
            Err(DbError {
                code: "backend_unavailable",
                ..
            })
        ));
        assert!(!path.exists());

        let mut foreign = bare(&path).await;
        foreign
            .execute("CREATE TABLE outside_zynk (body TEXT)")
            .await
            .unwrap();
        foreign.close().await.unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            db::open_bound_at_without_recovery(&path, &instance).await,
            Err(DbError {
                code: "db_foreign_conflict",
                ..
            })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let path = temp.path().join("bound.db");
        let installed = Store::open(&path, &identity()).await.unwrap();
        installed.close().await.unwrap();
        assert!(matches!(
            db::open_bound_at_without_recovery(&path, "wrong-instance").await,
            Err(DbError {
                code: "db_identity_mismatch",
                ..
            })
        ));
        let lease = lease::WriterLease::acquire(&path).unwrap();
        let (mut existing, bound) = db::open_bound_at_without_recovery(lease.path(), &instance)
            .await
            .unwrap();
        assert_eq!(bound, identity());
        let settings: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&mut existing)
            .await
            .unwrap();
        assert_eq!(settings, 1);
        existing.close().await.unwrap();
    }

    #[tokio::test]
    async fn second_writer_is_refused_for_the_whole_first_writer_lifetime() {
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        let first = Store::open(&path, &identity()).await.unwrap();
        let second = Store::open(&path, &identity()).await;
        assert!(
            matches!(
                second,
                Err(DbError {
                    code: "db_writer_busy",
                    ..
                })
            ),
            "only one admitted writer may own this DB"
        );
        drop(first);
        assert!(Store::open(&path, &identity()).await.is_ok());
    }

    #[tokio::test]
    async fn a_store_cannot_be_rebound_to_another_zynk_instance() {
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        drop(Store::open(&path, &identity()).await.unwrap());
        let other = StoreIdentity {
            zynk_instance_id: "other".into(),
            ..identity()
        };
        assert!(matches!(
            Store::open(&path, &other).await,
            Err(DbError {
                code: "db_identity_mismatch",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn every_committed_prefix_resumes_with_unchanged_baseline_checksums() {
        use sha2::{Digest, Sha256};
        use sqlx::migrate::Migrate;
        let expected = [
            "4b5dae90de914023ebef06d0225880d5f72180191d2a01b6ea37566db48eea07",
            "abceb9f4dff981aa5f478a27f5c04be07edd3babbffe82ab12f7530d4b501c7a",
            "b2f00d7d74697f82cf2281539c54c7cec301a75d98206b48d1301f6355ee452b",
            "c96f55d721bf24bae4698ee80829e33cba80409dd607317c611dbe3778bf57ab",
            "68c336a321fd783b8be1a661cfc45fe23441a4b563e92c0dfa8b7cba41a68baa",
        ];
        for (migration, expected) in sqlx::migrate!("migrations/zynk").iter().zip(expected) {
            assert_eq!(
                format!("{:x}", Sha256::digest(migration.sql.as_str().as_bytes())),
                expected
            );
        }
        for prefix in 0..=11 {
            let temp = private_temp();
            let path = temp.path().join("messages.db");
            bootstrap(&path, &identity()).await;
            let mut connection = bare(&path).await;
            connection
                .ensure_migrations_table("_sqlx_migrations")
                .await
                .unwrap();
            for migration in sqlx::migrate!("migrations/zynk").iter().take(prefix) {
                connection
                    .apply("_sqlx_migrations", migration)
                    .await
                    .unwrap();
            }
            connection.close().await.unwrap();
            let state = db::classify_db_at_with_state(&path).await.unwrap();
            assert_eq!(state.0, db::DbClassification::Native, "prefix {prefix}");
            assert_eq!(
                state.1,
                if prefix == 11 {
                    db::MigrationState::Current
                } else {
                    db::MigrationState::Pending
                }
            );
            let mut store = Store::open(&path, &identity()).await.unwrap();
            let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
                .fetch_one(&mut store.connection)
                .await
                .unwrap();
            assert_eq!(versions, 11);
            store.close().await.unwrap();
        }
    }

    #[test]
    fn sqlite_migrations_keep_the_recorded_raw_sha384_bytes() {
        use sha2::{Digest, Sha384};
        let expected = [
            "36db8fefa409fa59f10b7ccf2df0d23a7e4c32b94979ec6e03447ef7c63effa7a62d7b17dee624f5ee2b59cc56fa792f",
            "78454f7fa5b72c8ae93282e26c7de13b2a00e2b0b92adc7447c2806e844ba6eec28516403d721ac611626ae7c1f3ecb0",
            "d0d3e306b3da7b055a57858c93a9cf0ea0e721fbee119f17ecbdaa6a3ef80431122127cb9ad13b2e015d1b4621c75fce",
            "487337ead48a209fb3fd37e8d99f17244f4170befae402e14a0f02eb5f8e2822dc9ae63c41cc78e85324cdc31059f40b",
            "de3fd532c3b0e82f5337dbed032d0c2d88cc9e9f17d85c20dee13e2b5d957c3c906a4ed1e93fa7514fe0369fe1767c3a",
            "44a1efebeab7787727745b26acd11b81daaab93c9d718b8d3a37a804145a1846161a794c96b7760c61a92a124175b9c9",
            "34c1b56cb0905ecd8150ecda667ce2d05ac8bf4f3b011a29b816dca3d107ceb900f53fedcbdb51c20638f645865c0502",
            "140ac686e44a56a601405a93da80de3f83f08083bb8bf741be73bde38e3f1b61abdc2d8a5f2a83e6f7d13e6e2d051428",
            "16dc07f58b5e6cf6db71c2d016ee27aee9a831293aaf0b57f7b70645e2cb72dda7d9e88e99f3d36e88c18f4cf0f2ea12",
            "750d8f0115ae51cca8c8af2a49895ba666df8a75e6a17531ac70dff9888aa779dce0f15a4e2353e4b43c04bc87790d8d",
            "e689e0110b476ccc738a1a041dc61dd45b6b49eccf19d20cc26943b5fa14001656a7fa82b54517abb41ca7c88e72cb86",
        ];
        let migrator = sqlx::migrate!("migrations/zynk");
        assert_eq!(migrator.iter().count(), expected.len());
        for (index, (migration, expected)) in migrator.iter().zip(expected).enumerate() {
            assert_eq!(migration.version, index as i64 + 1);
            let sql: &str = migration.sql.as_ref();
            let digest = Sha384::digest(sql.as_bytes());
            assert_eq!(format!("{digest:x}"), expected);
            assert_eq!(migration.checksum.as_ref(), digest.as_slice());
        }
    }

    #[tokio::test]
    async fn gate2_minor2_upgrade_keeps_0007_proof_rows_and_constraints() {
        use crate::core::{endpoint::fixture_key, message::SendCommand};
        use sqlx::migrate::Migrate;
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        bootstrap(&path, &identity()).await;
        let mut conn = bare(&path).await;
        conn.ensure_migrations_table("_sqlx_migrations")
            .await
            .unwrap();
        for migration in sqlx::migrate!("migrations/zynk").iter().take(7) {
            conn.apply("_sqlx_migrations", migration).await.unwrap();
        }
        let mut tx = conn.begin().await.unwrap();
        persistence::begin_send_attempt_in_transaction(
            &mut tx,
            persistence::SendAttempt {
                command: SendCommand::ZynkSend,
                message_id: "old-message",
                target_arg: "b",
                from: &fixture_key("a").party(Some("pi".into())),
                to: &fixture_key("b").party(Some("claude".into())),
                message_type: None,
                body: "legacy body",
                created_at: "2026-12-09T01:00:00Z",
                trace: None,
                model_id: None,
            },
            "instance".into(),
            "namespace".into(),
        )
        .await
        .unwrap();
        sqlx::query("INSERT INTO delivery_events VALUES ('old-event','old-message','failed','adapter.refused','event-origin',1,'old-time','{\"old\":true}')")
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let event_sql = "SELECT id,message_id,event_type,proof_source,zynk_event_id,seq,timestamp,payload_json FROM delivery_events WHERE id='old-event'";
        type Row = (
            String,
            String,
            String,
            String,
            Option<String>,
            i64,
            String,
            String,
        );
        let before: Row = sqlx::query_as(event_sql)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        let mut store = Store::open(&path, &identity()).await.unwrap();
        let conn = &mut store.connection;
        let after: Row = sqlx::query_as(event_sql)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(before, after);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_schema WHERE type='index' AND name='idx_delivery_events_message_seq'").fetch_one(&mut *conn).await.unwrap(), 1);
        for (id, proof, seq, message, success) in [
            ("new-1", "engine.refused", 2, "old-message", true),
            ("new-2", "engine.unknown", 3, "old-message", true),
            ("bad-1", "engine.invented", 4, "old-message", false),
            ("bad-2", "engine.unknown", 3, "old-message", false),
            ("bad-3", "engine.unknown", 4, "absent-parent", false),
        ] {
            let result = sqlx::query("INSERT INTO delivery_events (id,message_id,event_type,proof_source,seq,timestamp) VALUES (?,?,'unknown',?,?,'now')")
                .bind(id).bind(message).bind(proof).bind(seq).execute(&mut *conn).await;
            assert_eq!(result.is_ok(), success, "{id}: {result:?}");
        }
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn bad_checksum_or_marker_refuses_without_repair() {
        for mutation in [
            "UPDATE _sqlx_migrations SET checksum=X'00' WHERE version=1",
            "PRAGMA application_id=0",
            "UPDATE v4_store_identity SET format_version=3",
        ] {
            let temp = private_temp();
            let path = temp.path().join("messages.db");
            Store::open(&path, &identity())
                .await
                .unwrap()
                .close()
                .await
                .unwrap();
            let mut connection = bare(&path).await;
            connection
                .execute("PRAGMA ignore_check_constraints=ON")
                .await
                .unwrap();
            connection.execute(mutation).await.unwrap();
            connection.close().await.unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(Store::open(&path, &identity()).await.is_err(), "{mutation}");
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn readonly_open_never_migrates_or_creates_events() {
        let temp = private_temp();
        let path = temp.path().join("messages.db");
        bootstrap(&path, &identity()).await;
        let before = std::fs::read(&path).unwrap();
        assert!(db::open_query_readonly_at(&path).await.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        Store::open(&path, &identity())
            .await
            .unwrap()
            .close()
            .await
            .unwrap();
        let mut reader = db::open_query_readonly_at(&path).await.unwrap();
        assert!(reader
            .execute("INSERT INTO v4_recovery_epochs VALUES ('fake','now',0,NULL)")
            .await
            .is_err());
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(events, 0);
        reader.close().await.unwrap();
    }

    #[tokio::test]
    async fn linked_database_or_lease_is_refused_without_following_it() {
        use std::os::unix::fs::symlink;
        for suffix in ["", ".writer-lock", "-wal", "-journal", "-shm"] {
            let temp = private_temp();
            let path = temp.path().join("messages.db");
            let victim = temp.path().join("unrelated");
            std::fs::write(&victim, b"do not change these bytes").unwrap();
            symlink(&victim, temp.path().join(format!("messages.db{suffix}"))).unwrap();
            assert!(Store::open(&path, &identity()).await.is_err(), "{suffix}");
            assert_eq!(
                std::fs::read(&victim).unwrap(),
                b"do not change these bytes"
            );
            assert!(
                std::fs::symlink_metadata(temp.path().join(format!("messages.db{suffix}")))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }
}
