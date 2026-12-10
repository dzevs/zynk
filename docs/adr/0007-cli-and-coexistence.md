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

Operator follow-up msg_74242a345e318cac: M2 status reports each agent's
v4 skill installation with the exact fix command. The short `zynk-v4` stub
invokes the absolute installed binary with `--skill`. Its managed path is under
`~/.claude/skills`, `~/.agents/skills` (the user root in the Codex
[0.174.0](https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/ext/skills/src/host_roots.rs#L151-L166)
and [0.175.0](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/ext/skills/src/host_roots.rs#L151-L166)
loaders), or `~/.pi/agent/skills`. Claude and Pi need no zynk hook.

Disposition msg_524ac023b939cb3e: Codex status separates the owned skill and
SessionStart entry from trust, which is always `unknown`. Pinned Codex
app-server startup writes non-log state even for `hooks/list`; status neither
spawns it nor infers trust from `config.toml`. Open Codex `/hooks`, approve the
zynk-v4 entry, then start a new session. The observed live hook binding is
separate from trust and only that binding can establish a Codex session for
sends. Status itself never gates message delivery.

`skill install AGENT` only installs the stub; `integration install AGENT`
also appends the managed Codex SessionStart group when applicable.
`CLAUDE_CONFIG_DIR` and `PI_CODING_AGENT_DIR` select explicit profiles;
`CODEX_HOME` overrides the Codex hook file and selects that explicit
profile's compatible skills directory. The defaults remain the measured user
paths above.

A byte-exact managed asset with only an old quoted binary path is
`stale`, not `modified`. Install repairs it atomically by file; a stale
Codex hook is replaced at its existing position only when still last.
Modified entries and later positional conflicts give manual custody
instructions instead of a futile install command. Existing group order and
unrelated JSON values are retained. Edits normalize JSON object key order,
whitespace and string escape spelling, not array order; F4 reports the
normalization and backup.
Duplicate keys and numeric spellings that do not round-trip byte-for-byte
refuse before backup or edit; the user can resolve them manually.
Replacement exchanges entries atomically and verifies the displaced bytes
and inode. Removal moves the entry to a private name without replacing an
existing file, then verifies it. A mismatch is restored when possible;
otherwise both locations are reported and retained. An in-place writer
holding an open descriptor across the exchange or removal move can write
to the displaced inode after verification; this protocol does not serialize
that writer. A crash after a removal move can leave the prior bytes at
`.zynk-integration-*/displaced` in the original parent. A crash after an
exchange can leave the previous bytes at `.zynk-integration-*/.tmpXXXX`.
Integration status reports a staging directory that is still present (or
an incomplete scan). A directory can belong to an in-progress edit;
do not remove it while an edit is running. Status does not delete or
restore anything. Failure messages distinguish no replacement, restored
concurrent bytes, a committed change, and a displaced image kept for
manual recovery. Cleanup errors include the staging path.
Multi-file edits report any partial state; failures clean up only empty
directories created by that operation. Uninstall removes an empty managed
skill directory and does not leave an empty managed SessionStart array.
Unix permission denial reports an approval/permissions hint without
claiming the daemon is absent. Invalid profile paths produce an integration
diagnostic without changing the daemon's status or exit code. Integration
custody that cannot be verified is reported as unknown, not modified.
Unmapped ancestor owners in sandboxes are not trusted for integration
edits; those edits still refuse before writing. Invalid status handshakes
leave the daemon state unknown. Invalid
non-UTF-8 backup state paths refuse before integration edits.

`integration uninstall AGENT` removes only assets that still match their
expected bytes or exact group, refuses if another group's trust position would
shift, and never edits Codex trust configuration. Shared-file edits save a
private timestamped backup and report pre/post hashes. Modified files and
changed group positions are not automatically repaired (integration_conflict).

The same decision makes config the single instance source. `server run
--instance NAME` asserts equality with config; it never overrides. Mismatch
refuses before bind. Changing config's instance after first use refuses the
existing DB with db_identity_mismatch, never silently relabels history.

CLI is a client, never a DB writer. Missing local service gives one complete
nonzero local_zynk_unavailable failure, no input and no possible ledger row.
Pre-input failures are not_submitted; possible input without conclusive outcome
is delivery_unknown. A retry reconciles the same ID without retyping; if the
client cannot obtain the recorded result, its effect is still unknown. For a
pre-dispatch submit with an explicit ID, not_submitted describes only this call
and `earlier_attempt_unverified` marks the unverified earlier outcome. Explicit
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
- On both OSes Codex tools must run inside their Rex agent's native tree.
  Configure `[features] daemon_auto_start = false`, or use `codex --no-daemon`
  for the session, including when a shared daemon is already running. The
  Mac control (msg_c6c6daaa326e8fd7) observed an approved call from the shared
  daemon refuse as `caller_outside_backend`; local `--no-daemon` preserved
  owner/root ancestry and admitted a real G05 binding and submitted send.
  This is user setup, not an argv test or a daemon stop performed by zynk.
- Use Codex's on-request approval policy when its sandbox blocks zynk:
  Unix socket on Linux, Mach lookup on macOS. Approve the specific command
  once, or save approval only for the exact zynk command prefix. Keep the
  sandbox enabled. The Darwin native lookup denial (SDK
  `BOOTSTRAP_NOT_PRIVILEGED`, distinct from a missing service)
  returns `authority_approval_required`, `effect=not_submitted`,
  `approval_required=true`, and the one-time approval instruction.
  For an explicit request ID any previous attempt remains unverified.
  There is no Unix fallback, durable sandbox permission or proof change
  (msg_9f05297fdadb149e, msg_2f3695f001365f6a).
- The label-less side's origin host ID is announced rather than independently authenticated. That is accepted (G12, same uid trusted).

This ADR supersedes only the v3 CLI/runtime assumptions relevant to a message
service; it does not edit historical ADR0010/0013/0016 or release authorizations.
