# Zynk V4 Message Service

M1 work in progress: the message engine, store, CLI and a test-only backend
contract suite. The real Rex adapter and native caller authority are M2.
This tree is not an installed replacement for the live v3 runtime.

Binding specification: V4-SPEC-V5.md, SHA-256
da59f5e7f23d871d70d7da870cae0086c67808762076a92011020c4969f4030c,
plus V4-REQUEST-EPOCH-DELTA-V1.md (d5b64ca6) and the accepted
V4-CONFIG-HEADER-STATUS-DELTA-V1.md (d5d20c5f). M1 authority:
operator "mulai M1 sekarang", relayed in msg_44ac201e75517f3f.

V3 and v4 are separate messaging worlds. Migrate communicating cohorts
together; no bridge or automatic v3 history import is provided. V3.2.0 stays
available through its preserved binary, configuration and database.

The store uses SQLite WAL with synchronous=NORMAL. Process-crash consistency
does not promise durability of every acknowledged write across power loss.
Unknown delivery is never silently retyped. Request IDs are issued by the
running daemon; an absent old-epoch ID cannot initiate a new effect.

Codex in a sandbox that forbids Unix sockets needs approval to reach the zynk
socket, the same as v3 today. No authority fence is weakened.
The label-less side's origin host ID is announced rather than independently authenticated. That is accepted (G12, same uid trusted).

Embedding is off by default: no model download, jobs or lazy vec table. Explicit
fastembed/backfill is opt-in; vector/hybrid while off refuses embeddings_off.
Query adds --mode auto|fts|vector|hybrid (default auto); --exact remains a lexical
phrase option and cannot be combined with vector-only. The receiving daemon
owns model computation and all indexing writes. See docs/EMBEDDINGS.md for
explicit provisioning; enabling the provider never silently backfills history.
Headers are receiving-host config, full/compact with selectable fields, mandatory
sender/non-agent marking and both hosts on a cross-host message. A positive
blocked report refuses loudly unless the caller explicitly uses audited force;
other states do not hold a message. A draft or a dialog-opening race remains
an accepted risk. No receipt or acknowledgement hook is provided.

See WORKFLOW.md and docs/adr/. PROVENANCE.tsv is the approved maximum carry
allowlist; docs/EXTRACTION.tsv records the actual selected subset and functional
adaptations at this checkpoint. Provenance is recorded per function; owner
integrity is carried and upstream-dependent plumbing independently replaced.
No service installation, path switch or ref push is authorized by M1.
