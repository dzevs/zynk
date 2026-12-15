use crate::adapters::ProgramStatus;
use serde_json::Value;
use sqlx::{sqlite::SqliteRow, Connection, Row, SqliteConnection};

use super::db::DbError;

pub(super) async fn persist(
    conn: &mut SqliteConnection,
    attempt: &str,
    epoch: &str,
    status: &ProgramStatus,
    cancelled: impl Fn() -> bool,
) -> Result<(), DbError> {
    let refuse = || {
        DbError::new(
            "force_audit_unavailable",
            "force audit was not committed exactly once; nothing was typed",
        )
    };
    if status.state != "blocked" || status.kind.as_ref().is_some_and(|kind| kind.len() > 128) {
        return Err(refuse());
    }
    let encoded = crate::core::frame::encode_json(status, 4096).map_err(|_| refuse())?;
    let json = std::str::from_utf8(&encoded).map_err(|_| refuse())?;
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    if cancelled() {
        return Err(refuse());
    }
    let affected = sqlx::query(
        "UPDATE messages SET meta_json=json_set(meta_json,'$.v4_force_status',json(?)) \
         WHERE id=(SELECT message_id FROM v4_attempts WHERE id=? AND created_epoch=? AND state='in_flight' AND force=1) \
         AND json_type(meta_json)='object' AND json_extract(meta_json,'$.v4_force_status') IS NULL",
    )
    .bind(json).bind(attempt).bind(epoch).execute(&mut *tx).await?.rows_affected();
    if affected != 1 || cancelled() {
        return Err(refuse());
    }
    tx.commit().await?;
    Ok(())
}

pub(super) fn read(row: &SqliteRow) -> Result<Option<ProgramStatus>, DbError> {
    row.try_get::<Option<String>, _>("force_status")?
        .map(|json| {
            serde_json::from_str(&json)
                .map_err(|e| DbError::new("invalid_force_audit", e.to_string()))
        })
        .transpose()
}

pub(super) fn project(row: &SqliteRow, mut outcome: Value) -> Result<Value, DbError> {
    if let Some(status) = read(row)? {
        outcome["status_override"] = serde_json::to_value(status)
            .map_err(|e| DbError::new("invalid_force_audit", e.to_string()))?;
    }
    Ok(outcome)
}
