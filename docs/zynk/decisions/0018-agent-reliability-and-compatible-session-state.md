# ADR 0018 - Agent reliability and compatible session state

- **Status:** Accepted by operator on 2026-12-05 for the contracts below; implementation awaits its Major-tier gates.
- **Amends:** ADR 0014's unchanged-shape assurance for the additive fields below and ADR 0017's live-handoff metadata contract, not their caller principals or receipt rules.
- **Preserves:** ADRs 0002, 0003, 0009 and 0015 for delivery, persistence, body purity and prompt submission proof.
- **Scope:** The A2 agent, integration and reliability milestone on Linux x86_64 and Apple Silicon macOS 15+.

## Context

Agent reliability fixes intersect session restore, prompt observation and live
handoff. Treating those changes as ordinary detection fixes would conceal their
public and persisted contracts. This decision names the permitted extensions
before implementation and keeps detection, stored session intent and live caller
authority separate.

The operator selected all recommendations in the A2 change register. The bounded
detection, integration, CLI and worker fixes remain Standard changes; the six
contract slices below require Major evidence and review once for the containing
candidate. This is not a release or permission to change other contracts.

## Decision

1. **Default inbox read scope.** Without `--agent`, resolve the caller to its
   stable terminal identity in the current socket namespace. Do not broaden to
   the shared agent label or include legacy participants without a terminal
   anchor. Explicit `--agent` remains label-wide. Two same-label helpers must
   not see each other's verdicts by default. This is read selection, not an
   access-control boundary against explicit queries or same-UID database access.
   Query paths still write no delivery events and need no database migration.

2. **Prompt activity and deadline (M-P).** Repair activity observation and total
   wait-budget accounting around the existing single admitted input item,
   delayed Enter suffix, baseline and F4 submission proof. Do not import a
   second-stage actor submission protocol. The optional wait cannot restart its
   budget after dispatch. A later timeout never undoes or repeats a proven
   submission, appends a compensating failure, or fabricates a receipt.

3. **Interrupted sessions and restoration (M-S).** Preserve the confirmed layout
   before interrupted-pane removal. An automatic empty replacement must not
   overwrite it; newer intentional changes still win. Serialize saves while
   retaining exact writes, caller-owned temporaries, file sync, atomic replace,
   parent sync, symlink semantics and separate session/history files. A failure
   after replacement still finishes history handling and reports durability
   honestly; there is no file-pair transaction or rollback claim.

   Keep unavailable saved directories or shells as non-running placeholders
   with their saved layout, cwd, label and session intent and an observable
   cause. They are not a fallback HOME shell, a ready agent or receipt authority.
   Keep the fork's ordinary CWD selection rules.

   Add an optional history `layout_fingerprint`: SHA-256 of the paired structural
   snapshot's deterministic normalized JSON. Matching tagged history restores;
   mismatching tagged history is ignored with a diagnostic, not deleted.
   Untagged legacy history keeps its existing behavior. The fingerprint is
   correlation, not authentication. Old required fields and versions remain
   compatible. No new retention, pruning, logind or global-signal policy is added.

4. **Actual completion (M-C).** Add optional `completion_seq` to agent information
   and track genuine work completion separately from state transitions. Initial
   idle and session rollover do not count as finished work. Keep the old sequence
   and response fields, default missing new fields, and preserve the fork's panel
   layout, glyphs and green +N presentation. Old ordinary clients remain usable.

5. **Fresh-pane environment (M-E).** New panes identify their terminal program as
   zynk and remove inherited outer-terminal handles and agent nesting/session
   markers. Both Codex session-hint keys remain scrubbed.
   `CLAUDE_CODE_MESSAGING_TOKEN` is deliberately not inherited: it is a parent
   child-session capability, not an API credential for a fresh pane. Preserve
   unrelated API credentials, locale, display and SSH policy, already-supported
   explicit environment overrides and reserved pane-identity injection/removal.
   Environment variables never establish caller authority.

6. **Hook metadata through live handoff (M-H).** Extend runtime metadata with an
   optional field for bounded hook presentation/session state and its live
   owner/generation binding. The importer must revalidate that binding before
   activating the state. Unknown, stale, reused or unreadable principals never
   gain authority from transferred metadata. Missing fields keep the old
   conservative behavior. Cold session metadata remains observation only.

   Never deserialize `AuthorityProof`, encode Mach rights into JSON or bypass
   an identity/receipt check. Keep the existing handoff size and descriptor
   bounds, guard and receive-right custody, commit barrier, admission cancellation
   and rollback. Linux handshake bytes remain unchanged. Test old/new payload
   compatibility separately from that handshake guarantee.

7. **Letta integration and resume (M-L).** Add an explicitly installed Letta
   SessionStart integration, its integration target/status and known-binary
   resume from validated session selectors. A conversation selects
   `letta --conversation ID`; `default:AGENT` selects
   `letta --conversation default --agent AGENT`. Empty or malformed selectors
   refuse. The hook never supplies an executable command or arbitrary flags.
   Its stdout stays empty on every path because the host can inject hook output
   into a later prompt. Keep the existing trust workflow, pane-descendant helper
   routing, executable/PATH resolution and time bounds. No automatic install or
   new receipt-capable classification is introduced.

8. **Unchanged authority and persistence.** Preserve exact selected-process argv,
   the flag allowlist, exactly one Codex `--no-daemon`, retained `--yolo`, managed
   resume and `shared_codex_daemon` refusal. Codex installs SessionStart at 10 s
   only, without Interrupt. Do not adopt WSL comm-only probing or self-reported
   resume commands. Hook trust, existing receipt classes, body/hash/FTS and old
   database identities remain unchanged. No database migration is permitted.
   Darwin's five caller-bound methods, Mach budgets, kernel proof and raw-Unix
   refusal remain as in ADR 0017. Linux Unix credentials remain unchanged.

9. **Compatibility and verification.** Pin old and missing fields, explicit
   new-target requests and old-server rejection without narrowing unrelated
   public limits. Use red-first native regressions with Linux as the shared
   oracle, real-pane hook/resume and authority negatives, exact full checks and
   release audit, and bounded causal faults. Native macOS pre-push checks and
   hosted macOS 15 floor checks are both required. One final Major evidence
   packet and bounded independent review cover the candidate; acceptance,
   merge, push, install and release remain separate gates.

## Consequences

- Detection and stored session intent still cannot manufacture authority.
- The new optional fields are explicit compatibility work, not a DB migration.
- Integration changes are installed only on request. Changed asset markers can
  show outdated status on Linux too until the integration is reinstalled.
- Background/suspended-agent observation and retained-event draining belong to
  the later measured runtime milestone, not this change. New lifecycle replay/
  errors, client-side shell relocation and global startup defaults stay excluded.
- A stable helper for preserved panes whose original binary disappears and
  which have no zynk on PATH remains a macOS release blocker, not a silently
  widened development-build guarantee.
- Accepted ADR texts are retained. This decision adds only the stated contracts;
  any further authority, schema, startup or visible behavior change needs review
  and an explicit operator disposition before implementation.

## Alternatives Rejected

- Treat all upstream agent fixes as Standard despite their session/wire effects.
- Grant identity or receipts from detection, environment, cold snapshots or an
  unvalidated handoff owner.
- Broaden default inbox reads to every terminal sharing the caller's label.
- Keep only Letta detection while leaving its resume half without an owner.
- Lose exact argv through comm-only probing or trust a self-reported resume
  command. These would weaken the retained managed-resume contract.
