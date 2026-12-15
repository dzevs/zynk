use super::{QueryFilters, QueryHit};
use sqlx::{Row, SqliteConnection};

/// Maximum filtered rows scored by exact cosine distance before disclosing an
/// incomplete vector leg. Keeps filtered vector/hybrid queries bounded on large
/// stores while covering typical scoped filters completely.
pub const FILTERED_CANDIDATE_CAP: i64 = 100_000;

/// The outcome of a vector-side KNN attempt. `functional` is the honesty signal:
/// `true` ONLY when the vector index was actually usable end-to-end (model row +
/// vec0 table + embedder + KNN all OK). On any degradation `functional = false`
/// and `hits` is empty — never an error, never a panic.
pub struct VectorOutcome {
    /// Distance-ordered, prefiltered vector hits (`vector_rank = Some(i+1)`,
    /// `matched_modes = ["vector"]`). EMPTY when the vector index was unavailable.
    pub hits: Vec<QueryHit>,
    /// `true` iff the vector index was usable (model row + vec0 table + embedder).
    pub functional: bool,
    /// `embedding_jobs` for the active model not yet in `'done'` (best-effort).
    pub pending_jobs: i64,
    /// The active model id (`None` only if `active_model_id()` resolves empty).
    pub model_id: Option<String>,
    /// The global pool reached this limit. Whether it limits the results
    /// depends on how the caller uses the vector leg.
    pub reached_candidate_limit: Option<i64>,
}

/// Format a query vector as the JSON-array string vec0 binds — EXACTLY as the
/// embedding worker formats stored vectors (`embedding_worker::write_embedding_in_transaction`),
/// so the query vector lands in the same space the worker persisted.
fn vec_to_json(v: &[f32]) -> String {
    format!(
        "[{}]",
        v.iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join(",")
    )
}

/// The provenance SELECT for a set of candidate rowids — mirrors `fts.rs`'s
/// `messages` / `conversation_participants` join and binds the SAME prefilters, but
/// keyed by `m.rowid IN (<candidates>)` instead of an FTS MATCH (no snippet/bm25).
/// `placeholders` is a comma-separated run of `?` for the candidate rowids.
fn provenance_sql(placeholders: &str) -> String {
    format!(
        "SELECT \
           m.rowid AS rowid, \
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
           (SELECT de.event_type FROM delivery_events de WHERE de.message_id = m.id ORDER BY de.seq DESC LIMIT 1) AS delivery_status \
         FROM messages m \
         JOIN conversation_participants fp ON fp.id = m.from_participant_id \
         JOIN conversation_participants tp ON tp.id = m.to_participant_id \
         WHERE m.rowid IN ({placeholders}) \
           AND (? IS NULL OR m.workspace_id = ?) \
           AND (? IS NULL OR m.conversation_id = ?) \
           AND (? IS NULL OR m.created_at >= ?) \
           AND (? IS NULL OR m.type = ?) \
           AND (? IS NULL OR m.branch = ?) \
           AND (? IS NULL OR m.cwd = ?) \
           AND (? IS NULL OR fp.agent_label = ? OR tp.agent_label = ?) \
           AND (? IS NULL OR json_extract(m.meta_json, '$.trace_id') = ?)"
    )
}

/// Filtered exact cosine-distance query over the row-filtered subset in one SQL
/// statement: applies row filters first, probes `{vec_table}` by `message_rowid`,
/// caps the scanned subset at `filtered_cap + 1` to detect overflow, scores exact
/// `vec_distance_cosine` over at most `filtered_cap` rows, and computes
/// `delivery_status` only for the top `candidate_k` winners.
fn filtered_sql(vec_table: &str) -> String {
    format!(
        "WITH matched AS ( \
           SELECT \
             m.rowid AS rowid, \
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
             v.embedding AS embedding \
           FROM messages m \
           JOIN conversation_participants fp ON fp.id = m.from_participant_id \
           JOIN conversation_participants tp ON tp.id = m.to_participant_id \
           CROSS JOIN {vec_table} v ON v.message_rowid = m.rowid \
           WHERE (? IS NULL OR m.workspace_id = ?) \
             AND (? IS NULL OR m.conversation_id = ?) \
             AND (? IS NULL OR m.created_at >= ?) \
             AND (? IS NULL OR m.type = ?) \
             AND (? IS NULL OR m.branch = ?) \
             AND (? IS NULL OR m.cwd = ?) \
             AND (? IS NULL OR fp.agent_label = ? OR tp.agent_label = ?) \
             AND (? IS NULL OR json_extract(m.meta_json, '$.trace_id') = ?) \
           LIMIT ? \
         ), \
         counted AS (SELECT COUNT(*) AS matched_count FROM matched), \
         bounded AS (SELECT * FROM matched LIMIT ?), \
         ranked AS ( \
           SELECT \
             b.rowid, b.id, b.conversation_id, b.conversation_seq, b.type, \
             b.created_at, b.workspace_id, b.tab_id, b.branch, b.cwd, \
             b.from_agent, b.to_agent, b.trace_id, b.force_status, \
             vec_distance_cosine(b.embedding, vec_f32(?)) AS distance \
           FROM bounded b \
           ORDER BY distance ASC, b.rowid ASC \
           LIMIT ? \
         ) \
         SELECT \
           r.rowid AS rowid, \
           r.id AS id, \
           r.conversation_id AS conversation_id, \
           r.conversation_seq AS conversation_seq, \
           r.type AS type, \
           r.created_at AS created_at, \
           r.workspace_id AS workspace_id, \
           r.tab_id AS tab_id, \
           r.branch AS branch, \
           r.cwd AS cwd, \
           r.from_agent AS from_agent, \
           r.to_agent AS to_agent, \
           r.trace_id AS trace_id, \
           r.force_status AS force_status, \
           (SELECT de.event_type FROM delivery_events de WHERE de.message_id = r.id ORDER BY de.seq DESC LIMIT 1) AS delivery_status, \
           r.distance AS distance, \
           c.matched_count AS matched_count \
         FROM ranked r \
         CROSS JOIN counted c \
         ORDER BY r.distance ASC, r.rowid ASC"
    )
}

/// Vec0 KNN over the active model's vec0 table (unfiltered) or bounded exact
/// cosine-distance search over the filtered subset (when row filters are set).
/// Returns a [`VectorOutcome`] directly — it SWALLOWS every vector-side error
/// into `functional = false` + empty hits, so the caller can degrade to BM25-only
/// honestly. NEVER errors out, NEVER panics.
pub async fn knn_search(
    conn: &mut SqliteConnection,
    model: &str,
    query_vec: Option<&[f32]>,
    filters: &QueryFilters,
) -> VectorOutcome {
    knn_search_with_cap(conn, model, query_vec, filters, FILTERED_CANDIDATE_CAP).await
}

pub(super) async fn knn_search_with_cap(
    conn: &mut SqliteConnection,
    model: &str,
    query_vec: Option<&[f32]>,
    filters: &QueryFilters,
    filtered_cap: i64,
) -> VectorOutcome {
    let model_id = model.to_owned();
    if model_id.is_empty() {
        return VectorOutcome::degraded(0, None);
    }

    // (1) pending_jobs: best-effort. On error, the vector index is not usable yet.
    let pending_jobs: i64 = match sqlx::query(
        "SELECT COUNT(*) AS c FROM embedding_jobs WHERE model_id = ? AND status <> 'done'",
    )
    .bind(&model_id)
    .fetch_one(&mut *conn)
    .await
    .and_then(|row| row.try_get::<i64, _>("c"))
    {
        Ok(count) => count,
        Err(_) => return VectorOutcome::degraded(0, Some(model_id)),
    };

    // (2) Resolve the model row (vec_table + dim). No row → not functional.
    let model_row = sqlx::query("SELECT vec_table, dim FROM embedding_models WHERE id = ?1")
        .bind(&model_id)
        .fetch_optional(&mut *conn)
        .await;
    let (vec_table, dim) = match model_row {
        Ok(Some(row)) => {
            let vec_table: String = match row.try_get("vec_table") {
                Ok(t) => t,
                Err(_) => return VectorOutcome::degraded(pending_jobs, Some(model_id)),
            };
            let dim: i64 = match row.try_get("dim") {
                Ok(d) => d,
                Err(_) => return VectorOutcome::degraded(pending_jobs, Some(model_id)),
            };
            (vec_table, dim)
        }
        // No model row (worker hasn't registered it) OR a query error → degrade.
        Ok(None) | Err(_) => return VectorOutcome::degraded(pending_jobs, Some(model_id)),
    };

    // (3) Confirm the vec0 table exists (the worker creates it lazily). 0 → degrade.
    let table_exists: i64 = match sqlx::query(
        "SELECT COUNT(*) AS c FROM sqlite_master WHERE type = 'table' AND name = ?1",
    )
    .bind(&vec_table)
    .fetch_one(&mut *conn)
    .await
    .and_then(|row| row.try_get::<i64, _>("c"))
    {
        Ok(count) => count,
        Err(_) => return VectorOutcome::degraded(pending_jobs, Some(model_id)),
    };
    if table_exists == 0 {
        return VectorOutcome::degraded(pending_jobs, Some(model_id));
    }

    // Model compute is bounded by the service, never run on this read connection.
    let Some(query_vec) =
        query_vec.filter(|v| v.len() as i64 == dim && v.iter().all(|value| value.is_finite()))
    else {
        return VectorOutcome::degraded(pending_jobs, Some(model_id));
    };
    if !crate::store::embed::vec::is_safe_identifier(&vec_table) {
        return VectorOutcome::degraded(pending_jobs, Some(model_id));
    }

    // (5) Format the query vector exactly as the worker formats stored vectors.
    let json_vec = vec_to_json(query_vec);
    let limit = filters.effective_limit();
    let candidate_k = (limit * 8).clamp(limit, 512);

    if filters.has_row_filters() {
        let cap = filtered_cap.max(1);
        let sql = filtered_sql(&vec_table);
        let rows = match sqlx::query(sqlx::AssertSqlSafe(sql))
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
            .bind(cap.saturating_add(1))
            .bind(cap)
            .bind(&json_vec)
            .bind(candidate_k)
            .fetch_all(&mut *conn)
            .await
        {
            Ok(rows) => rows,
            Err(_) => return VectorOutcome::degraded(pending_jobs, Some(model_id)),
        };
        let matched_count: i64 = rows
            .first()
            .and_then(|row| row.try_get("matched_count").ok())
            .unwrap_or(0);
        let mut hits = Vec::with_capacity(rows.len());
        let mut rank: i64 = 0;
        for row in &rows {
            let distance: f64 = row.try_get("distance").unwrap_or(0.0);
            if let Some(mut hit) = build_hit(row, distance) {
                rank += 1;
                hit.vector_rank = Some(rank);
                hits.push(hit);
            }
        }
        return VectorOutcome {
            hits,
            functional: true,
            pending_jobs,
            model_id: Some(model_id),
            reached_candidate_limit: (matched_count > cap).then_some(cap),
        };
    }

    // (6) Step A — unfiltered vec0 KNN candidate pool.
    // `vec_table` is a validated identifier from `embedding_models` (NOT user input);
    // vec0 syntax needs the table name as a literal, so format it into the SQL.
    let knn_sql = format!(
        "SELECT message_rowid AS rowid, distance AS distance \
         FROM {vec_table} \
         WHERE embedding MATCH ?1 AND k = ?2 \
         ORDER BY distance"
    );
    let knn_rows = match sqlx::query(sqlx::AssertSqlSafe(knn_sql))
        .bind(&json_vec)
        .bind(candidate_k)
        .fetch_all(&mut *conn)
        .await
    {
        Ok(rows) => rows,
        Err(_) => return VectorOutcome::degraded(pending_jobs, Some(model_id)),
    };
    if knn_rows.is_empty() {
        // No stored vectors yet, but the index IS functional (it answered the KNN).
        return VectorOutcome {
            hits: Vec::new(),
            functional: true,
            pending_jobs,
            model_id: Some(model_id),
            reached_candidate_limit: None,
        };
    }

    // Candidate rowids in distance order (the order Step C walks).
    let mut candidate_rowids: Vec<i64> = Vec::with_capacity(knn_rows.len());
    let mut distance_by_rowid: std::collections::HashMap<i64, f64> =
        std::collections::HashMap::with_capacity(knn_rows.len());
    for row in &knn_rows {
        let rowid: i64 = match row.try_get("rowid") {
            Ok(r) => r,
            Err(_) => return VectorOutcome::degraded(pending_jobs, Some(model_id)),
        };
        // distance is a placeholder score C3 (`fuse_results`) overwrites with RRF.
        let distance: f64 = row.try_get("distance").unwrap_or(0.0);
        if distance_by_rowid.insert(rowid, distance).is_none() {
            candidate_rowids.push(rowid);
        }
    }

    // (6) Step B — provenance + prefilters for the candidate rowids (mirror fts.rs).
    let placeholders = std::iter::repeat_n("?", candidate_rowids.len())
        .collect::<Vec<_>>()
        .join(",");
    let prov_sql = provenance_sql(&placeholders);
    let mut prov_query = sqlx::query(sqlx::AssertSqlSafe(prov_sql));
    for rowid in &candidate_rowids {
        prov_query = prov_query.bind(rowid);
    }
    // Bind the SAME prefilters, in the SAME order/shape as `fts.rs`.
    prov_query = prov_query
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
        .bind(&filters.trace_id);
    let prov_rows = match prov_query.fetch_all(&mut *conn).await {
        Ok(rows) => rows,
        Err(_) => return VectorOutcome::degraded(pending_jobs, Some(model_id)),
    };

    // Map surviving rowid -> provenance QueryHit (snippet/bm25_rank None; the score
    // is the vec0 distance, a placeholder `fuse_results` overwrites with RRF).
    let mut hit_by_rowid: std::collections::HashMap<i64, QueryHit> =
        std::collections::HashMap::with_capacity(prov_rows.len());
    for row in &prov_rows {
        let rowid: i64 = match row.try_get("rowid") {
            Ok(r) => r,
            Err(_) => continue,
        };
        let hit = match build_hit(row, distance_by_rowid.get(&rowid).copied().unwrap_or(0.0)) {
            Some(h) => h,
            None => continue,
        };
        hit_by_rowid.insert(rowid, hit);
    }

    // (6) Step C — walk the KNN distance order; emit ALL surviving candidates (already
    // bounded by `candidate_k`, the generous pool) with a contiguous 1-based
    // `vector_rank` among the survivors. We do NOT pre-truncate to `limit` here: a
    // vector doc ranked past `limit` can still legitimately enter the fused top-`limit`
    // after BM25 reshuffles, so RRF must see the full surviving leg. The single
    // post-fusion `truncate(limit)` in `fuse_results` cuts the final list.
    let mut hits = Vec::with_capacity(hit_by_rowid.len());
    let mut rank: i64 = 0;
    for rowid in &candidate_rowids {
        if let Some(mut hit) = hit_by_rowid.remove(rowid) {
            rank += 1;
            hit.vector_rank = Some(rank);
            hits.push(hit);
        }
    }

    VectorOutcome {
        hits,
        functional: true,
        pending_jobs,
        model_id: Some(model_id),
        reached_candidate_limit: (knn_rows.len() == candidate_k as usize).then_some(candidate_k),
    }
}

/// Map a provenance row to a vector `QueryHit`. `score` is the placeholder vec0
/// distance (the hybrid `fuse_results` overwrites it with the RRF score). Returns
/// `None` if a required column is missing (the candidate is dropped, not panicked).
fn build_hit(row: &sqlx::sqlite::SqliteRow, score: f64) -> Option<QueryHit> {
    Some(QueryHit {
        message_id: row.try_get("id").ok()?,
        conversation_id: row.try_get("conversation_id").ok()?,
        conversation_seq: row.try_get("conversation_seq").ok()?,
        message_type: row.try_get::<Option<String>, _>("type").ok()?,
        from: row.try_get("from_agent").ok()?,
        to: row.try_get("to_agent").ok()?,
        workspace_id: row.try_get("workspace_id").ok()?,
        tab_id: row.try_get("tab_id").ok()?,
        branch: row.try_get::<Option<String>, _>("branch").ok()?,
        cwd: row.try_get::<Option<String>, _>("cwd").ok()?,
        created_at: row.try_get("created_at").ok()?,
        trace_id: row.try_get::<Option<String>, _>("trace_id").ok()?,
        score,
        matched_modes: vec!["vector".to_string()],
        bm25_rank: None,
        vector_rank: None, // set by Step C among the survivors
        snippet: None,
        delivery_status: row.try_get::<Option<String>, _>("delivery_status").ok()?,
        status_override: crate::store::force_audit::read(row).ok()?,
    })
}

impl VectorOutcome {
    pub(super) fn index_status(&self, candidate_limit: Option<i64>) -> serde_json::Value {
        let mut info = serde_json::json!({
            "ready": self.functional && self.pending_jobs == 0 && candidate_limit.is_none(),
            "pending_jobs": self.pending_jobs,
            "model_id": self.model_id,
        });
        if let Some(limit) = candidate_limit {
            info["complete"] = false.into();
            info["candidate_limit"] = limit.into();
        } else if self.functional {
            info["complete"] = true.into();
        }
        info
    }
    /// A degraded outcome: no hits, not functional. Carries `pending_jobs`/`model_id`
    /// so the envelope can still report them honestly.
    fn degraded(pending_jobs: i64, model_id: Option<String>) -> Self {
        VectorOutcome {
            hits: Vec::new(),
            functional: false,
            pending_jobs,
            model_id,
            reached_candidate_limit: None,
        }
    }
}
