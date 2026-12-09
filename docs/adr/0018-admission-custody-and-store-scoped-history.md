# ADR 0018: Admission Custody and Store-Scoped History

Authority: M1 Gate-3 disposition msg_e40efab45949a37d and the
unresolved-attempt design accepted in msg_2380ac3ce19e24b9. No new
migration, runtime adapter, or transport is introduced.

- A successful submit reply must prove a submitted result for the same
  command and issued request ID. No real adapter proof is approved in
  M1; its fake proof stays test-only. Losing that evidence after dispatch
  is unknown, never a retry or success. An admitted connection's
  monotonic deadline bounds both handling and response writes, with
  cancellation on shutdown.
- Endpoint Parties must agree with the generation-bound key, including
  the address used for display and reply. A missing local target display
  address is derived from its key. Peer Parties arrive canonical from
  the origin; checking them does not grant native sender authority.
- Positive blocked status is still the only dialog gate. Its full audit
  has a 4096-byte encoded limit and must fit the complete forced reply
  before input. Non-force refusals bound the kind and detail separately:
  an oversized detail does not lose a short known kind or change known
  no-effect.
- A proven current-epoch not-found or ambiguous resolution owns a
  terminal failed attempt with a tagged unresolved-selector fingerprint.
  Same intent returns it without resolving again. No endpoint, message
  or participant is invented. Only a new ID can request a new effect.
- Check cancellation again at commit. If it races commit or the
  receiver drops an unread result, reserved completion custody writes
  `request_cancelled` as definite no-effect. Consuming the result
  transfers that custody to the existing effect supervisor.
- Model work remains single in flight with dedicated completion
  capacity. The writer can track two bounded claims. A failed
  durable transition or expired consumer invalidates its in-memory
  owner. The next claim/backfill repairs the bounded stale batch using
  its original attempt counters. A late vector never owns a newer claim.
- The verified store/instance and endpoint pair scope history, not the
  socket name. Moving the socket leaves rows and their path provenance
  unchanged; wrong wire namespaces still refuse. Inbox and trace order
  by local admission order. Unsequenced legacy rows precede sequenced
  rows in ascending order; within legacy rows use time, conversation
  sequence and ID. Thread order remains conversation sequence.
- A standalone vector search that cannot fill its limit at the candidate
  cutoff reports incomplete plus the cutoff. With row filters, hybrid
  and auto disclose a reached global cutoff as possibly incomplete
  even when the final result window is full: RRF needs the vector leg
  beyond the output limit. No additional candidates are fetched. JSON
  and human output show the ranking used and its index state.
- V3 header parity: only agent recipients get an awareness header.
  Mandatory header fields still apply there. Non-agent recipients get
  body only, because a header typed into a shell would run extra lines.
