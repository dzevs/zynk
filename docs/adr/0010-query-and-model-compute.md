# ADR 0010: Query Modes and Bounded In-Process Model Work

Status: accepted refinement, implementation pending verification.
Authority: msg_2f0d8d6089ed73ee, 2026-12-09; M1 retrieval shapes V2.
This is the v4 ADR namespace, not an edit to historical v3 ADR 0010.

query adds --mode auto|fts|vector|hybrid without removing legacy spellings.
Auto is provider-driven. Off ordinary/FTS reports real BM25 with provider=off;
off vector/hybrid fails embeddings_off. Enabled auto/hybrid retain the carried
RRF/BM25 degradation. Vector-only cannot silently substitute FTS. --exact is
the existing lexical phrase option for auto/fts/hybrid; with vector it is a
usage error, not an ignored option. Read errors retain complete read-F4 JSON.

db backfill-embeddings is an explicit daemon mutation, not a CLI DB writer or
startup action. Bounded batches use only the configured active model, queue
missing bodies and requeue its failed jobs, report counts, and stop new batches
when the caller disconnects. Already committed jobs remain admitted work.

retrieval.model_dir names pre-provisioned local ONNX/tokenizer files. There is
no provider/model environment selector, download on query, fake release mode,
or silent default backfill. Missing feature/ORT/model gives model_unavailable.
Provisioning the optional feature, ORT and model files is an explicit user step.

At most one model call runs on a blocking thread. A finite deadline stops the
wait, records the batch as failed/retryable through the writer, discards late
output and exposes a stall. No second call starts until the old one completes.
Daemon shutdown stops admission, uses Runtime::shutdown_timeout, and exits;
process exit ends any remaining native work. Tests cover a blocking embedder,
late discard/no accumulation and bounded shutdown. Fake embedding is cfg(test).

Implementation limits: 32 texts and 1 MiB aggregate per batch, a 30 s compute
deadline (including loading), and one shared model slot for indexing and query.
The writer reserves no unbounded body allocation: candidate lengths are read
before bodies. Claims use monotonically increasing attempts. Automatic failure
retries stop at three attempts; explicit backfill requeues without resetting the
claim token. A daemon restart recovers running index claims to pending under its
exclusive writer lease; no old model thread has a DB handle. The job completion
fences status plus attempt before changing vectors, mappings or the job itself.

The lazy-index classifier generates the baseline schema and each registered
vec0 catalog through SQLite. Unregistered, aliased, wrong-dimension or extra
schema is foreign. A registered but absent table remains lazy. Reopening with
embedding=off neither activates nor deletes an existing vector index.

Sources: Tokio 1.50 Runtime::shutdown_timeout and task::spawn_blocking:
https://docs.rs/tokio/1.50.0/tokio/runtime/struct.Runtime.html#method.shutdown_timeout
https://docs.rs/tokio/1.50.0/tokio/task/fn.spawn_blocking.html
They bound the shutdown wait, not the blocking operation itself. The daemon
must exit after the bounded shutdown; there is no claim that a native call was
cancelled. The subprocess test exercises exactly that process-exit boundary.

The proposed child executor was rejected: hidden CLI, framed pipes and child
custody add maintenance cost to an opt-in/default-off feature. No model child
or helper protocol is built. A real measured hang can justify a later review.

## Filtered vector completeness (2026-12-16)

Unfiltered vector and hybrid queries retain the vec0 KNN index path unchanged.
When any row filter (--workspace, --conversation, --agent, --since, --type,
--branch, --cwd, --trace) is present, vector retrieval evaluates exact cosine
distances over the filtered subset in one SQL statement (row filters first, then
`vec_distance_cosine` over the stored `vec0` embeddings, ordered by distance and
bounded to the candidate window). To bound query latency on broad filters, the
filtered subset is capped at 100,000 rows (`FILTERED_CANDIDATE_CAP`) with no
schema change: filtered queries within the cap report `complete=true` (and
`ready=true` when no embedding jobs are pending), while filtered subsets
exceeding the cap preserve the honest `complete=false`, `ready=false` and
`candidate_limit` disclosure across vector, hybrid and auto modes.

## 2026-12-16: re-audit fixes

This supersedes the sentence beginning “--exact is the existing lexical
phrase option for auto/fts/hybrid” and qualifies the earlier “Auto is
provider-driven” sentence for lexical constraints.

`--exact` matches a single FTS5 phrase, and `--fts-syntax` passes an FTS5
expression. Either flag uses BM25 in `auto` and `fts`. The flags are mutually
exclusive, and each is invalid with `vector` and `hybrid`. The daemon returns
`invalid_filter` before computing a query vector. Auto responses report why
they used lexical ranking.
