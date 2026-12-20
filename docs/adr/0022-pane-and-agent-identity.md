# ADR 0022: Pane and agent-kind identity

Status: accepted design, implementation pending review.

## Decision and scope

The operator approved dropping the agent session layer on 2026-12-13,
relayed in msg_94bde8dc64a3bb9e. Gate-1 msg_bdf3d3613286d7dd approved this
Major milestone from the M3 base. The follow-up msg_0b9e0cc0f7693060
settled whoami, historical requests and the local IPC transition.

This is a cooperative single-operator system. Agents run under the same
user on the operator's hosts. Zynk verifies the correct pane and agent kind,
the intended destination, duplicate effects and honest delivery outcomes.
Same-user forgery scenarios are outside this design and its review scope.

The caller's pane comes from the existing native process placement proof.
Its agent kind comes from that pane's live Rex program_status. Claude,
Codex, Pi and agy use this same model. The exact app string antigravity
maps to the label agy. Without OSC 7501 status, a fresh agy endpoint is
plain and receives body-only input.

Gate-3 dispositions msg_24360b5894f809c5 and msg_54825a287fdd61b9, clarified
by D3-01 in msg_69c92d287b8d2d35, make the status contract explicit: the
label is the kind in the Rex status record. Zynk pins the current PID,
birth and UID of that record's owner, with sender-specific descent. These
current pins do not establish historical generation continuity or prove
that the same process existed at report time. There is no
current-foreground equality for labeling. Rex API31 attributes a report
to the foreground process when it arrived; OSC 7501 keeps done/error
across process exit and shell prompt, and may keep idle.

The target input fence is unchanged: the current foreground must be the
owner or its descendant (ADR 0019). Separately, the supported-use
precondition is that the agent itself is the foreground owner when it
reports. Launch it directly from an interactive shell, as the pane
command, or via exec (including npm shims). A wrapper that stays alive
after its agent child exits is
outside that boundary. Its retained label can survive until Rex's next
status change; another tool branch beneath the wrapper may be labeled as
that agent, and a target message may be typed into the wrapper's terminal.
This is the documented worst case. Agent state belongs to Rex; zynk adds
no process-name checks, hooks, sessions or environment heuristics for it.
The cooperative correctness model remains unchanged.

Agent conversation IDs have no identity role. Zynk never reads
program_resume_records. Rex manages resume. The Codex G05 binding store,
SessionStart admission RPC, hint checks and observer subscription are
removed. The agy reporter and hook machinery from the preceding design
are not included. Earlier session-based decisions remain historical.

Native caller/owner/tree and foreground checks remain. Live status is
checked again before input. Existing negative owner pins prevent transient
status removal from changing a still-live agent into a plain endpoint.
Their retry lifecycle remains independent of the removed G05 observer.
Rex version/API pins, terminal routing and the M3 link lifecycle remain.

## Visible behavior and compatibility

- whoami reports the pane and its live agent kind. who and status retain
  honest route/readiness reporting. New parties, responses and headers
  carry no agent session IDs, identity tiers or session provenance.
  Degraded topology rows use the existing identity_verification field.
- All four integrations install, inspect and uninstall only the managed
  skill. Their hook field is not_required. The legacy internal command
  codex-session-start immediately prints {} and succeeds without reading
  stdin or contacting the service. Existing hooks.json files remain
  untouched, including old v4, v3, Rex and user entries.
- Codex accepts any launch flags when native attribution succeeds. A
  shared app-server daemon can spawn tools outside the requesting pane's
  tree. That case keeps caller_outside_backend and suggests running Codex
  with --no-daemon or without its shared daemon. Neither thread IDs nor
  inherited REX_BLOCK/REX_SERVER values select or redirect a pane.
- Peer revision 2 carries the new identity contract. Both hosts upgrade
  together; mixed revisions fail before input. Local IPC major 5 removes
  the session RPC, so CLI and daemon upgrade together as well. The
  application remains on the v4 release line.
- Optional historical fields and SQL columns remain readable. New
  participant rows use NULL session columns and pane/kind participant
  keys. No schema migration or history rewrite is needed. A request
  retained across this pre-cutover identity change may refuse with
  request_conflict. It never causes a new input effect through a retry.

Rex terminal session/block locators, store instance scope and zynk
conversation/message/request IDs remain part of routing and the ledgers.
Body purity, force audit, endpoint-scoped inboxes and uncertain-delivery
reconciliation retain their existing contracts.

Local `send`/`reply` and `pane`/`wait` target selectors share one pure selector
helper: full `block:<uuid>` or bare `<uuid>` (case-insensitive), exact Rex block
label, and `>= 6`-character case-insensitive hyphen-free hex UUID suffix,
resolved across all local terminal blocks (`com.superlogical.terminal` on the
local host). Session names are never selectors, and v3 pane IDs (e.g. `w4:p10`,
`w1:t2:p3`, `pane:w4:p10`) fail before block lookup with guidance toward
`zynk pane list`. Any selector matching more than one block (same kind or
cross-kind, such as a label matching another block's suffix) refuses before
input with `{id, label, session}` candidates sized to stay within the 4096-byte
unresolved-error budget (retaining `truncated`, `total`, and `(+N more)` when
capped, with control characters escaped in human text). Selectors introduce no
new identity source; storage, JSON, replies and history remain keyed by the
canonical native pane.

## Verification

Red-first checks cover status-only admission, plain endpoints, skill-only
integration, legacy no-op and the revision transition. Owner/kind-change
controls replace obsolete session-change controls. Native P10 covers both
hosts, real tool-shell attribution and the shared-daemon refusal, dialog
refusals, the combined four-agent cohort and affected M3 recovery paths.
Review covers cooperative correctness. Publication and live cutover remain
separately gated.

P10 records shell, pane-command and npm-shim launch evidence on both hosts.
It also observes a wrapper surviving its agent and records what Rex
retains; that informational observation is not a stop. Deterministic
ingress and pre-input controls pin the retained-label behavior.

## 2026-12-20: Rex compatibility

The Rex version and API pin in the identity decision is superseded by the
capability admission addendum in [ADR 0019](0019-local-rex-and-native-authority.md).
The native pane, owner and terminal routing proofs keep their existing contract.
