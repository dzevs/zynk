# ADR 0007: Message CLI and Separate Runtime Worlds

Status: frozen V4-SPEC-V5 sections 6-22/30/64 and P1-P5/P9/P11.
Date: 2026-12-09. Implementation pending verification.

Keep the message grammar send/reply/thread/inbox/query/trace/whoami/who and
F4 field names, with truthful adapter proof names and qualified endpoints.
Optional request_id/host/backend/generation/tier metadata is additive; v4 wire
is not a v3 socket protocol. Remove multiplexer/receipt commands explicitly.
Bare zynk prints help; it cannot launch a multiplexer or discover v3.

Operator naming decision msg_130668d628b5f5b6, 2026-12-09: `zynk status
[--json]` is the status command. Human text is the default, JSON is explicit,
and neither form autostarts the daemon. An absent daemon exits 1, reports
local_zynk_unavailable/running=false clearly, creates no DB row and types
nothing. The CLI golden fixtures pin this exit and both output forms.

Status includes the configured stable zynk instance, namespace/socket,
format/WAL/NORMAL readback and current request epoch, plus adapter health.
M1 fixtures show the cfg(test) fake adapter; no fake input adapter is reachable
from a release artifact. M2 adds pinned Rex version/API, host_id and instance;
M3 adds Rex host links. Lifecycle remains `zynk server run --instance NAME`
and `zynk server stop`. There is no `server status`, v3 client/server split
or multiplexer client status.

Operator follow-up msg_74242a345e318cac: M2 status also reports each agent's
v4 skill installation, with the exact fix command. For Codex it distinguishes
SessionStart hook installed from trusted; missing either refuses Codex sends.
Claude and Pi use backend identity and need no zynk hook: say "not required",
never "missing". M2 skill install writes only a short stub invoking the installed
binary's guide command, so documentation cannot drift from the binary.

The same decision makes config the single instance source. `server run
--instance NAME` asserts equality with config; it never overrides. Mismatch
refuses before bind. Changing config's instance after first use refuses the
existing DB with db_identity_mismatch, never silently relabels history.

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

M1 selector isolation is tested in owned exact-filtered child processes with
private HOME/XDG/TMP paths and inherited-looking v3 selectors. Both default
v4 discovery and explicit ZYNK_V4_* paths ignore those selectors, never connect
to the owned v3 listener, and leave config/DB/binary byte sentinels unchanged.
Separate foreground fixtures cover outside-v3 callers, v3-shaped targets,
proven shell/script send/reply and no downgrade after failed agent proof.
The genuine v3 migration-lineage refusal remains a separate store test.
Bounded live before/after metadata/hash observations are not a claim that an
active v3 ledger cannot change through ordinary messaging after that window.

User documentation retains these explicit qualifications:
- Codex in a sandbox that forbids Unix sockets needs approval to reach the zynk socket, the same as v3 today. No fence change.
- The label-less side's origin host ID is announced rather than independently authenticated. That is accepted (G12, same uid trusted).

This ADR supersedes only the v3 CLI/runtime assumptions relevant to a message
service; it does not edit historical ADR0010/0013/0016 or release authorizations.
