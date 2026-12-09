# Zynk V4 Message Service

M1 work in progress: the message engine, store, CLI and a test-only backend
contract suite. The real Rex adapter and native caller authority are M2.
This tree is not an installed replacement for the live v3 runtime.

Binding specification: V4-SPEC-V5.md, SHA-256
da59f5e7f23d871d70d7da870cae0086c67808762076a92011020c4969f4030c,
plus V4-REQUEST-EPOCH-DELTA-V1.md (d5b64ca6). M1 authority:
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

See WORKFLOW.md and docs/adr/. Provenance is recorded per function; owner
integrity is carried and upstream-dependent plumbing independently replaced.
No service installation, path switch or ref push is authorized by M1.
