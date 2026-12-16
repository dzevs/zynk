# Optional Local Embeddings

Embedding is opt-in and uses the configured v4 namespace.
Off is the default. It uses real FTS/BM25, reports provider=off, creates no model
jobs or vec tables, and leaves any existing vectors inert rather than deleting
them. Explicit vector/hybrid requests refuse with embeddings_off. No fake
provider is available in the product.

Provisioning is explicit and separate from starting the daemon:

1. Build the v4 binary with --features fastembed. Provision the ONNX Runtime
   native library for that build environment before an offline build. The
   pinned fastembed 5.16.2 default build may download ORT binaries; this is not
   a model download and must not be confused with runtime offline operation.
2. Obtain intfloat/multilingual-e5-small model files explicitly, recording the
   upstream revision and file hashes for the intended installation. Put them
   in a local directory: model.onnx (or onnx/model.onnx), tokenizer.json,
   config.json, special_tokens_map.json and tokenizer_config.json. Runtime
   loading reads these exact files; it does not use the hub/cache downloader.
3. Configure retrieval.embedding="fastembed" and an absolute retrieval.model_dir
   in v4's own config. Model identity is multilingual-e5-small@1, dimension 384.
   Use the matching model, not arbitrary same-dimension weights. Missing feature,
   ORT or files produces actionable model_unavailable, never random vectors.
4. Explicitly run zynk db backfill-embeddings to enqueue missing historical
   bodies/requeue failed jobs. It goes through the running daemon's sole writer
   and reports counts, not a claim that all vectors are already computed. There
   is no automatic backfill after opt-in or restart.

Auto uses BM25 when off and honest RRF/BM25 degradation when enabled. Fts always
uses lexical ranking. Vector-only never substitutes FTS; an unusable index is
vector_unavailable. Hybrid retains the lexical leg when its vector leg degrades.
JSON reports the actual ranking, model and index freshness. `--exact` quotes
the lexical expression as a phrase. `--fts-syntax` uses raw FTS5 syntax. Both
flags use BM25 in `auto` and `fts` and are invalid with `vector` or `hybrid`.

Unfiltered vector and hybrid queries use the vec0 KNN index directly. Filtered
queries (--workspace, --conversation, --agent, --since, --type, --branch, --cwd,
--trace) filter rows first and compute exact cosine distances over the matching
subset in one SQL statement, bounded at 100,000 filtered rows. Complete filtered
results report complete=true (and ready=true when no embedding jobs are pending);
if the filtered subset exceeds the cap, results honestly report complete=false,
ready=false and candidate_limit.

One in-process model call serves query and indexing at a time, with at most 32
texts/1 MiB aggregate and a 30 s deadline including model load. Deadline expiry
releases the waiter and records the index batch failed/retryable through the
writer. Late results cannot write; a stalled call blocks additional model calls,
not message delivery. zynk status shows busy/stalled and the last model error.
Shutdown bounds its runtime wait and exits; it does not claim to cancel a stuck
native call. Automatic job retries are capped; explicit backfill is available.

The optional-feature offline check sets ORT_SKIP_DOWNLOAD=1 and
CARGO_NET_OFFLINE=true. This proves compilation/Clippy without a download; it
does not prove ONNX linking or model inference. Default tests use cfg(test)
embedders with no network, including a blocking model and late-result controls.
