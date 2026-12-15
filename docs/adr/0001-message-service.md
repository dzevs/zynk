# ADR 0001: Standalone Message Service

Status: frozen V4-SPEC-V5.md (da59f5e7); M0 approved, M1 authorized.
M1 consolidation: 2026-12-09, msg_44ac201e75517f3f/msg_18654bd1d09afe17.

Use the current repository's isolated orphan v4/message-service branch. Own only
messages and adapters, not a multiplexer. Rex first; Claude, Codex and Pi and real
void/Mac authority are mandatory. V3 remains a separate messaging world.

This v4 decision supersedes the relevant product-shape/platform assumptions of
v3 ADR0010/0013/0016 without editing their historical records. No v3 source tree
or attribution is removed. A future signed two-parent promotion preserves both
histories with exactly the reviewed v4 tree and a non-force main fast-forward.
No promotion, push or installation is authorized by this ADR.

One package contains core, store, authority, adapters, bridge, service and cli,
with one zynk binary. M1 implements the message engine and fake contracts only;
the real Rex adapter is M2 and real two-host product acceptance is M3. No live
path switches in M1. M0's archived source remains separate immutable evidence.
