use super::{QueryFilters, QueryHit};
use crate::store::db::DbError;
use sqlx::{Row, SqliteConnection};

/// Classify an error from the BM25 SELECT. The ONLY user-variable input in this
/// fixed query is the FTS5 `MATCH` expression (every filter + the limit are bound
/// literals), so `SQLITE_ERROR` (primary code 1) is a malformed caller query
/// (`fts_query_error` → `invalid_query`), NOT an infra failure. `SQLITE_BUSY`
/// (code 5) is a concurrent-writer lock (`persistence_busy`); anything else maps
/// via the default. This routes on the structured code instead of sniffing the
/// human message (the bundled SQLite emits FTS5 parse errors as "unterminated
/// string" / "no such column: X" with no "fts5"/"syntax error" substring).
fn classify_fts_error(err: sqlx::Error) -> DbError {
    if let sqlx::Error::Database(db) = &err {
        match db.code().as_deref() {
            Some("5") => return DbError::new("persistence_busy", err.to_string()),
            Some("1") => return DbError::new("fts_query_error", err.to_string()),
            _ => {}
        }
    }
    DbError::from(err)
}

const BM25_SQL: &str = "\
SELECT \
  m.id AS id, \
  m.conversation_id AS conversation_id, \
  m.conversation_seq AS conversation_seq, \
  m.type AS type, \
  m.created_at AS created_at, \
  m.workspace_id AS workspace_id, \
  m.tab_id AS tab_id, \
  m.branch AS branch, \
  m.cwd AS cwd, \
  fp.agent_label AS from_agent, \
  tp.agent_label AS to_agent, \
  json_extract(m.meta_json, '$.trace_id') AS trace_id, \
  json_extract(m.meta_json, '$.v4_force_status') AS force_status, \
  bm25(messages_fts) AS bm25_score, \
  snippet(messages_fts, 0, '[', ']', '…', 12) AS snippet, \
  (SELECT de.event_type FROM delivery_events de WHERE de.message_id = m.id ORDER BY de.seq DESC LIMIT 1) AS delivery_status \
FROM messages_fts \
JOIN messages m ON m.rowid = messages_fts.rowid \
JOIN conversation_participants fp ON fp.id = m.from_participant_id \
JOIN conversation_participants tp ON tp.id = m.to_participant_id \
WHERE messages_fts MATCH ? \
  AND (? IS NULL OR m.workspace_id = ?) \
  AND (? IS NULL OR m.conversation_id = ?) \
  AND (? IS NULL OR m.created_at >= ?) \
  AND (? IS NULL OR m.type = ?) \
  AND (? IS NULL OR m.branch = ?) \
  AND (? IS NULL OR m.cwd = ?) \
  AND (? IS NULL OR fp.agent_label = ? OR tp.agent_label = ?) \
  AND (? IS NULL OR json_extract(m.meta_json, '$.trace_id') = ?) \
ORDER BY bm25(messages_fts) ASC \
LIMIT ?";

/// Build the effective FTS5 `MATCH` expression for the lexical leg.
///
/// - Default (plain text): split on whitespace and quote each token as an FTS5
///   string (doubling internal `"`), joined by spaces (implicit AND). FTS5's
///   unicode61 tokenizer handles punctuation inside each quoted string safely.
/// - `--exact`: quote the entire query as a single FTS5 phrase.
/// - `--fts-syntax`: pass the raw FTS5 `MATCH` expression through unchanged.
pub fn lexical_expression(query: &str, filters: &QueryFilters) -> Result<String, DbError> {
    if query.trim().is_empty() {
        return Err(DbError::new("fts_query_error", "query text is empty"));
    }
    if filters.exact {
        Ok(format!("\"{}\"", query.replace('"', "\"\"")))
    } else if filters.fts_syntax {
        Ok(query.to_string())
    } else {
        Ok(query
            .split_whitespace()
            .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" "))
    }
}

/// Run the BM25 query against `messages_fts` and map rows to `QueryHit`s, ranked.
pub async fn bm25_search(
    conn: &mut SqliteConnection,
    query: &str,
    filters: &QueryFilters,
) -> Result<Vec<QueryHit>, DbError> {
    let match_query = lexical_expression(query, filters)?;
    let limit = filters.effective_limit();

    let mut rows = sqlx::query(BM25_SQL)
        .bind(&match_query)
        .bind(&filters.workspace)
        .bind(&filters.workspace)
        .bind(&filters.conversation)
        .bind(&filters.conversation)
        .bind(&filters.since)
        .bind(&filters.since)
        .bind(&filters.message_type)
        .bind(&filters.message_type)
        .bind(&filters.branch)
        .bind(&filters.branch)
        .bind(&filters.cwd)
        .bind(&filters.cwd)
        .bind(&filters.agent)
        .bind(&filters.agent)
        .bind(&filters.agent)
        .bind(&filters.trace_id)
        .bind(&filters.trace_id)
        .bind(limit)
        .fetch(&mut *conn);

    let mut hits = Vec::new();
    let mut remaining = crate::core::MAX_REPLY_BYTES;
    while let Some(row) = std::future::poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
        let row = row.map_err(classify_fts_error)?;
        let hit = QueryHit {
            message_id: row.try_get("id")?,
            conversation_id: row.try_get("conversation_id")?,
            conversation_seq: row.try_get("conversation_seq")?,
            message_type: row.try_get::<Option<String>, _>("type")?,
            from: row.try_get("from_agent")?,
            to: row.try_get("to_agent")?,
            workspace_id: row.try_get("workspace_id")?,
            tab_id: row.try_get("tab_id")?,
            branch: row.try_get::<Option<String>, _>("branch")?,
            cwd: row.try_get::<Option<String>, _>("cwd")?,
            created_at: row.try_get("created_at")?,
            trace_id: row.try_get::<Option<String>, _>("trace_id")?,
            score: row.try_get::<f64, _>("bm25_score")?,
            matched_modes: vec!["bm25".to_string()],
            bm25_rank: Some((hits.len() as i64) + 1),
            vector_rank: None,
            snippet: row.try_get::<Option<String>, _>("snippet")?,
            delivery_status: row.try_get::<Option<String>, _>("delivery_status")?,
            status_override: crate::store::force_audit::read(&row)?,
        };
        // Snippets can include large separators. Bound accumulation without
        // truncating the body or pretending an incomplete search succeeded.
        let bytes = crate::core::frame::encode_json(&hit, remaining)
            .map_err(|error| DbError::new("reply_too_large", error.to_string()))?;
        remaining -= bytes.len();
        hits.push(hit);
    }
    Ok(hits)
}
