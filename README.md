# Zynk v4 message service

Zynk delivers messages between coding agents and plain endpoints through
Rex, records local history, and reports uncertain effects honestly.
The current source version is **4.0.0-dev.0**, under Apache-2.0. Promotion,
installation and release remain separate operator decisions.

## Build and start

Supported targets are Linux x86_64 and macOS arm64. The Rex CLI must report
API31 or newer. The Rex server must support API31 and provide the required
methods and fields. Zynk's direct control connections use API31. Use the
Rust toolchain in rust-toolchain.toml and the author tools pinned in
scripts/ci-tools.mjs. Native Mac evidence uses
SDK 15.5 with MACOSX_DEPLOYMENT_TARGET=15.0 and an explicit SDKROOT.

```sh
export CARGO_TARGET_DIR="$(mktemp -d)/target"
cargo build --release --locked
"$CARGO_TARGET_DIR/release/zynk" --help
```

Use that absolute binary for the following commands. Print a starting
configuration with `zynk --default-config`, configure the v4 instance and
namespace, and validate it with `zynk config check`. Run the configured
service with `zynk server run`; `--instance NAME` asserts the configured
instance rather than selecting a new store. `zynk status --json` and
`zynk db status --json` report readiness and store state.

`zynk status --json` also reports Rex capability admission per backend scope:
verified, indeterminate with its cause, or unsupported. The daemon emits
Zynk warnings by default; a valid `RUST_LOG` explicitly selects diagnostics.

The defaults are `$XDG_CONFIG_HOME/zynk/config.toml` (or
`~/.config/zynk/config.toml`) and `$XDG_STATE_HOME/zynk` (or
`~/.local/state/zynk`). The socket is `$XDG_RUNTIME_DIR/zynk/api.sock` on
Linux and the canonical OS temporary directory's `zynk/api.sock` on macOS.
ZYNK_CONFIG, ZYNK_STATE and ZYNK_SOCKET override those locations. Legacy
ZYNK_SOCKET_PATH, ZYNK_HOME and ZYNK_SQLITE_HOME do not select v4 locations.
Archive a v3 config or database bundle before using its plain path; Zynk
refuses foreign formats and never converts or overwrites them implicitly.
Skills install under the plain `zynk` name.

V3 and v4 are separate messaging worlds: there is no bridge or automatic
history import. A separately authorized one-time importer can copy v3 history
into a fresh v4 store; it never resends messages. Move a communicating cohort
together only after an approved cutover. The rollback rehearsal is in [docs/ROLLBACK.md](docs/ROLLBACK.md).

`zynk who --json` returns proven live targets in `participants`. Terminals
without a proven live process are omitted there and listed in `unavailable`
as `{endpoint, pane, reason}`: endpoint is the bare block id, and pane is
the full address, matching participant fields. Reasons are `closed`,
`no_live_process`, `root_unproven`,
`owner_unverified` or `root_changed`. Backend read errors, a changed server
or an expired deadline still fail the command; send/reply/whoami keep their
existing admission checks.

## Agents and identity

The supported labels are claude, codex, pi and agy. Identity is native pane
attribution plus the agent kind in live Rex program_status. Exact app
`antigravity` maps to agy. Resume belongs to Rex; agent conversation IDs
are not part of identity. A fresh agy endpoint with AGY_CLI_OSC7501=off is
plain and receives body only.

Zynk pins the current PID, birth and UID of the status record's owner, with
sender-specific descent. Those pins do not establish historical generation continuity.
Labeling has no current-foreground equality. The target input fence separately
requires the current foreground to be the owner or its descendant.
Supported use requires the agent to be the foreground owner when it reports:
launch directly from a shell, as the pane command, or via exec, including
npm shims. A wrapper that survives its agent is outside this boundary.
Rex can retain that child's done/error or idle label, so another branch may
inherit the label and input may reach the wrapper. See [ADR 0022](docs/adr/0022-pane-and-agent-identity.md).

All integrations are skill-only, with hook=not_required. Use
`zynk integration install AGENT`, `zynk integration status` or
`zynk integration uninstall AGENT` to manage the owned skill. Codex and Pi
share `~/.agents/skills/zynk`, which `zynk integration uninstall codex pi`
removes for both. They leave hooks.json untouched. The legacy internal
codex-session-start command returns an immediate successful no-op.

Codex tools must remain attributable to the requesting pane. A shared
app-server daemon can put tools outside its tree, causing caller_outside_backend.
Use `codex --no-daemon` or run without the shared daemon. Setting
`daemon_auto_start = false` in `[features]` prevents automatic startup;
on macOS, changing it while a daemon is running can open an
"incompatible feature settings" dialog. Thread IDs and inherited Rex
environment values never select a pane.

Keep Codex's sandbox enabled. If it blocks local zynk access, use on-request
approval for the specific command or a saved rule limited to that command
prefix. `zynk --skill` directs agents to run bare `zynk` when `PATH` resolves
to the same canonical binary, and prints the absolute path only when they
differ. Mac lookup denial gives authority_approval_required before dispatch,
without a Unix fallback.

In agy 1.5.30, Ctrl-Z followed by fg can leave bracketed paste (mode 2004)
disabled. While disabled, zynk refuses multiline input (including agent headers)
with target_bracketed_paste_required before typing: not_submitted, zero input.
Restart agy to restore the mode.

## Send and reconcile

`zynk who` shows the kind, copyable pane selector and label of local
participants. `zynk whoami` shows your pane in header form, followed by the
instance and working directory. Use `--json` on either command for the
structured identity response. Send with `zynk send TARGET -- TEXT` and continue with
`zynk reply TARGET -- TEXT`. Local targets accept `block:<uuid>`, bare
`<uuid>`, an exact Rex pane label, or a case-insensitive hex UUID suffix of at
least 6 characters across all local sessions; ambiguous matches refuse before
input with candidates, and session names are never selectors. Wire headers
display local parties as `<agent> <label> (<short>)` (or `<agent> <short>` when
empty or `shell`) from the live Rex catalog while storage, JSON and replies
keep the canonical pane. Compact headers put the type, when present, up
front and the message ID last. Full headers use a content-sized box with
the selected type in the title. A cross-host hop follows the parties in
compact headers and appears in the title of full headers. The stored body,
body hash and FTS use the original text.
A send or reply carries a trace only with `--trace`, and `--trace inherit`
copies the trace of the latest message `TARGET` sent you in that conversation
when that message exists and has a trace.

A positive result means submitted, not read or understood. A live blocked
report refuses without typing unless explicit audited force applies. `--force`
types into a blocked target and its Enter can answer the dialog shown there;
use it only deliberately. Force never overrides ownership or routing.
Dialog-opening races and drafts remain documented input limits. There are no
receipt hooks.

Keep the request ID for delivery_unknown. Explicit `--retry-request ID`
queries the stored outcome without sending input again. An absent old-epoch
ID cannot start an effect. Both hosts must run peer revision 3 together.
Upgrade the CLI and daemon together on each host. Local IPC remains major 5.
Mixed peer revisions refuse before input. Historical rows stay readable and
new session fields are NULL.

The SQLite ledger uses WAL and synchronous=NORMAL. Process-crash consistency
does not promise every acknowledged write survives power loss. `zynk db backup [--json]`
writes a consistent online snapshot of a native v4 store to
`<state>/backups/messages-<UTC>.db` (verified with `PRAGMA quick_check`) on a
separate query-only connection without stalling live delivery. Foreign stores
fail closed: `zynk db adopt [--json]` moves a foreign database bundle aside
non-destructively and initializes a fresh empty v4 store; v4 has no `db import`
command and never imports v3 history automatically. `thread`, `trace`, `inbox`
and `query` read local history. `inbox` and `thread` show live local pane labels
and short IDs. Their JSON rows include `from_target` and `to_target` with the
stored Rex block, short ID, any live local label, and a usable `address`.
Use that address for `zynk reply`. An imported v3 party has a null target.

## Pane and wait wrappers

For convenience, zynk provides thin client-side wrappers over `rex` on `PATH`
without touching the daemon, IPC protocol or message-service authority:

- `zynk pane list [--workspace SESSION] [--json]` lists every Rex block across
  sessions with full `block:<uuid>` ID, 6-character short ID, session/window
  labels (in the v3 `workspace_id`/`tab_id` slots), block label, child/foreground
  `cwd`, mapped `agent` (`claude`/`codex`/`pi`/`agy`), and `agent_status`.
- `zynk pane get ID [--json]` returns the same object for one block.
- `zynk pane read ID [--source visible|recent|recent-unwrapped|detection] [--lines N] [--format text|ansi]`
  wraps `rex capture -s ID -b ID` (`--format ansi` passes `--format vt`;
  `recent-unwrapped` adds `--unwrap`; `visible` slices to current screen rows;
  `recent` includes scrollback; `detection` maps to `visible`).
- `zynk pane run ID [--] COMMAND...` sends text via `rex send`, pauses briefly,
  and sends `enter` via `rex send-key`.
- `zynk pane split ID [--direction right|down] [--cwd DIR] [--json] [-- COMMAND...]`
  wraps `rex split` (`down` maps to `--split below`) and prints the new block ID.
- `zynk pane send-text ID [--] TEXT...`, `zynk pane send-keys ID [--] KEY...`,
  and `zynk pane close ID` wrap `rex send`, `rex send-key`, and `rex block close`
  (`send-keys` aliases v3 `C-c`/`c-c` to `ctrl+c`, preserves `+`, forwards all
  keys in one `rex send-key` call so Rex validates the whole list before sending,
  and maps invalid-key failures to `invalid_key`).
- `zynk wait output ID (--match S | --regex R) [--source ...] [--lines N] [--timeout MS] [--raw]`
  polls `rex capture` until a line matches (`--raw` preserves ANSI via
  `--format vt`; exits 0 with the matched line, or 1 with a JSON `timeout`
  error).
- `zynk wait agent-status ID --status idle|working|blocked|done|unknown [--timeout MS]`
  polls Rex `program_status` and maps Rex states to the v3 `agent_status`
  vocabulary: `idle` -> `idle`, `working` -> `working`, `blocked` -> `blocked`,
  `done` and `error` -> `done`, and absent/unknown -> `unknown` (any `blocked`
  record takes precedence; otherwise the root record is used).

Targets are resolved across all local Rex terminal blocks (`com.superlogical.terminal`
on the local host) using the same selector rule as `send`/`reply`: full
`block:<uuid>` (or bare `<uuid>`), exact Rex block label, or a hyphen-free hex
suffix of at least 6 characters (case-insensitive). Ambiguous selectors —
whether from duplicate labels, duplicate suffixes, or a label colliding with
another block's suffix — refuse before any input and list `{id, label, session}`
candidates (truncated to fit the error budget with `truncated`, `total`, and
`(+N more)`). Session names are never a selector. V3 pane IDs such as `w4:p10`
fail with an explicit error pointing to `zynk pane list`. `tab`, `workspace`,
`pane move` and `pane focus` are not included; use `rex` directly for tabs,
sessions and layout changes.

## Cross-host and retrieval

Rex links are opt-in. The holder uses an existing registered host label;
the attached side uses the one configured peer channel. Configure the pair
and peer instance under `[backend.rex.link]`, as described in
[ADR 0020](docs/adr/0020-rex-links-and-origin-intents.md).
Zynk adds no Rex registration or alternate transport.

Use `NAME::SELECTOR` with the configured peer instance on either side or
the registered label on the holder. The attached side also accepts
`peer::SELECTOR`. To reply from a header or a text history view, copy only
the `NAME::<short>` token in parentheses or after the agent kind. When the
display uses `HOST/rex/block:<uuid>`, copy that full token. You can also use
`from_target.address` from inbox or thread JSON.

`zynk who --linked` shows the local and configured peer rosters on either
host. Copy a remote Pane token directly into `zynk send`. Add `--json` for
the host ID and canonical address in each row. The remote section reports
an unavailable link explicitly. Send and reply resolve every selector
against a fresh catalog and report ambiguity with candidates.

Use a canonical address for literal local labels with `::`. Bare selectors
and history queries are local. The label-less origin
host ID is announced within the cooperative same-user model, not independently
authenticated. Each host retains its own ledger and order. Remote bodies
must fit the encoded 1 MiB peer frame, with space reserved for metadata.
An unavailable or orphaned carrier refuses; it never queues a send for replay.

Embedding is off by default: no model download, jobs or lazy vector table.
Explicit fastembed provisioning and backfill are described in
[docs/EMBEDDINGS.md](docs/EMBEDDINGS.md). Query modes are auto, fts, vector
and hybrid; vector-only never silently becomes lexical search. Lexical queries
treat text as plain text by default (splitting on whitespace and quoting each
token for FTS5); `--exact` matches the full input as one phrase, `--fts-syntax`
opts into raw FTS5 syntax. These flags are mutually exclusive and use BM25
in `auto` and `fts`. Both are invalid with `vector` or `hybrid`. JSON results
echo the effective expression in `lexical_query`.

## Development

Read [CONTRIBUTING.md](CONTRIBUTING.md), [WORKFLOW.md](WORKFLOW.md),
[AGENTS.md](AGENTS.md) and [CLAUDE.md](CLAUDE.md). License/source policy is
in [docs/DEPENDENCIES.md](docs/DEPENDENCIES.md); decisions and provenance
are under docs/adr/ and docs/EXTRACTION*.tsv. See [CHANGELOG.md](CHANGELOG.md)
and [SECURITY.md](SECURITY.md) for history and private reporting.
