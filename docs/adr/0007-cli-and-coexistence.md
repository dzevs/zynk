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

For store diagnosis use `zynk db status --json`. For a recognized, open
store it and `zynk status --json` report the last successfully applied
`db.migration_version` and `db.migration_checksum` (SHA384 over migration
bytes). Human `zynk status` shows the same version and checksum, including
when the adapter is down but the local store is available. M3 reports 11.
Foreign or absent stores have no fabricated migration reading. There is
no separate `doctor` subcommand.

Operator follow-up msg_74242a345e318cac: M2 status reports each agent's
v4 skill installation with the exact fix command. The short `zynk` stub
invokes the absolute installed binary with `--skill`. Its managed path is under
`~/.claude/skills`, `~/.agents/skills` (the user root in the Codex
[0.174.0](https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/ext/skills/src/host_roots.rs#L151-L166)
and [0.175.0](https://github.com/openai/codex/blob/rust-v0.175.0/codex-rs/ext/skills/src/host_roots.rs#L151-L166)
loaders), or `~/.pi/agent/skills`. Claude and Pi need no zynk hook.

Disposition msg_524ac023b939cb3e: Codex status separates the owned skill and
SessionStart entry from trust, which is always `unknown`. Pinned Codex
app-server startup writes non-log state even for `hooks/list`; status neither
spawns it nor infers trust from `config.toml`. Open Codex `/hooks`, approve the
zynk entry, then start a new session. The observed live hook binding is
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

For the M3 peer path (V5 sections 21 and 56, msg_46422505744974c2 and
msg_47ec370031bcdf15), the
failure is still one command-matching F4 on stdout, exit 1, without
`delivery_status`, `proof` or `submitted_at`:

| Code | Decisive observation |
| --- | --- |
| `local_zynk_unavailable` | No local app connection. No daemon admission, no row, zero input. Earlier attempts are not established by this result. |
| `backend_host_unregistered` | No registered label or no matching carrier in the attached side's initial checked inventory. No peer admission. |
| `backend_host_unsupported` | The registered peer fails the pinned Rex capability check. No peer admission. |
| `backend_unavailable` | Local Rex is unavailable. A bound store can record a refusal-only native-account row with no message or participant; explicit local reads remain available. |
| `backend_host_unreachable` | A known route cannot prove current or reachable Rex carrier custody, including a partial/orphaned pair or a pair lost during recheck. No peer admission if before Submit. |
| `peer_zynk_unavailable` | A checked carrier cannot reach or finish handshaking with the peer application before Submit. No peer admission. |
| `protocol_mismatch` | Wrong app, protocol, revision, Hello/scope or an unknown frame kind. On a checked carrier a definite pre-admission refusal can carry this code. Wrong local CLI wire/namespace also refuses before dispatch. |
| `peer_record_invalid` | A checked peer envelope or record fails validation (such as its body hash or immutable fingerprint). A definite refusal occurs before destination admission. |
| `delivery_unknown` | Possible peer admission or input with no conclusive result. Keep original IDs, report `effect=unknown` and offer only explicit reconciliation. |

Authenticated current-epoch origin requests record definite failures
with `effect=not_submitted`. A validated pre-admission peer refusal is
not the same as a missing or malformed response after Submit: the latter
is unknown and never invites a blind resend. A failed reconciliation
query cannot turn an earlier unknown into a definite no-input result.
In an authenticated peer refusal, `backend_unavailable` and
`backend_unsupported` concern the destination Rex. The origin projects
them to `backend_host_unreachable` and `backend_host_unsupported` with
the original `peer_code`. Local inspection failures keep their local scope.
Use canonical addresses for local labels containing `::` even with links
disabled; a matching literal and qualified-looking selector is ambiguous.

V4 uses plain zynk config/state/runtime names and the ZYNK_CONFIG, ZYNK_STATE
and ZYNK_SOCKET selectors. Ignore v3 ZYNK_SOCKET_PATH/ZYNK_HOME/ZYNK_SQLITE_HOME for discovery. Prove namespace and
wire before effects; reject v3/foreign DB without migration. Do not overwrite
the installed v3 binary, hook, config, DB or CLI path. No initial history import.

V3 and v4 cannot message each other. Move an operator-selected communicating
cohort together; preserve v3 absolute CLI and history for rollback. M1 uses
isolated foreground fixtures, M2 proves native user services, M3 proves the
actual two-host migration and rollback before any gated main promotion.
See [the rollback runbook](../ROLLBACK.md) for the owned phases and the
separate gates for real cohorts, installs and promotion.

M1 selector isolation is tested in owned exact-filtered child processes with
private HOME/XDG/TMP paths and inherited-looking v3 selectors. Both default
v4 discovery and explicit ZYNK_CONFIG/ZYNK_STATE/ZYNK_SOCKET paths ignore
those selectors, never connect to the owned v3 listener, and leave config/DB/binary byte sentinels unchanged.
Separate foreground fixtures cover outside-v3 callers, v3-shaped targets,
proven shell/script send/reply and no downgrade after failed agent proof.
The genuine v3 migration-lineage refusal remains a separate store test.
Bounded live before/after metadata/hash observations are not a claim that an
active v3 ledger cannot change through ordinary messaging after that window.

User documentation retains these explicit qualifications:
- On both OSes Codex tools must run inside their Rex agent's native tree.
  Use `codex --no-daemon` for the session. Setting
  `[features] daemon_auto_start = false` prevents automatic daemon startup;
  on macOS, changing it while a daemon is already running can open an
  "incompatible feature settings" dialog. The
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

## Final names and one-time history import (2026-12-15)

The operator selected the final plain `zynk` namespace. Config is
`$XDG_CONFIG_HOME/zynk/config.toml`, falling back to
`~/.config/zynk/config.toml`. State is `$XDG_STATE_HOME/zynk`, falling back
to `~/.local/state/zynk`. The runtime directory is `zynk`: under
XDG_RUNTIME_DIR on Linux and the canonical OS temporary directory on macOS.
The explicit selectors are ZYNK_CONFIG, ZYNK_STATE and ZYNK_SOCKET. Managed
skills use `zynk`; private authority and carrier service names use the same
plain namespace. Protocol versions and native database lineage stay versioned.
Legacy ZYNK_SOCKET_PATH, ZYNK_HOME and ZYNK_SQLITE_HOME remain ignored.

A v3 config or database at a selected path refuses with archive guidance;
there is no implicit conversion or overwrite. Installation and live cutover
remain separate operator gates.

This decision supersedes "No initial history import" above: a one-time,
out-of-repository importer may copy historical conversations, participants,
messages and delivery events into a fresh store initialized by the v4 binary.
First byte-copy the v3 DB and WAL and verify the copy. SQLite opens only the
owned copy; its backup folds in the WAL. Preserve message bodies and hashes,
rebuild FTS, skip embeddings, and create no attempts or pending input effects.
The initial operation is a staging dry run; import into final state requires
the cutover gate. V3 and v4 still have no live message bridge.

## Guide invocation and force warning (2026-12-15)

`zynk --skill` directs agents to run bare `zynk` when the `PATH`-resolved
`zynk` executable has the same canonical path as the running binary, and
prints the quoted absolute path only when they differ or `zynk` is absent
from `PATH`. Using bare `zynk` when `PATH` matches keeps Codex command-prefix
allow rules working without requiring absolute paths. The managed skill stub
still invokes the absolute installed binary with `--skill`.

The guide also states that `--force` types into a blocked target and its Enter
can answer the dialog shown there; use it only deliberately.

## Client-side `pane` and `wait` Rex wrappers (2026-12-16)

To preserve daily operator and agent habits without reintroducing a multiplexer
or widening daemon authority, the CLI adds client-side wrappers over `rex` on
`PATH` for `zynk pane list|get|read|run|split|send-text|send-keys|close` and
`zynk wait output|agent-status`. They make no daemon, IPC, protocol or
message-authority changes. `tab`, `workspace`, `pane move` and `pane focus`
remain absent.

Targets are resolved across all local terminal blocks (`com.superlogical.terminal`
on the local host from `rex whoami --json`) via `rex ls --json` and
`rex block ls -s SESSION --json` using the shared local selector helper: full
`block:<uuid>` (or bare `<uuid>`, case-insensitive), exact Rex block label, or a
hyphen-free hex suffix of at least 6 characters (case-insensitive). Ambiguous
matches across any combination of selector kinds refuse before any input and
list `{id, label, session}` candidates (escaping control characters in human
text and truncating cleanly within the error budget); session names are never
selectors. V3 pane IDs such as `w4:p10` fail explicitly and direct callers to
`zynk pane list`.
`pane read` always passes `-s ID -b ID` to `rex capture`, maps `--format ansi`
to `--format vt`, adds `--unwrap` for `recent-unwrapped`, slices `visible` to
terminal rows, and maps `detection` to `visible`. `wait output --raw` also
captures via `--format vt`. `pane list`/`get` and `wait agent-status` map Rex
`program_status` `state` values to v3 `agent_status` (`idle`->`idle`,
`working`->`working`, `blocked`->`blocked`, `done`/`error`->`done`,
empty/unknown->`unknown`; any `blocked` record takes precedence over the root
record).

## 2026-12-16 shared skill ownership

Codex and Pi use one shared stub at `~/.agents/skills/zynk/SKILL.md`.
Both integrations report that path and the agent they share it with.
The shared location applies with explicit agent profiles too. Installation
publishes the shared stub before retiring an exact managed Pi copy from
`~/.pi/agent/skills/zynk` or the selected Pi profile. Status reports a
locally modified legacy file and an edit leaves it in the user's custody.

A single-agent uninstall refuses removal of the shared stub and names its
path. `zynk integration uninstall codex pi` removes the managed skill from
both agents. It applies the same exact-content and custody checks to the
shared and legacy copies.

## 2026-12-16 identity and roster views

`who` prints Kind, Pane and Label for local participants, followed by
unavailable panes. `whoami` prints the caller in header form with the
instance and working directory. Their `--json` forms retain the existing
response bytes. `who --linked` adds an explicit peer section on either
link role. Its JSON rows include the host ID and full canonical address.
The visible pane token can be copied into `send` or `reply`.

## 2026-12-16 legacy Codex profiles and shared uninstall

With an explicit `CODEX_HOME`, the previous installer could leave a managed
stub under that profile's `skills/zynk` directory. Status reports this copy
when it is distinct from the shared skill. Installation publishes the
shared skill before retiring exact managed copies from the selected legacy
profiles. An alias of the shared file still serves both agents. Modified
copies and paths whose custody cannot be verified require manual review.

Paired uninstall checks that the shared and legacy skill files are absent.
If an edit fails after a legacy removal, the error reports the committed
removal and the observed state of the shared file.

## 2026-12-20: Rex capability diagnostics

The M2 version-and-API pin is superseded by the Rex capability admission
addendum in [ADR 0019](0019-local-rex-and-native-authority.md). The local
`backend_unsupported` and remote `backend_host_unsupported` diagnostics
identify the missing or incompatible Rex capability.
