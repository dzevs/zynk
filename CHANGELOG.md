# Changelog

## [Unreleased]

**Changed**

- Explicit Letta integration installation adds a quiet SessionStart hook and validated
  conversation/default-agent resume. Letta settings honor `LETTA_CONFIG_DIR`; `LETTA_HOME`
  remains state-only. No automatic installation, lifecycle or receipt authority is added.
- Updated bundled integrations are reported as outdated until explicitly reinstalled, on Linux too;
  no automatic installation or trust approval is performed.
- Default `zynk inbox` reads only the caller's stable terminal or complete, confirmed live-hook session
  in its namespace, retaining that scope through proven live handoff and cold resume, excluding
  unanchored legacy participants. Same-label helpers no longer see each other's messages by
  default; explicit `--agent NAME` retains the label-wide, database-only view.
  Saved intent and a session retained only against saved intent never broaden that default;
  reserved-native agents remain terminal-only even after cold resume. Identity displays,
  receipt admission and recorded participants are unchanged.
- Agent information adds optional `completion_seq` independently of whether a pane was viewed.
  Initial idle, startup permission prompts and session changes no longer appear as finished work;
  genuine completion keeps the existing panel, green +N, attention and notification behavior.
- New panes identify `TERM_PROGRAM` as zynk and clear inherited outer-terminal handles and agent
  nesting/session markers, including `CLAUDE_CODE_MESSAGING_TOKEN`. API credentials, locale,
  display and SSH policy remain intact; supported explicit launch overrides still precede the
  protected Zynk pane-identity injection.
- ADR 0017 specifies Darwin's caller-bound Mach transport with 1 MiB requests and 8 MiB replies.
  Oversized replies refuse with `response_too_large` and actual/limit byte counts, without truncation or
  Unix-authority fallback; mutating calls must establish the reply budget before applying changes.
  Linux, the Unix socket and other methods retain their current behavior and limits.
- Darwin live handoff requires both peers to support ADR 0017; M0a/M0b development servers cannot
  hand off across that boundary. Linux retains the version-2 handshake without the Darwin extension.
- On macOS, live-handoff `--import-exe` must name the zynk binary itself; wrappers are refused and the old server keeps serving.

**Fixed**

- Live handoff keeps a hookless pane's terminal-only inbox anchor when the imported PTY's
  original root process generation is still live. Missing or changed roots keep a fresh anchor;
  this grants no hook, session or receipt authority and does not reuse cold-restore anchors.
- Live handoff retains full-lifecycle hook status and its session-bound message when the
  same live process generation and pane tree can be revalidated. Unknown, changed or retired
  owners keep the conservative behavior; imported receipt identity still needs a fresh
  native process observation. Cold restores gain no hook authority.
- Interrupted pane exits preserve the preceding session layout, including an imported PTY
  whose child exit status is unavailable, before exit bookkeeping clears its managed name or
  resume intent. Later exits in the same burst cannot overwrite the first checkpoint;
  a newer user mutation or explicit close still wins. Session writers remain serialized.
  Failed checkpoints retain and retry the exact pre-removal snapshot and history rather than
  marking unsaved state as saved; retries back off from 250 ms to 30 s, logging the first
  failure and recovery without repeated error spam. Shutdown retries the retained job too.
  Automatic shell respawn clears dead live identity without cancelling that checkpoint through
  its save or focus bookkeeping. Managed readiness/timeout settlement, readiness reads and
  automatic resume fulfillment likewise preserve its retained job, retry and deadline.
- Failed session restores keep non-running panes with their saved directory, label and session
  intent instead of substituting HOME or deleting the layout. The pane and `pane.get` expose the
  restore cause; deferred failures stop automatic retries and grant no readiness or receipt authority.
- New pane-history snapshots carry an optional layout fingerprint. A tagged mismatch is ignored
  with a diagnostic instead of replaying history into another layout; legacy untagged history
  keeps its loading behavior. Session and history still use separate files, not a transaction.
- Prompt waits count dispatch time against the same observation budget and do not accept a
  status received after it expires. A proven submission remains submitted on wait failure;
  zero-budget waits still submit once, and no input is retried or receipt fabricated. Pending
  activity and a completed probe are checked before declaring the internal effect deadline stalled.
- Worktree list/open discovery runs on bounded background workers, including the existing-worktree
  picker. Typing stays responsive during slow Git queries; stale workspace results and cancelled
  dialogs cannot open or relabel a replacement workspace. An unrelated workspace's shell cd does
  not invalidate the source. Worker errors release their admission slot.
  Worktree open revalidates cwd-derived target matches off the app loop before changing
  membership, focus or labels, including a workspace newly entering the requested checkout.
- Refused plugin worker launches return a finished failed log without occupying a command slot.
  Output-reader launch failures close owned pipes and stop/reap only the owned ordinary command;
  startup bounds and successful background-child behavior are unchanged. An unwinding command
  worker also completes with failure and releases its slot.
- Worktree creation/removal reports a worker-launch failure through its existing completion
  path, releasing pending operations and returning the owned request even when the event queue is full.
  Worker panics use that same failure path; refused forced-removal launches leave terminals running.
- Refused background-check worker launches leave the server running and keep the existing
  check schedule, without a synchronous fallback or changes to update/manifest policy.
- Git refresh recovers from a refused worker launch or an unwinding worker panic, clearing
  in-flight state without dropping pending discovery. Failed work retries at the existing interval,
  even if the last app client disconnects. Clientless periodic refresh stays disabled; a full event
  queue cannot force synchronous Git work in the app loop.
- Integration config updates stage exact bytes in exclusively created `.zynk-config-*.tmp`
  files beside the resolved target, preserving owner, permissions, ACLs, xattrs and supported
  symlinks before atomic replacement. Failed writes keep the last-good file; unsupported targets
  and multiple hard links refuse before managed assets change. Cooperating config edits hold a
  stable private directory lease from read through publication/removal, including case aliases;
  one multi-file operation reuses its lease without a transient close that can release NFS
  backing locks, while independent contention refuses for retry.
  Absent multi-file co-targets, including dangling case-alias symlinks, refuse before config
  or asset publication. Droid also refuses overlapping current and legacy config roles instead
  of letting legacy cleanup remove its new hook.
  Original bytes and metadata are rechecked, but arbitrary external editors are not atomic
  compare-and-swap participants. Invalid lock metadata names the file and safe manual repair;
  unavailable filesystem locking explains the required filesystem support. No lock is automatically
  repaired or removed. A crash can leave an orphan
  temporary; no cleanup sweep or multi-file transaction is implied.
- Repeated Letta SessionStart reports can update that same running owner's new/resumed
  selector without changing receipt admission, principal fences or known-binary resume argv.
- OpenCode installs and registers its V2 TUI directory through `cli.json`, preserving existing
  options and comments. An absent `cli.json` stays absent for OpenCode's first-start migration;
  installation reports when a V2 start and reinstall are needed. Uninstall preserves a CLI config
  and its supported symlink even when empty, plus user settings, comments and other plugins.
- OpenCode V1/V2 full TUIs report their pane-local root and lifecycle, including child blockers,
  completion/interruption, late hydration and route changes. A directly attached V2 child keeps
  its own subtree boundary instead of claiming the absolute parent root. Returning home settles the previous
  selection to idle without overwriting a new selection. Shared servers and remote attachments
  do not claim the inherited pane; local `run` and Mini retain server hooks.
  V2 keeps working while any owned descendant runs, including after the root finishes,
  and bounds pending execution deltas without turning overflow into a false completion.
  Failed descendants settle without stranding the root as blocked; the selected root's
  own failure still blocks until its next execution. Idle or absent cache entries retire
  completed deltas instead of accumulating false uncertainty.
  A partial reconnect family cannot finish while a running orphan's ancestry is unresolved;
  idle history and proven foreign roots do not consume the bounded activity budget.
  Deleting the selected root or child retires its boundary and cancels queued reports even
  when the route still names it, without preventing a newly selected replacement.
  V1 also bounds its failed-hydration journal, preserving reply/delete fences and reporting
  unknown on overflow instead of replaying a snapshot over lost events.
- OpenCode recognizes existing TUI plugin registrations in `tui.json` or `tui.jsonc`, preserving
  their options without a shadow registration. Install validates both files before writing assets;
  uninstall cleans both, keeps unrelated preferences and reports errors from either file.
- OpenCode integration paths honor a nonempty `OPENCODE_CONFIG_DIR`, then `XDG_CONFIG_HOME`;
  Kilo honors `XDG_CONFIG_HOME`. Empty values are ignored; the default stays `~/.config`, and
  supplied paths remain literal. Install, status and uninstall share the root without moving old files.
- OpenCode's server plugin exposes the V1 `server` entrypoint alongside its legacy named export;
  the shared V2 server setup does not attribute another client's events to its inherited pane.
- Hermes configuration edits preserve supported inline and indentless plugin lists, quoting,
  comments, node properties and unrelated siblings. Uninstall removes only direct matching
  enabled entries and keeps empty sequences valid; repeated install/uninstall is idempotent.
- The Claude session hook ignores Cursor payloads and non-SessionStart events. Grok reports the
  session-start source while retaining its environment-session precedence and identity-only payload.
- Claude installation scopes SessionStart to native startup/resume/clear/compact/fork sources,
  preserving user hooks. Grok's `new` event can replace its own session, never another owner.
- OMP stays working across scheduled continuations and ignores nested OMP sessions. Older end
  events still settle normally, and existing retry, blocked-state and helper bounds remain.
- Muse and interactive Letta Code processes have bounded screen/process detection and per-agent
  sound settings. Batch Letta commands and incidental launcher names are not interactive agents;
  detection alone grants neither hook identity nor receipt authority.
- Pi detects bordered and plain working spinners; Copilot recognizes its live waiting-agent row.
  Cline and Kiro use current prompt/dialog controls, and Grok handles custom or absent OSC signals.
  Antigravity recognizes live dialogs and turn controls; background task counts alone are idle
  for Antigravity and Grok. Detection still grants no identity or receipt authority.
- Cline detection accepts its `.cline` native launcher and Node wrapper when the runtime comm
  is `MainThread`; unrelated arguments/eval text still cannot identify an agent.
- Codex screen detection handles live composers/sparkles, queued follow-ups, remapped interrupt
  controls, mention popups and both startup choosers. Stale controls stay non-authoritative, and
  the fork's known-agent Idle fallback and hook/PTY arbitration remain unchanged.
- Claude detection recognizes live turn/MCP summaries and named-session dialogs, and Bash approval
  options at every cursor position. Composer text cannot impersonate the working progress row;
  background shells alone remain idle and fork dialog freshness stays intact.
- Detection polls share immutable compiled regex rules until reload instead of cloning their
  search caches; existing readers remain valid while a new rule generation is published.
- Hermes detection recognizes both captured Python installer launcher forms, without treating helper
  modes or incidental Python source as an interactive agent or substituting a sibling's argv.
- The first agent acquisition retains only completed OSC title/progress observations at or after
  the selected process's pinned kernel birth, dropping a predecessor's retained evidence.
  Unknown process facts clear it; replacing or clearing an identified agent still drops old evidence.
- Letta's Linux SessionStart hook reports directly over the Unix socket without requiring a zynk
  executable. Darwin retains its bounded helper route, with no Unix-authority fallback.
- On macOS, complete input submissions that exceed the live canonical terminal's line capacity
  refuse before queueing, including delayed Enter. No partial text is written or truncated;
  Linux, raw-mode input and existing failed-attempt audit behavior remain unchanged.
- A failed partial worktree removal offers the existing explicit force-confirmation retry.
  Cancelling remains available; retries still refuse unrelated replacement directories.
- Manifest refresh activates checked, already-current on-disk rules when the in-memory cache is
  older, without reloading agents whose check failed or was not performed. Automatic catalog
  fetching remains disabled unless explicitly configured.
- Agent explain-file read errors use structured JSON; reporter options may precede the pane and
  use supported equals forms. Plugin-install options may precede the repository, session names
  after `--` remain literal, and numeric workspace aliases cannot exceed the workspace count.
  Invalid socket requests retain an unambiguous string request ID, as do subscription setup errors.
- Session deletion requires the exact directory-entry spelling before probing its socket or deleting;
  case-sensitive true absence remains idempotent, and running/default session refusals remain.
- Plugin panes default PWD to their chosen working directory in every placement. Explicit plugin
  PWD values, including an empty value, keep their existing precedence.
- Workspace Git status limits HEAD and loose-ref reads to 64 KiB. Empty, unreadable, oversized or
  broken loose refs are unavailable instead of falling back to an older same-name packed OID.
  A loose-ref directory counts as absent and permits the normal packed-ref fallback.
- API listeners retry accept errors with stop-aware 50 ms backoff. Failed transport-worker spawns
  clean only their owned startup or connection resources without a synchronous fallback, and a
  Unix connect timeout preserves the existing socket instead of treating it as stale.
- Attaching without a usable terminal refuses before autostart. Terminal loss detaches only that
  client instead of fabricating an 80x24 grid; transient zero-size samples retain the last grid and pending resize.
- Session saves sync temporary file contents before atomic replacement, then sync the parent
  directory. Failures before replacement keep the last-good file; a later directory-sync failure
  reports a durability error without claiming rollback. Existing session/history schemas and symlinks remain.
  Concurrent saves use exclusively created, caller-owned `.zynk-save-*.tmp` files beside the resolved
  target; a failed save never cleans another writer's temporary. A crash may leave an orphan temporary.
  After a visible session replacement, history save/clear is still attempted before the original
  session durability error is returned; pre-replacement failures still leave history untouched.
- Native clipboard helpers share a five-second read/write deadline across backends and image probes,
  with at most 250 ms for cleanup. Existing payload caps and OSC52 fallback remain; successful
  daemonizing Wayland selection owners stay alive.
- Darwin caller-bound requests validate Codex session hints from the pinned process, matching Linux.
- Darwin live handoff verifies the importer and descriptor channel before loaning authority custody,
  refuses readiness after a lost lease, and quiesces pending Mach requests without waiting on app dispatch.
- Darwin integration helpers fall back to `zynk` on PATH when the inherited executable path is gone.
- Fresh Darwin authority setup waits for orderly predecessor teardown within the existing five-second
  setup budget, so an immediate server stop/start does not permanently lose authority to that lease race.
- Agent acquisition retries a first unidentified foreground child across exec within its existing window;
  the initial pane-shell group and stable idle probe path remain unchanged.
- A failed plugin startup signals its process group before reaping the command. Startup output capture
  ends by the deadline even if a descendant holds a pipe; a successful startup does not signal the group.

**Removed**

- `zynk update` no longer special-cases Homebrew-managed installs. A binary under a Homebrew-style prefix now
  follows the same fail-closed update path as any other direct install; the Homebrew tap is retired under ADR
  0013.

## [3.2.0] — 2026-10-02

This release restores operator-selected 3.0.x presentation and interaction behavior on top of 3.1.0. Binary
protocol 20 and the socket API method and field shapes remain unchanged, as do persistence, session snapshots,
and handoff data. The complete F4 SendOutcome command roster is: `zynk agent send`, `zynk agent prompt`,
`zynk pane run`, `zynk pane send-text`, `zynk send`, `zynk reply`. All six serialize optional Codex-hint audit
metadata at `from.identity_verification`; its value is `verified` or `unverified`, and the member is omitted
without a Codex hint. It reports hint consistency only and grants no routing or receipt authority. The separate
reader surfaces expose top-level `identity_verification` on `zynk whoami --json` and implicit
`zynk inbox --json`. The existing JSON error envelope also gains three typed code values:
`shared_codex_daemon`, `duplicate_agent_session`, and `caller_identity_conflict`.

The source-derived delivery-status roster is: submitted: `zynk agent send`, `zynk agent prompt`,
`zynk pane run`, `zynk send`, `zynk reply`; drafted: `zynk pane send-text`. Submission proves atomic
dispatch, not receipt; the server-validated receipt event remains the only path to `received`.

**Added**

- `ui.agent_panel_scope = "current" | "all"` is effective again, with `all` as the default. Scope filters the
  expanded panel, collapsed rail, mobile switcher, navigation, and hit testing before agent-view filters and
  grouped, priority, or plugin sorting. It remains UI-only: `agent.list`, API topology, and global mobile counts
  stay complete. The header toggle persists the setting back to `[ui]`.
- `ui.agent_panel_header = "scope" | "sort" | "both"` controls the single control row in the fixed three-row
  expanded-panel header and defaults to the 3.0.x scope control. Active view labels remain visible status,
  narrow layouts abbreviate then drop sort/view before scope, and omitted controls have no click target. The
  default no longer shows the sort toggle; set this key to `"sort"` or `"both"` to keep that control visible.
- `[ui.sidebar.agents].group_gap` is independent of `row_gap` and defaults to 1. With the default agent
  `row_gap = 0`, this restores no gap within groups and one blank row before every later emitted group header.
- `ui.working_animation` defaults to true and restores the yellow sidebar pulse plus navigator/mobile braille
  spinner. Expanded agent rows, mobile switcher rows, and navigator rows also sweep a three-letter red band
  across the literal `working` label without changing its resting color, glyphs, or width. The server advances one
  visible frame per 128 ms only while App clients demand animation and uses a retained chrome path; detached
  and terminal-attach-only servers schedule none. Animation is active render work and can raise idle CPU, so
  set the key to false to use the static 3.1.0 marks and labels.
- Exact Alt+left-drag performs zynk-local selection in a pane even when its application captures mouse input.
  Exact Alt+click and Alt+double-click are also zynk-owned and do not reach that application; plain gestures
  keep the application's existing mouse-reporting behavior.
- `zynk agent wait --status S` is an alias of `--until S`. Either form can repeat with the same any-of status
  semantics; `agent prompt` does not gain the alias.
- The existing sidebar `git_status` token now prefixes ahead/behind counters with a green `+N` when `N` paths
  differ from `HEAD`. Staged, modified, deleted, and individual untracked files count; ignored paths do not.

**Changed**

- `[ui.sidebar.spaces].row_gap` now defaults to 1. Linked-worktree parents and indented members remain packed
  together under the 3.1.0 rule; one blank row follows the group's last member before the next top-level space,
  with no trailing gap. Users who did not set this key will see the new spacing.
- Group gaps follow every emitted header under every ordering. Priority-sort and plugin-sort users can therefore
  see a blank row before each re-emitted group header when an ordering interleaves groups.
- `ui.window_title` now defaults to empty, so zynk leaves the host terminal title alone. Set a template such as
  `{hostname}: {workspace}` to opt in; explicit API title overrides keep their existing behavior.
- A focused, terminal-active pane in a multi-pane layout uses heavy merged-border edges. Split geometry, labels,
  drag hit boxes, single-pane rendering, pane-gap behavior, and disabled borders remain unchanged.
- Wheel forwarding and left-button scrollbar actions over an unfocused pane focus it through runtime authority
  before acting. Accepted modifier-right-click passthrough instead delivers its Down bytes to the explicit pane
  first, then focuses it; rejected delivery leaves focus unchanged and opens the ordinary pane menu.
  Navigate-mode Tab and Shift-Tab cycle panes without leaving Navigate.
- Working-label shimmer now keeps each surface's existing resting foreground (including yellow working text and
  muted mobile/context labels) and uses a moving red band: two leading letters at full red and one trailing letter
  at a half blend. Its 128 ms cadence and `ui.working_animation` gate are unchanged.
- Dirty-path status uses the existing configured-token background refresh only. Each checkout runs at most one
  bounded query per 5 seconds. Success requires Git to exit and both output pipes to reach EOF inside 250 ms;
  failure cleanup signals the original process group before reaping the direct child, whose unreaped state keeps
  its PID/PGID reserved during that signal. Failures use a separate bounded cleanup grace, retain the last value
  (or hide it before the first success), and back off for 30 seconds. A process descendant retaining a pipe can
  no longer stall later Git refreshes.

**Fixed**

- Documentation correction for the released 3.1.0 input-queue bullet: The source-derived agent-prompt transport
  contract is: `zynk agent prompt` dispatches `agent.prompt`, which queues prompt text immediately and Enter
  300 ms later through one ordered PTY actor command; `zynk agent send`, `zynk pane run`, `zynk send`, and
  `zynk reply` dispatch `pane.send_input` as one validated encoded byte vector; `zynk pane send-text` dispatches
  `pane.send_text` without Enter.
- Safe flags from a manually launched official Claude or Codex process now survive normal shutdown and restart.
  Flags come only from the exact foreground process selected by leader-first or priority detection, so a
  same-name sibling cannot add or remove them. The most recent live launch wins over an older recorded command,
  Tier-B captures resume by the official command name rather than a vendor-internal path, and Pi retains safe
  Tier-A flags when its rewritten process title is not a faithful view of its launch.
- Protocol-version refusals from native `send`, `reply`, and caller-bound `inbox` now retain the typed F4
  `protocol_mismatch` with both versions instead of becoming a generic transport failure. Explicit
  `inbox --agent` remains database-only.
- Zynk-managed Codex 0.157.1+ launches and resumes with `--no-daemon`, preventing a shared managed daemon from
  reporting one session through another pane's inherited identity. Session reports through such a daemon,
  cross-pane duplicate authoritative sessions, and contradictory Codex session hints now fail closed with the
  additive typed errors named above. Cold snapshot restore preserves the layout but resumes neither owner of a
  duplicated session; live handoff preserves both imported runtimes while dropping both conflicting identity
  anchors. Managed-daemon detection also applies when the daemon itself is the pane-root process.
- Attached/local animation scheduling now commits Symbols-mode demand from the final composed frame after
  viewport clipping, truncation, and overlay z-order. Covered mobile headers and rows with neither a visible
  animated mark nor a full `working` label no longer keep the 128 ms timer active; visible marks and labels do.
- The bundled root skill now stays numerically pinned to binary protocol 20.

## [3.1.0] — 2026-09-25

The **herdr v0.7.1 port** (36 upstream changes re-applied on top of the Zynk identity — see
`docs/zynk/fork-patch-ledger.md`, *v0.7.1 PORT LEDGER*), subsequent Linux-only port work, and a hardened
single public repo. The binary client input protocol advances to 20; existing JSON socket method IDs,
protocol-ID fields, and the delivery/receipt matrix are unchanged. Two documented config keys are
removed (see **Changed** and **Removed**), and zynk now builds for Linux x86_64 only.

**Added**

- First-class agent automation now includes raw `agent send-keys`, typed multi-state `agent wait`, bounded
  prompt waiting, readiness-gated prompt submission, Copilot focus, supported-shell startup waits, and clear
  blocked/working refusal codes. Raw keys create no message row; prompt wait failures preserve the one durable
  submission and must not be resubmitted.
- Plugins now share one private global registry across named sessions. Local links work without a running
  server; manifest commands preserve argv and resolve relative programs from the plugin root. Linux startup
  hooks run once per server process with bounded, isolated failures, and typed agent views can filter/sort the
  displayed agent list without changing identity, receipts, global counts, or underlying state.
- `zynk --skill` prints the bundled root agent skill. Commands that need a local server now report one typed
  `server_not_running` diagnostic with startup guidance, without masking protocol or API errors. Codex
  trust-directory prompts are recognized as Blocked observations through manifest engine version 3.
- The desktop tab bar can render bounded right-side zoom, hostname, datetime, text, and command status entries.
  Status commands run outside rendering with bounded output, interval, timeout, and process-group cancellation.
  Headless servers also accept startup-only `server.headless_cols` and `server.headless_rows` dimensions.
- Direct pane-resize and move-tab keybindings are available as typed actions. Sidebar token occurrences may
  add `fg`, `bold`, and `dim` styles without changing plain-token demand, metadata, or selection semantics.
- Managed-agent launch and prompt automation. `agent start` reserves a name while Pending, launches
  into an existing supported shell, and waits for interactive readiness; `agent prompt` persists the
  resolved Party, enforces terminal and foreground readiness, submits once, and can optionally wait
  without resubmitting after a wait failure. Wait failures preserve the submitted `message_id` and
  exit 3. Protocol 19 temporarily spans the incompatible old and new `agent.start` request shapes;
  old-shape requests are refused rather than launched.
- Modal terminal popups for plugin panes and custom commands, with cell/percent
  dimensions and `zynk popup close`. Popups leave tiled pane identities and layout
  unchanged, receive terminal input including Escape, and close on process exit
  or explicit request. They are not persisted or restored by live handoff.
  App-surface graphics are hidden while a popup is open without cancelling streams;
  accepted frames keep replacing the latest stored layer for reveal after close.
- CLI operational requests and agent subscriptions check the server protocol
  before connecting. Ordinary mismatches report one `protocol_mismatch` error;
  native delivery commands retain their F4 `transport_failed` contract. Direct
  status, stop and explicit live handoff remain recovery routes. The check and
  operation are separate connections, with no automatic retry or version lock.
- Experimental pane graphics socket methods: `pane.graphics.set`, `.clear`,
  `.info`, and `.stream`, with App-local stream ownership and retained graphics
  updates that respect full-render priority and writer backpressure. The existing
  default-off `experimental.kitty_graphics` opt-in now also admits API uploads.
  Public decoded payloads are capped at 512 KiB and raw stream bodies at 16 MiB;
  there is no aggregate memory quota or connection cap. Layers and streams do not
  survive restart or live handoff. See README for framing, conflicts, cell hints,
  and the resource limitation. Native message receipts are unchanged; the binary client protocol is 20.
- Direct pane-frame delivery now sends validated regular-file RGBA frames to an eligible local app client,
  with one active owner, bounded queueing, explicit retirement, response matching, and high-DPI cell scaling.
  Static/API graphics keep their canonical RGBA bounds and fallback acknowledgement path. The feature remains
  experimental, default-off, and subject to the existing aggregate resource limitation.
- Expanded sidebar token rows and canonical per-agent overrides, using pane or
  workspace metadata and optional raw/stripped terminal titles. Plain layouts
  accept at most 16 rows of 16 tokens; explicit empty overrides do not fall back.
  Drawing, content-line clicks, scrolling and follow share resolved heights and
  configured gaps. Group identity, status glyphs and active backgrounds remain;
  final agent state text is right aligned. Collapsed/mobile rendering is unchanged.
  Title synchronization remains unconditional, with configured-title redraw
  consumers in both loops. Periodic Git detail demand follows builtin space tokens.
  Styled token tables retain the same demand and occurrence semantics; malformed rows invalidate the UI
  section under the existing startup and partial-reload policy.
- Expanded sidebar agents and spaces accept reloadable `row_gap` values from 0
  through 65535, both defaulting to zero. Workspace parents and indented children
  stay packed; agent gaps apply within and between groups. No single value restores
  both old agent spacing rules. Final content rows need no trailing gap to fit.
  Collapsed/mobile layouts are unchanged; malformed gap
  values now invalidate the UI section instead of being ignored.
- Pane/agent info exposes read-only raw and stripped OSC terminal-title observations,
  independently of reported presentation and agent detection. Stripping handles the
  supported braille, star and quarter-circle activity frames. Semantic title changes
  advance the info revision and emit `pane.updated`; spinner-only changes retain the
  latest raw title without that increment or event. Cold restore drops observations;
  live handoff retains them and may emit initialization events on first synchronization
  for nonempty stripped titles. Revisions are not transferred. Configured sidebar
  rendering is described above; no lossless title-frame stream or content-revision
  implementation is added.
- `pane.report_metadata` and `zynk pane report-metadata` accept bounded display-only
  token patches, exposed by pane/agent reads and `pane.updated` subscriptions.
  Value or TTL changes and expiry emit full snapshots; true no-ops do not.
  Pane admission fences survive live handoff but reset on cold restore; values
  remain ephemeral. Clearing, expiry and respawn do not release source slots.
  Configured sidebar rows can display these values as explicit custom tokens.
- `workspace.report_metadata` and `zynk workspace report-metadata` accept bounded,
  display-only token patches with per-source sequences and optional expiry.
  Workspace reads expose tokens; `workspace.metadata_updated` subscriptions report
  full snapshots after changes and expiry, without plugin hooks or receipt authority.
  Values and sequence slots reset on restart or handoff. Configured space rows can
  display these values; pane reporting is described above.
- `zynk config check` prints full local configuration diagnostics without a
  running server or config writes. It exits 0 for valid or missing config,
  1 for diagnostics, and 2 for unsupported arguments; no JSON mode is provided.
  Startup validation now reports inverted sidebar width bounds, as reload does.
- Pane reads expose optional scroll offset, maximum offset, and viewport rows.
  The `pane.scroll_changed` subscription reports subsequent sampled changes;
  seed from `pane.get`, because it sends no initial event or lossless replay.
- Remote interactive clients can transfer a local image path received as one
  bracketed paste, including quoted or backslash-escaped paths. PNG, JPEG, GIF,
  WebP, and BMP files must match their signatures and fit within 16 MiB;
  rejected input is forwarded unchanged. Ordinary typed paths are not reassembled.
- `zynk api snapshot` prints the complete live `session.snapshot` JSON response.
  Agent projections remain observations, not authenticated identity or receipt
  evidence; the command takes no arguments and needs a running server.
- The `layout.updated` socket subscription reports layout snapshots after pane,
  layout, workspace/tab creation, and plugin-pane changes. It is not a plugin
  hook or a lossless redraw stream; reconnecting consumers should refresh with
  `session.snapshot` rather than rely on retained event history.
- `events.wait` now handles pane agent-status matches at the socket layer with
  server-owned timeouts. `wait agent-status` uses it without changing its event
  JSON output; the fork's `agent wait` now accepts Idle, Done, or Blocked. These status
  projections remain observations, not identity or delivery-receipt authority.
- `pane split --current` now selects the calling pane through `ZYNK_PANE_ID`,
  independently of UI focus. Omitted targets and unusable caller values keep
  focus fallback; explicit targets retain argument-order precedence.
- `zynk completion` (alias `completions`) generates static scripts for Bash,
  Elvish, Fish, PowerShell, and Zsh without a server, database, or file installation.
- `zynk api schema` describes the socket API offline. `--json` prints its schema
  and `--output PATH` writes it to an explicit file, including fork-owned receipt
  methods without opening a server, configuration directory, or conversation DB.
- The read-only `session.snapshot` socket method returns all workspace, tab,
  pane, layout, and agent projections together with current focus and version
  metadata. Agent projections are observations, not authenticated identity or
  delivery-receipt evidence.
- `zynk terminal session observe <target>` streams read-only terminal frames as
  NDJSON, while `terminal session control` adds an explicit single-controller
  stream with input, resize, scroll, release, and takeover commands. Observers
  never inherit write ownership when a controller disconnects.
- Agent-panel ordering: `ui.agent_panel_sort = "spaces"` (default) or `"priority"`. Priority keeps Zynk's
  blocked > working > done ranking.
- Optional host light/dark theme switching: `theme.auto_switch = true` (default **off**) with
  `theme.dark_name` / `theme.light_name`.
- Independent sidebar color overrides: `theme.custom.sidebar_bg`, `active_row_bg`, and
  `selection_bg`. The sidebar background stays unset by default; active and Navigate rows have
  separate colors.
- `ui.pane_borders` / `ui.pane_gaps` for pane chrome.
- `ui.tab_bar_position = "bottom"` places desktop tabs below the panes.
- `ui.pane_scrollbars = false` hides pane scrollbars and reclaims their column;
  `ui.pane_outer_borders = false` keeps internal splitters without an outside frame.
- `ui.status_indicators = "symbols"` uses distinct static status glyphs. The default
  `"dots"` retains the fork's existing surface-specific marks. The Indicators
  settings tab applies and persists this choice.
- `update.version_check` / `update.manifest_check` toggles. They only *disable* checks; self-update stays
  unavailable (no update-manifest hosting yet).
- Linux: `ZYNK_AGENT` environment hints identify agents running inside wrapped foreground processes.

**Changed**

- `agent prompt` now queues text and a 300 ms delayed Enter as one ordered PTY actor command, so later input
  cannot overtake submission. GitHub Copilot receives focus before the prompt text on the same command.
- `pane.send_input`, `agent send`, and `pane run` now enqueue one encoded byte vector after validating all keys.
  Empty text with no keys is one empty queue item rather than no item. `agent prompt` instead queues prompt text
  immediately and Enter 300 ms later through one ordered PTY actor command, so later input cannot overtake Enter.
- Migration 0005 adds `agent.prompt` to delivery-event proof provenance by rebuilding the constrained
  table and copying all existing row columns verbatim. Older binaries typed-refuse the newer database
  lineage; rollback requires a compatible binary or operator-owned recovery.
- Nonempty pane token reports use strict source/TTL rules and 16-request-key,
  32-stored-key and 32-sequenced-token-source limits. Absent or empty tokens
  retain legacy presentation admission. Previously ignored token fields are
  now interpreted, so malformed values can be refused and mixed reports may
  require source/TTL migration. Token changes now advance the existing pane/agent
  info revision; pane/agent read-result revisions remain zero. This counter is
  not a content revision and does not persist across restart or handoff.
- Initial API request reads share explicit Unix polling helpers, preserving
  existing framing, size, timeout, and error behavior.
- Config banners now show the file basename, an optional TOML location, and
  `zynk config check` instead of four warning excerpts plus an overflow count.
  Desktop banners use the full frame; mobile banners keep the header clear.
  Full diagnostics and partial-reload behavior remain available.
- Follow-policy terminal creation prefers the source pane's foreground process-group
  leader CWD, with runtime and cached CWD fallbacks. Explicit CWDs and other policies
  keep precedence; public CWD reporting can still show a nonleader group member.
- CLI workspace, tab, worktree, and pane-placement requests share typed internal adapters;
  argument parsing, target selection, JSON responses, and exit statuses are unchanged.
- The socket API adds `workspace.move_block` for atomic block reordering. It returns the complete workspace
  list and emits `workspace.reordered` only when the order changes, with the moved IDs, optional anchor, and
  resulting order.
- New workspaces follow the source workspace's focused-pane CWD instead of its
  first-tab root. A named-workspace prompt rechecks that source's current focus
  on confirmation, even after workspace focus or ordering changes.
- Remote restart checks now recognize detached-daemon support. Older servers
  without that capability trigger a restart recommendation even when version
  and protocol match; existing stop, handoff, and install confirmation gates remain.
- Remote attach now reuses one managed SSH connection by default, preserves SSH authentication causes,
  discovers package-managed and canonical mise installs, uses portable atomic helper replacement, falls back
  to `sh` for path discovery, and restores accepted bridge streams to blocking mode before forwarding.
- Binary client protocol 20 carries the complete protocol-19 automation surface plus Kitty key event identity,
  report-all state, pane-originated bells, pixel mouse input, direct graphics transfer state, and window-title
  synchronization. Clients and servers must use the same protocol version; protocol-19 peers fail before
  executing protocol-20 operations.
- `pane read` and `wait output` accept reordered value options and `--flag=value`. Pane queries using
  `--current` bind to the authenticated caller pane rather than UI focus. Worktree commands no longer
  advertise the redundant `--json` flag but continue accepting it as a compatibility no-op.
- `ui.window_title` defaults to `{hostname}: {workspace}` and accepts `{workspace}`, `{tab}`, `{pane}`, and
  `{terminal_title}` tokens. An empty value disables server-managed outer titles. API overrides survive live
  handoff and remain dominant until cleared; unsafe control terminators are removed before host output.
- The Experiments tab is removed from Settings. Pane history remains available
  through `experimental.pane_history` in the config file; Header settings remain.
- `ui.agent_panel_scope` no longer controls filtering; the agent panel shows all workspaces.
  `ui.agent_panel_sort` controls ordering only and does not restore current-workspace filtering. Historical
  `current` and `all` values remain accepted and ignored as compatibility no-ops without a startup diagnostic;
  other values remain invalid.
- Custom keys and prefixes now **displace** conflicting default bindings instead of being rejected; a config
  reload keeps the valid subset of bindings.
- The raw image-paste shortcut is remote-only: `keys.remote_image_paste` (default `ctrl+v`; empty disables).
- **Linux x86_64 only** ([ADR 0013](docs/zynk/decisions/0013-linux-only-platform-scope.md)): zynk builds for
  `x86_64-unknown-linux-gnu`; every other target fails at compile time with a message naming that ADR — the
  build script skips the native library there, so that message is what the build reports. There are
  no platform tiers, no optional targets and no release artifacts to verify — distribution is source only, from
  this repository or crates.io. CI is one Ubuntu `just check` (which now includes the maintenance unittests).
- `NOTICE` now records that upstream relicensed from AGPL-3.0-or-later to Apache-2.0 (upstream commit
  `cd5ea1be`), and the repository ships that Apache-2.0 text as `LICENSE-APACHE-2.0.upstream`. zynk's own
  license is unchanged: AGPL-3.0-or-later, as recorded in `LICENSE`. `CONTRIBUTING.md` and `README.md` now tell
  that same story — they no longer say zynk carries the same license as the upstream project, and they name
  both provenance licenses and where each text lives.

**Fixed**

- Pane and agent reads now report explicit truncation metadata. Idle alternate-screen reads use server-owned
  history observation without changing conversation or delivery-event state, and retain separate content and
  event sequence semantics.
- Linux host input preserves lone Escape boundaries, parses default mouse reports without leaking partial
  bytes, and keeps Kitty printable press/repeat/release identity through pane encoding. Report-all mode is
  forwarded with scalar terminal-state reads rather than aggregate snapshots.
- Workspace hierarchy/reordering, last-tab close, and per-pane right-click routing now use typed state and
  caller/pane ownership. Closing a workspace's final tab closes that workspace; right-click routing can be set
  to `zynk` or `pane` per pane without bypassing input admission.
- Pane-originated bells reach only the active client. Transient terminal resizes repaint, contiguous ANSI diffs
  batch safe writes, and local/remote hangup, server EOF, and broken CLI output pipes restore or exit cleanly.
- Non-UTF-8 process arguments now produce a bounded usage diagnostic instead of panicking.
- Linux foreground-process-group probes use an invalidated cache, sound and status subprocesses have bounded
  lifetime, WSL defaults to a drawn host cursor, and host palette queries are skipped under WSL. Unknown theme
  names are diagnosed while reload retains the previous live palette.
- Pane graphics stream reads skip mode reset on terminal no-data completion.
  Successful reads still reset their mode; a read error remains the reported
  error if the reset attempt also fails. Linux setup errors remain visible.
- `events.wait` returns `pane_not_found` when a stable agent-status poll finds
  the target gone, using the original wait request ID. Other polling errors
  continue waiting; setup errors still refuse immediately. Subscription setup
  now preserves the decoded application error instead of misdecoding it as pane data.
- Incomplete full SGR mouse prefixes get a 150-ms first reassembly poll under
  active client mouse capture, and in the legacy reader. Timed-out full prefixes
  use a prefix-inclusive 128-byte drain budget; uninspected surplus is retained.
  A further quiet flush ends mouse-tail discard for both prefix origins, so a
  tail arriving after that reset is ordinary input. These are polling policies,
  not a guarantee about terminal scheduling or end-to-end latency.
- Successful live handoff waits for its socket response write attempt before
  setting the old server's final exit flags. Completion, writer disconnection,
  or the six-second receive timeout permits shutdown; this is not proof that
  the caller read the response or received a native message.
- API-driven tab renames refresh label widths and click targets immediately,
  including inactive tabs in the active workspace, without changing focus.
- Explicit pane or agent API focus clears unseen attention even for an already
  focused target. Every unseen pane in that tab becomes seen, so an idle sibling
  stops reporting `done` even if it was not displayed; this is not viewing or
  message-receipt evidence.
- `zynk server stop` and named `session stop` wait for both selected API and
  client sockets to become unreachable before reporting success. A stop ACK
  alone no longer permits an immediate restart to race the old listeners.
- Local clients no longer read clipboard images for empty bracketed paste.
  Remote clients keep this bridge even when the raw image-paste shortcut is disabled.
- Interactive terminal clients clear inherited mouse-reporting modes on setup,
  transitions, and cleanup. Delayed SGR mouse tails no longer leak into pane
  input; ordinary keys and bracketed paste retain their existing handling.
  Active mouse capture uses a longer Escape-sequence reassembly poll window.
- Client stream EOF and I/O failures are reported as connection loss, while
  malformed and oversized protocol frames remain protocol errors.
- New tabs and new-tab layouts follow the focused pane's cached working
  directory when no runtime CWD is available, respecting the target workspace.
- Normal server launches and live-handoff replacements create a separate POSIX
  session, avoiding the launching terminal's session hangup. Remote connection
  loss includes a reattach hint without promising that every pane survived.
- High-rate output from hidden panes now coalesces redundant wakeups, while a
  pane visible to the app or a direct terminal stream still wakes pending work.
  Terminal input-mode checks also avoid formatting scrollback for scalar state.
- Large terminal ANSI redraws now stay below the normal transport limit by
  reusing style state and safe contiguous cursor advances.
- Server stop requests bypass API and pane backlogs, reject new client work,
  and complete bounded shutdown cleanup without creating delivery events.
- Read-only terminal observers and already-disconnected clients can no longer
  route input or stage orphaned clipboard-image files through the server.
- Halfwidth Katakana with voiced or semi-voiced marks renders as one wide
  grapheme without overwriting its trailing cell in full or incremental frames.
- Background client rendering no longer resets the foreground client's
  workspace, agent-panel, tab, or mobile-switcher scroll position.
- Headless servers resume restored agent sessions after a bounded host-theme
  wait even when no foreground client has attached yet.
- Host focus, resize, and handoff repaints preserve uploaded Kitty graphics
  instead of clearing the terminal surface before redrawing text.
- Oversized bracketed text pastes are rejected with a client-local notification
  without disconnecting the client; malformed or non-paste oversized input
  remains a fail-closed protocol violation.
- A handled URL click retains ownership across host focus loss and cannot consume another
  client's mouse gesture. Disconnect clears only that client's pending click and held keys.
- Remote VS Code terminals prefer OSC 52 clipboard writes. When graphics are enabled and the
  host does not report pixel dimensions through the terminal ioctl, the client queries cell size
  and updates its resize geometry; split replies cannot leak into pane input.
- Page Up/Page Down scroll pane history at zsh/REPL prompts using application-cursor mode with
  bracketed paste. Primary-screen pagers, alternate-screen apps and mouse-reporting apps retain
  their own page keys.
- Held-key repeats and releases stay with the pane that received the press, even after focus changes
  or a move between workspaces. Client focus loss, disconnect, and terminal shutdown release that
  source's held keys. Clipboard shortcuts suppress only their own client's key lifecycle; explicit
  text commits bypass keybindings and structured input limits include expanded repeats and payloads.
- Alternate-screen applications reclaim the scrollbar column, restoring it on exit.
- A bottom mode bar does not activate the tabs underneath it. Background pane
  restoration honors the scrollbar setting when choosing its initial size.
- Sidebar worktree groups stay packed, two-digit workspace positions retain their status mark,
  and the collapsed agent list highlights only the focused pane. Active rows remain visible under
  the Navigate cursor when its selection background follows the terminal.
- Tab labels are centered by display width. Rename and new-worktree inputs position the host
  cursor at a blank caret cell, including wide text and overflowing names, so IME composition stays
  inside the input field.
- Kitty CSI-u associated IME text is preserved as generated text, including multicodepoint
  compositions, and bypasses key encoding and bindings.
- Tab and workspace clicks retain ownership per input source when terminal drag reports stray
  coordinates; chrome reordering requires a real drop target and disconnect clears only its source.
- Ctrl-click URL opener processes are retained and reaped alongside detached custom commands,
  including failed opener processes.
- Live handoff keeps imported hook identity provisional until the new detector
  observes that owner's process running. An exit after snapshot capture cannot
  leave a dead session receipt-capable; a still-running session needs no new hook report.
- Build provenance no longer treats a failed Git status query as a clean checkout.
  A failed query emits no source attestation, which remote custody refuses.
- Concurrent database initialization rechecks temporary orphan sidecars under the
  existing init lock. A sidecar link or a surviving orphan remains a refusal.
- Remote attach binds executable validation and execution to an open file on the
  remote host, including bridge startup and live handoff. Replacing an install
  pathname cannot redirect the checked execution. Linux remote hosts require
  `sha256sum` and executable procfs access; see `DEVELOPMENT.md` for the trust boundary.
- Vendoring: source archives are validated before extraction, including on interpreters without tarfile
  filters. Link traversal is refused, and a failed staged replacement preserves the previous vendor tree.
- Startup: two zynk processes opening a fresh shared database at the same time (for example two named-session
  servers) no longer make the second one fail closed with a false "foreign database" error — first-time
  initialization is serialized across processes, and a database that holds only an empty migration ledger is
  treated as new. A database is recognized as zynk's own by its recorded migration lineage (versions and
  checksums), never by table names alone; any other non-empty database — whatever its objects are named — fails
  closed and its existing data bytes are left unmodified (inspecting a WAL-mode database may create the usual
  SQLite `-shm`/empty `-wal` sidecars; see ADR 0011). A server that cannot initialize or migrate its database
  now exits with the error — printed and written to its server log — instead of starting without persistence.
  The guard inspects and writes on one pinned connection (a symlink flip or rename under it cannot redirect
  the writes), creates a new database only after the init lock is held, refuses to initialize over a
  nonempty `-wal`/`-journal` left beside a missing database, counts `sqlite_*`-named user tables, reports a
  database migrated by a newer zynk as *newer* (never "ready") and refuses to open it, refuses a database
  whose rollback journal looks hot (a crashed writer) instead of rolling it back, resolves a symlinked
  database path the way SQLite does so its guards and lock apply to the file actually opened, and escapes
  control characters in the schema names and paths it prints. The Unix live-handoff replacement runs the same
  pre-flight before serving (a failure rolls back to the old server) without orphan-message recovery; the old
  server pauses its DB workers before withdrawing any service (a worker busy for longer than
  `ZYNK_HANDOFF_WORKER_IDLE_MS`, default 10 s, fails the update quickly and cleanly) and the replacement
  takes the workers over only after "committed" — so receipts keep working after a handoff, an in-flight send
  is never marked failed by it, and no embedding job runs twice.
- Several zynk servers sharing one database (named sessions, a live update) no longer trip over each other:
  an embedding job is claimed atomically and owned by that claim — a job another server is running inside its
  10-minute lease is not re-run, and a worker that stalled past the lease can neither complete nor fail the
  job its successor owns (nor write a vector under it); start-up recovery of messages that never got a delivery
  event fails only those older than five minutes, exactly once even when several servers start together, so a
  peer server's in-flight send is never marked failed by another server starting; and a receipt is accepted
  only from the participant the message was addressed to (its full hook session — source, kind and value,
  reported for that same agent — which survives pane-id churn, restarts and live updates; its terminal when
  the hook reported no session of its own), never from another pane that merely carries the same agent label
  or a session another agent persisted on it, and never by the sender of a self-addressed message, whatever
  pane it now occupies.
- `zynk db adopt` / `zynk db backup` relocate the **complete SQLite bundle** (main file plus any `-journal`,
  `-wal`, `-shm`, a dangling sidecar link included) into one backup **directory**, `<db>.wrapper-backup-N/`,
  reserved with a single atomic `mkdir`; a leftover journal no longer strands the native path, nothing at an
  existing slot name is ever touched, each member moves in one atomic no-replace step (Linux
  `renameat2(RENAME_NOREPLACE)`; where no atomic no-replace move exists the command refuses instead of
  copying), a backup that gained
  an entry that is not a bundle member is refused and rolled back, a blocked rollback is reported naming the
  members left under the slot, a symlinked database path is relocated where SQLite would open it (the link
  stays), and `adopt` never touches the ambient `~/.zynk/zynk-v2` database when the native path was selected
  explicitly. A sidecar that is a symbolic link is refused at startup instead of being opened through. They also move aside what the startup guards refuse to open (a rollback journal that looks hot, orphan
  sidecars beside a missing database) — the remedy those refusals name. Output from every `zynk db` command
  escapes control and Unicode format/bidi characters in names and paths.
- Sessions: OMP resumes in the same pane after a restart with root-only hook state; lifecycle hook generations
  re-anchor; root-agent restore ownership is protected; Pi/OMP agents are released on shutdown.
- Plugins: workspace/tab/pane lifecycle events also fire for panes created from the UI.
- Worktrees: `worktree.create` / `worktree.remove` run their Git work in the background — the UI and server
  stay responsive and the requesting client still receives the final response; duplicate/stale operations are
  guarded; forced removal recovers leftover checkouts; creating a worktree checks out an existing branch.
- Removing a linked worktree focuses its surviving parent workspace in the same worktree group,
  rather than an adjacent sibling or the previously active workspace. Without a parent, normal
  close-selection behavior remains unchanged.
- Terminal/render: wide-character cells in pane text, border intersections use the active pane color, Kitty
  file/temp/shared-memory image media, split host-color replies, duplicate release-key input, focus after
  temporary pane commands.
- Kitty graphics: replacing one pane image no longer makes a second image drawn in the same frame vanish. The
  image a source moved away from is now freed only once nothing else on screen still references it.
- Agents/remote: Devin hook on Python 3.9; Copilot `ask_user` accept prompt detected; OpenCode hook scoped to
  the root agent and adopting new sessions; the idle client writer blocks instead of busy-polling; remote
  handshakes get a 60 s budget (local stays 5 s).
- Self-update messages now say accurately that self-update is unavailable; the updater remains fail-closed.
- Claude Code 2.1.228 and newer spin with half-circle frames in the terminal title; a working Claude was
  detected as idle. The title rule now recognizes those frames. Because Claude keeps that busy title while an
  approval, permission or selection dialog waits for you, a *current* dialog outranks the retained title
  (blocked, not working). A dialog is current when its hint footer is the last logical line on screen, or the
  line directly above a closing box border that ends the screen — nothing else admits an earlier footer.
  *Logical* means soft wraps are joined first, so a pane too narrow to hold the footer on one row (below
  roughly 48 columns) still reports blocked instead of hiding the approval as working. One line of output
  printed below the footer already ends the match and the busy title wins again.
- An agent whose integration reports only its session identity (Hermes) keeps that identity. Its pane still
  shows the session the integration reported, and it can record receipt of a message addressed to it, while
  its status stays screen-detected. A pane carrying a merely detected agent still cannot record a receipt.
- Captured process exits fence receipts even while the event queue is full, and remain effective across a
  live handoff before the queued event is handled. Fresh process observations confirm a restarted hook
  owner without overriding the lifecycle status reported by its integration.
- That reported identity is also retired for good when the agent ends. After the integration releases the
  pane, clears it, or its process exits, a late hook callback can no longer restore the receipt authority of
  the finished session; a genuinely new session, or a freshly observed process, anchors the pane again.
- Resuming that finished session anchors the pane again too, because an agent that resumes keeps its session
  id. The integration's own resume report is accepted once the agent's process has been seen running again;
  a resume with nothing observed since, or any ordinary late callback, still cannot revive the session.
- A process seen running is only evidence while it is still running: if it is then seen ending, a resume
  arriving afterwards waits for the agent to be observed running again, as it did before.
- Observations that arrive out of order are judged against the last ending seen, not merely against the
  newest evidence held: a report of the agent running that was taken before that ending no longer revives it.
- Those comparisons use when each observation was **taken**, not when zynk got round to handling it. A report
  of the agent running that was taken after its ending revives the session even when a busy moment makes both
  arrive together; one taken before that ending, or at the very same instant, still cannot — and an ending
  seen while the identity was still being retired is now remembered rather than lost.
- Releasing or clearing a pane is such an ending too, even though it observes no process of its own: once the
  integration reports a different session, a resume of the released one still waits for the agent to be seen
  running again. A report of the agent running that was taken before that release, or at the very same
  instant, no longer revives the released session, and each further release moves the line forward.

**Removed**

- Dedicated pane `custom_status` / `clear_custom_status` fields and their CLI flags,
  including legacy hook fallback, mobile/navigator suffixes and switcher priority.
  JSON info and agent-status events omit the retired member. JSON requests ignore
  retired keys under the existing unknown-field policy: retired-only metadata
  reports fail with `invalid_metadata_request`, while otherwise valid mixed reports
  apply surviving fields and retain the contentless `ok` response without an ignored-key
  signal. CLI flags are rejected as unknown arguments before a socket request.
  Use explicit pane tokens such as `--token task=reviewing` and configured desktop
  `$task` rows; no alias or automatic value migration is provided. Binary client-frame
  protocol version 19 is unchanged. See the README migration section.
- **macOS and Windows support** ([ADR 0013](docs/zynk/decisions/0013-linux-only-platform-scope.md)): the
  platform implementations, the Windows PTY / named-pipe IPC / console input paths, the darwin archive-rewrite
  path in `build.rs`, the platform-only dependencies and the non-Linux CI targets. A build for any other target
  now stops at a compile error instead of producing a binary.
- The Nix flake and package, and distribution through a package manager. zynk is source only: this repository
  or crates.io. The prebuilt release binaries, `RELEASE_MANIFEST.txt` and `SHA256SUMS` flow are gone with them.
- The multi-target release workflows (`release-dryrun.yml`, `build-artifacts-manual.yml`, `nix.yml`) and the
  release evidence/manifest scripts.
- The vendored `portable-pty` (the Windows ConPTY patch). zynk links the registry crate directly, so a
  crates.io source build and a Git-source build now use identical PTY code.
- `experimental.switch_ascii_input_source_in_prefix` (macOS-only input-source switching). The
  Settings › Experiments section loses that row, and the key now emits a removed-key startup diagnostic.
- The PowerShell hook assets for claude, codex, copilot, droid, kimi and qodercli.
- `tests/darwin_archive_parser.rs`.

**Install notes**

- When 3.1.0 is on crates.io, prefer `cargo install zynk --version 3.1.0 --locked` (without `--locked` Cargo
  ignores the packaged lockfile).
- Refresh installed integrations (`zynk integration install …`) after upgrading to receive the hook changes.
- A **live update** (`server.live_handoff`) between a 3.0.x server and 3.1.0 — in either direction — is refused
  (handoff protocol version 2 hands the DB workers over in order; 3.0.x cannot); the running server keeps
  serving. Restart zynk normally for that upgrade.
- Contributors: Zynk is now one canonical public repo with public design docs (`docs/zynk/`) and
  contributor/tooling guides; private content is kept out by fail-closed gates.

## [3.0.1] — 2026-06-23

Source crate on crates.io: `cargo install zynk` now installs the native Zynk terminal app **from source**. It
builds with Rust (stable) and **Zig 0.15.2**, and requires **network access during the build** — after Cargo
fetches the crate, the build fetches libghostty-vt's Zig package dependencies into Zig's global cache
(`cargo install --offline` is not supported). For a no-build install, prefer the prebuilt binaries (GitHub
Releases / Homebrew) or Nix. This is a packaging-only release — app behavior is identical to 3.0.0; the
GitHub Release binaries and Homebrew formula remain at 3.0.0.

## [3.0.0] — 2026-06-20

First public installable release of the **native Zynk terminal app** (AGPL-3.0-or-later), a fork of
[herdr](https://github.com/ogulcancelik/herdr) with a net-new multi-agent conversation layer (global SQLite
persistence, native protocol metadata + a visible message header, honest delivery/receipt, and hybrid
retrieval) on top of the inherited terminal-multiplexer base (workspaces / tabs / panes / agent awareness).

This is an early, evolving release — expect rough edges.

**Downloads** ([GitHub Releases](https://github.com/dzevs/zynk/releases)): prebuilt binaries for
`linux-x86_64`, `linux-aarch64` (GNU/glibc dynamic, **glibc ≥ 2.30**), `macos-x86_64`, `macos-aarch64`, and
`windows-x86_64`, plus `SHA256SUMS`. The macOS and Windows binaries are **unsigned** (clear the macOS
quarantine with `xattr -dr com.apple.quarantine`; use Windows SmartScreen "Run anyway"). Homebrew
(`brew install dzevs/tap/zynk`), Nix (`nix run github:dzevs/zynk`), and a source build (Rust + Zig 0.15.2)
also work.

**Deferred:** `cargo install zynk` is not the native app yet (the crates.io `zynk` is the retired 2.x), and
self-update/auto-update — both planned.

**Lineage:** the 2.x `zynk` crate on crates.io was a separate, now-retired ACP portable protocol/helper CLI
(MIT); the native app continues the name on the 3.x line under AGPL-3.0-or-later.
