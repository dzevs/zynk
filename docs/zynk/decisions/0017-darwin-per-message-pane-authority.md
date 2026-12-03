# ADR 0017 - Darwin per-message pane authority

- **Status:** Accepted 2026-12-03 for architecture and operator-selected contracts; implementation awaits its Major-tier gates.
- **Amends:** ADR 0014 for Darwin caller transport and ADR 0016 decision 2 for Darwin authority. Linux principals and transport remain unchanged.
- **Scope:** M0b; required before a macOS release.

## Context

M0a restores native Apple Silicon operation but deliberately refuses
caller-bound Unix-socket requests. Darwin socket peer snapshots do not
establish who wrote a particular request. Socket-holder enumeration is
also not a per-message principal. Inheriting a registered Mach send right
does not cover ordinary fork/exec pane descendants.

Native proofs established a kernel audit trailer on each Mach message,
a public audit-token generation witness, and one-shot per-user launchd
MachServices with receive-right transfer. Production must integrate these
primitives without replacing the existing foreground server, detached
server or monolithic TUI, or weakening the pane-tree receipt contract.

## Decision

1. **Per-message authority.** On Darwin the caller-bound set is
   `pane.report_agent`, `pane.report_agent_session`,
   `zynk.message_received`, `pane.input.set`, and `pane.current` with
   `caller_pane_id`. Each request carries a complete kernel audit trailer.
   Require matching UID and a live PID/pidversion witness through public
   interfaces such as `proc_pidpath_audittoken`. Establish the existing
   native PID/start-time pane ancestry and revalidate the sender before
   mutation. Unknown, stale, reparented, foreign or unreadable principals
   refuse. Detection, labels, environment and JSON PID claims grant nothing.
   Preserve selected-process argv, managed-resume allowlists, Codex
   `--no-daemon`, and message/session/runtime receipt checks.

2. **Unix refusal.** The five Darwin caller-bound methods never gain
   authority through Unix. A private typed caller proof is constructed
   only by the Mach receiver, not by deserialization or a caller field.
   Other methods stay on Unix; Linux retains its existing transport.
   In-pane self-assertion remains the ADR 0014 model, not attestation that
   an integration binary ran.

3. **Registrar and executable binding.** Keep the existing application
   process. A transient one-shot per-user launchd job checks in for a
   MachServices receive right and transfers it to that process.
   Use no LaunchAgents/LaunchDaemons file, login item, SMAppService,
   demand-started server, supervisor or replaced pane bootstrap port.
   Pin the zynk executable's device/inode at owner start. Require the
   submitted job PID to match the registrar's audit PID/pidversion and
   its public audit-token path to resolve to the pinned file. A changed
   on-disk executable refuses registration, not silently different bytes.

4. **Namespace ownership.** A new Darwin exclusive guard protects the
   canonical effective API socket namespace and UID. Pin owned directory,
   lock and descriptor identities; never unlink a contended lock.
   Inspect existing public sockets so a legacy owner is not bypassed.
   Bind label, domain and runtime generation under the held guard.
   Publish readiness, recover stale state and transfer ownership within
   that transaction. Unknown, live, foreign or unreadable owners refuse.
   Negative inspection alone is not proof of death. Only an exact owned,
   provably dead generation may be recovered. Normal stop removes its
   exact job; crash residue, if any, is inert and cannot demand-launch a
   program. Same-label lookup must work across supported GUI/background
   contexts in both directions.

5. **Availability and startup identity.** Failed, missing, denied or timed
   out registration must not fail server startup or stop panes/terminal
   operation. Report authority unavailable and its cause in status, keep
   typed M0a refusals, and never fall back to Unix authority.
   Prevent a SessionStart identity report from being lost during setup:
   use a bounded readiness barrier before first pane execution or bounded
   integration retry on initializing refusal. Measure setup latency at
   the initial checkpoint; a median above about 500 ms requires review.

6. **Bounds and helpers.** The Mach caller-bound path accepts requests up
   to 1 MiB and replies up to 8 MiB in one bounded OOL region. An oversized
   serialized reply returns `response_too_large` with actual and limit byte
   counts in context; never truncate or fall back to Unix authority.
   For `pane.report_agent`, `pane.report_agent_session`,
   `zynk.message_received` and `pane.input.set`, prove the success reply
   fits or check its size before any side effect. Read-only `pane.current`
   may refuse after serialization. Linux, Unix and other methods acquire
   no new limit. Bound queues, rights, OOL regions and all deadlines.
   A bundled integration helper accepts exactly one typed
   request on stdin, permits only this roster and has a hard timeout.
   Spawn it as a real pane descendant, without a shell, detach or generic
   relay. Bump changed integration assets and verify parity.

7. **Live handoff.** Extend the existing non-bootstrap handoff with
   explicit Darwin capability negotiation and sole receive-right/guard
   ownership. Quiesce admission before transfer; activate the successor
   only at the existing commit barrier. Pre-commit rollback restores the
   old owner, sockets, readers and workers without duplicate authority.
   Unknown ownership refuses rather than creating another receiver.
   Post-commit missing acknowledgment does not authorize replay.
   A Darwin M0a-to-M0b or M0b-to-M0a handoff rejects before commit; no
   macOS release predates this change. With the extension absent,
   Linux handoff handshake bytes and behavior remain identical.

8. **Verification.** Remove all 103 M0a Darwin exclusions with native
   positive coverage, retaining Unix and stale/foreign-principal negatives.
   Verify real helper ancestry, executable replacement, setup degradation,
   cold-start races, cross-domain lookup, lock transfer, every handoff
   boundary and rollback. Keep Linux parity. Native macOS pre-push gates
   and hosted macOS 15 floor evidence are both required. Registration,
   cross-domain lookup, lock transfer, rollback, degradation and latency
   form the initial checkpoint, not final M0b acceptance.

## Consequences

- The initial 1 MiB reply proposal was disproved by valid existing label
  and custom-agent fields. The operator selected the 8 MiB Mach-only
  reply contract on 2026-12-04 before transport implementation.

- Native Darwin integrations use Mach only where caller authority is
  required; old direct-Unix callers retain explicit refusal.
- Authority can be unavailable while the server remains useful. Status
  must distinguish that state from a working receipt/identity channel.
- A private receive-right lifecycle and registrar are necessary; their
  labels and owner records are not themselves credentials.
- Accepted ADR texts and historical receipt provenance are not rewritten.
  Release, install, distribution and all Major-tier gates remain separate.
