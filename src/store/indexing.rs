use super::db::DbError;
use crate::core::embedding::{EmbeddingModel, MODEL_BATCH_BYTES, MODEL_BATCH_LIMIT};
use crate::core::message::{body_hash, new_prefixed_id, now_rfc3339};
use sqlx::{Connection, Row, SqliteConnection};
use std::sync::{Arc, Weak};

const AUTOMATIC_ATTEMPTS: i64 = 3;

#[derive(Clone, Debug)]
struct Job {
    id: String,
    message_id: String,
    rowid: i64,
    attempt: i64,
    body: String,
}

#[derive(Clone, Debug)]
pub struct ModelBatch {
    model_id: String,
    table: String,
    dim: usize,
    jobs: Vec<Job>,
    custody: Arc<()>,
}

impl ModelBatch {
    pub(crate) fn empty() -> Self {
        Self {
            model_id: String::new(),
            table: String::new(),
            dim: 384,
            jobs: vec![],
            custody: Arc::new(()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }
    pub fn len(&self) -> usize {
        self.jobs.len()
    }
    pub fn texts(&self) -> Vec<String> {
        self.jobs.iter().map(|job| job.body.clone()).collect()
    }
}

/// The actor keeps only the claim fence, not the input texts or a strong
/// reference to a cancelled consumer.
pub(crate) struct RunningClaim {
    owner: Weak<()>,
    jobs: Vec<(String, i64)>,
}

impl RunningClaim {
    pub(crate) fn of(batch: &ModelBatch) -> Option<Self> {
        (!batch.is_empty()).then(|| Self {
            owner: Arc::downgrade(&batch.custody),
            jobs: batch
                .jobs
                .iter()
                .map(|job| (job.id.clone(), job.attempt))
                .collect(),
        })
    }
    pub(crate) fn is_live(&self) -> bool {
        self.owner.strong_count() != 0
    }
    pub(crate) fn owns(&self, batch: &ModelBatch) -> bool {
        self.owner.ptr_eq(&Arc::downgrade(&batch.custody))
    }
    pub(crate) fn abandon(&mut self) {
        self.owner = Weak::new();
    }

    pub(crate) async fn recover(
        conn: &mut SqliteConnection,
        claims: &mut Vec<Self>,
    ) -> Result<(), DbError> {
        let stale: Vec<_> = claims
            .iter()
            .enumerate()
            .filter_map(|(index, claim)| (!claim.is_live()).then_some(index))
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        for &index in &stale {
            for (id, attempt) in &claims[index].jobs {
                sqlx::query("UPDATE embedding_jobs SET status='failed',last_error='model claim ended without a durable result',finished_at=? WHERE id=? AND status='running' AND attempts=?")
                    .bind(now_rfc3339()).bind(id).bind(attempt).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        for index in stale.into_iter().rev() {
            claims.remove(index);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BackfillCounts {
    pub queued: u64,
    pub requeued: u64,
}

pub(crate) async fn recover(conn: &mut SqliteConnection) -> Result<(), DbError> {
    // Exclusive writer custody plus no DB handle on the model thread means no
    // previous run can still complete these claims. Attempts never reset.
    sqlx::query(
        "UPDATE embedding_jobs SET status='pending', started_at=NULL WHERE status='running'",
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) async fn claim(
    conn: &mut SqliteConnection,
    model: EmbeddingModel,
) -> Result<ModelBatch, DbError> {
    if matches!(model, EmbeddingModel::Off) {
        return Ok(ModelBatch::empty());
    }
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let mut batch = ensure_model(&mut tx, model).await?;
    // Fetch lengths before bodies, so even a batch of large messages stays
    // inside the aggregate byte cap before allocating its text.
    let candidates = sqlx::query("SELECT j.id,j.message_id,m.rowid AS message_rowid,length(CAST(m.body AS BLOB)) AS bytes FROM embedding_jobs j JOIN messages m ON m.id=j.message_id WHERE j.model_id=? AND (j.status='pending' OR (j.status='failed' AND j.attempts<?)) ORDER BY j.enqueued_at,j.id LIMIT ?")
        .bind(&batch.model_id).bind(AUTOMATIC_ATTEMPTS).bind(MODEL_BATCH_LIMIT as i64)
        .fetch_all(&mut *tx).await?;
    let mut bytes = 0usize;
    for row in candidates {
        let length = usize::try_from(row.try_get::<i64, _>("bytes")?)
            .map_err(|_| DbError::new("embedding_batch_too_large", "invalid stored body length"))?;
        if bytes.saturating_add(length) > MODEL_BATCH_BYTES {
            if batch.jobs.is_empty() {
                return Err(DbError::new(
                    "embedding_batch_too_large",
                    "stored body exceeds the 1 MiB model batch cap",
                ));
            }
            break;
        }
        let id: String = row.try_get("id")?;
        let message_id: String = row.try_get("message_id")?;
        let attempt: i64 = sqlx::query_scalar("UPDATE embedding_jobs SET status='running',started_at=?,finished_at=NULL,last_error=NULL,attempts=attempts+1 WHERE id=? RETURNING attempts")
            .bind(now_rfc3339()).bind(&id).fetch_one(&mut *tx).await?;
        let body: String = sqlx::query_scalar("SELECT body FROM messages WHERE id=?")
            .bind(&message_id)
            .fetch_one(&mut *tx)
            .await?;
        bytes += length;
        batch.jobs.push(Job {
            id,
            message_id,
            rowid: row.try_get("message_rowid")?,
            attempt,
            body,
        });
    }
    tx.commit().await?;
    Ok(batch)
}

pub(crate) async fn complete(
    conn: &mut SqliteConnection,
    batch: ModelBatch,
    result: Result<Vec<Vec<f32>>, String>,
) -> Result<u64, DbError> {
    if batch.is_empty() {
        return Ok(0);
    }
    let vectors = match result {
        Ok(vectors)
            if vectors.len() == batch.len()
                && vectors.iter().all(|v| {
                    v.len() == batch.dim && !v.is_empty() && v.iter().all(|value| value.is_finite())
                }) =>
        {
            vectors
        }
        Ok(_) => return fail(conn, &batch, "model returned invalid vectors").await,
        Err(reason) => return fail(conn, &batch, &reason).await,
    };
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let mut written = 0;
    for (job, vector) in batch.jobs.iter().zip(vectors.iter()) {
        match write_embedding_in_transaction(
            &mut tx,
            &batch.table,
            job.rowid,
            vector,
            &job.message_id,
            &batch.model_id,
            &job.body,
            &JobClaim {
                job_id: &job.id,
                attempt: job.attempt,
            },
        )
        .await
        {
            Ok(WriteOutcome::Written) => written += 1,
            Ok(WriteOutcome::Stale) => {}
            Err(error) => {
                tx.rollback().await?;
                fail(conn, &batch, &error.to_string()).await?;
                return Err(error);
            }
        }
    }
    if let Err(error) = tx.commit().await {
        fail(conn, &batch, &error.to_string()).await?;
        return Err(error.into());
    }
    Ok(written)
}

pub(crate) async fn backfill(
    conn: &mut SqliteConnection,
    model: EmbeddingModel,
) -> Result<BackfillCounts, DbError> {
    if matches!(model, EmbeddingModel::Off) {
        return Err(DbError::new(
            "embeddings_off",
            "embeddings are off; no backfill jobs were queued",
        ));
    }
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let batch = ensure_model(&mut tx, model).await?;
    let queued = backfill_missing(&mut tx, &batch.model_id, MODEL_BATCH_LIMIT as i64).await?;
    // Preserve monotonically increasing attempts so an old result never owns a
    // later explicit retry. Pending permits one new claim even beyond the cap.
    let requeued = sqlx::query("UPDATE embedding_jobs SET status='pending',started_at=NULL,finished_at=NULL,last_error=NULL WHERE id IN (SELECT id FROM embedding_jobs WHERE model_id=? AND status='failed' ORDER BY enqueued_at,id LIMIT ?)")
        .bind(&batch.model_id).bind(MODEL_BATCH_LIMIT as i64 - queued as i64).execute(&mut *tx).await?.rows_affected();
    tx.commit().await?;
    Ok(BackfillCounts { queued, requeued })
}

async fn ensure_model(
    conn: &mut SqliteConnection,
    model: EmbeddingModel,
) -> Result<ModelBatch, DbError> {
    let id = model
        .id()
        .ok_or_else(|| DbError::new("embeddings_off", "no active embedding model"))?;
    let table = vec_table_for(id);
    let dim = 384usize;
    sqlx::query("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES (?,?,?,?,1,?,?) ON CONFLICT(id) DO NOTHING")
        .bind(id).bind(model.provider_name()).bind(id).bind(dim as i64).bind(&table).bind(now_rfc3339()).execute(&mut *conn).await?;
    let recorded: (String, String, i64, i64, String) = sqlx::query_as(
        "SELECT provider,model_name,dim,normalize,vec_table FROM embedding_models WHERE id=?",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let aliases: i64 =
        sqlx::query_scalar("SELECT count(*) FROM embedding_models WHERE lower(vec_table)=lower(?)")
            .bind(&table)
            .fetch_one(&mut *conn)
            .await?;
    if recorded
        != (
            model.provider_name().into(),
            id.into(),
            dim as i64,
            1,
            table.clone(),
        )
        || aliases != 1
    {
        return Err(DbError::new(
            "model_identity_mismatch",
            "stored model metadata does not match the configured model; nothing was overwritten",
        ));
    }
    super::embed::vec::ensure_vec0_table(conn, &table, dim).await?;
    Ok(ModelBatch {
        model_id: id.into(),
        table,
        dim,
        jobs: vec![],
        custody: Arc::new(()),
    })
}

async fn fail(
    conn: &mut SqliteConnection,
    batch: &ModelBatch,
    reason: &str,
) -> Result<u64, DbError> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let mut failed = 0;
    for job in &batch.jobs {
        failed += sqlx::query("UPDATE embedding_jobs SET status='failed',last_error=?,finished_at=? WHERE id=? AND status='running' AND attempts=?")
            .bind(reason).bind(now_rfc3339()).bind(&job.id).bind(job.attempt).execute(&mut *tx).await?.rows_affected();
    }
    tx.commit().await?;
    Ok(failed)
}

/// Deterministic, safe `vec0` table identifier for `model_id`: `message_vec_` +
/// the lowercased model_id with every non-`[a-z0-9]` char replaced by `_`. Always
/// an ASCII alnum/underscore identifier (so `ensure_vec0_table`'s validation passes).
pub(crate) fn vec_table_for(model_id: &str) -> String {
    let mut out = String::with_capacity("message_vec_".len() + model_id.len());
    out.push_str("message_vec_");
    for ch in model_id.chars() {
        let lowered = ch.to_ascii_lowercase();
        if lowered.is_ascii_alphanumeric() {
            out.push(lowered);
        } else {
            out.push('_');
        }
    }
    out
}

/// Enqueue up to `limit` `pending` jobs for messages that have NO `embedding_jobs`
/// row for `model_id` (pre-worker messages / never-enqueued). Returns how many were
/// enqueued; the caller loops until 0 (bounded backfill).
pub(crate) async fn backfill_missing(
    conn: &mut SqliteConnection,
    model_id: &str,
    limit: i64,
) -> Result<u64, DbError> {
    let rows = sqlx::query(
        "SELECT m.id AS id FROM messages m \
         LEFT JOIN embedding_jobs j ON j.message_id = m.id AND j.model_id = ? \
         WHERE j.id IS NULL ORDER BY m.created_at LIMIT ?",
    )
    .bind(model_id)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;

    let now = now_rfc3339();
    let mut enqueued: u64 = 0;
    for row in rows {
        let message_id: String = row.try_get("id")?;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO embedding_jobs (id, message_id, model_id, status, attempts, enqueued_at) VALUES (?, ?, ?, 'pending', 0, ?)",
        )
        .bind(new_prefixed_id("ejob"))
        .bind(&message_id)
        .bind(model_id)
        .bind(&now)
        .execute(&mut *conn)
        .await?;
        enqueued += result.rows_affected();
    }
    Ok(enqueued)
}

/// This worker's ownership of one job: the `attempts` value its claim produced. A job recovered
/// as stale and re-claimed elsewhere carries a higher value, so a late `done`/`failed` from the
/// stale claim matches nothing (AUD-310-WORKER-001).
struct JobClaim<'a> {
    job_id: &'a str,
    attempt: i64,
}

/// Outcome of the fenced embedding write.
enum WriteOutcome {
    /// This claim still owned the job: vector + `message_embeddings` written, job marked `done`.
    Written,
    /// The job was recovered as stale and re-claimed while the provider call ran: nothing was
    /// written (the transaction is rolled back) and nothing is recorded — the job is its new
    /// owner's.
    Stale,
}

#[allow(clippy::too_many_arguments)]
async fn write_embedding_in_transaction(
    conn: &mut SqliteConnection,
    vec_table: &str,
    rowid: i64,
    embedded: &[f32],
    message_id: &str,
    model_id: &str,
    body: &str,
    claim: &JobClaim<'_>,
) -> Result<WriteOutcome, DbError> {
    let now = now_rfc3339();
    // Ownership fence FIRST, inside the transaction: BEGIN IMMEDIATE holds the write lock, so no
    // claim can interleave between this check and the writes below. Only THIS claim completes
    // the job; zero rows means it was recovered as stale and re-claimed while the provider call
    // ran, and a late success must leave no trace — the caller rolls back before any side effect
    // (a vector committed under the new owner would make its own completion fail on the vec0
    // UNIQUE and strand the job `failed` beside a live vector).
    let fenced = sqlx::query(
        "UPDATE embedding_jobs SET status='done', last_error=NULL, finished_at=? \
         WHERE id=? AND status='running' AND attempts=?",
    )
    .bind(&now)
    .bind(claim.job_id)
    .bind(claim.attempt)
    .execute(&mut *conn)
    .await?;
    if fenced.rows_affected() == 0 {
        return Ok(WriteOutcome::Stale);
    }
    // Format the embedding as a JSON array string — vec0's bind form.
    let json = format!(
        "[{}]",
        embedded
            .iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );

    // vec_table is a validated identifier (NOT user input); format it in.
    let insert_vec =
        format!("INSERT OR REPLACE INTO {vec_table} (message_rowid, embedding) VALUES (?, ?)");
    sqlx::query(sqlx::AssertSqlSafe(insert_vec))
        .bind(rowid)
        .bind(&json)
        .execute(&mut *conn)
        .await?;

    sqlx::query(
        "INSERT OR REPLACE INTO message_embeddings (message_id, model_id, vec_rowid, text_hash, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(message_id)
    .bind(model_id)
    .bind(rowid)
    .bind(body_hash(body))
    .bind(&now)
    .execute(&mut *conn)
    .await?;

    Ok(WriteOutcome::Written)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vec_table_for_is_a_safe_identifier() {
        let table = vec_table_for("fake@1");
        assert_eq!(table, "message_vec_fake_1");
        assert!(
            !table.is_empty() && table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "vec_table must be a safe ascii alnum/underscore identifier: {table}"
        );
        // The real model id maps to a safe identifier too.
        let real = vec_table_for("multilingual-e5-small@1");
        assert_eq!(real, "message_vec_multilingual_e5_small_1");
        assert!(real.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }
}

#[cfg(test)]
mod contract_tests;
