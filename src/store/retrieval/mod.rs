//! Carried query envelopes and ranking; explicit daemon-owned read connections.
#[cfg(test)]
mod contract_tests;
pub mod fts;
pub mod rrf;
pub mod vector;
use crate::core::embedding::{EmbeddingModel, EmbeddingProvider};

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueryMode {
    #[default]
    Auto,
    Fts,
    Vector,
    Hybrid,
}

/// Read-only retrieval on an already admitted connection. Model computation is
/// owned by the service; this function never loads a provider or writes the DB.
pub async fn query(
    conn: &mut sqlx::SqliteConnection,
    text: &str,
    filters: QueryFilters,
    mode: QueryMode,
    provider: EmbeddingProvider,
    query_vector: Option<&[f32]>,
) -> QueryResponse {
    query_with_model(conn, text, filters, mode, provider.into(), query_vector).await
}

async fn query_with_model(
    conn: &mut sqlx::SqliteConnection,
    text: &str,
    filters: QueryFilters,
    mode: QueryMode,
    model: EmbeddingModel,
    query_vector: Option<&[f32]>,
) -> QueryResponse {
    query_with_model_and_cap(
        conn,
        text,
        filters,
        mode,
        model,
        query_vector,
        vector::FILTERED_CANDIDATE_CAP,
    )
    .await
}

async fn query_with_model_and_cap(
    conn: &mut sqlx::SqliteConnection,
    text: &str,
    filters: QueryFilters,
    mode: QueryMode,
    model: EmbeddingModel,
    query_vector: Option<&[f32]>,
    filtered_cap: i64,
) -> QueryResponse {
    let text = text.trim();
    if text.is_empty() {
        return QueryResponse::failed(
            "invalid_query",
            "query text is empty",
            serde_json::json!({}),
            "supply a non-empty query",
        );
    }
    if let Some(error) = filters.validation_error(mode) {
        return error.into_response();
    }
    if matches!(model, EmbeddingModel::Off) && matches!(mode, QueryMode::Vector | QueryMode::Hybrid)
    {
        return QueryResponse::failed("embeddings_off", "embeddings are off; explicit vector or hybrid retrieval is unavailable",
            serde_json::json!({"provider":"off","mode":mode}), "use auto/fts, or explicitly configure fastembed and provision its model; no automatic backfill occurs");
    }
    let vector = match model.id() {
        Some(model_id) if filters.uses_vector(mode) => Some(
            vector::knn_search_with_cap(conn, model_id, query_vector, &filters, filtered_cap).await,
        ),
        _ => None,
    };
    if matches!(mode, QueryMode::Vector) {
        let mut vector = match vector {
            Some(vector) if vector.functional => vector,
            missing => {
                let mut context = serde_json::json!({"model_id":model.id()});
                if let Some(index) = missing {
                    context["pending_jobs"] = index.pending_jobs.into();
                }
                return QueryResponse::failed(
                    "vector_unavailable",
                    "the configured vector index is not usable",
                    context,
                    "provision the active model and explicitly backfill, or request --mode fts",
                );
            }
        };
        let limit = filters.effective_limit() as usize;
        let candidate_limit = vector
            .reached_candidate_limit
            .filter(|_| filters.has_row_filters() || vector.hits.len() < limit);
        vector.hits.truncate(limit);
        let index_status = vector.index_status(candidate_limit);
        let mut response = QueryResponse::ok(text, &filters, vector.hits, "vector", index_status);
        response.provider = Some(model.provider_name().into());
        response.next = if candidate_limit.is_some() {
            if filters.has_row_filters() {
                "vector results are incomplete: filtered candidate limit reached; use narrower filters or --mode fts for exhaustive lexical filtering"
            } else {
                "vector results are incomplete: global candidate limit reached; use --mode fts for exhaustive lexical filtering"
            }
        } else {
            "vector-only results; scores are cosine distances (lower is closer)"
        }
        .into();
        return response;
    }
    let lexical_query = match fts::lexical_expression(text, &filters) {
        Ok(expr) => expr,
        Err(error) => {
            return QueryResponse::failed(
                "invalid_query",
                error.message,
                serde_json::json!({"query":text}),
                "supply a non-empty query",
            );
        }
    };
    let hits = match fts::bm25_search(conn, text, &filters).await {
        Ok(hits) => hits,
        Err(error) if error.code == "reply_too_large" => {
            return QueryResponse::failed(
                "reply_too_large",
                "encoded query results exceed the 8 MiB limit",
                serde_json::json!({"max_reply_bytes":crate::core::MAX_REPLY_BYTES}),
                "retry with a smaller --limit or narrower filters",
            );
        }
        Err(error) => {
            let (code, next) = if error.code == "fts_query_error" {
                (
                    "invalid_query",
                    "check --fts-syntax FTS5 expression or omit --fts-syntax for plain-text search",
                )
            } else {
                (
                    "db_unavailable",
                    "check FTS syntax and the configured v4 instance; no v3 path is used",
                )
            };
            return QueryResponse::failed(
                code,
                error.message,
                serde_json::json!({"query":text}),
                next,
            );
        }
    };
    let (hits, ranking, vector_index) = match vector {
        Some(vector) => fuse_results(hits, vector, &filters),
        None => (
            hits,
            "bm25",
            serde_json::json!({"ready":false,"pending_jobs":0,"model_id":model.id()}),
        ),
    };
    let mut response = QueryResponse::ok(text, &filters, hits, ranking, vector_index);
    response.lexical_query = Some(lexical_query);
    response.provider = Some(model.provider_name().into());
    if let (QueryMode::Auto, Some((flag, _))) = (mode, filters.lexical_constraint()) {
        response.next = format!("lexical FTS/BM25 results; {flag} requires lexical matches");
        return response;
    }
    response.next = if response.vector_index.as_ref().is_some_and(|index| index["complete"] == false) {
        if filters.has_row_filters() {
            "the vector leg may be incomplete: filtered candidate limit reached; use narrower filters or --mode fts for exhaustive lexical filtering"
        } else {
            "the vector leg may be incomplete: global candidate limit reached; use --mode fts for exhaustive lexical filtering"
        }
    } else if ranking == "rrf" {
        "hybrid results fused from lexical and vector ranks"
    } else {
        "lexical FTS/BM25 results; no vector ranking was used"
    }
    .into();
    response
}

/// Row filters for BM25 and for the bounded vector candidate pool before fusion.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueryFilters {
    pub workspace: Option<String>,
    pub conversation: Option<String>,
    pub agent: Option<String>,
    pub since: Option<String>, // RFC3339; the CLI validates before calling
    pub message_type: Option<String>,
    pub branch: Option<String>,
    pub cwd: Option<String>,
    /// Feature #107 (IM2): prefilter to a single trace id
    /// (`json_extract(meta_json, '$.trace_id') = ?`). Validated at the CLI via
    /// `validate_trace_id`. Old rows (no trace_id) are excluded by the equality.
    pub trace_id: Option<String>,
    pub limit: usize,
    pub exact: bool,      // --exact => quote the query as an FTS5 phrase
    pub fts_syntax: bool, // --fts-syntax => pass raw FTS5 MATCH syntax
}

const MAX_LIMIT: usize = 200;

/// One ranked result row (provenance per plan §7).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct QueryHit {
    pub message_id: String,
    pub conversation_id: String,
    pub conversation_seq: i64,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub message_type: Option<String>,
    pub from: String,
    pub to: String,
    pub workspace_id: String,
    pub tab_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub created_at: String,
    /// Feature #107 (IM2): the per-message trace id (`meta_json.$.trace_id`), surfaced
    /// when present and omitted when the message carries no trace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    pub score: f64,
    pub matched_modes: Vec<String>,
    /// 1-based rank in the BM25/lexical list (`None` for a vector-only hit).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bm25_rank: Option<i64>,
    /// 1-based rank in the vector/ANN list (`None` for a BM25-only hit).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector_rank: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_override: Option<crate::adapters::ProgramStatus>,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueryStatus {
    Ok,
    Failed,
}

/// The F4-enveloped `zynk query` response (matches the `SendOutcome` contract:
/// leads with `result` + `command`; failures carry `code`/`message`/`context`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct QueryResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub result: QueryStatus,
    pub command: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub response_type: Option<String>,
    // success payload (omitted on failure):
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lexical_query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranking: Option<String>,
    /// Hybrid-retrieval vector-index health, present on success (omitted on failure):
    /// `{ "ready": bool, "pending_jobs": i64, "model_id": <string|null> }`. `ready`
    /// is honest — `false` when the vector path degraded or jobs are still landing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector_index: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub results: Option<Vec<QueryHit>>,
    // failure payload (omitted on success):
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
    pub next: String,
}

const COMMAND: &str = "zynk query";

const RESPONSE_TYPE: &str = "zynk_query_result";

/// Compose BM25 hits + the vector outcome into the final ranked result list, the
/// `ranking` discriminator, and the `vector_index` JSON. PURE (no DB / no I/O), so
/// it is the unit-testable heart of the hybrid pipeline.
///
/// - **Hybrid (RRF):** when the vector index was `functional` AND returned ≥1 hit,
///   `ranking = "rrf"` and the two id lists are fused via [`rrf::rrf_fuse`]. The
///   per-id provenance prefers the BM25 entry (it carries the snippet); each output
///   hit reports `matched_modes` per membership (bm25 first if both), the 1-based
///   `bm25_rank`/`vector_rank` for the lists it appears in, and the fused score.
/// - **Degraded (BM25-only):** when the vector index was NOT functional (any
///   degradation), or functional-but-empty, `ranking = "bm25"` and the BM25 hits
///   pass through unchanged (truncated to the effective limit).
/// - `vector_index` is ALWAYS reported honestly:
///   A full global pool can leave the filtered vector leg incomplete, even
///   when enough candidates survive to fill the final result window.
fn fuse_results(
    bm25_hits: Vec<QueryHit>,
    vec: vector::VectorOutcome,
    filters: &QueryFilters,
) -> (Vec<QueryHit>, &'static str, serde_json::Value) {
    let limit = filters.effective_limit() as usize;
    let candidate_limit = vec
        .reached_candidate_limit
        .filter(|_| filters.has_row_filters() || vec.hits.len() < limit);
    let vector_index = vec.index_status(candidate_limit);

    // Degrade to BM25-only: vector not functional, OR functional-but-empty.
    if !vec.functional || vec.hits.is_empty() {
        let mut results = bm25_hits;
        results.truncate(limit);
        return (results, "bm25", vector_index);
    }

    // Hybrid: fuse the two ranked id lists with RRF.
    let bm25_ids: Vec<String> = bm25_hits.iter().map(|h| h.message_id.clone()).collect();
    let vec_ids: Vec<String> = vec.hits.iter().map(|h| h.message_id.clone()).collect();

    // Position lookups for the 1-based per-list ranks.
    let bm25_pos: std::collections::HashMap<&str, i64> = bm25_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), (i as i64) + 1))
        .collect();
    let vec_pos: std::collections::HashMap<&str, i64> = vec_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), (i as i64) + 1))
        .collect();

    // Provenance map id -> QueryHit, preferring the BM25 entry (it has the snippet).
    let mut provenance: std::collections::HashMap<String, QueryHit> =
        std::collections::HashMap::new();
    for hit in vec.hits {
        provenance.entry(hit.message_id.clone()).or_insert(hit);
    }
    for hit in bm25_hits {
        provenance.insert(hit.message_id.clone(), hit); // BM25 wins (snippet)
    }

    let fused = rrf::rrf_fuse(
        &[(1.0, bm25_ids.clone()), (1.0, vec_ids.clone())],
        rrf::RRF_K,
    );

    let mut results = Vec::with_capacity(limit.min(fused.len()));
    for (id, fused_score) in fused.into_iter().take(limit) {
        let Some(mut hit) = provenance.remove(&id) else {
            continue;
        };
        let in_bm25 = bm25_pos.get(id.as_str()).copied();
        let in_vec = vec_pos.get(id.as_str()).copied();
        // matched_modes: bm25 first when both.
        let mut modes = Vec::with_capacity(2);
        if in_bm25.is_some() {
            modes.push("bm25".to_string());
        }
        if in_vec.is_some() {
            modes.push("vector".to_string());
        }
        hit.matched_modes = modes;
        hit.bm25_rank = in_bm25;
        hit.vector_rank = in_vec;
        hit.score = fused_score;
        results.push(hit);
    }

    (results, "rrf", vector_index)
}

impl Default for QueryFilters {
    fn default() -> Self {
        QueryFilters {
            workspace: None,
            conversation: None,
            agent: None,
            since: None,
            message_type: None,
            branch: None,
            cwd: None,
            trace_id: None,
            limit: 20,
            exact: false,
            fts_syntax: false,
        }
    }
}

#[derive(Debug)]
pub struct LexicalFilterError {
    message: String,
    context: serde_json::Value,
    next: String,
}

impl LexicalFilterError {
    pub(crate) fn into_response(self) -> QueryResponse {
        QueryResponse::failed("invalid_filter", self.message, self.context, &self.next)
    }
}

impl QueryFilters {
    fn lexical_constraint(&self) -> Option<(&'static str, &'static str)> {
        if self.exact {
            Some(("--exact", "exact"))
        } else if self.fts_syntax {
            Some(("--fts-syntax", "fts_syntax"))
        } else {
            None
        }
    }

    pub(crate) fn uses_vector(&self, mode: QueryMode) -> bool {
        !matches!(mode, QueryMode::Fts) && self.lexical_constraint().is_none()
    }

    pub(crate) fn validation_error(&self, mode: QueryMode) -> Option<LexicalFilterError> {
        let vector_mode = match mode {
            QueryMode::Vector => Some("vector"),
            QueryMode::Hybrid => Some("hybrid"),
            QueryMode::Auto | QueryMode::Fts => None,
        };
        if self.exact && self.fts_syntax {
            let next = match vector_mode {
                Some(mode_name) => format!(
                    "use --mode auto or --mode fts with either --exact or --fts-syntax, or drop both flags for {mode_name} ranking"
                ),
                None => "use either --exact or --fts-syntax, not both".into(),
            };
            return Some(LexicalFilterError {
                message: "--fts-syntax cannot be combined with --exact".into(),
                context: serde_json::json!({"exact":true,"fts_syntax":true}),
                next,
            });
        }
        let mode_name = vector_mode?;
        let (flag, field) = self.lexical_constraint()?;
        Some(LexicalFilterError {
            message: format!("{flag} cannot be combined with --mode {mode_name}"),
            context: serde_json::json!({"mode":mode_name,(field):true}),
            next: format!(
                "use --mode auto or --mode fts with {flag}, or drop {flag} for {mode_name} ranking"
            ),
        })
    }

    fn effective_limit(&self) -> i64 {
        self.limit.clamp(1, MAX_LIMIT) as i64
    }

    fn has_row_filters(&self) -> bool {
        self.workspace.is_some()
            || self.conversation.is_some()
            || self.agent.is_some()
            || self.since.is_some()
            || self.message_type.is_some()
            || self.branch.is_some()
            || self.cwd.is_some()
            || self.trace_id.is_some()
    }

    fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "workspace": self.workspace,
            "conversation": self.conversation,
            "agent": self.agent,
            "since": self.since,
            "type": self.message_type,
            "branch": self.branch,
            "cwd": self.cwd,
            "trace": self.trace_id,
            "limit": self.limit.clamp(1, MAX_LIMIT),
            "exact": self.exact,
            "fts_syntax": self.fts_syntax,
        })
    }
}

impl QueryResponse {
    /// Build a successful F4-enveloped response. `ranking` ("rrf" | "bm25") + the
    /// `vector_index` JSON are HONEST: the caller (`run_query`/`fuse_results`) sets
    /// `ranking="rrf"` ONLY when the vector index was actually used, and reports
    /// `vector_index.ready=false` whenever the vector path degraded or jobs are
    /// still landing — never claiming hybrid it didn't run.
    fn ok(
        query: &str,
        filters: &QueryFilters,
        hits: Vec<QueryHit>,
        ranking: &'static str,
        vector_index: serde_json::Value,
    ) -> Self {
        let count = hits.len();
        // Guidance is gated on the ACTUAL `ranking` FIRST (ARB-M5C-001), never on
        // `vector_index.ready` alone: a partial-freshness RRF response (`ranking="rrf"`
        // with `ready=false` because some embedding jobs are still pending) IS hybrid —
        // it must NOT be described as "BM25-only". `ranking="rrf"` always implies
        // `count>=1` (fusion includes the non-empty vector list), so a zero-result query
        // is necessarily `ranking="bm25"`.
        let vector_ready = vector_index
            .get("ready")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let next = if ranking == "rrf" {
            if vector_ready {
                "hybrid (BM25 ∥ vector → RRF) results".to_string()
            } else {
                // RRF over the LANDED vectors, but some embeddings are still pending —
                // honest: it IS hybrid now, with fuller vector coverage to come.
                "hybrid (BM25 ∥ vector → RRF) results using the landed vectors; some \
                 embeddings are still pending — re-run as they complete for fuller vector \
                 coverage"
                    .to_string()
            }
        } else if count == 0 {
            "no matches — broaden the query tokens or relax --filters".to_string()
        } else if !vector_ready {
            // BM25-only because the vector index is not yet landed / unavailable.
            "vectors are still landing (or unavailable) — results are BM25-only for now; \
             re-run shortly for full hybrid (RRF) ranking"
                .to_string()
        } else {
            // Functional vector index that is ready, but no vector hits to fuse → BM25-only.
            "BM25-only results (vector index ready but no vector hits to fuse)".to_string()
        };
        QueryResponse {
            provider: None,
            result: QueryStatus::Ok,
            command: COMMAND.into(),
            response_type: Some(RESPONSE_TYPE.into()),
            query: Some(query.to_string()),
            lexical_query: None,
            filters: Some(filters.as_json()),
            ranking: Some(ranking.into()),
            vector_index: Some(vector_index),
            count: Some(count),
            results: Some(hits),
            code: None,
            message: None,
            context: None,
            next,
        }
    }

    fn failed(
        code: &str,
        message: impl Into<String>,
        context: serde_json::Value,
        next: &str,
    ) -> Self {
        QueryResponse {
            provider: None,
            result: QueryStatus::Failed,
            command: COMMAND.into(),
            response_type: None,
            query: None,
            lexical_query: None,
            filters: None,
            ranking: None,
            vector_index: None,
            count: None,
            results: None,
            code: Some(code.to_string()),
            message: Some(message.into()),
            context: Some(context),
            next: next.to_string(),
        }
    }

    /// CLI-side filter-validation failure (`invalid_filter`) — a bad `--since`,
    /// `--limit`, etc. is rejected before any DB access.
    pub fn invalid_filter(message: impl Into<String>, context: serde_json::Value) -> Self {
        Self::failed(
            "invalid_filter",
            message,
            context,
            "correct the filter value (--since must be RFC3339; --limit a non-negative integer)",
        )
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.result, QueryStatus::Failed)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{\"result\":\"failed\"}".to_string())
    }

    /// Concise human output (one block per hit).
    pub fn to_human(&self) -> String {
        if self.is_failed() {
            return format!(
                "query failed [{}]: {}",
                self.code.as_deref().unwrap_or("error"),
                self.message.as_deref().unwrap_or(""),
            );
        }
        let hits = self.results.as_deref().unwrap_or(&[]);
        let provider = self.provider.as_deref().unwrap_or("unknown");
        let ranking = self.ranking.as_deref().unwrap_or("unknown");
        let mut summary = format!("provider: {provider}; ranking: {ranking}");
        if let Some(index) = &self.vector_index {
            let state = if provider == "off" {
                "off"
            } else if index["complete"] == false {
                "incomplete"
            } else if index["ready"] == true {
                "ready"
            } else {
                "not ready"
            };
            summary.push_str(&format!("; vector index: {state}"));
            if let Some(limit) = index["candidate_limit"].as_i64() {
                summary.push_str(&format!(" (candidate limit: {limit})"));
            }
            if let Some(pending) = index["pending_jobs"].as_i64().filter(|number| *number > 0) {
                summary.push_str(&format!(" ({pending} pending)"));
            }
        }
        if hits.is_empty() {
            return format!(
                "0 results for {:?}\n{summary}\n{}",
                self.query.as_deref().unwrap_or(""),
                self.next
            );
        }
        let mut out = String::new();
        for (i, h) in hits.iter().enumerate() {
            let status = h.delivery_status.as_deref().unwrap_or("?");
            let kind = h.message_type.as_deref().unwrap_or("-");
            // Render `bm25#N` / `vec#N` only for the modes this hit actually matched.
            let mut ranks = Vec::with_capacity(2);
            if let Some(r) = h.bm25_rank {
                ranks.push(format!("bm25#{r}"));
            }
            if let Some(r) = h.vector_rank {
                ranks.push(format!("vec#{r}"));
            }
            out.push_str(&format!(
                "#{}  {}  {}→{}  {}  [{}]  {}\n",
                i + 1,
                h.message_id,
                h.from,
                h.to,
                kind,
                status,
                ranks.join(" "),
            ));
            if let Some(s) = &h.snippet {
                out.push_str(&format!("    {s}\n"));
            }
            out.push_str(&format!(
                "    {}#{} · {} · {}\n",
                h.conversation_id,
                h.conversation_seq,
                h.branch.as_deref().unwrap_or("-"),
                h.created_at,
            ));
        }
        out.push_str(&format!(
            "{} result(s)\n{summary}\n{}",
            hits.len(),
            self.next
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn query_filters_default_limit_is_20() {
        let f = QueryFilters::default();
        assert_eq!(f.limit, 20);
        assert!(f.workspace.is_none() && f.agent.is_none() && !f.exact);
    }

    #[test]
    fn limit_is_clamped() {
        let high = QueryFilters {
            limit: 100_000,
            ..QueryFilters::default()
        };
        assert_eq!(high.effective_limit(), MAX_LIMIT as i64);
        let low = QueryFilters {
            limit: 0,
            ..QueryFilters::default()
        };
        assert_eq!(low.effective_limit(), 1);
    }

    fn hit() -> QueryHit {
        QueryHit {
            message_id: "msg_a".into(),
            conversation_id: "conv_x".into(),
            conversation_seq: 7,
            message_type: Some("review".into()),
            from: "claude".into(),
            to: "codex".into(),
            workspace_id: "w65".into(),
            tab_id: "w65:2".into(),
            branch: Some("zynk-fork".into()),
            cwd: Some("/repo".into()),
            created_at: "2026-06-14T00:00:00Z".into(),
            trace_id: Some("trace-x".into()),
            score: -1.2,
            matched_modes: vec!["bm25".into()],
            bm25_rank: Some(1),
            vector_rank: None,
            snippet: Some("the [footer]".into()),
            delivery_status: Some("received".into()),
            status_override: None,
        }
    }

    /// A BM25-only outcome equivalent: not functional, so `fuse_results` degrades.
    fn bm25_only_index() -> serde_json::Value {
        serde_json::json!({ "ready": false, "pending_jobs": 0, "model_id": "fake@1" })
    }

    #[test]
    fn success_response_is_f4_enveloped() {
        let resp = QueryResponse::ok(
            "footer",
            &QueryFilters::default(),
            vec![hit()],
            "bm25",
            bm25_only_index(),
        );
        let v: serde_json::Value = serde_json::from_str(&resp.to_json()).unwrap();
        assert_eq!(v["result"], "ok");
        assert_eq!(v["command"], "zynk query");
        assert_eq!(v["type"], "zynk_query_result");
        assert_eq!(v["ranking"], "bm25");
        assert_eq!(v["count"], 1);
        assert_eq!(v["results"][0]["message_id"], "msg_a");
        assert_eq!(v["results"][0]["from"], "claude");
        assert_eq!(v["results"][0]["bm25_rank"], 1);
        // vector_rank is None on a BM25-only hit → omitted.
        assert!(v["results"][0].get("vector_rank").is_none());
        // vector_index is always present on success, honest about readiness.
        assert_eq!(v["vector_index"]["ready"], false);
        assert_eq!(v["vector_index"]["pending_jobs"], 0);
        assert_eq!(v["vector_index"]["model_id"], "fake@1");
        assert!(v["next"].is_string());
        // failure-only fields absent on success:
        assert!(v.get("code").is_none());
    }

    /// FIX 2: a functional-but-empty vector index (`ready=true`, `ranking="bm25"`)
    /// must NOT claim a hybrid fuse in `next` — it never ran.
    #[test]
    fn next_does_not_claim_hybrid_for_functional_empty_index() {
        let functional_empty = serde_json::json!({
            "ready": true, "pending_jobs": 0, "model_id": "fake@1"
        });
        let resp = QueryResponse::ok(
            "footer",
            &QueryFilters::default(),
            vec![hit()],
            "bm25", // functional index, but no vector hits to fuse
            functional_empty,
        );
        assert!(
            !resp.next.contains("hybrid"),
            "ready-but-empty index must not claim a hybrid fuse: {:?}",
            resp.next
        );
        assert!(
            resp.next.contains("BM25-only"),
            "ready-but-empty index reports honest BM25-only guidance: {:?}",
            resp.next
        );

        // Sanity: the genuine RRF case DOES claim hybrid.
        let ready = serde_json::json!({ "ready": true, "pending_jobs": 0, "model_id": "fake@1" });
        let rrf = QueryResponse::ok(
            "footer",
            &QueryFilters::default(),
            vec![hit()],
            "rrf",
            ready,
        );
        assert!(
            rrf.next.contains("hybrid"),
            "the genuine rrf case claims hybrid: {:?}",
            rrf.next
        );
    }

    /// ARB-M5C-001: a partial-freshness RRF response (`ranking="rrf"` with
    /// `vector_index.ready=false` — some embedding jobs still pending) IS hybrid; `next`
    /// must say so (landed vectors + pending), NOT "BM25-only". This was the reachable
    /// state (`fuse_results_pending_jobs_makes_ready_false`) the old `!vector_ready`-first
    /// branch mislabeled.
    #[test]
    fn next_for_partial_freshness_rrf_says_hybrid_not_bm25() {
        let partial = serde_json::json!({
            "ready": false, "pending_jobs": 2, "model_id": "fake@1"
        });
        let resp = QueryResponse::ok(
            "footer",
            &QueryFilters::default(),
            vec![hit()],
            "rrf",
            partial,
        );
        assert!(
            !resp.next.contains("BM25-only"),
            "a partial-freshness RRF response must NOT claim BM25-only: {:?}",
            resp.next
        );
        assert!(
            resp.next.contains("hybrid") || resp.next.contains("RRF"),
            "a partial-freshness RRF response reports hybrid/RRF guidance: {:?}",
            resp.next
        );
        assert!(
            resp.next.contains("pending"),
            "it must mention the still-pending embeddings: {:?}",
            resp.next
        );
    }

    #[test]
    fn failure_response_is_f4_enveloped() {
        let resp = QueryResponse::failed(
            "invalid_query",
            "query text is empty",
            serde_json::json!({ "query": "" }),
            "supply a non-empty query",
        );
        assert!(resp.is_failed());
        let v: serde_json::Value = serde_json::from_str(&resp.to_json()).unwrap();
        assert_eq!(v["result"], "failed");
        assert_eq!(v["command"], "zynk query");
        assert_eq!(v["code"], "invalid_query");
        assert_eq!(v["message"], "query text is empty");
        assert_eq!(v["context"]["query"], "");
        assert!(v["next"].is_string());
        // success-only fields absent on failure:
        assert!(v.get("results").is_none());
        assert!(v.get("ranking").is_none());
    }

    #[test]
    fn human_output_non_empty_for_hits_and_empty_set() {
        let ok = QueryResponse::ok(
            "q",
            &QueryFilters::default(),
            vec![hit()],
            "bm25",
            bm25_only_index(),
        );
        assert!(ok.to_human().contains("msg_a"));
        assert!(ok.to_human().contains("claude→codex"));
        assert!(ok.to_human().contains("bm25#1"), "renders bm25 rank");
        let none = QueryResponse::ok(
            "q",
            &QueryFilters::default(),
            vec![],
            "bm25",
            bm25_only_index(),
        );
        assert!(none.to_human().contains("0 results"));
    }

    /// A minimal QueryHit with a given id + mode, for the pure `fuse_results` tests.
    fn hit_with(id: &str, mode: &str) -> QueryHit {
        QueryHit {
            message_id: id.into(),
            conversation_id: "conv".into(),
            conversation_seq: 1,
            message_type: Some("review".into()),
            from: "alice".into(),
            to: "bob".into(),
            workspace_id: "w".into(),
            tab_id: "w:1".into(),
            branch: None,
            cwd: None,
            created_at: "2026-06-14T00:00:00Z".into(),
            trace_id: None,
            score: 0.0,
            matched_modes: vec![mode.into()],
            bm25_rank: if mode == "bm25" { Some(1) } else { None },
            vector_rank: if mode == "vector" { Some(1) } else { None },
            snippet: if mode == "bm25" {
                Some("snip".into())
            } else {
                None
            },
            delivery_status: Some("received".into()),
            status_override: None,
        }
    }

    #[test]
    fn fuse_results_hybrid_rrf_ranks_both_mode_doc_first() {
        // bm25 order: [a, b]; vector order: [b, c]. b is in BOTH → it must rank first.
        let bm25 = vec![hit_with("a", "bm25"), hit_with("b", "bm25")];
        let vec = vector::VectorOutcome {
            hits: vec![hit_with("b", "vector"), hit_with("c", "vector")],
            functional: true,
            pending_jobs: 0,
            model_id: Some("fake@1".into()),
            reached_candidate_limit: None,
        };
        let (results, ranking, vector_index) = fuse_results(bm25, vec, &QueryFilters::default());

        assert_eq!(ranking, "rrf", "functional vector with hits → hybrid RRF");
        assert_eq!(
            vector_index["ready"], true,
            "functional + 0 pending → ready"
        );

        // b first (both-mode).
        assert_eq!(results[0].message_id, "b");
        assert_eq!(
            results[0].matched_modes,
            vec!["bm25".to_string(), "vector".to_string()],
            "both-mode doc lists bm25 first then vector"
        );
        assert_eq!(results[0].bm25_rank, Some(2), "b is 2nd in the bm25 list");
        assert_eq!(
            results[0].vector_rank,
            Some(1),
            "b is 1st in the vector list"
        );
        // b's provenance is the BM25 entry (it has the snippet).
        assert_eq!(results[0].snippet.as_deref(), Some("snip"));
        // b's fused score is the RRF score: 1/(60+2) + 1/(60+1).
        assert!((results[0].score - (1.0 / 62.0 + 1.0 / 61.0)).abs() < 1e-12);

        // a is bm25-only: bm25_rank set, vector_rank None, modes=["bm25"].
        let a = results.iter().find(|h| h.message_id == "a").unwrap();
        assert_eq!(a.bm25_rank, Some(1));
        assert_eq!(a.vector_rank, None);
        assert_eq!(a.matched_modes, vec!["bm25".to_string()]);
        // c is vector-only: vector_rank set, bm25_rank None, modes=["vector"].
        let c = results.iter().find(|h| h.message_id == "c").unwrap();
        assert_eq!(c.bm25_rank, None);
        assert_eq!(c.vector_rank, Some(2));
        assert_eq!(c.matched_modes, vec!["vector".to_string()]);

        // All three ids present, deduped.
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn fuse_results_degrades_to_bm25_when_vector_not_functional() {
        let bm25 = vec![hit_with("a", "bm25"), hit_with("b", "bm25")];
        let vec = vector::VectorOutcome {
            hits: vec![],
            functional: false,
            pending_jobs: 3,
            model_id: Some("fake@1".into()),
            reached_candidate_limit: None,
        };
        let (results, ranking, vector_index) = fuse_results(bm25, vec, &QueryFilters::default());

        assert_eq!(ranking, "bm25", "non-functional vector → BM25-only");
        assert_eq!(vector_index["ready"], false, "honest: not ready");
        assert_eq!(vector_index["pending_jobs"], 3);
        assert_eq!(vector_index["model_id"], "fake@1");

        // BM25 results unchanged (same order, same per-hit ranks).
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].message_id, "a");
        assert_eq!(results[0].bm25_rank, Some(1));
        assert_eq!(results[0].vector_rank, None);
        assert_eq!(results[0].matched_modes, vec!["bm25".to_string()]);
        assert_eq!(results[1].message_id, "b");
    }

    #[test]
    fn fuse_results_functional_empty_vector_is_bm25_ranking() {
        let bm25 = vec![hit_with("a", "bm25")];
        let vec = vector::VectorOutcome {
            hits: vec![],
            functional: true,
            pending_jobs: 0,
            model_id: Some("fake@1".into()),
            reached_candidate_limit: None,
        };
        let (results, ranking, vector_index) = fuse_results(bm25, vec, &QueryFilters::default());
        assert_eq!(
            ranking, "bm25",
            "functional-but-empty vector → BM25 ranking (no vector hits to fuse)"
        );
        // ready is true: the index IS functional and nothing is pending.
        assert_eq!(vector_index["ready"], true);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].message_id, "a");
    }

    #[test]
    fn fuse_results_pending_jobs_makes_ready_false() {
        let bm25 = vec![hit_with("a", "bm25")];
        let vec = vector::VectorOutcome {
            hits: vec![hit_with("a", "vector")],
            functional: true,
            pending_jobs: 5,
            model_id: Some("fake@1".into()),
            reached_candidate_limit: None,
        };
        let (_results, ranking, vector_index) = fuse_results(bm25, vec, &QueryFilters::default());
        // It still fuses (ranking="rrf" — vectors that DID land are usable)...
        assert_eq!(ranking, "rrf");
        // ...but readiness is honest: jobs are still landing.
        assert_eq!(
            vector_index["ready"], false,
            "pending jobs → not fully ready"
        );
        assert_eq!(vector_index["pending_jobs"], 5);
    }
}
