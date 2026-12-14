# Zynk V4 Message Service

Pane and agent-kind identity in development: cross-host delivery through the pinned Rex adapter,
with each host proving its callers and recording its own ledger.
This tree is not an installed replacement for the live v3 runtime.

Binding specification: V4-SPEC-V5.md, SHA-256
da59f5e7f23d871d70d7da870cae0086c67808762076a92011020c4969f4030c,
plus V4-REQUEST-EPOCH-DELTA-V1.md (d5b64ca6) and the accepted
V4-CONFIG-HEADER-STATUS-DELTA-V1.md (d5d20c5f),
V4-DB-ADMIN-DELTA-V1.md (2cf9b372), and the accepted internal peer/0007
external-parent contract (msg_0ae42884b7c4b26d). M1 authority:
operator "mulai M1 sekarang", relayed in msg_44ac201e75517f3f.

V3 and v4 are separate messaging worlds. Migrate communicating cohorts
together; no bridge or automatic v3 history import is provided. V3.2.0 stays
available through its preserved binary, configuration and database.

The store uses SQLite WAL with synchronous=NORMAL. Process-crash consistency
does not promise durability of every acknowledged write across power loss.
Unknown delivery is never silently retyped. Request IDs are issued by the
running daemon; an absent old-epoch ID cannot initiate a new effect.
Explicit same-ID reconciliation queries stored outcomes, never resends input.
Each host keeps its own ledger/order; a copy whose parent is not local retains
an origin-only parent reference without fetching, syncing or a placeholder.

The release artifact has no fake ingress, adapter or peer mode. Effects
require the pinned local Rex backend. Static help/config/completion and
client-side failures remain available without autostart. Explicit historical
reads from a bound v4 store still work when Rex is down. Status names a
foreign-store administrative state as running but not ready; only explicit
db adopt/backup/import may relocate that foreign bundle, never import its
contents or touch v3 history.

Identity is the native caller-to-pane result and that pane's live Rex
program_status agent kind. Claude, Codex, Pi and agy are supported. Exact
app `antigravity` maps to `agy`. With `AGY_CLI_OSC7501=off`, a fresh agy
endpoint is plain and receives body-only input. whoami, who, status and
new headers no longer show agent session IDs or session tiers/provenance.
Zynk does not read resume records; resume belongs to Rex. The operator and
his same-user agents cooperate; review covers correct attribution and
delivery. See [ADR 0022](docs/adr/0022-pane-and-agent-identity.md).

The agent label is the kind in the Rex status record. Zynk pins the current
PID, birth and UID of that record's owner, with sender-specific descent.
This does not establish historical generation continuity: it does not prove
that the same process existed at report time. Labeling does not require
current-foreground equality. The unchanged target input fence separately
requires the current foreground
to be the owner or its descendant. Supported use requires the agent to
be the foreground owner when it reports: launch it directly from a shell,
as the pane command, or via `exec` (including npm shims). A wrapper
that survives its agent is outside that boundary: Rex can retain the
child's done/error or idle label under the live wrapper until the next
status change. Zynk can then label another branch under that wrapper as
the agent, or type a message into the wrapper's terminal. Zynk does not
add process-name, hook, session or environment heuristics to distinguish
that case. Use a direct launch or `exec`.

All integrations are skill-only, with `hook=not_required`. The legacy
`__internal codex-session-start` command immediately returns `{}` as a
successful no-op. Integration install/status/uninstall leave hooks.json
untouched, including legacy v4 and v3 entries.

Codex works with any launch flags when its tools remain attributable to
the requesting pane. A shared app-server daemon can place tools outside
that pane's process tree; zynk then refuses with `caller_outside_backend`.
Run Codex with `--no-daemon` or without its shared daemon. Setting
`daemon_auto_start = false` in `[features]` prevents automatic daemon
startup. On macOS, changing that setting while a Codex daemon is already
running can open an "incompatible feature settings" dialog. Thread IDs and
inherited `REX_BLOCK`/`REX_SERVER` never select a pane.

In agy 1.5.30, Ctrl-Z followed by `fg` can leave bracketed paste
(mode 2004) disabled. While it is disabled, Zynk refuses multiline input
(including agent headers) with `target_bracketed_paste_required` before typing
(`effect=not_submitted`, zero input). Restart agy to restore it.

Both hosts must run peer revision 2 together. CLI and daemon must also
upgrade together to local IPC major 5. Mixed versions refuse before input.
Historical rows stay readable without migration, with new session columns
NULL. A request retained across this pre-cutover identity change may return
`request_conflict`; retries never silently retype input.

When Codex's sandbox blocks local zynk access, use an on-request approval
policy and approve the specific command once, or save approval limited to
the exact zynk command prefix. On Linux this permits access to the local Unix
socket; on macOS it permits lookup of the local Mach service. Keep the sandbox
enabled. On macOS, a denied lookup returns `authority_approval_required`
before dispatch; it does not fall back to the Unix socket.
The label-less side's origin host ID is announced rather than independently authenticated. That is accepted (G12, same uid trusted).

Cross-host delivery is opt-in. In `[backend.rex.link]`, use `role = "holder"`
with an existing Rex host `label` on the side that holds the registration.
Use `role = "attached"` without a label on the other side. Both use
`holder_dir` and `attached_dir` for the dedicated canonical Unix socket
directories and `peer_instance` for the other zynk store's configured instance.
The holder owns a dedicated Rex session and paired forwards. No zynk command
adds a host registration or uses an alternate route.
After the forward child dies, takeover waits for Rex to mark the pair
orphaned (about 60 seconds in the native run, not a fixed time). Until
takeover and a fresh Hello succeed, status shows the link is not live and
remote sends refuse explicitly. No send is replayed.

On the holder, address a remote target as `LABEL::SELECTOR`. On the
attached side, use `peer::SELECTOR` for the one admitted channel.
Use a canonical `HOST/rex/ENDPOINT` address for a literal local label
containing `::`, even if links are disabled.
`HOST/rex/ENDPOINT` stays canonical. Bare selectors and all history
queries are local. Use explicit `--retry-request` to reconcile by the
original ID; it never repeats a send.

Remote messages must fit the 1 MiB encoded peer frame. Before contacting
Rex, zynk reserves 64 KiB for the resolved destination plus the JSON
envelope, frame header and worst-case parent and trace fields. The
resulting body allowance is below 960 KiB and can shrink with JSON
escaping and sender metadata. An oversized send refuses before contact.

Use [the rollback runbook](docs/ROLLBACK.md) to rehearse the isolated native
services, absolute CLI selection and preservation of both stores before a
real cohort switch. `zynk db status --json` diagnoses the configured v4
store only; it does not look for or open v3 history.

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
Only isolated test services are in scope for M3. No live path switch or ref
push is authorized.
