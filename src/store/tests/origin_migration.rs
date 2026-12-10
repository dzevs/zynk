use super::*;
use crate::core::request_id::Epoch;
use sqlx::migrate::Migrate;

const AT: &str = "2026-12-11T00:00:00Z";
const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CHECKSUM: &str = "e689e0110b476ccc738a1a041dc61dd45b6b49eccf19d20cc26943b5fa14001656a7fa82b54517abb41ca7c88e72cb86";

async fn seed_epoch(conn: &mut SqliteConnection) -> Epoch {
    let epoch = Epoch::random().unwrap();
    sqlx::query("INSERT INTO v4_recovery_epochs (id, started_at) VALUES (?, ?)")
        .bind(epoch.hex())
        .bind(AT)
        .execute(conn)
        .await
        .unwrap();
    epoch
}

async fn insert_intent(
    conn: &mut SqliteConnection,
    id: &crate::core::request_id::RequestId,
) -> Result<(), sqlx::Error> {
    let scope = identity();
    sqlx::query("INSERT INTO v4_origin_intents (origin_backend_host_id, origin_zynk_instance_id, request_id, request_epoch, attempt_id, intent_fingerprint, source_json, target_intent_json, force, created_at) VALUES (?,?,?,?,?,?,'{\"party\":{}}',?,0,?)")
        .bind(scope.backend_host_id)
        .bind(scope.zynk_instance_id)
        .bind(id.as_str())
        .bind(id.epoch_hex())
        .bind("same-attempt")
        .bind(FINGERPRINT)
        .bind(serde_json::json!({"selector":"peer::pi","command":"zynk reply","message_type":"review"}).to_string())
        .bind(AT)
        .execute(conn)
        .await?;
    Ok(())
}

async fn insert_attempt(
    conn: &mut SqliteConnection,
    id: &crate::core::request_id::RequestId,
    role: &str,
) -> Result<(), sqlx::Error> {
    let scope = identity();
    sqlx::query("INSERT INTO v4_attempts (id, origin_backend_host_id, origin_zynk_instance_id, request_id, request_epoch, fingerprint, role, source_json, target_json, force, state, error_code, result_json, created_epoch, created_at, updated_at) VALUES (?,?,?,?,?,?,?,'{}','{}',0,'failed','shutting_down','{}',?,?,?)")
        .bind("same-attempt")
        .bind(scope.backend_host_id)
        .bind(scope.zynk_instance_id)
        .bind(id.as_str())
        .bind(id.epoch_hex())
        .bind(FINGERPRINT)
        .bind(role)
        .bind(id.epoch_hex())
        .bind(AT)
        .bind(AT)
        .execute(conn)
        .await?;
    Ok(())
}

#[tokio::test]
async fn m3_origin_migration_0011_keeps_prefix_and_reports_reviewed_checksum() {
    let temp = private_temp();
    let path = temp.path().join("messages.db");
    bootstrap(&path, &identity()).await;
    let mut prior = bare(&path).await;
    prior
        .ensure_migrations_table("_sqlx_migrations")
        .await
        .unwrap();
    for migration in sqlx::migrate!("migrations/zynk").iter().take(10) {
        prior.apply("_sqlx_migrations", migration).await.unwrap();
    }
    let migrations = || {
        sqlx::query_as::<_, (i64, Vec<u8>)>(
            "SELECT version, checksum FROM _sqlx_migrations ORDER BY version",
        )
    };
    let before = migrations().fetch_all(&mut prior).await.unwrap();
    assert_eq!(before.len(), 10);
    prior.close().await.unwrap();
    let (writer, task) = writer::Writer::start(&path, identity(), "scope".into())
        .await
        .unwrap();
    let status = writer.status().await.unwrap();
    let mut reader = db::open_query_readonly_at(&path).await.unwrap();
    let after = migrations().fetch_all(&mut reader).await.unwrap();
    assert_eq!(after.len(), 11, "0011 must be appended");
    assert_eq!(&after[..10], before.as_slice());
    assert_eq!(status["migration_version"], 11);
    assert_eq!(status["migration_checksum"], CHECKSUM);
    drop(reader);
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn m3_origin_migration_0011_prevents_both_cross_table_insert_orders() {
    let temp = private_temp();
    let mut store = Store::open(&temp.path().join("messages.db"), &identity())
        .await
        .unwrap();
    let conn = &mut store.connection;
    let id = seed_epoch(conn).await.issue().unwrap();
    insert_intent(conn, &id)
        .await
        .expect("0011 must hold the intent");
    for role in ["origin", "local", "destination"] {
        let error = insert_attempt(conn, &id, role).await.unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().message(),
            "v4 origin intent has not been consumed",
        );
    }
    sqlx::query("DELETE FROM v4_origin_intents")
        .execute(&mut *conn)
        .await
        .unwrap();
    insert_attempt(conn, &id, "origin").await.unwrap();
    let error = insert_intent(conn, &id).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().message(),
        "v4 origin key already has an attempt",
    );
}

#[tokio::test]
async fn m3_origin_migration_0011_delete_and_insert_roll_back_as_one() {
    let temp = private_temp();
    let mut store = Store::open(&temp.path().join("messages.db"), &identity())
        .await
        .unwrap();
    let conn = &mut store.connection;
    let id = seed_epoch(conn).await.issue().unwrap();
    insert_intent(conn, &id)
        .await
        .expect("0011 must hold the intent");
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("DELETE FROM v4_origin_intents")
        .execute(&mut *tx)
        .await
        .unwrap();
    insert_attempt(&mut tx, &id, "origin").await.unwrap();
    tx.rollback().await.unwrap();
    let persisted: (String, String) =
        sqlx::query_as("SELECT attempt_id, created_at FROM v4_origin_intents")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(persisted, ("same-attempt".into(), AT.into()));
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_attempts")
        .fetch_one(conn)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
}

#[tokio::test]
async fn m3_origin_recovery_consumes_pre_contact_row_without_a_message_or_effect() {
    let temp = private_temp();
    let path = temp.path().join("messages.db");
    let mut original = Store::open(&path, &identity()).await.unwrap();
    let id = seed_epoch(&mut original.connection).await.issue().unwrap();
    insert_intent(&mut original.connection, &id).await.unwrap();
    original.close().await.unwrap();

    let (writer, task) = writer::Writer::start(&path, identity(), "scope".into())
        .await
        .unwrap();
    assert!(!id.belongs_to(writer.epoch()));
    let read = &mut db::open_query_readonly_at(&path).await.unwrap();
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM v4_origin_intents), (SELECT count(*) FROM v4_attempts), (SELECT count(*) FROM messages), (SELECT count(*) FROM delivery_events)",
    ).fetch_one(&mut *read).await.unwrap();
    assert_eq!(
        counts,
        (0, 1, 0, 0),
        "recovery must consume the intent without constructing a message"
    );
    let (attempt, reserved, at, role, state, code, result): (
        String, String, String, String, String, String, String
    ) = sqlx::query_as(
        "SELECT id, created_epoch, created_at, role, state, error_code, result_json FROM v4_attempts WHERE request_id=?",
    ).bind(id.as_str()).fetch_one(&mut *read).await.unwrap();
    assert_eq!(attempt, "same-attempt");
    assert_eq!(reserved, id.epoch_hex());
    assert_eq!(at, AT);
    assert_eq!(role, "origin");
    assert_eq!(state, "failed");
    assert_eq!(code, "shutting_down");
    let value: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(value["command"], "zynk reply");
    assert_eq!(value["type"], "review");
    assert_eq!(value["request_id"], id.as_str());
    assert_eq!(value["attempt_id"], attempt);
    assert_eq!(value["error"]["context"]["effect"], "not_submitted");
    assert_eq!(
        value["error"]["context"]["reason"],
        "origin_interrupted_before_submit"
    );
    assert!(value.get("message_id").is_none());
    assert!(value.get("proof").is_none());
    drop(writer);
    task.join().await.unwrap();
}
