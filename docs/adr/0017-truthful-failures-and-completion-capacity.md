# ADR 0017: Truthful Failures and Completion Capacity

Authority: M1 Gate-2 findings G2-M1 through G2-m12 in msg_8c0679b8c0d06484,
and the exact 0008 DDL disposition in msg_77e3b4a5e58e8c10. This is a
correction under V5, not a new delivery, transport or identity capability.

- Check a syntactically valid, scoped request ID before consulting live
  target resolution. Only the same live verified source can get the
  recorded result or its real IDs and effect on a comparison failure.
  A record that cannot be inspected or safely disclosed is not evidence
  of no effect. An old absent key still cannot start a new effect.
- Separate ordinary writer capacity from reserved delivery completion
  capacity. Reserve one of 64 completion slots before a new admission;
  the single actor drains both paths. A cancelled effect does not require
  an ordinary queue entry to persist its outcome. The 32 active workers
  and five-second target bound are unchanged. Reconciliation is a query
  and may record a completion; it never resends.
- Poll effect and deadline together. An expiry before entering adapter
  input or peer delivery is `deadline_exceeded/not_submitted`. After
  that boundary a lost outcome is unknown. Shutdown reports
  `shutting_down` before dispatch, not target congestion. At shutdown an
  already connected client may receive a refusal for one buffered frame;
  neither an incomplete frame nor an idle peer is awaited. This does
  not change the write-then-close overload path.
- Keep positive blocked policy and force rules. Report a failed status
  read as `context.status_unavailable` without treating it as blocked.
  Preserve the actual overridden record on an accepted, refused or
  uncertain input. The result and new delivery-event audit carry those
  observations. Reconciliation does not replace a first recorded audit.
- Migration 0008 widens only the proof-source CHECK. The earlier raw
  migration bytes and historical rows are unchanged. The typed writer
  distinguishes `engine.refused`, `engine.unknown`, the adapter's
  result and `system.recovery`; no failure claims an accepted operation.
- Bound the whole reply including protocol metadata. A read that cannot
  fit gets a complete `reply_too_large` with the bound and a narrowing
  hint. Auto/hybrid query may use BM25 when the model is unavailable;
  vector-only reports `vector_unavailable`. Embedding off is unchanged.
- Distinguish failure to connect from a reached, unready daemon. A
  post-connect I/O loss is `daemon_disconnected`; actual daemon errors
  keep their codes. Wrong envelope versions/namespaces refuse before
  strict method decoding. Successful status omits an error code, and an
  issued ID has type `zynk_request_id_result`.
- The default Clippy gate denies production unwrap, expect, panic and
  unreachable. Legitimate parsing and custody failures use typed
  outcomes; fixture assertions remain available in tests.
