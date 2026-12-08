# zynk — specification (zynk fork)

**Status:** operator-gated design → spec (Phase 1). Converged Claude↔Codex (decorrelated),
operator-gated. Implementation is IN PROGRESS (see the current-state note below).
**Repo:** this is the zynk terminal workspace manager (`upstream` = `dzevs/zynk`).
**Supersedes:** the design draft at `agent-collab-protocol:outputs/sessions/zynk-fork-architecture/design-draft.md`.

> **CURRENT STATE (2026-06-15, M6):** This spec's requirements are binding and unchanged; the notes below
> only record build progress and the two path/binary refinements made by ADR 0007/0008 (additive, not a
> rewrite). Implemented: F1 global SQLite persistence (M2), F2 protocol metadata + visible header (M3b/M4, ADR 0009),
> dormant server-authoritative receipt API (M3a), F4 structured responses (CLI-wide), and F3 hybrid retrieval
> (M5: FTS5/BM25 + sqlite-vec + RRF). M6 makes the native
> command surface (`zynk send/reply/thread/inbox/whoami/who/query`), the user-facing rebrand (binary `zynk`;
> crate/package stays `zynk`), the native config/data layout, and a safe wrapper→native DB cutover
> **repo-ready** — no live install/dogfood/wrapper-replacement/cutover (those are gated to later milestones;
> see `docs/zynk/cutover-readiness.md`). Two current-state path refinements vs the original prose, both via
> accepted ADRs: the final DB path drops the `zynk-v2` subdir (ADR 0008 — see §3 F1 / §7 notes), and config
> lives at `~/.config/zynk/config.toml` separate from data (ADR 0007 §5 — see §8 note). The user-facing
> override env vars are now `ZYNK_*`-primary with `ZYNK_*` retained as transitional compat (ADR 0007 §5).
> The M3b/M4 hidden, pi-only receipt **footer** is superseded by **ADR 0009**: a uniform **visible awareness
> header** is prepended to every agent-targeted message, and footer-driven auto-receipt is removed
> (`delivery_status` stays `submitted`; the server-authoritative receipt API stays dormant) — see the §3 F2
> and §6 STATUS notes.

---

## 0. Hard rules (binding)

1. **NO publish / push before full LOCAL testing + operator gate.** No `cargo publish`,
   no `git push` of the fork, until everything is tested locally and the operator approves.
2. **Local testing ALWAYS via an ISOLATED dev runtime.** zynk (+ the frozen zynk wrapper) is
   LIVE on this machine and the agents (claude/codex/pi — including the dev session itself) run
   INSIDE zynk. The fork MUST NEVER touch the live zynk socket/config. **Isolation mechanism
   (source-grounded):** rebrand zynk's `app_dir_name()` -> `zynk`/`zynk-dev`, so `config_dir()` and
   the derived data dir + both sockets relocate to `~/.config/zynk[-dev]` by construction
   (`ZYNK_CONFIG_PATH` is a config FILE, not a dir); plus an isolated `CARGO_TARGET_DIR`
   (e.g. `/tmp/zynk-target`). Broad `ZYNK_*` explicit-override aliasing is a later complete rebrand task.
   **ENFORCEABLE preflight (not prose — code):** the dev binary/test harness MUST, before any
   socket connect, print and assert the active `session_name`, `config_dir`, `config_path` (the config
   FILE), `api_socket`, `client_socket`, and `target_dir`, and **ABORT (nonzero) if ANY resolves to the
   live zynk default** (catching `ZYNK_SOCKET_PATH`/`ZYNK_CLIENT_SOCKET_PATH`/`ZYNK_CONFIG_PATH`
   overrides) or if `CARGO_TARGET_DIR` is unset/default; dev runs scrub those override vars. The `db_path` assertion joins in **M2** (when the
   DB exists). No test runs against an un-asserted runtime.
3. **Accepted decisions are binding** — amend via a new ADR in `docs/zynk/decisions/`, do not
   rewrite. The wrapper's old `decisions/` (ADR 024–041) do NOT carry; they bound only the
   frozen `zynk` v1.5.1 wrapper.

## 1. Goal & non-goals

**Goal:** zynk stops being a zynk *wrapper* and BECOMES a zynk *fork* — owning the
terminal-multiplexer layer — and adds a native conversation protocol with persistence,
auto-metadata, retrieval, and legible responses, so multi-agent collaboration is first-class
and observable without text-scraping.

**Non-goals / explicitly deleted:** the wrapper-era delivery machinery (marker verification,
`classify_input`, `--source visible` scraping, marker-poll, preflight, the whole ADR 038–041
saga). Those were artifacts of observing zynk from outside. Owning the terminal makes submit +
state native, so they are **deleted, not ported**. D8 ("authoritative input-state") is not
"solved" — it **evaporates**.

## 2. Licensing & repo

- zynk is **AGPL-3.0-or-later** (dual w/ commercial). zynk = a derivative fork → **AGPL permanent**
  (operator-accepted; no proprietary zynk without a future commercial license from the zynk author).
- **Model = oh-my-pi**: `git clone` zynk (history KEPT) → repo `zynk` → `upstream` remote → minimal
  rebrand → preserve AGPL LICENSE + attribution (`© ogulcancelik`, `© Zevs`).
- **Identity:** the fork **IS `zynk`**. crates.io `zynk` 0.x–1.5.1 stay MIT (frozen, immutable);
  the fork ships as a **major bump (2.0.0)** with an explicit relicense note (not silent) — one
  package, one version line. NO second package, no "zynk-terminal".
- Operator's own NEW modules MAY also be released as standalone MIT crates (reusable), but the
  shipped zynk binary (= zynk + zynk code) is AGPL.
- **Upstream relicensed after the fork** (upstream `cd5ea1be`, 2026-07-22), so the bullets above
  describe only the pre-relicense provenance. Upstream code taken from that commit onward arrives
  under **Apache-2.0**, not AGPL, and is redistributed inside zynk's AGPL combined work under
  Apache-2.0 §4 — text in `LICENSE-APACHE-2.0.upstream`; the modified-file index in `NOTICE` tracks the
  change notices §4(b) requires in modified files (a convention, not compliance proof by itself).
  zynk's own license is unchanged. `NOTICE` is authoritative on provenance.

## 3. Feature set (FINAL)

zynk = **zynk's full command surface** (workspace/tab/pane/agent/wait/worktree/integration/…),
rebranded `zynk X` → `zynk X`, **plus** four zynk-layer features:

- **F1 — Global conversation DB.** Every zynk message auto-persists to a **global SQLite** store
  (NOT per-project). Path convention keeps the Codex-style `ZYNK_HOME` root (default `~/.zynk`) while
  namespacing the native fork DB under `zynk-v2`: config `sqlite_home` override → `ZYNK_SQLITE_HOME`
  override → `$ZYNK_HOME/zynk-v2` → `~/.zynk/zynk-v2`; DB file `zynk.db`. The wrapper-era
  `~/.zynk/zynk.db` is never migrated/overwritten in place. **sqlx migrations**
  (migration-table-driven), **WAL**, 4KiB pages. One core DB; optional separate retrieval DB if
  vector-index bloat warrants. **Security is the operator's responsibility — no warnings.**
  > **STATUS (ADR 0008, supersedes the DB-path default only):** the `zynk-v2` subdir was a temporary
  > coexistence workaround; the **final native default path is the clean `$ZYNK_HOME/zynk.db`** (default
  > `~/.zynk/zynk.db`). Native zynk **fails closed** (no overwrite, no in-place migration) if a foreign or
  > wrapper-era DB occupies that path, and provides an explicit, non-destructive `zynk db` adopt/backup/import
  > cutover action; the legacy `…/zynk-v2/zynk.db` is recognized only for transitional detection/import. All
  > other F1 decisions (schema, WAL, async embedding, multi-runtime provenance) stand.
- **F2 — Auto protocol metadata + visible header.** The agent sends a **plain message**; zynk auto-attaches
  **two field classes** (see ADR 0002 §Decision 1): (a) **provenance/environment fields — native zynk
  only, never invented:** agent identity + `agent_session{source,kind,value}`, workspace/tab (topology),
  branch/`git_sha`/`cwd`/`foreground_cwd`, optional `report_metadata` annotations; (b) **zynk-generated
  protocol IDs — `message_id`/`conversation_id`/`conversation_seq` — which ARE zynk's own.** Both classes are
  persisted structured in the `protocol_json` DB column (indexed separately from body) so receiver
  integrations can correlate; the protocol IDs + sender identity ALSO render in the visible header (see the
  STATUS note below). Replaces the hand-crafted `[zynk from=… mid=…]` header the wrapper forced agents to
  build. **Body is pure text; the structured metadata (`protocol_json`) is separate; neither pollutes
  `body`/`body_hash`/FTS.**
  > **STATUS (ADR 0009, supersedes the rendered *wire* footer only):** the M3b/M4 hidden, pi-only wire
  > footer (parsed + stripped by a custom pi receiver, invisible to the model) is **deleted**. Every native
  > message to an agent target (claude/codex/pi alike) now carries a **VISIBLE awareness HEADER prepended
  > before the body** (`HEADER + "\n\n" + PURE_BODY`) — uniform, never stripped, showing sender identity,
  > `message_id`, `conversation_id#conversation_seq`, the type (when present), and an exact `zynk reply`
  > instruction; `body_hash` is not shown. The structured protocol-metadata persistence (this bullet's two field
  > classes, ADR 0002 §1 / ADR 0005) is preserved, though its DB column is renamed `footer_json` → `protocol_json` (ADR 0009); only the *rendered wire footer* is replaced. Body +
  > `body_hash` + FTS stay pure (the header is wire-only, never persisted/indexed as content).
- **F3 — Retrieval (powerful + fast, for agents).** Full **hybrid from v1** (no phased downgrade):
  **FTS5 BM25** (exact tokens — paths, symbols, errors, mids, branches) + **local multilingual
  embeddings** (bge-m3 / multilingual-e5-small, on-device) via **sqlite-vec** + **RRF** fusion.
  Metadata **prefilters** (workspace/tab/conversation/agent/branch/time/type) before ranking.
  In-process SQLite, no service, no network. `zynk query <text> [--workspace|--conversation|--agent|
  --since|--limit]` → ranked results + provenance. (Short messages → 1 message = 1 embedding unit,
  no chunking.)
  **Embedding is ASYNC — send NEVER blocks on the model.** On send, the message is persisted and
  FTS-indexed **immediately** (so it is keyword-searchable at once); the embedding is computed by a
  background worker (`embedding_jobs` with `pending|running|done|failed` + retry). **Freshness
  contract:** FTS results are always fresh; vector results are eventually-consistent (a just-sent
  message may be FTS-hit before its vector lands). The model is kept warm; a job failure never blocks
  or fails the send.
- **F4 — Clear structured responses (CLI-WIDE).** NO silent success, no bare `ok`. Every command
  returns a clear structured response. **Response contract (agent-facing):** `result` (ok|failed),
  `command`, relevant `ids`, `target_resolution`, `status`, `proof`/`receipt` state, `next` (what the
  agent can/should do next). **Dual-mode:** stable JSON for automation + concise explicit human text.
  Failure → `{code, message, context}` with `result:"failed"`. Rationale: a new agent must NOT infer
  zynk semantics from empty stdout + exit code.

## 4. Command surface & the message-layer

> **STATUS (ADR 0007 §1–§2, M6):** the produced binary is now `zynk` (the crate/package stays `zynk`
> internally for upstream-merge survivability). In addition to the message-layer send commands below, M6
> promotes a native top-level verb surface — `zynk send` / `zynk reply` (transport reuse; `reply` has **no**
> `--reply-to`, parent auto-derived) and the read-only `zynk thread` / `zynk inbox` / `zynk query` plus the
> live-socket `zynk whoami` / `zynk who`. All return the F4 envelope; no invariant is weakened (receipt
> server-authoritative only; read paths write zero delivery events). The legacy `zynk query` /
> `zynk message-received` subcommand group is retained transitionally for back-compat.

zynk inherits ALL zynk commands (rebranded). The zynk **message-layer** (`--type` + auto-header +
auto-persist + delivery-tracking) is applied **UNIFORMLY across every text-send command**, not
special to one:

```
zynk pane run       <pane>   <text> [--type <t>]
zynk pane send-text <pane>   <text> [--type <t>]
zynk agent send     <target> <text> [--type <t>]
zynk agent prompt   <name>   <text> [--type <t>] [--trace <id|inherit>] [--wait] [--timeout <ms>]
```

- Agent supplies the positional `text` (+ optional `--type`). NO `--reply-to` (parent derived from
  target + `conversation_seq`).
- System auto-fills + persists: from/to, workspace, tab, branch, cwd, timestamps, protocol metadata, delivery —
  uniform regardless of which send command.
- **Submit semantics per command — `delivery_status` reflects them honestly (resolves the P1 ambiguity):**
  - `zynk agent send` → a **message**: zynk resolves `target` → its pane and **SUBMITS** via
    `pane.send_input` (atomic). It does NOT inherit zynk's raw `agent send` literal-no-Enter behavior
    (that was the stuck-draft bug). → `delivery_status = submitted`.
  - `zynk pane run` → atomic submit (`pane.send_input`). → `delivery_status = submitted`.
  - `zynk agent prompt` → persist the pure body and resolved Party, require the same terminal at
    dispatch, then submit only when the named agent is ready and is still the pane's foreground
    process. A verified response records `delivery_status = submitted` with
    `proof_source = agent.prompt` before an optional wait. A wait failure exits 3 with the original
    `message_id` and submitted state, and MUST NOT resubmit or append a compensating Failed event.
    A missing or contradictory response is explicitly unverified and advises against automatic
    resubmission; it is not proof that no terminal effect occurred. Prompt readiness, status and
    sequence observations never create receiver or receipt authority.
  - `zynk pane send-text` → explicit NO Enter (deliberately staging text). → `delivery_status = drafted`
    (message persisted + protocol metadata/type, but NOT submitted; a future submit transitions it to `submitted`).
  The source-derived delivery-status roster is: submitted: `zynk agent send`, `zynk agent prompt`,
  `zynk pane run`, `zynk send`, `zynk reply`; drafted: `zynk pane send-text`. M2/F1 persists drafts but
  defers the future `pane submit` transition per ADR 0004.
- **Draft → submitted transition (explicit, no implicit Enter-binding):** deferred by ADR 0004 until
  zynk has exact raw-input proof or a reviewed fail-closed draft guard. The intended future command is
  `zynk pane submit <pane> [--message-id <id>]`, sending one Enter and transitioning the targeted draft
  (default: latest `drafted` message on that pane) to `submitted`. **Collision rule:** if the pane's
  current input no longer matches the draft's `body_hash`, ABORT with a structured error
  (`result:"failed"`, `code:"draft_mismatch"`) — never submit a mutated draft. (We do NOT implicitly
  bind "next Enter from the pane" to the latest draft — that races user input.)
- `pane send-keys` (raw key codes, not text) is **excluded** from the message-layer — not a message.
- New retrieval command: `zynk query …` (F3).

### Managed agents and submission boundaries

`zynk agent start <name> --kind <kind> --pane <id> [--timeout <ms>] [-- <args...>]`
launches in an existing pane and waits for `interactive_ready`. A name is reserved in both Pending
and Active phases; duplicate attempts report `agent_name_taken` with the holder terminal, while a
rename during Pending reports `agent_launch_pending`. A timeout releases the managed reservation
but keeps the launch name as the pane's manual label and does not prove that the command did not run.
The server accepts `sh`, `bash`, `dash`, `zsh`, `ksh`, `mksh`, and `fish` foreground shells on Linux.
It refuses `pwsh`, `powershell`, `csh`, `tcsh`, `elvish`, `xonsh`, `nu`, and `cmd` as unsupported
dialects; absent child PID, unavailable foreground job, and a non-shell foreground process are
separate reason-bearing refusals in the same busy admission class. PATH is the server's environment.
PID reuse, concurrent typing, and a nonempty shell edit buffer are not observable admission facts.

`AgentInfo.launch_pending`, `interactive_ready`, `agent_status`, and `state_change_seq` are
observations, not identity or receipt authority. Managed metadata never manufactures
`agent_session`; receipt admission remains the confirmed owner-coherent hook path, including its
pending-exit fence. Restored Active metadata remains Active, Pending metadata is never persisted,
and invalid managed kinds are ignored and logged. A restored presentation seed deliberately has no
detector-observation timestamp: a visible blocker cannot override restored hook state until a real
detector observation supplies both state and time. `agent.get` can reconcile a due managed transition
and mark session state dirty; `agent.list` only projects the state already reconciled by the scheduler.
Neither read method creates conversation DB rows or delivery events. Both interactive and headless
schedulers reconcile due managed transitions; the headless call is a fork-owned correction absent
from upstream `e0758c32` and upstream `v0.8.2`.

Optional `AgentInfo.completion_seq` identifies the current idle transition that completed observed
work, independently of whether that pane was viewed. The ordinary state-change sequence is kept.
Initial idle, startup blockers and session/agent replacement are not completed work. A replacement
clears the previous completion and pending completion notification; a fresh working observation can
arm a subsequent completion, including work interrupted by a permission prompt. Cached restored
presentation cannot arm it. Missing or null completion fields decode as absent, and older readers
ignore the additive field. The fork's green +N, panel style, attention policy and viewing rules remain;
neither sequence supplies readiness, identity, receipt authority or a DB mutation.

Fresh panes set `TERM_PROGRAM=zynk` and `TERM_PROGRAM_VERSION` to the build version, retaining
`TERM=xterm-256color` and `COLORTERM=truecolor`. At launch, clear inherited outer-terminal handles
`ITERM_SESSION_ID`, `LC_TERMINAL`, `LC_TERMINAL_VERSION`, `WEZTERM_PANE`, `KITTY_WINDOW_ID`,
`WT_SESSION`, `TMUX`, `TMUX_PANE`, `STY`, `ZELLIJ`, `ZELLIJ_SESSION_NAME` and `ZELLIJ_PANE_ID`.
Also clear inherited `CODEX_THREAD_ID`, `CODEX_SESSION_ID`, `OMPCODE`, `CLAUDECODE`,
`CLAUDE_CODE_CHILD_SESSION`, `CLAUDE_CODE_SESSION_ID` and `CLAUDE_CODE_MESSAGING_TOKEN`.
The last key is a parent child-session capability, not an API credential for a fresh pane.
Preserve unrelated credentials, locale, display variables and existing SSH policy. Supported explicit
launch environment is applied afterwards, then the existing protected Zynk identity/base variables.
An explicit intentional child-session override remains possible; environment never grants authority.

`zynk agent wait <name> [--until|--status <state>]... [--timeout <ms>]` resolves once, pins the terminal,
and completes on observed Idle, Done, or Blocked. `--status` is an alias of `--until` on `agent wait` only;
either spelling can repeat and the requested states use any-of semantics. `agent prompt` does not accept the
alias. Wait does not require launch readiness or a sequence advance, so a Pending
managed agent whose detector already reports Idle can satisfy it; use `agent start` when interactive
launch readiness is required. Prompt `--wait` is stricter: completion must be later than the prompt
baseline sequence. The prompt observation budget starts immediately before its dispatch and is
shared by activity and completion observation; it never restarts after admission. A status received
after that budget expires cannot complete the prompt wait. A zero budget still submits once, then
reports the wait failure without undoing a proven submission or resubmitting. Timeouts do not cancel
admission or bound a blocked in-flight IPC read. Ordinary `agent wait` retains its existing timeout
behavior. A changed terminal or name fails instead of retargeting.

At the internal prompt-effect deadline, drain pending activity events and consider a completed
matching state probe before declaring `agent_prompt_stalled`. This does not extend the overall
observation budget or admit a status received after that overall deadline.

The source-derived agent-prompt transport contract is: `zynk agent prompt` dispatches `agent.prompt`, which
queues prompt text immediately and Enter 300 ms later through one ordered PTY actor command; `zynk agent send`,
`zynk pane run`, `zynk send`, and `zynk reply` dispatch `pane.send_input` as one validated encoded byte vector;
`zynk pane send-text` dispatches `pane.send_text` without Enter. For `pane.send_input`, all keys are validated
before mutation and the vector contains optional bracketed text plus encoded keys. The empty-text/empty-keys
request enqueues one empty item rather than no item. One queue item is not a promise of one kernel write or
external consumption. Legacy and Kitty disambiguation-only Enter encode CR; Kitty report-all Enter encodes
`ESC[13u`.

Protocol remains 19 in this intermediate range. It therefore spans two incompatible `agent.start`
request shapes: the equality-only guard cannot detect that difference, and an old-shape request is
typed-refused rather than launched. The later protocol-20 port must absorb this contract change.
`AgentPromptParams.expected_terminal_id` is an optional fork wire precondition; the fork CLI always
supplies it from the same resolution that produced the persisted Party.

### B1 agent automation refinements

`agent.send_keys` is the raw automation counterpart to the fork's persisted `agent.send`: it resolves the
agent target, validates every key before mutation, sends no text, and creates no message or delivery event.
`agent.wait` accepts repeated `--until` states and otherwise defaults to Idle, Done, or Blocked. Prompt
`--wait` uses the same status vocabulary but still requires the post-submission sequence gate described above.
These four B1 wire additions (`agent.send_keys`, `agent.wait`, `agent.view.set`, and `agent.view.clear`) remain
on protocol 19 only as an uninstalled port intermediate; protocol 20 absorbs them in B2.

Prompt submission separates the encoded text from Enter and schedules Enter 300 ms later through one ordered
PTY actor command. Input queued after that command remains behind the delayed suffix. GitHub Copilot receives
a focus-gained sequence before the prompt text on that same submission. A Working target returns
`agent_working`; a Blocked target returns `agent_blocked`; neither path writes input or records Submitted.
On Darwin, `pane.send_input`, `agent.prompt` and `agent.start` preflight the complete encoded submission
against the live PTY's sampled ICANON mode and `_PC_MAX_CANON`, including the delayed Enter suffix.
An over-capacity canonical line refuses the entire submission through the existing failure envelope,
before enqueue or managed-start identity mutation; no prefix is written, truncated or split. Failed-attempt
audit recording remains. Linux, raw mode and input fragments retain their behavior. The check does not
account for an earlier incomplete line or promise a mode cannot change while queued input drains.
The guard holds only a weak reference to the actor-owned master file and cannot keep a closed PTY alive.
The Codex `trust_directory` detector rule is a priority-950 `visible_blocker` over the top 20
nonempty lines. It is status evidence only: it may gate prompt admission but cannot mint identity,
`agent_session`, managed ownership, proof, or receipt authority.

Newly launched panes are polled until the same terminal exposes one of the accepted Linux foreground shells
before `agent.start` is submitted. The client never retargets during that wait. A missing local server produces
one typed `server_not_running` diagnostic with a concrete start command; protocol mismatches and typed API
errors retain their own diagnostics. `zynk --skill` prints the bundled root `SKILL.md`; release preparation
continues to use the repository's `zynk-pre-release-audit` skill.

### B2 input, read, presentation, and protocol contract

Binary client/server protocol 20 atomically absorbs the protocol-19 B1 method set and adds Kitty printable
press/repeat/release identity, report-all state, SGR-pixel mouse input, pane-originated bells, direct graphics
transfer state, and outer-window-title updates. Wire discriminants and runtime method populations are unique
and exhaustive. Compatibility remains equality-only: protocol-19 and protocol-20 peers receive a typed
upgrade diagnostic before mutation and cannot partially execute the other's methods. Protocol 17, 18, and
the incompatible intermediate protocol-19 agent shapes are not installable B2 states.

The pre-version `Hello` envelope preserves protocol-19 launch-mode tags (`App = 0`,
`TerminalAttach = 1`) so either peer can decode far enough to exchange that typed rejection. A compatible
full-app client enables direct graphics only after an error-free `Welcome` whose version exactly equals the
client protocol version, using the append-only
`EnableDirectGraphics` client capability; a terminal-attach or unregistered client cannot enable it, a
duplicate enable is idempotent, and a client that sends no capability remains non-direct.

Linux host framing separates a coalesced lone Escape from the following escape sequence, while ordinary
client framing retains its established Alt-key interpretation. Default and SGR mouse frames are complete
before dispatch; incomplete frames receive the bounded mouse reassembly policy and never leak a consumed
prefix. Kitty report-all state is read through narrow scalar terminal accessors. Printable press, repeat, and
release kinds remain distinct through raw input, wire transport, routing, and pane encoding. Windows VTI
and aggregate terminal snapshots remain outside the supported platforms and input path.

Pane and agent read results carry an explicit `truncated` fact. A bounded result marks truncation when omitted
history exists; it does not infer content that was not returned. Idle alternate-screen reads use the
server-owned scroll observer and the optimized terminal-history snapshot path while preserving content/event
sequence separation. Read, wait, and observation paths create zero conversation rows and zero delivery
events. `pane read` and `wait output` accept reordered value options and `--flag=value` without changing
defaults. Query `--current` resolves from the authenticated caller pane and refuses an absent binding.
Worktree `--json` is absent from help and command specification but remains accepted by all four worktree
parsers as a hidden compatibility no-op; worktree output is always JSON. Non-UTF-8 argv is a bounded usage
error rather than a panic.

An idle alternate-screen history traversal owns a per-terminal screen-detection pause from before its first
wheel event through viewport restoration. Screen-derived detection reads and publication stop during that
window, while foreground-process probes and process-exit publication continue. Input requests for the same
terminal are serialized behind the traversal in arrival order: `pane.send_input`, `pane.send_keys`,
`pane.send_text`, `agent.send`, `agent.send_keys`, `agent.prompt`, and pane-targeted `agent.start` dispatch
through their existing paths only after restoration. Other terminals and `pane.input.set` are unaffected.
No deferred send records Submitted before that dispatch; shutdown or live handoff returns the existing
`server_unavailable` response instead of dropping queued requests. Deferral changes no timeout start point:
the prompt and start timers retain their existing semantics, although traversal can add up to the existing
15-second traversal plus 5-second restoration bound before those timers begin. Protocol 20 and its wire IDs
are unchanged. A deferred request resolves its terminal identity once at intake and enters that terminal's
FIFO bucket. That identity is immutable through final dispatch: the server re-resolves the raw target exactly
once when releasing the request and requires equality before entering the App handler. A missing pane or agent
returns its existing target-missing response, while an agent alias rebound to another terminal returns
`agent_target_changed`; neither case can write to the replacement terminal. The unchanged request, including
its caller and response channels, reaches the ordinary socket-to-App path only after that check. Ordinary loop
passes neither resolve nor scan deferred keys, panes, tabs, layouts, or the request backlog. A vanished terminal
with a pending traversal completes through the traversal poll; a terminal held only by a handoff barrier remains
ordered through that handoff rather than being discovered by a layout-wide liveness scan.
This event-loop bound is guarded in two independent ways. Deterministic one- and fifteen-pane controls drive
the production poll-and-release boundary while counting the real `Layout::pane_ids` traversal primitive. A
source change-detection guard fingerprints the masked whole `run` body and the five named maintenance bodies:
`process_pending_alt_screen_reads`, `poll_pending_alt_screen_reads`,
`release_deferred_alt_screen_terminals`, `release_deferred_alt_screen_terminals_with`, and
`take_ready_handoff`. It also pins the loop's reviewed direct self-call set and rejects layout-collection
identifiers in the loop and maintenance boundary. The guard detects any change to the `run` body and to the
five named maintenance bodies. It does not detect a traversal added inside the body of a function that `run`
already calls outside those five. That residual, `ARCH-C1-EXISTING-CALLEE-RESIDUAL`, is operator-accepted as
of 2026-09-25 and is covered only by ordinary code review, plus the dynamic `Layout::pane_ids` counter for
`pane_ids`-based work on the production maintenance path.
Deferred live handoffs use monotonic per-terminal barriers: a handoff remains ordered after each captured
traversal and before later input for those terminals, while input for other terminals remains immediate.
Pre-barrier requests fail closed before the barrier is reached. Failed handoffs release suffixes through the
same identity check, successful handoffs retain the existing stopping response, and drained buckets and
satisfied handoff state are removed.

Workspace hierarchy and reorder events preserve fork metadata tokens, agent-view projection, glyph grammar,
selection, and authority boundaries. Closing a workspace's final tab closes the workspace through the normal
mutation/event path. Right-click routing is typed per pane as `zynk` or `pane`; API/CLI mutation requires the
same caller/pane admission as input, and context-menu handling cannot mutate an unowned target.
`workspace.move_block` atomically moves a nonempty, duplicate-free ordered set of workspace IDs before an
optional `before_workspace_id`, or to the end when the anchor is absent. It returns the complete workspace
list and emits `workspace.reordered` only on an actual move; that event carries the moved IDs, optional anchor,
and resulting complete workspace list.

Contiguous ANSI diff runs may share one write only when cursor, style, and flush semantics are unchanged.
Transient resize requests repaint. Pane BEL counts route only to the active client. Local or remote terminal
hangup, server EOF, and broken output pipes restore terminal state or exit quietly on Linux.

Working-agent animation is a fork-owned presentation feature controlled by reloadable
`ui.working_animation`, which defaults to true. Dots-mode sidebar surfaces use the yellow
`◌ ◎ ◉ ● ◉ ◎` pulse for working agent rows, group aggregates, workspace dots, and the collapsed rail.
Navigator rows/chips and mobile header/switcher surfaces use `⠋ ⠙ ⠹ ⠸ ⠼ ⠴ ⠦ ⠧ ⠇ ⠏`.
The literal `working` label on expanded sidebar rows, mobile switcher rows, and navigator rows also receives a
style-only hue sweep. Its symbols, width, alignment, background, modifiers, and per-surface resting foreground
never change. The target is `palette.red`; the moving three-letter band has two leading cells at full red and a
trailing cell at a half blend with that surface's resting color. Passed cells return to their resting color, so
ordinary working text remains `palette.yellow` while muted mobile/context labels remain `palette.overlay0`.
The deterministic ten-step period is the seven-character label plus the three-cell tail. Symbols-mode sidebar
marks remain static while the label shimmer and braille surfaces animate.
If either palette endpoint cannot resolve, the label stays static. Turning the key off restores the static
3.1.0 marks and labels everywhere. Both execution loops advance by eight tick units every 128 ms, producing the
same one-frame-per-128-ms visual cadence without intermediate wakeups; the shimmer is intentionally stepped,
and no faster timer or doubled frame rate is part of this release.

View computation exposes a scalar `WorkingAnimationDemand`; schedulers never recollect UI topology merely to
check a deadline. A headless full-render pass resets demand and ORs it across every full App render target.
TerminalAttach, TerminalObserve, and TerminalPending targets contribute nothing. Zero App clients means no
animation deadline, tick, render, or frame, including when the server computes its no-client virtual frame;
detaching the last App client cancels the deadline and reattaching arms it after the first full render. An
explicit animation origin shares `RenderSignal` without becoming generic work. Headless animation uses the
retained chrome path only when equivalence is proven, and composes that chrome patch with a retained visible-PTY
update when both are due; generic work, geometry/config changes, unsafe retained state, or preparation failure
selects or falls back once to a full render. Animation demand is suppressed outside Terminal, Navigate, and
Navigator modes, and the server arms its timer only when at least one App client's committed frame contains an
animated cell. The measured steady path performs no filesystem/process inspection. At each fixed topology,
animation scheduling adds no heap allocation relative to the same before-deadline idle pass; demand lookup,
planning, target lookup, and in-place chrome patching likewise add no separate allocation after one full render
and first animation frame per App client. Protocol 20 frame ownership still requires one `FrameData` clone and
send preparation per client, which is O(frame cells) and is explicitly allowlisted and counted. Fixed 240x80
controls cover one and fifteen animated agents, one and fifteen visible panes with agent count held at fifteen,
and one and fifteen same-size App clients over sixteen consecutive ticks. The per-client frame-ownership
allocation count is unchanged across agent and visible-pane cardinality; total allocation, frame count, and
serialized bytes scale linearly with App clients and normalize to the one-client result. The allocation counter
is a thread-scoped, opt-in `cfg(test)` global allocator in the unit-test crate, so the release binary has no
allocator or counting seam and the proof does not duplicate the crate's unit tests in an integration binary. A
A working list entry may be scrolled out of view, but without a committed animated cell it arms no timer and sends
no frame.
Switching the last App client to Observe can permit one already-scheduled harmless tick before the next demand
commit cancels the timer. Headless demand is deliberately recomputed from each client's rendered list rather
than reused from renderer internals; that is a bounded performance note, not an additional topology or process
scan. The attached/local loop instead treats view-computed demand as a preflight and stores the immutable full
render's returned, committed demand. The final composed frame is the authority for committed local animation demand:
any later layer replaces the contribution of the earlier cells it covers, and a full-frame layer replaces every
animation contribution beneath it. In Symbols mode, expanded-sidebar and Navigator shimmer demand is present only
when a visible post-truncation span emitted the full animated literal `working`. A mobile switcher contributes for
either that full visible label or its separately visible working spinner; a full-frame Navigate panel replaces the
header's contribution, while a bounded Navigator popup retains visible header demand. Dots-mode pulse demand is
unchanged. Render entry points keep `&AppState`, return this metadata without mutating `AppState` or `ViewState`,
and accumulate it during the existing placement pass without a second list traversal or per-tick allocation.
Committed metadata may only narrow a preflight bit; it never re-enables animation in a mode where preflight
suppressed that surface.
`App::commit_rendered_animation_demand` is the attached loop's sole production writer: each completed draw
passes its returned demand through that helper exactly once. The helper, its call edge, and the absence of a
second local writer are architecture-guarded so model-level `ViewState` demand cannot replace rendered demand.

Multi-pane border rendering represents every junction arm as none, light, or heavy and maps every mixed-weight
corner, tee, and cross combination; light and heavy straight arms collapse to their single Unicode straight
glyphs. The focused pane's four edges are heavy only while its terminal is active and no popup is open; all
other edges remain light. Pane gaps, outer-border policy, drag hit boxes, inner rectangles, and border/agent-label
placement retain their geometry, a single pane is unchanged, and `pane_borders = false` draws no border. Wheel
events over pane content or its scrollbar and left-button scrollbar clicks first focus an unfocused pane through
runtime authority in Terminal or Resize mode only. Horizontal wheel focus follows the same Terminal-only
forwarding gate as horizontal mouse reporting. Wheel events over the already-focused pane skip the focus API,
preserving mode and seen state; intentional left/middle presses keep their existing pre-focus behavior. A wheel
over an unfocused pane in Resize mode deliberately focuses that pane and settles the mode to Terminal. Focus
failure on these pre-focus paths stops forwarding to a stale pane.

Configured or per-pane right-click passthrough uses deliver-then-focus ordering in Terminal mode. Zynk first
encodes and tries the Down event against the explicit pane runtime under the pointer. Only an accepted send may
focus an unfocused target through runtime authority, clear selection and owned chrome state, and install the
terminal/right-click gesture owners; an already-focused target skips the focus API. Under DECSET 1004 the
application-visible order is right-click bytes followed by `FocusIn`. If the accepted send is followed by a focus
failure, the explicit target has already received the bytes, focus remains unchanged, and the gesture remains
owned so Drag/Up keep the same target. An unencodable, missing, Full, or Closed send does not focus, change seen
state, clear selection, or install owners; it falls through to the ordinary pane menu, including “Swap with
focused pane”. The target runtime's existing `scroll_reset` may already have run before a Full or Closed result.
Navigate owns its overlays and mouse input, so pane mouse hit testing never pre-focuses through an active Navigate
view. A wheel during an in-progress selection whose pane lost focus is consumed without stale scrolling or bytes.
Navigate-mode Tab and Shift-Tab cycle panes without leaving Navigate; the existing Enter, numeric, and Escape exit
paths remain.

An exact Alt+left press inside a pane selects locally even when that application enabled mouse reporting. The
press anchors the same selection state as a plain press in a non-capturing pane; drag extends it, release follows
the existing `copy_on_select` policy, and double-click keeps the existing word-selection behavior. No byte from
that Alt gesture, including its click or double-click, is forwarded to the application. Without exact Alt, a
capturing pane retains its current mouse-reporting behavior; on a non-capturing pane, Alt+drag is equivalent to
plain local selection. Shift is not the bypass because host terminals commonly reserve Shift+drag for native
selection, while desktops that bind Alt+drag to window moves (some KDE setups) may intercept it before zynk
receives it.

Zynk-managed Codex requires CLI 0.157.1 or newer and receives exactly one `--no-daemon` argument on every start,
resume, and snapshot restore. A failed `agent start` returns typed guidance naming the verified minimum and flag;
snapshot restore/resume exposes the older Codex process's own launch error. Neither path probes or silently
downgrades. A session-bearing Codex hook report is accepted only when its peer ancestry remains inside that pane
without crossing `codex app-server --managed-daemon`. Every inspected principal, including hop zero when the
peer is the pane root, is classified before a pane-root success return; the exact `app-server` and
`--managed-daemon` tokens are recognized in either supported argument order. Unreadable, replaced, cyclic,
over-bound, or managed-daemon ancestry fails closed, with the managed-daemon case returning
`shared_codex_daemon`. A
normalized `(source, agent, kind, value)` session may be authoritative for only one terminal. The duplicate
ownership check is one O(terminals) scan at session-bearing report admission and never runs from view or render
work. Duplicate runtime claims return `duplicate_agent_session`. On cold snapshot restore, a duplicated session's
layout and pane working directories restore as plain shells, neither owner resumes, both anchors are dropped, and
one diagnostic names the conflict. Live handoff instead keeps both already-running imported runtimes and drops
only their conflicting identity and resume anchors. Clearing current authority releases its session anchor for a
later terminal.

Snapshot preservation for manually launched official agents stores only default-deny, adapter-sanitized resume
argv. Claude and Codex read argv from the exact process selected by leader-first or priority detection; no second
same-name search can let a sibling add or remove another process's flags. They treat that present live foreground
as authoritative: a safely flagged launch replaces the same-session runtime cache, while a canonical-only or
rejected launch records a tombstone that suppresses stale Tier-A or cached privileged flags after the process
exits. A safe Tier-B capture normalizes argv0 to the official agent command name, so restore resolves `claude` or
`codex` rather than replaying a vendor-internal binary path; explicit Tier-A argv0 remains unchanged. Pi's
rewritten process title is not a faithful flag view, so a canonical-only Pi foreground does not erase safe Tier-A
flags. The cache is runtime-only, exact-session keyed, never stores raw argv, and changes no snapshot schema. A
zynk-managed canonical resume clears an older cache; Codex's restore plan still injects exactly one `--no-daemon`.

For Codex-origin CLI operations, `CODEX_THREAD_ID` and `CODEX_SESSION_ID` are optional consistency hints, never
routing authority. When both are present they must agree. When the source pane already has an authoritative Codex
session, a receipt hint must match that current session. For a session-bearing report, a present hint instead
must match the session ID carried by that report, allowing a same-pane clear, resume, or compaction to replace
the old authority. Contradiction returns `caller_identity_conflict` before state or DB mutation. Missing hints,
or hints observed before hook authority exists, proceed through the existing pane-bound path and are reported as
unverified. No mismatch reroutes a request to a pane found by session value. These three additive error codes use
the existing error envelope. The socket API remains on protocol 20 with unchanged methods and request/response
field shapes; persistence, handoff, and session-snapshot schemas are also unchanged. The complete F4 SendOutcome
command roster is: `zynk agent send`, `zynk agent prompt`, `zynk pane run`, `zynk pane send-text`, `zynk send`,
`zynk reply`. All six serialize optional Codex-hint audit metadata at `from.identity_verification`; its value is
`verified` or `unverified`, and the member is omitted without a Codex hint. It reports hint consistency only and
grants no routing or receipt authority. The separate reader surfaces expose top-level `identity_verification` on
`zynk whoami --json` and implicit `zynk inbox --json`.

`ui.window_title` defaults to empty, leaving the host terminal title untouched. A template such as
`{hostname}: {workspace}` opts in and may also use `{tab}`, `{pane}`, and `{terminal_title}`. Malformed
templates diagnose without taking the title. The server sanitizes rendered and API titles, deduplicates
unchanged sends, targets only the foreground client, and retains an explicit API override across live handoff
until clear. Its render wake joins `RenderSignalState` without removing generic or immediate PTY wake sources.

Direct pane-frame delivery is an internal optimization behind the existing default-off
`experimental.kitty_graphics` gate. It admits only an eligible local app owner, one current transfer, bounded
queue/backpressure, private regular source/cache files, exact transfer/image acknowledgement, and explicit
retirement. Input response matching cannot consume unrelated keys, paste, mouse, or graphics bytes. Canonical
RGBA dimensions, public upload/body limits, conflict rules, cleanup, fallback acknowledgement, and the open
aggregate resource bound remain those in the Experimental pane graphics section. High-DPI direct files scale
from read-time cell geometry; absent geometry or direct-delivery refusal retains the bounded encoded fallback.
Neither enqueue nor acknowledgement proves physical display.

### B3 Linux platform, remote, configuration, and status contract

Linux keeps foreground-process-group caching, WSL detection and its host-cursor and palette policy.
`ui.host_cursor = "auto"` selects native cursor handling on ordinary Linux and drawn handling under
WSL. WSL skips host palette queries without disabling ordinary theme synchronization.
ADR 0016 adds an arm64 macOS backend for native process facts, PTY and clipboard support and atomic
no-replace DB moves. Shared Unix child cleanup still signals the original group before reaping.
Native clipboard reads and writes share one five-second deadline across backends and MIME probes,
plus at most 250 ms of cleanup. Reads retain the 1 MiB text and 16 MiB image caps; failure keeps
the existing bool/Option and OSC52 fallback behavior, without truncation or new feedback. Successful
daemonizing Wayland selection owners survive; failed helpers are signalled before their leader is reaped.
Session and history saves keep their required fields and separate-file behavior. Each save writes
the exact temporary bytes, syncs the held file, atomically replaces the target in the same directory,
then syncs the parent directory. Failure before replacement keeps the last-good target and removes
only that save's temporary data. Each save exclusively creates its own hidden `.zynk-save-*.tmp` file
beside the resolved target, retaining the existing creation permissions. A crash before replacement
can leave an orphan temporary; no sweeping or retention scheme is applied.
A directory-sync failure after replacement reports that the new file is already visible,
without claiming rollback. Absolute, relative and dangling session symlinks keep their existing behavior.
If the session was replaced before its durability error, history save/clear is still attempted before
returning that original session error. A pre-replacement session error leaves history untouched.
Session and history remain separate files, not an atomic multi-file transaction.
Before exit bookkeeping clears a signal-interrupted pane's managed name or resume intent, save
its preceding session layout after joining any older writer. Imported PTYs have no child wait
status, so their exit conservatively receives the same checkpoint treatment. Normal known exit
statuses retain ordinary close behavior. An automatic replacement or interrupted launch-pane
shell respawn (including its focus bookkeeping), later exit bookkeeping in the same burst, and subsequent saves or shutdown cannot
overwrite the first checkpoint without a newer user mutation; a later explicit close still wins.
Managed-agent readiness or timeout settlement, readiness reads, observed process-exit bookkeeping
and automatic fulfillment of saved resume intent do not supersede that checkpoint, its retained
job, retry or deadline. Genuine newer reported session/navigation intent still does.
Background writers remain serialized, and a synchronous save joins the older writer before writing
the current snapshot. A failed pre-removal checkpoint retains its captured snapshot and history;
retrying that same job uses exponential backoff from 250 ms up to 30 s. The first failure and
recovery are logged, while repeated failures are quiet. Shutdown also attempts the retained job
without waiting for its deadline; a genuine newer mutation supersedes it. A durability error after replacement remains
an error, not a rollback claim. No global signal handler is added.
New history captures add an optional `layout_fingerprint`, SHA-256 of deterministic structural
session JSON with sorted object keys and set entries, computed from the same captured snapshot
paired with that history. Restore ignores a newly tagged mismatch with a diagnostic, without
deleting it. Missing or null legacy tags keep their old loading behavior; malformed field types
are rejected as invalid history. This is correlation, not authentication, and changes no DB schema.
Unavailable saved directories or shells retain non-running placeholders with the original cwd,
label, layout and validated session intent. They never fall back to HOME, grant interactive readiness
or hook/receipt authority, or fabricate a live runtime. The pane displays its cause, also available
as optional `PaneInfo.restore_error`; healthy responses omit it and older readers ignore it.
Failed deferred resumes stop automatic retries and retain that intent for a later session restart.
Imported handoff runtimes are not replaced just because their recorded directory is now unavailable.
Async worktree open revalidates cwd-derived checkout matches, including new candidates, on a
worker before mutating membership, focus or labels. An unrelated cwd change with unchanged
matches succeeds. Validation retains the same admission slot and uses one phase; another
concurrent input change refuses as stale rather than repeating work without bound.
An attaching client must have a usable terminal before socket lookup or autostart; explicit headless
server startup remains valid without one. A real terminal geometry failure detaches only that client,
without substituting 80x24. A transient zero-sized grid retains the last valid geometry and any pending
resize signal through the existing polling interval; ordinary pixel-size fallback is unchanged.
The API accept loop retries errors with stop-aware 50 ms backoff, logging the first failure and
recovery. A failed API accept-worker spawn cleans its owned socket; a failed connection, handshake
or writer-worker spawn drops only that work, without running it synchronously. Unix connect timeout
preserves the socket and returns the original error. Wire, peer credentials and path-custody rules remain unchanged.
The source maintenance gate confines target declarations to the two supported backends and named test
fixtures. On macOS, Unix requests requiring ADR 0014 pane-tree authority fail with `caller_outside_pane`;
the five caller-bound methods use the Mach path defined below, with no Unix-authority fallback.

ADR 0017 defines that milestone's Mach-only caller-bound transport: 1 MiB requests and one bounded
OOL reply of at most 8 MiB. Oversized serialized replies return `response_too_large` with actual and
limit byte counts in context, without truncation or Unix-authority fallback. The four mutating methods
(`pane.report_agent`, `pane.report_agent_session`, `zynk.message_received`, `pane.input.set`) must prove
their success reply fits or check the reply size before any side effect; read-only `pane.current` may
refuse after serialization. Linux, the Unix socket and every other method retain their current limits.
Fresh Darwin authority setup waits for an orderly predecessor's namespace lease only within its existing
five-second setup deadline; a lease still held at that deadline degrades authority without stopping panes.
Darwin live handoff requires `import_exe` to name the directly executed zynk binary; wrappers are refused before authority transfers, with the old server restored on failure.

Live-handoff runtime metadata may independently carry the terminal anchor for an imported live
PTY, bound to its existing pane-root PID/start-time principal and descriptor custody. Both export
and import revalidate that same live root generation; missing, unreadable, dead or reused roots
keep the new terminal ID. This anchor grants no hook, session or receipt authority and is not
restored from a cold session snapshot. Missing legacy metadata retains the conservative behavior.
Live-handoff runtime metadata may also carry a full-lifecycle hook's state, message, session, replay
sequence and optional terminal anchor with its currently selected live process binding. The exporter projects pending exits
before capture. Import activates this state only after revalidating the same process PID/start time,
parent, argv digest, selected agent and pane-root generation/ancestry, and after checking the restored
session and retirement fences. Unknown, unreadable, dead, replaced, conflicting or retired owners
do not activate this hook payload or reuse its hook-bound terminal anchor. The independent PTY
anchor does not require that optional hook payload. Receipt identity still waits for a fresh native post-import process observation;
restoring presentation is not a new completion. Cold session snapshots never carry this live field.
Missing/null metadata retains the conservative old behavior, and older readers ignore the optional
field. The existing 16 MiB handoff line and descriptor bounds, Linux handshake, Mach right/guard
custody, admission cancellation, commit barrier and rollback are unchanged.
The default inbox matches that live terminal anchor or the caller's complete hook-derived
agent/source/kind/value session in the same socket namespace, only under a confirmed hook owner.
The session must have been reported by that live owner, or retained against a live authority
whose session was itself reported; retention against restored intent does not qualify.
This inbox-only provenance survives a proven live handoff, with missing legacy provenance
defaulting to false, and is never part of a cold session snapshot. Cold restores allocate new terminal
anchors but a resumed full-lifecycle hook session can read its own earlier anchored messages.
Reserved-native agents remain terminal-only by default, fresh or resumed. Saved intent remains
available to existing identity displays and resume policy; neither that policy nor receipt admission
changes. Historical participant tuples remain as recorded, with no rewrite.
`pane.get` optionally accepts `include_hook_agent_session`; its optional result-level
`hook_agent_session` contains only this eligible live session and is omitted otherwise.
Default pane, pane-list and whoami projections are unchanged. Older servers ignore the request
option and omit the result, so a new implicit-inbox client stays terminal-only against them.
Legacy participants
without a terminal anchor remain excluded; explicit `--agent` remains label-wide. No DB rewrite occurs.
Darwin reads only `CODEX_THREAD_ID` and `CODEX_SESSION_ID` from the verified caller's bounded
environment, with parent/start-time revalidation around the read, matching Linux hint consistency.
Handoff loans neither the namespace guard nor the receive right before the exact child's audited,
image-pinned offer and its stream generation match; rollback refuses readiness if a fresh contender
does not prove the lease remains held. Mach admission is claimed by the app before the snapshot or
cancelled with an explicit not-submitted refusal, so joining the worker never waits on app dispatch.
Darwin hooks use an executable regular `ZYNK_BIN_PATH`, otherwise `zynk` on PATH, with the same bounds.

Remote attach uses one managed SSH connection when configured, includes user SSH configuration before zynk's
keepalive fallback, preserves authentication causes, discovers package-managed and canonical mise installs,
installs helpers by portable atomic replacement, and falls back to `sh` for path discovery. Accepted bridge
streams are restored to blocking mode before forwarding. The SSH host remains Linux x86_64. macOS clients
require an explicit reviewed Linux image via `ZYNK_REMOTE_BINARY`, from the client's own clean commit,
and parse its ELF metadata without running it locally. The same held copy supplies the SHA-256 and
the transferred bytes; Linux verifies the staged bytes and live metadata before replacing the install.
Replacement of the install path by a hostile process in the same remote account is outside the threat
model: zynk refuses unverified bytes for execution or reuse, and any post-promotion verification failure
aborts attach.
The split attach/host implementation retains
private paths, same-source custody, peer checks, cleanup, and no implicit local live-server launch. Test
fixtures bind HOME, XDG, and inherited `ZYNK_*` variables to sentinel roots and prove that no helper path
escapes them.

Unknown theme names produce diagnostics and retain the prior live palette on reload. Reloadable
`ui.agent_panel_scope = "all" | "current"` is effective UI state, with `all` as the default. Current means the
active/presented workspace. Scope selects the workspace population before collection, optional `agent.view`
filtering, and grouped, priority, or plugin ordering. Expanded and collapsed sidebar agents, the mobile
switcher, navigation, hit testing, and scroll metrics use the same filtered list; global mobile counts remain
all-workspace. The config file is authoritative and a visible scope-header click saves the canonical value.
All attached App clients share the server-rendered scope. `agent.list` and API/headless topology projections,
protocol 20, persistence, session snapshots, handoff manifests, and schema remain unchanged.

`ui.agent_panel_header = "scope" | "sort" | "both"` is reloadable and defaults to `scope`. The expanded
panel keeps three header rows: title/controls on row one, row two blank, body at row three. A blank column must
separate ` agents` from any rendered control. A hidden control still affects filtering or ordering but has no
invisible hit target. An active agent-view label occupies the sort slot as non-clickable accent status. Narrow
layout precedence is title, then scope, then sort/view; the separator belongs to the second slot, and `both`
abbreviates `priority` to `prio` or `grouped` to `group` before omitting sort ahead of scope. A view label
truncates with `truncate_end` only when at least one display column plus its ellipsis fits; below that it and its
separator are omitted. A 26-column sidebar supplies a real 25-column agent area: ` agents` plus the blank column
and `current · grouped` fit exactly, while priority renders as `current · prio`.

Expanded agent spacing separates `row_gap`, inserted before every entry after the first, from `group_gap`, which
is additionally inserted before every emitted group header except the first. Defaults are `row_gap = 0` and
`group_gap = 1`; nonzero values compose at a transition with saturating height arithmetic. This grammar also
applies to priority and plugin sorts, so interleaved groups can gain a blank row before nearly every re-emitted
header.
Scope and sort persistence share the existing config upsert limitations: a spaced `[ ui ]` header, an inline
comment on `[ui]`, quoted keys, or an inline comment on the replaced value are not preserved as structured TOML.
These pre-existing edge cases are a follow-up candidate; ordinary `[ui]` files, including the operator-shaped
fixture with a trailing `[ui.sidebar.spaces]` table, retain comments and unrelated bytes.
Spaces default to `row_gap = 1` while retaining 3.1.0 packing: linked-worktree parent and indented members are
adjacent, one gap follows the group's last member before another top-level space, and no trailing gap is
reserved. Pane-resize and move-tab actions have typed keybinding fields and contextual admission. Sidebar
token occurrences accept optional `fg`, `bold`, and `dim` styling while preserving plain-token demand,
occurrence, selection, metadata, and B1 view semantics.

The plain configured `git_status` token also demands a cached dirty-path count. It renders a green `+N` before
the existing ahead/behind segments when `N > 0`; zero and unavailable values are hidden. `N` counts unique
porcelain-v1 paths that differ from `HEAD`: staged, modified, deleted, and every individual untracked file count,
ignored paths do not, a path dirty in both columns counts once, and disabled rename detection makes a rename a
deletion plus an addition. The existing demand-gated background scheduler runs no dirty query for custom tokens
or spaces without plain `git_status`. For each configured Git checkout it runs at most one bounded query per
5,000 ms, with optional locks and fsmonitor disabled. Success requires the Git child to exit and both output
pipes to reach EOF inside one 250 ms wall-clock deadline; stdout has a 4 MiB cap. On failure, descriptors close
and cleanup signals the original process group before reaping the direct child. The unreaped child reserves its
PID/PGID through that signal; both steps have a separate 250 ms cleanup grace. A same-group or escaped descendant
retaining a pipe cannot stall the global refresh worker or later refreshes. Any timeout, overflow,
process/read/wait error, nonzero exit, or malformed NUL record retains the last successful count (or hides it
before first success) and delays the next attempt for 30,000 ms. The query sets
`GIT_CONFIG_GLOBAL=/dev/null` and `GIT_CONFIG_SYSTEM=/dev/null`, so a custom global `core.excludesFile` is not
honored; repository `.gitignore` and repository-local excludes still apply. No Git or filesystem work occurs on
the render path; non-Git and pure `jj` spaces remain unaffected.

HEAD and loose-ref file reads are limited to 64 KiB without truncation. A genuinely absent loose
ref, including a directory at the loose-ref path, may resolve through packed-refs; an empty,
unreadable, oversized, invalid-UTF-8 or broken-symlink loose ref is unavailable and must not
resurrect an older same-name packed OID. The size cap is for
these small files, not the whole packed-refs table. Normal packed and reftable handling and refresh
cadence remain unchanged; this is not a new filesystem I/O deadline.

`ui.tab_bar_right` is an ordered list of at most 16 typed `zoom`, `hostname`, `datetime`, `text`, and `command`
entries. Commands execute outside render through `/bin/sh -lc`, with bounded output, interval, timeout, and
process-group cancellation; invalid entries are diagnosed and hidden. The shared scheduler advances or clears
every consumed deadline. Its headless order remains metadata expiry, fork-owned managed-agent reconciliation,
status work, then geometry. `server.headless_cols` and `server.headless_rows` set only the startup size when no
client is attached; they do not resize existing panes on reload or erase a pane's last attached size.

**Send response (F4):** every send returns the persisted record + delivery state:
```json
{ "result": "ok", "command": "agent send", "message_id": "...", "conversation_id": "...",
  "conversation_seq": N,
  "from": {"agent":"claude","pane":"...","terminal_id":"...","agent_session":{...}},
  "to":   {"agent":"codex","pane":"...","terminal_id":"...","agent_session":{...}},
  "type": "review|null", "delivery_status": "submitted", "submitted_at": "<rfc3339>",
  "body_hash": "...", "next": "delivered (submitted); agent targets receive a visible Zynk header and can reply via zynk reply" }
```

> **STATUS (ADR 0009):** no `footer_rendered` (or header) field is returned. The delivered WIRE text to an
> agent target is `HEADER + "\n\n" + body` (the visible header is prepended); the persisted `body` +
> `protocol_json` are separate — the header is **wire-only**, never part of `body`. There is no auto-receipt,
> so `next` does not promise `received`.

## 5. Conversation model

- Granularity **per-tab**. Participants derived from zynk **live topology** (pane/agent list),
  not from messages.
- **Threading:** the target already encodes reply-to. `derived_parent_id` is computed at insert =
  **the latest message in this conversation whose sender is the same logical party as the resolved
  target, keyed by `agent_label`** (the stable conversation-scoped identity) — NOT by pane/terminal/
  agent_session, which rotate on agent restart or pane churn. (Participant rows may rotate; the
  threading identity is `agent_label` within the conversation.) No user-facing flag. `type=approve/
  review` targets the latest relevant item by that rule (precise because the target disambiguates).
  Replying to a non-latest old message is rare → quote in body.

## 6. Delivery / receipt model (honesty preserved, native)

> **STATUS (ADR 0009, supersedes the auto-receipt path only):** the M3b/M4 footer-driven auto-receipt is
> **removed**. A delivered/visible awareness **header is NOT receipt proof** — `delivery_status` stays
> **`submitted`** for every agent and is **never auto-promoted** to `received` by any header/footer/marker/
> screen/status observation. The server-authoritative `zynk.message_received` API + `receipt.rs` + the binding
> acceptance invariants below are **retained as a DORMANT capability** (callable, but nothing auto-fires them),
> so a future **uniform** receipt (all agents, each requiring hook-authority) stays possible. The proof
> invariant is **unchanged** — `received` is reachable only via the validated server event. Consequence: with
> pi-only footer receipt gone and no uniform receipt yet, **no agent reaches `received`** until that future
> ADR lands. (Pi's custom receiver/parser/strip is removed; Pi is Zynk state-only like every other agent —
> its live extension must be reinstalled state-only.)

Four explicit states; never collapse:
- **`drafted`** — message persisted + protocol metadata/type, text written to the pane but NOT submitted
  (`pane send-text`, no Enter). A durable, typed-only state; a future exact submit transitions it to
  `submitted` (deferred by ADR 0004). Raw input commands are not protocol "deliveries" until submitted.
- **`submitted`** — atomic dispatch succeeds for `zynk agent send`, `zynk agent prompt`, `zynk pane run`,
  `zynk send`, or `zynk reply`. The direct send paths use `proof_source=pane.send_input`; the readiness-gated
  prompt uses `proof_source=agent.prompt`. A future explicit `zynk pane submit`, once exact proof exists,
  uses `proof_source=pane.submit`. Native submit proof is authoritative — zynk owns the PTY.
- **`received`** — the **receiving zynk integration** reports a **message-specific** receipt via a
  native event **`zynk.message_received`** (`message_id`, `conversation_id`, `conversation_seq`,
  receiver `agent_session`, `status`, `seq`, `timestamp`). SEPARATE from `report-agent` (lifecycle/state).
- **`processed`** — optional stronger receiver/operator confirmation. (`observed` is a DEFERRED alias,
  not a distinct `event_type` yet — §7 uses `processed`.)

`pane.agent_status_changed` is **corroboration only, never receipt by itself** — a generic status
change does not identify which message caused it. **Honest fallback:** a receiver without the zynk
integration stays at `submitted` (never falsely `received`). NO marker, NO scraping.

## 7. Storage schema (global SQLite)

Durable identity: store STABLE anchors (`terminal_id`, `agent_session.value`, `git_sha`, workspace/tab
at send time). zynk compact pane ids (`w…-1`) are live-session only and MUST NOT be the durable key.
**Runtime namespace (because the DB is GLOBAL but multiple runtimes — `zynk-dev`, live, future — write
to it):** every conversation/message carries `runtime_session_id` + `socket_namespace` so a dev-test
conversation is never conflated with a live one. Participants are referenced by FK (normalized snapshot),
not denormalized onto every message.

- `conversations(id, runtime_session_id, socket_namespace, workspace_id, tab_id, topic, created_at,
  last_message_at, status, meta_json)`
- `conversation_participants(id PK, conversation_id, agent_label, pane_id, terminal_id, terminal_instance_id,
  agent_session_source, agent_session_kind, agent_session_value, joined_at, left_at)`
- `messages(id, conversation_id, conversation_seq, derived_parent_id NULL, runtime_session_id,
  socket_namespace, created_at, target_arg,
  from_participant_id FK, to_participant_id FK,
  type NULL, body, body_hash, workspace_id, tab_id, cwd, foreground_cwd, branch, git_sha,
  protocol_json, meta_json)`
  — `from_participant_id`/`to_participant_id` reference `conversation_participants` (the agent/session
  snapshot, with decomposed `source`/`kind`/`value`), instead of denormalizing `agent_session` per row.
- `delivery_events(id, message_id, event_type drafted|submitted|received|processed|failed,
  proof_source pane.send_text|pane.send_input|pane.submit|agent.prompt|integration|pane_tree|operator|system.recovery,
  zynk_event_id NULL, seq, timestamp, payload_json)`
  — migration 0005 adds `agent.prompt` by rebuilding the table and copying all eight columns
  verbatim. Migrations 0001-0004 remain immutable. A pre-0005 binary sees the resulting DB as
  `Newer`, never ready or Foreign; rollback requires a compatible binary or an operator-owned
  database backup/recovery decision, not migration-row/checksum edits or a reverse migration.
- `messages_fts` — FTS5 external-content over `body` + selected searchable metadata (written synchronously
  on insert — keyword search is always fresh)
- `embedding_models(id, local_model, dims, tokenizer_hash, created_at)`
- `embedding_jobs(id, message_id, model_id, status pending|running|done|failed, attempts, last_error,
  created_at, updated_at)` — async pipeline; send never blocks on the model (§3 F3)
- `message_embeddings(message_id, model_id, text_hash, vector)` (or sqlite-vec virtual table + mapping)

## 8. Native zynk primitives we build on

> **STATUS (ADR 0007 §5, M6):** the runtime tree is now Zynk-branded by construction. Config lives at
> `~/.config/zynk/config.toml` (separate from data); sockets/logs use `zynk.sock` / `zynk-client.sock` /
> `zynk*.log` under `~/.config/zynk[-dev]/`. User-facing override env vars are `ZYNK_*`-primary
> (`ZYNK_CONFIG_PATH` / `ZYNK_SOCKET_PATH` / `ZYNK_CLIENT_SOCKET_PATH` / `ZYNK_SESSION`) with the existing
> `ZYNK_*` retained as transitional compat aliases — when both are set, the `ZYNK_*` var wins. The data home
> is separate: `~/.zynk/` for the DB (§3 F1 / ADR 0008).

- Transport: newline-delimited JSON over `~/.config/zynk/zynk.sock` (zynk → `~/.config/zynk/…`).
- `pane.send_input` (atomic submit), `pane.send_text`/`send_keys` (no Enter).
- `pane.report_agent` (lifecycle), `pane.report_agent_session` → `agent_session{source,agent,kind:id|path,value}`,
  `pane.report_metadata` (display: title/display-agent/state-labels/tokens/ttl).
- `events.subscribe`/`events.wait` (`pane.agent_status_changed`, `workspace.*`).
- `integration install <pi|omp|claude|codex|…>` — registers agent hooks; zynk registers its own.
- zynk has NO native conversation persistence → F1/F2/F3/F4 + delivery records are 100% zynk-layer.
  (zynk's `src/persist*` is session/layout state, not messages — a pattern to learn from, not reuse.)

Public `events.wait` accepts agent-status event matches; other event matches
are refused before subscription setup. Setup errors return immediately with
the original wait request ID. During agent-status polling, only `pane_not_found`
ends the wait with an error; other poll errors continue toward a match or timeout.
If the event sequence changes during a pane snapshot, its result, including an
error, is discarded and re-derived on the next stable poll. Ordinary subscription
polling continues to suppress snapshot errors. The internal `pane_get` helper
decodes the existing `ErrorResponse` and preserves its remote ID; the wait path
then rebinds that ID to the original wait request. These are separate contracts,
not a new error envelope or wire method. Read-only waits create no new delivery
events. The binary client protocol remains 19.

Dedicated `custom_status` and `clear_custom_status` presentation are retired. JSON request decoding
keeps its existing unknown-field policy: retired keys are ignored, even in otherwise valid mixed
reports, with no alias or ignored-key signal in the legacy contentless `Ok {}` API response.
Retired-only metadata reports fail the existing missing-field check (`invalid_metadata_request`).
CLI `--custom-status` and `--clear-custom-status` fail as unknown arguments before a socket request.
JSON projections and agent-status events omit the retired member; the binary client-frame protocol
stays at version 19. This does not change F4's separate CLI command-envelope contract. Explicit
display tokens such as `task`, opted into as `$task` in desktop agent rows, replace user-chosen text;
they do not migrate old values or acquire lifecycle, hook, replay or receipt authority. Mobile and
navigator details and the agent switcher have no automatic token alias. See the README migration
section for the three caller experiences and token reporting limits.

Successful `server.live_handoff` sends its response, waits for completion of the
ordinary socket writer's existing write attempt, then sets the old server's final
exit flags. The internal completion carrier is neither a JSON field nor a native
message receipt: it proves no peer read or parse. A disconnected writer or the
six-second channel receive timeout permits shutdown; scheduling can extend the
observed duration, so this is not a six-second wall-clock service guarantee.
Internal dispatch without a socket waiter does not wait. Failed handoff retains
its existing error path, and caller identity, ownership transfer, rollback,
delivery status and `message_received` admission are unchanged.

Incomplete full SGR mouse prefixes (`ESC[<` followed by ASCII digits or
semicolons, including an empty suffix) receive a 150-ms first reassembly poll
when client mouse capture is active. The existing lone-Escape alternative is
unchanged. The legacy reader extends only full prefixes; lone Escape stays at
10 ms there. The new full-prefix alternative is ineligible inside an existing
discard family, including OSC/ST payloads. The second poll remains 10 ms;
these policies do not establish a real delayed-reader trace or latency SLA.

A timed-out full prefix is dropped and arms mouse-tail discard only when its
length is at most 128 bytes, counting that prefix in the budget. Exactly 128
arms until the next drain call, including an empty push; longer prefixes are
dropped without arming. The existing orphan path after an emitted Escape keeps
its zero-based continuation budget. Both use the fork's immediate budget
termination and inspected-only removal, retaining uninspected same-buffer
surplus. A further quiet flush clears mouse discard state for both origins;
later tails become ordinary input. This intentionally changes the old orphan
lifetime without discharging its carried origin. Host-reply CSI discard keeps
its separate behavior. The new full-prefix entry clears its spent Escape hold
without cancelling outstanding host replies; it does not repair the separate
parent generic-drop spent-hold condition recorded in the patch ledger.

### Experimental pane graphics

`pane.graphics.set`, `pane.graphics.clear`, `pane.graphics.info`, and
`pane.graphics.stream` are public socket methods gated by the existing
`experimental.kitty_graphics` flag, default false. Reusing an existing true value
widens its capability from painting to upload admission without a separate
consent step. The acceptance depends on owner-only socket permissions (currently
0600), not hostile-plugin isolation. The existing socket permission test checks
application of the constant, not a literal 0600 policy; the handoff listener
has its own hardcoded 0600. Any permission change must revisit both paths and
this capability acceptance.

After successful decoding, disabled public methods and internal open/set return
`feature_disabled` before target or payload processing. Malformed requests use
the existing earlier `invalid_request` decoder path. Internal close/cancellation
remain available after disable. No existing caller authority set is widened.

Set requires pane ID, format (`png`, `rgb`, `rgba`), nonzero width/height and
nonempty data. Public base64 is checked for encoded length before a bounded
decode, with at most 512 KiB decoded data. Over-limit data may return
`image_too_large` before malformed-encoding diagnosis; invalid dimensions,
encoding or RGB/RGBA length use `invalid_image`. PNG content remains opaque.
Set replaces one layer; clear removes it or succeeds when absent. Placement
defaults to viewport (0,0) and the pane's inner grid dimensions when either
grid dimension is zero, with clipping to the pane. Info returns
`pane_graphics_info` and positive cell pixel dimensions or
`cell_size_unavailable`; available foreground-client hints can be the existing
8x16 fallback, not physical measurement. Set/clear use the existing `ok` envelope.

Stream begins with an ordinary public Request and one open `ok`. Following frames
use an LF-terminated JSON header plus exactly `data_length` raw bytes. Headers
include format, image dimensions, length and optional placement. The header cap
is 64 KiB including LF; the nonempty body cap is 16 MiB, checked before allocation
and again at mutation. Body reads use 64 KiB chunks. Header timing starts with
its first byte; header/body idle and total limits are 5 and 30 seconds. An idle
connection awaiting its first header has no header deadline. These are configured
receive bounds, not scheduling-independent completion guarantees. Successful
frames do not receive individual `ok` replies. Frame errors end the stream.
Public Stream remains omitted from generated schema discovery (M832-G1-N1).

The dedicated stream's timed-read wrapper does not reset the socket mode when
the read returns its terminal no-data result (`None`). A successful value resets
the mode and propagates a reset error; a read error attempts reset while retaining
the original read error regardless of whether reset succeeds. These terminal streams
are not reused after `None`.
Linux setup errors, including `InvalidInput`, remain errors. The existing
`Unsupported` fallback uses nonblocking polling; this does not change framing,
payload caps, deadlines or cancellation policy.

Internal Open/Set/Close Method variants are skipped by both serde and schemars;
attempted serialization of such a typed variant intentionally fails. Transport
sends them only through the typed App request channel. Public owner/data fields
are ignored and default empty/None, independently of method exclusion. The
server supplies owner and raw bytes, preserves the accepted ApiCaller, resolves
the pane once, and validates the active matching owner on subsequent frames.
An active claim makes public set/clear and a second open return `stream_conflict`.
An abandoned queued open returns `stream_closed` rather than deleting a later
static layer. Unknown close is idempotent; stale close cannot remove another
owner. Runtime registrations are App-local weak tokens, never pure-state handles.

Pane/tab/workspace removal and feature disable clear relevant state. Finite
request/event synchronization and pre-wait/render synchronization invalidate
claims and propagate changed cleanup to Full rendering; re-enable resurrects
nothing. Layers, claims, revision and cell hints are session-local, absent from
persisted and handoff schemas. Successful handoff loses all streams/layers and
requires reconnect/resend, without a guaranteed final `stream_closed`. Early
handoff failure differs from listener rollback replacing ServerHandle; no stream
continuity guarantee applies after replacement. No graphics handoff experiment
or native receipt guarantee is implied by these source contracts.

Layer collection and encoding use the same B1 bounded collision resolver, with
tagged source/placement ownership, adoption before release and a retained
pre-update upload snapshot. Full UI work wins over graphics; visible PTY plus
graphics is Full, hidden/clean plus graphics can be Graphics. App-only targets
need compatible geometry and a valid semantic baseline; other cases retain
their full/raw paths. Speculative cache commits only after successful enqueue,
or for empty output with no send. A full writer lane retains the old cache and
strongest pending kind. Graphics-only work does not replace semantic baselines;
presentation-attempt cadence is not evidence of physical display.

M832-AGGREGATE-RESOURCE-BUDGET stays open: no global quota or connection cap.
With panes P, overlapping accepted/queued/retired bodies K, pending JSON requests
N and clients C, payload accounting is O(P*S + K*S + N*J + C*F + C*P), where
S=16 MiB, J=1 MiB and F=32 MiB. This is not an RSS maximum; encoding and copies
allocate before the outgoing frame check. Valid traffic can exhaust resources.
The accepted nonblocking status depends on the flag remaining default false
and experimental. Before changing either, resolve the budget or explicitly
document the limitation for the changed policy; the operator retains release
approval. Per-request tests do not establish aggregate memory safety.

### Global plugins, startup hooks, and agent views

Plugin-pane PWD defaults to the chosen launch cwd for overlay, popup, split, zoomed and tab panes.
An explicitly supplied PWD, including an empty value, is preserved. This does not change cwd
selection, target/context resolution or the protected plugin/pane environment fields.

The installed-plugin registry is global across named sessions under zynk's private config directory. Registry
and lock files are same-user regular files, capped and opened without following symlinks; updates serialize
through the lock, write a private temporary file, sync it, rename atomically, and sync the directory. A corrupt
registry is never overwritten by a mutation. `plugin link` can validate and persist a local manifest without a
running server, and live sessions refresh the shared registry before plugin operations. Tests must provide an
explicit isolated registry root; test code never falls back to the user's live config directory.

Manifest build, action, event, pane, and startup commands are nonempty argv vectors. Arguments are never
flattened into a shell string. A relative program containing `/` resolves from the plugin root while its
arguments and environment remain distinct. Startup commands are platform-filtered, failure-isolated, capped to 32
concurrent plugin commands and 64 KiB per output stream, and bounded to 10 seconds. They run once per actual
server process after registry refresh, not during CLI-only linking, restore replay, or handoff import. Startup
logs redact command argv; one failed hook does not prevent another hook or server readiness. A failed startup
signals its process group before reaping; a successful one leaves its group alone. In both cases output
capture ends by the startup deadline, even if a descendant still holds a pipe.
Worker-launch refusal or an unwinding command worker records a finished failed command and releases
its slot, without synchronous fallback. An ordinary command's output-reader launch failure closes its owned pipes and
stops/reaps only that command, never its inherited process group; its normal finish timestamp
remains the process exit observation before output-reader joins.

`agent.view.set` installs one bounded, typed projection with recursive filters over status, workspace, tab,
pane, agent kind, seen state, state sequence, or metadata tokens, plus stable sort fields. `agent.view.clear`
is source-guarded. A view changes only sidebar/mobile projection, scroll selection, and the displayed label or
empty state; global counts and underlying agent state stay unchanged. Plugin disable/unlink clears that
plugin's view. Detection-labelled view data remains observation and never creates receiver or receipt authority.

### Modal terminal popups

`plugin.pane.open` accepts placement `popup`, optional `width` and `height`, and
the existing plugin trust/platform/entrypoint checks. A popup is session-modal,
not a tile or plugin-owned public pane. It leaves underlying focus, layout and
plugin context unchanged, has no public pane ID, and emits no pane lifecycle
events. Only one popup may exist; plugin opening requires Terminal mode and
rejects workspace, target-pane or split-direction options. `focus=false` does
not make it non-modal. Non-popup sizes are invalid rather than silently ignored.

Dimensions describe the outer rectangle: unsigned cell counts through 65535
(including zero) or canonical percent strings `"1%"` through `"100%"`. Signs and
leading zeros in percentages are rejected. Omitted dimensions default to half
the available area; small values clamp to a 6-column by 4-row minimum, then to
the available area. An area too small for that minimum is refused. Request
dimensions override manifest dimensions independently. For example:

```sh
zynk plugin pane open --plugin example.picker --entrypoint picker --placement popup --width 80% --height 20
zynk popup close
```

The plugin must already be installed and enabled with the named entrypoint.
Manifest `[[panes]]` entries may set `placement = "popup"`, `width` and `height`.
Custom commands use the same dimensions without changing the old `pane` action:

```toml
[[keys.command]]
key = "prefix+t"
type = "popup"
command = "exec \"${SHELL:-sh}\""
description = "open scratch terminal"
width = "80%"
height = "80%"
```

Popup commands receive host appearance and existing plugin/workspace context but
not `ZYNK_PANE_ID`, even when supplied in extra environment. Agent detection is
disabled. This is identity isolation, not a process or resource sandbox.
Terminal keys, text, paste and fresh mouse input go to the popup; Escape is input,
not a universal close shortcut. Existing key/mouse gestures retain their original
source and target. Closing releases forwarded keys before removing the runtime
and suppresses later repeats until the existing release/teardown policy clears
their ownership. A failed repeat does not erase its original forwarded lease.
Opening a popup forces Terminal mode. While the popup owns input, both local and
headless key ingress route prefix sequences to its runtime before modal or Navigator
dispatch, so input such as the ordinary `prefix+g` binding cannot open Navigator.

Process exit or `{"id":"close","method":"popup.close","params":{}}` closes
the popup. Close returns `ok`, or `popup_not_open` when absent. The fork convenience
route `zynk popup close` uses that same API and compatibility guard; its help and
invalid arguments do not connect. Background removal of the opening workspace
does not itself close a popup. Popup state and runtime handles are excluded from
persisted/handoff snapshots. Successful handoff drops the popup through ordinary
runtime shutdown; early failure before that commit path does not. No guarantee
is made about arbitrary detached descendants or an untested live popup handoff.

View computation resizes popup runtimes; rendering remains read-only. Popup text
and cursor replace the tiled presentation within its rectangle. Hidden cursor,
scrollback and synchronized output suppress cursor intent without tile fallback.
Tiled OSC-8 link metadata inside the popup rectangle is removed, not merely hidden
by text clearing; outside links remain. Retained-PTY rendering declines an app
popup. App-surface graphics are suppressed through normal cache deletion and
writer acceptance, without cancelling streams. Valid hidden stream frames still
replace the latest layer; close reveals surviving current data, not frame history.
No per-frame acknowledgment, instantaneous erasure at a blocked writer, popup
image support, or aggregate resource bound is added. Direct-terminal clients
retain their separate text/frame behavior. The resource and handoff limitations
in the graphics section remain in force.

### Agent detection refresh

First process acquisition retains completed OSC title/progress observations only at or after the
selected process's pinned kernel birth, using an OS-local monotonic clock. Linux discards the
ambiguous rounded birth tick; unknown or stale process facts clear the retained evidence. This
excludes a predecessor's retained observations, not unauthenticated stream-writer provenance.
Changing away from an identified agent still clears that evidence in both detection paths.
Terminal window titles and in-flight parsing are unchanged. This changes observation only, not
hook identity, probe/acquisition timing or the known-agent fallback. Claude working-progress
text must be above the prompt box; composed prompt lines cannot impersonate that row.

Hermes process detection recognizes its short and expanded isolated Python installer bootstraps. Helper
modes and unrelated source do not match; the selected leader/priority process still supplies its own argv.
This recognition alone grants no session identity or receipt authority.
Muse recognizes its exact launch aliases and versioned binaries; its paired live controls distinguish
approval/questions from transcript text and retain state through user-opened menus. Interactive Letta
entrypoints exclude batch commands and use live OSC/status controls rather than retained spinners.
Both have optional per-agent sound overrides. These additions do not change hook authority classes;
Letta integration and known-binary resume are independent of detection-derived identity.
Cline also recognizes the `.cline` native alias and a Cline Node script behind a runtime comm such
as `MainThread`. Incidental arguments, eval text and unrelated script names remain unrecognized;
leader-first selection still supplies that exact process's argv.

Claude's bounded live turn, waiting-agent and MCP-task summaries can supply working evidence without a
busy title; background shells alone remain idle. Bash approval grammar accepts the selected marker on
two- or three-option layouts. Named-session dialogs require end-anchored controls followed only by a
named divider and structured task rows. The fork's current unboxed/boxed dialog rules and stale-dialog
versus busy-title priority remain; the existing current-footer rule also covers MCP elicitation. These
are screen observations only, not identity or receipt authority.

Codex weak blockers exclude the current composer, including recognized sparkle markers, while newer
response markers remain observable. Live timers support dynamic labels, queued follow-ups and remapped
or hidden interrupt hints; completion/interruption output supersedes old timers. Mention popups require
all three tab labels after the prompt. Startup update choosers require paired live heading/footer gates;
trust dialogs remain inside the top-20-line region. The known-agent Idle fallback, PTY/hook arbitration,
transcript-viewer skip, probe cadence, exact-process argv and receipt classes remain unchanged.

Pi recognizes bordered and plain working spinners as well as its literal form. Copilot's current
waiting-agent status row is working. Cline's inline dialogs and composer override its working
fallback. Kiro uses bounded live controls and OSC evidence while retaining the fork's legacy boxed
prompt/approval grammar. Grok's custom titles require activity evidence and visible cancel controls
outrank idle OSC; Antigravity uses live permission/question/trust controls and current turn markers.
Background task counts alone are idle for both Grok and Antigravity. Stale and quoted output remains
non-authoritative; these corrections change neither identity nor receipt classes or probe intervals.

Manifest refresh distinguishes committed downloads from rule activation: a successful current check
also reloads a stale in-memory manifest and resets that agent's detector. Failed and unchecked agents,
including retained status entries, keep their loaded rules. Only committed downloads produce the
existing update notice; there is no new periodic fetch, automatic endpoint enablement or detection
cadence change. Explicit full reload, engine/min-engine validation and local-override precedence remain.
Compiled rules are immutable and shared across polls; reload publishes a new generation without
invalidating readers still using the old one or holding the cache lock during matching.

### Integration compatibility

User-owned integration configs publish through exclusively created, caller-owned
`.zynk-config-*.tmp` files in the resolved target's directory. The held file receives exact
bytes, syncs, then atomically replaces the target; failures before replacement clean only that
temporary and keep the last-good target. Relative, absolute and dangling final symlinks are
followed without replacing their links; cycles and nonregular targets refuse. Existing kernel
write access, owner/group, mode, ACLs and xattrs must be preserved; inherited staging grants are
removed before content is written. Multiple hard links and unpreservable targets refuse, with
metadata/staging preflight before managed assets change and another target check before replace.
The original bytes and identity come from the same held file. A stable, empty, private
`.zynk-config.lock` in the resolved target's directory serializes cooperating read/modify/
publish/remove operations, including absent names and filesystem case aliases. One multi-file
edit group reuses that directory lease without opening and closing an extra descriptor,
including on filesystems with process-associated backing locks. An independent edit in the same directory refuses with
a retryable error, even for a different file. Before a multi-file edit publishes anything,
absent co-targets are identified using private, exclusively created filename probes in the
resolved directory and refused; the filesystem's own case/normalization rules decide aliases.
If probing cannot establish distinct names, the operation refuses with both config paths.
Droid's current settings and legacy hooks must have distinct targets even when already present,
so legacy cleanup cannot remove a newly installed hook. Only owned probe files are removed;
the real target names are not created by probing. Zynk never automatically repairs or removes
lock files, and they cannot be config targets. A corrupt lock refusal names the exact path,
its required metadata and the manual repair action; repair only after confirming no config
edits are running. Unsupported locking names the path and requires moving the config to a
filesystem that supports flock, not repeated retries. The final check requires the
original bytes, device, inode, mode, owner/group, size and change/modification times, or continued
absence. Observed external changes refuse publication, but a non-cooperating editor can race
between that check and replace/remove: this is not a generic atomic compare-and-swap guarantee.
Fresh config permissions keep ordinary create/umask/ACL defaults. A crash can leave an orphan
temporary; there is no sweep, parent-directory durability claim or multi-file transaction.
Managed assets and the plugin registry retain their separate existing write/custody rules.

OMP end events with a scheduled continuation do not settle the root pane. Nested OMP runtimes marked
with OMPCODE=1 install no reporters; ordinary older end events retain their existing behavior. Bumped
integration assets show outdated until explicitly reinstalled on either OS, with no automatic install
or trust approval. Existing helper transport, retry bounds and receipt classifications remain unchanged.

Both OpenCode TUI entrypoints bind a directly selected child to that pane's initial subtree,
not the absolute parent root. Browsing descendants keeps the boundary; explicitly selecting
a different root replaces it. Other panes' parent or sibling sessions are not claimed.
Deleting the selected root or child retires its boundary and cancels obsolete queued work
even when the route still names the removed session; a genuinely selected replacement
acquires its own boundary.
V2 aggregates execution across that subtree, with blockers taking priority;
a root's completion cannot finish a still-running child. A failed descendant ends that
member's execution without blocking the selected root. Only the selected root's failure
blocks, until its next execution starts. Idle or absent cache entries settle completed
members; genuinely unrecognized statuses remain unknown. At most 1024 pending per-session
execution deltas bridge event/cache lag. Overflow cannot fabricate completion: once known
work and blockers settle it reports unknown until the selection context is replaced.
An incomplete reconnect family index cannot fabricate idle: potentially active cached
sessions with unresolved ancestry keep the result unknown after known work settles.
Public cached-session enumeration counts at most 1024 potentially active selected or
unresolved members; idle/absent entries and proven foreign roots neither consume that
budget nor get retained. Catalog overflow reports unknown independent of list order.
V1 retains at most 1024 pending hydration events, containing only decision fields of at most
512 characters each, not message/tool payloads. An overflow reports unknown until a new
selection/reconnect context; no late snapshot is applied over lost reply/delete tombstones.
Claude's session asset ignores Cursor inputs and requires SessionStart. Grok carries its start source
alongside the session ID, preferring GROK_SESSION_ID to the payload as before; neither asset emits
lifecycle state or receipts. The server still validates the caller and decides session replacement.
Claude installation matches only startup/resume/clear/compact/fork SessionStart sources; migration
removes only its owned wildcard command and preserves unrelated handlers and formatting. Grok's
`new` source may repoint an established same-owner session, not take over a different owner. Existing
sequence fences and receipt classifications remain, including Grok's unverified receipt admission.
Hermes config edits support flat `plugins` and mapped `plugins.enabled` block/flow sequences,
including indentless forms. They retain raw quoted scalars, header/following comments, node properties
and unrelated siblings. Membership is scoped to direct enabled items, not `disabled` or nested
collections; removing the final managed entry leaves an empty sequence. Repeated operations are
idempotent. The existing legacy-plugin-name cleanup remains scoped to its supplied name.
OpenCode's server asset supports the V1 default `server` entrypoint and retains its legacy
named export. The V2 shared server's `setup` does not report pane identity or lifecycle from
its inherited environment; pane attribution belongs to the pane-local TUI integration.
Full V1/V2 TUIs aggregate lifecycle and pending permission/question/form state only within the
pane's selected subtree. Late hydration, cancelled tools and another client's root cannot replace
that selection. Local `run` and Mini retain server hooks; shared servers and remote attachments do
not. Selection changes and disposal cancel obsolete queued work and abort an outstanding Darwin
helper when observed; a request already submitted to the server is not retractable. Existing
helper bounds, no-Unix-authority-fallback and receipt classifications remain unchanged.
OpenCode's integration root is nonempty `OPENCODE_CONFIG_DIR`, otherwise `opencode` under
nonempty `XDG_CONFIG_HOME` or `$HOME/.config`. Kilo uses `kilo` under that same config-home
selection, not OpenCode's override. Supplied paths are literal, including an unexpanded tilde;
empty overrides are absent. Install, status and uninstall agree on the selected root. No files
are automatically moved between old and new roots, and a missing config directory still refuses.
OpenCode installation validates both `tui.jsonc` and `tui.json` before writing assets and reuses
an existing managed registration in either file without rewriting its options. A fresh managed
registration uses `tui.jsonc`, leaving the app's `tui.json` migration target absent. Status accepts
either supported registration. Uninstall attempts both files, preserves unrelated entries and
preferences, and reports parse/write errors without claiming a multi-file rollback.
V2 loads the bundled `zynk-opencode/tui.js` directory entry through `cli.json`'s `plugins` list.
Existing string, tuple and package/options entries retain their exact registration and preferences.
Installation validates all three configs before writing assets. An absent cli.json always stays
absent for the application's first-start importer, regardless of whether its preference sources
exist yet; installation reports that a V2 start and explicit reinstall are needed. Installation
does not probe or modify OpenCode's state directory to decide whether import may run.
When cli.json exists, current status also requires its registration and current bundled wrapper.
Uninstall attempts valid siblings even if another config is invalid, removes only the managed
wrapper and entries, and removes the wrapper directory only if empty. Unrelated files remain.
A pre-existing CLI config remains when uninstall leaves it empty, including its supported
symlink and target. Zynk has no reliable ownership evidence for legacy install-created
CLI files, so it does not delete those either. User comments, settings and other plugins stay.
Returning from a V2 session to the home route settles the previous selection to idle under the
existing bounded retry policy, guarded against stale reports into a new selection.

### Letta SessionStart integration

Explicit `integration install letta` installs a versioned, quiet SessionStart command with a
10000 ms host timeout. Install, status and uninstall use an absolute, trimmed `LETTA_CONFIG_DIR`
when nonempty, otherwise `~/.letta`; Letta's `LETTA_HOME` changes state storage, not settings.
Installation preserves unrelated hooks and preferences and uses the existing protected config
publication, including supported symlinks and hard-link refusal. A final managed-asset publication
failure restores the prior settings or prior absence, reporting a rollback failure explicitly.
The two files are not a crash transaction and private staging can remain after a crash.

Only the explicit `letta` integration target is added; all existing wire IDs and ordinary request
and response shapes remain unchanged. An old server rejects that new target with typed
`invalid_request`, without a protocol bump or unsolicited new-target response.

The silent shipped hook reads at most 1 MiB of JSON and reports only a validated session selector.
Selectors are ASCII alphanumeric-led components containing only letters, digits, underscore, dot
and dash, at most 512 bytes in total. A conversation selects known argv `letta --conversation ID`;
`default:AGENT` selects `letta --conversation default --agent AGENT`. Bare `default`, empty or
malformed selectors refuse at report, snapshot and resume boundaries. Reported commands/flags are
ignored. Darwin uses only the existing pane-descendant helper with 500/1500 ms parent bounds; Linux
reports directly over the Unix socket, without resolving a zynk executable. No shipped receipt is emitted and no new receipt-capable or lifecycle
class is installed: a fresh session may identify its pane for whoami/who and save/restore, while
receipt admission remains `receiver_identity_unverified` and stored delivery remains submitted.
One running Letta owner can report a new or resumed selector again; same-owner replacement
keeps the existing principal, replay-sequence, foreign-owner and duplicate-session fences,
and resume still reconstructs only the known Letta binary's argv.

### Worktree removal retry

An unforced worktree removal that reports a partially removed checkout offers the existing explicit
force-confirmation retry, not an automatic retry. The user may cancel. A forced cleanup retains the
backend's registration and checkout-provenance checks and cannot remove an unrelated replacement.
API error codes, trust/force policy and workspace focus/close behavior are otherwise unchanged.
Creation/removal worker panics complete through the existing failed-operation path. A forced
remove shuts down terminals only after its worker is admitted; a refused spawn leaves them running.

Worktree list/open discovery, including the existing-worktree picker, runs off the app loop with
at most eight pending reads. Git and filesystem observations carry stable workspace IDs and the
captured membership and Git space, plus the source workspace's resolved identity CWD. Completion
re-resolves those IDs and refuses changed dependencies before mutating any workspace; a shell cd
in an unrelated workspace is not a stale result. Reordering does not change the target. Opening
uses the worker's prepared Git identity rather than repeating discovery in the app loop. Cancelled
picker/open completions are discarded. Spawn failure, discovery error, panic or a discarded completion
releases its owned admission slot. Wire shapes, repository trust and explicit force remain unchanged.

### CLI protocol compatibility

Operational CLI `send_request` and agent subscription paths obtain server status
on a separate connection and require protocol equality (currently 20), independent
of package version. Missing/malformed/unreachable ping is a transport error, not
assumed compatibility. Ordinary mismatch output is one JSON `protocol_mismatch`
error with the request ID and restart/upgrade guidance. The transport returns a
typed error and prints nothing itself, including during plugin rollback.

Offline `agent explain --file` read failures return `agent_explain_file_read_failed` JSON on stderr,
exit 1 and empty stdout, without creating a runtime. Both reporter CLI commands accept their supported
value options before the pane and as `--flag=value`, with unchanged caller binding. Plugin-install
options may surround the repository; ref values are not consent and the last explicit ref wins.
Session stop/delete parse a name after `--` literally; numeric workspace aliases are bounded by the
current workspace count. Session deletion requires an exact directory-entry name before socket lookup
or deletion, with true absence still idempotent and running/default session refusals unchanged.
Invalid socket requests preserve only an unambiguous top-level string ID; absent, duplicate, non-string
IDs and invalid JSON stay uncorrelated. Typed request validation is not relaxed, invalid requests never
dispatch, and subscription setup errors keep the outer request ID without starting a partial stream.
These corrections do not change wire IDs, credentials, transport limits, F4 or delivery proof.

Fork-native `zynk send` and `zynk reply` preserve a checked protocol refusal as an F4 `protocol_mismatch` with
structured context containing the request ID plus client and server protocol versions. They do not collapse it
into `transport_failed` or create a message, attempt, event, receipt, or input side effect. The separate
`agent send` and `pane send` compatibility routes retain their existing pre-resolution `transport_failed`,
unknown-target contract. Implicit-caller `inbox` uses the caller identity only to choose its live lookup; on a
mismatch it returns the same structured refusal instead of relabeling it `caller_unidentified`, but the error
response does not expose a caller label. Explicit `inbox --agent NAME` remains a database-only read and does not
perform the live protocol check. A genuinely missing caller remains `caller_unidentified`, and malformed ping,
dead socket, and other unrelated connection failures retain their transport classifications. A refusal after a
recorded attempt reaches the existing Failed append and F4 error; healthy-database controls observe Failed and
no Submitted/Received. The attempt itself creates no Submitted event. Existing append failures are not made
durably successful by this guard.

Default `zynk inbox` selects messages by that live pane's stable `terminal_id` in the active socket namespace,
not by its agent label or compact pane number. Missing or malformed terminal identity refuses without a
label-wide fallback. Legacy participants without a terminal anchor do not enter the default result. Explicit
`--agent NAME` keeps the label-wide, database-only view, including closed peers and unanchored legacy rows.
Two Pi helpers in the same swarm therefore do not see each other's verdicts by default. This read selection
does not change participant keys, identity checks, DB schema or explicit-query access, and writes no delivery
events (ADR 0018).

Direct status, explicit live handoff and direct server stop bypass the guard for
recovery; they are not invoked automatically. Low-level API and direct binary
clients remain separate. Ping and operation are not an atomic version lock:
ordinary live handoff can replace the server between them. The operation may
succeed or fail against the replacement, and a lost response is not proof of no
side effect. No retry, replay, recursion, new overall timeout or receipt authority
is introduced. Future low-level CLI routes require an explicit admission decision;
the present guard placement is not compiler-enforced route enumeration.

## 9. Fork engineering discipline

- zynk-native code in **NEW modules**: `zynk_db`, `zynk_messages`, `zynk_receipts`, `zynk_retrieval`,
  `zynk_header`, `zynk_response`. Touch upstream files ONLY at API/CLI dispatch + integration hook
  points. Maintain an explicit **fork-patch ledger** (`docs/zynk/fork-patch-ledger.md`) so
  `git merge upstream` stays survivable.
- **Rebrand: minimal** — binary/brand/docs/config/socket-path + `ZYNK_*` env (keep `ZYNK_*` compat
  during migration). Keep internal module/API names close to upstream to minimize merge cost. Avoid a
  global internal `zynk`→`zynk` rename.
- New socket methods (`zynk.message_received`, etc.) are additive and clearly fork-owned.
- **Runtime isolation for testing** (hard rule §0.2): isolation via the `app_dir_name()` rebrand
  (debug `zynk-dev` / release `zynk`) → config/state/socket tree relocates off `~/.config/zynk` by
  construction, + an isolated `CARGO_TARGET_DIR`, + the fail-closed preflight. (No binary rename in M0;
  broad `ZYNK_*` explicit-override env aliasing is a later complete rebrand task.)

### Test-only paint evidence

The monolithic paint regression may retain its evaluated outer-PTY capture when
`ZYNK_TEST_PAINT_EVIDENCE_ROOT` names an existing canonical, current-user-owned
mode-0700 directory. The isolated verification runner supplies a fresh on-disk
root explicitly after clearing inherited `ZYNK_*` variables. An unset input
means `NOT_REQUESTED`; invalid input or a returned storage error means
`RETENTION_FAILED`, with no temporary-directory fallback. This input is read
only in test code, not a production or debug-build configuration seam.

The reader retains ordered chunk endpoints, its state and a metadata-completeness
flag alongside the original bytes. It still appends before checking the two-MiB
cap, permitting one 8192-byte read of overshoot, and records at most 4096 chunk
endpoints. Metadata loss does not discard raw bytes. At either instrumented
failure site, the exact snapshot used by the assertion supplies the digest:
emit `MPD_EVALUATED`, attempt retention, emit `MPD_RETENTION`, then execute the
unchanged assertion or panic. There is no post-panic snapshot. Returned diagnostic
errors do not replace the original panic; blocked synchronous storage, abort and
OOM are outside that guarantee. Metadata bookkeeping may affect test timing.

A successful receipt binds private `raw.bin`, `manifest.json` and `complete.json`
files, including geometry 106x34, trigger, watermark and nullable clean length.
Files and directories are synced before success; the completion file alone does
not prove the final directory sync. The evidence root is outside fixture cleanup.
The cooperating single-writer assumption does not defend against hostile
same-UID path replacement. Raw evidence is binary terminal output, not text to
print directly into a terminal.

The test-only `ZYNK_TEST_PAINT_REPLAY` input names a private bounded JSON request
with `artifact_directory` and the independently supplied `evaluated_sha256`.
Explicit invalid input fails instead of falling back to the driver's always-run
synthetic control. An external replay requires `MPD_REPLAY` with `requested=true`
and matching input/artifact digests, not merely a passing driver test.

Replay uses the vendored parser and fallible viewport, active-screen and
synchronized-output queries. Zero scrollback is a declared outer-terminal
observer parameter, not the inner panes' configuration. Reader chunk endpoints
are samples, not displayed frames. A separate byte-prefix pass is capped at
65536 observations; legacy regex observations at chunk endpoints have a 64-MiB
cumulative prefix budget. Both passes record actual submitted-byte counts and
hashes. Geometry, ordering and artifact integrity are checked before accepting
completion; constructor/query errors, capture cap/error, missing metadata and
budget exhaustion retain positive observations but make results indeterminate.

Facts are independent: `RAW_LITERAL_ABSENT`,
`NO_CELL_MATCH_AT_OBSERVED_PREFIXES`, `CELL_MATCH_OBSERVED`,
`LATER_CELL_ABSENCE`, `CELL_REGEX_DISAGREEMENT` and `INDETERMINATE`.
Disagreement means cells match while the same-prefix legacy regex does not;
the watermark applies only to its cleaned-text predicate. Neither raw absence
nor sampled absence establishes never-painted output. Later absence does not
distinguish clearing, scrolling or a screen switch. `READING` and even `EOF` do
not establish that every intended producer byte was captured. These prospective
observations do not recover or explain the earlier unretained paint failure.

## 10. Open / deferred (named)

- Embedding model final pick (bge-m3 vs multilingual-e5-small) — bench on-device at impl.
- ANN (HNSW via usearch/hnsw_rs) only if brute-force sqlite-vec slows at scale (>~1M messages).
- `processed` stronger-confirmation state — define when an integration/operator supplies it.
  (`observed` is a DEFERRED alias, NOT a second `event_type` — see §6.)
- Exact `zynk.message_received` integration handshake per agent (claude/codex/pi) — impl detail.
- Production binary cutover: retire the frozen `zynk` v1.5.1 wrapper binary when the fork installs `zynk`.

## 11. Process / milestones (next)

Phase 1 (this doc) → ADRs in `docs/zynk/decisions/` (rebrand strategy; zynk-layer architecture;
message/DB/delivery model; runtime isolation) → writing-plans → subagent-driven implement (Opus) →
decorrelated review (Codex/Claude, peer-first) → operator gate per milestone. Roles assigned by the
operator per cycle. NO publish/push before full local test + operator gate (§0.1).
