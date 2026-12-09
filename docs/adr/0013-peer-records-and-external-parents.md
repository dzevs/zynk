# ADR 0013: Peer Records and External Parents

Status: M1 store slice implemented / pending review, 2026-12-09.
Authority: V5 sections 49-56 and msg_1cecde8e5b33b27f; API design items 1-13
accepted in msg_e1568c2d12b547b6; external-parent design and exact 0007 DDL
accepted in msg_0ae42884b7c4b26d (504840c5, a4f12613).

M1 proves the engine/store peer contract in process. Actual Rex transport,
host/instance channel checks, native remote endpoints and real pairs stay M3.
An admitted peer is non-Deserialize with a cfg(test)-only producer in M1.
An origin assertion never constructs a local VerifiedSender or a kernel proof.

The destination validates the bounded immutable copy, body hash and origin/local
target scope. One writer commits its copy, FTS/optional indexing job, anchors
and origin-scoped dedup mapping before input. It keeps the origin epoch and
allocates its own local order. Identical copies return the stored result;
changed data or a message-ID collision never gets another effect owner.

0007 adds only v4_external_parents. Local parents keep the baseline FK. An
absent parent is stored verbatim externally in the same transaction, with no
placeholder, derivation, remote fetch or later sync. Read/F4 projections report
the effective parent and parent_location=origin_only, never a false local row.
A store reset must not strand future messages behind a missing parent.

Carried-function amendments (the original fragment hashes/history stay in
EXTRACTION.tsv):

| Symbol | V4-only amendment |
| --- | --- |
| begin_send_attempt_in_transaction | Keeps the local entry point; common insertion moved to begin_with_parent with explicit Derive vs Copy selection |
| ThreadMessage | Add optional parent_location without changing existing field types |
| MESSAGE_SELECT / row_to_message | Project the external reference only when present; no read mutation |
| ThreadResponse/InboxResponse/TraceResponse to_human | Identify an origin-only parent; leave the stored body untouched |

Fresh bridge values, copy validation/admission and external-parent selection
are v4-authored; no additional v3 or herdr helper is imported. Structural party
validation is shared with local ingress policy but does not establish authority.
The baseline 0001-0006 bytes are unchanged; schema recognition derives its
expected catalog from the reviewed migration prefix, including 0007.

The store slice has causal import and parent-projection reds on both OSes,
then 226/226 tests and strict Clippy on both. Fixture-only corrections retain
their failed logs: helper visibility, thread argument order, and opening the
read-only connection before installing a deliberately foreign fault trigger.
No assertion, limit or production fence changed for those corrections.
