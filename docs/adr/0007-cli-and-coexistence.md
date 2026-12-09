# ADR 0007: Message CLI and Separate Runtime Worlds

Status: frozen V4-SPEC-V5 sections 6-22/30/64 and P1-P5/P9/P11.
Date: 2026-12-09. Implementation pending verification.

Keep the message grammar send/reply/thread/inbox/query/trace/whoami/who and
F4 field names, with truthful adapter proof names and qualified endpoints.
Optional request_id/host/backend/generation/tier metadata is additive; v4 wire
is not a v3 socket protocol. Remove multiplexer/receipt commands explicitly.
Bare zynk prints help; it cannot launch a multiplexer or discover v3.

CLI is a client, never a DB writer. Missing local service gives one complete
nonzero local_zynk_unavailable failure, no input and no possible ledger row.
Pre-input failures are not_submitted; possible input without conclusive outcome
is delivery_unknown. A retry reconciles the same ID without retyping. Explicit
force bypasses only positive blocked, not proof, generation or limits.

V4 uses zynk-v4 config/state/runtime names and only ZYNK_V4_* selectors. Ignore
v3 ZYNK_SOCKET_PATH/ZYNK_HOME/ZYNK_SQLITE_HOME for discovery. Prove namespace and
wire before effects; reject v3/foreign DB without migration. Do not overwrite
the installed v3 binary, hook, config, DB or CLI path. No initial history import.

V3 and v4 cannot message each other. Move an operator-selected communicating
cohort together; preserve v3 absolute CLI and history for rollback. M1 uses
isolated foreground fixtures, M2 proves native user services, M3 proves the
actual two-host migration and rollback before any gated main promotion.

User documentation retains these explicit qualifications:
- Codex in a sandbox that forbids Unix sockets needs approval to reach the zynk socket, the same as v3 today. No fence change.
- The label-less side's origin host ID is announced rather than independently authenticated. That is accepted (G12, same uid trusted).

This ADR supersedes only the v3 CLI/runtime assumptions relevant to a message
service; it does not edit historical ADR0010/0013/0016 or release authorizations.
