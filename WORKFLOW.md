# V4 Development and Evidence: M2

Codex implements; Claude reviews Gate-1/Gate-2; independent reviewers perform
bounded specification-bound Gate-3; the operator gates promotion, push, install,
tag, publish and release separately. No self-approval or hook bypass.

P10 was approved by the operator on 2026-12-08 (msg_2c7866cbdcff5632) for v4
milestones only. It does not change the paused upstream-catch-up workflow.

Frozen M1 source of truth: V4-SPEC-V5.md, sha256
da59f5e7f23d871d70d7da870cae0086c67808762076a92011020c4969f4030c.
The accepted V4-REQUEST-EPOCH-DELTA-V1.md (d5b64ca6) is also binding.
The accepted V4-DB-ADMIN-DELTA-V1.md (2cf9b372), msg_cff750d4699922f5,
adds the leased foreign administrative state and explicit relocation only.
The internal fake-peer contract V2 (a4f12613) and exact 0007 DDL (504840c5)
are accepted in msg_0ae42884b7c4b26d. M1 includes the store/engine destination
copy, local order and query-only peer reconciliation contracts, with
peer_record_invalid and external-parent projections. Actual transport remains
M3; there is no M1 peer IPC method or release fake producer.
The accepted V4-CONFIG-HEADER-STATUS-DELTA-V1.md (d5d20c5f),
msg_eab0e98d1220a999, adds config-only instance, full/compact fields and explicit
off/fastembed. Fake embedding/input providers are test-only. Default off neither
enqueues work nor creates vec tables; vector/hybrid while off refuses explicitly.
Retrieval refinement msg_2f0d8d6089ed73ee adds explicit query modes, model_dir
and writer-only backfill. Model work is in-process, one bounded call; a deadline
discards late results without starting another call, and runtime shutdown is
bounded before process exit. No hidden model-child CLI/protocol is authorized.
M1 closed on e7307d314e549a659190140a13b0de177335c313, msg_be81fdeb59121371.
M2 authority: operator "mulai M2 sekarang", msg_ba8d080952a42fa6. The M2 design,
selection manifest V4 and 0009 DDL are approved with conditions in
msg_ce1a672c91e8caf0. M0/M1 source archives and evidence remain immutable.
Main's WORKFLOW is not changed.

Before any commit containing carried v3 code, Claude approves its per-function,
artifact, history/blame and dependency manifest. Before appended migrations
are implemented, their final DDL receives Major review. Fresh v4 code can be
written red-first during document/manifest review. No review approval is inferred
from the author's checks or a previous milestone's unchanged claims.

For behavior changes retain red-first evidence, final-source focused Linux/native
parity and check results. Freeze each submitted candidate during consolidated
Gate-2 and Gate-3/delta review; review probes stay outside the candidate.

After code approval, run full Major evidence once on the final milestone SHA:
Linux lint/check/gate/parity/FULL/release-audit, complete native pre-push including
Clippy/check/release audit/Mach-O arm64/minos 15.0/standalone/Unix refusal, selected
causal faults (cap 20), one separately authorized candidate push and hosted Linux
and Mac run, then signed Layer B. A correction needs red-first/delta review and
a new exact SHA. Check every gating exit before push, freeze or submission.
Never silently rerun a failed acceptance step.
Source-mutated diagnostic/fault worktrees use separate build targets, never the
normal worktree's cache. Before accepting staged test binaries, verify dep-info
names the intended source root as well as checking source/artifact hashes.

M2 covers local Rex authority, input, integrations, services and the local
three-agent matrix on both hosts. Follow the milestone-to-AC partitions: fake
tests never close real M2/M3 product rows. The order is authority and Rex
reads, input/proofs and offline store, hooks/services, then the native cohorts.
Wrong-generation input in a native causal check is a named STOP, not unknown
acceptance. Local signed commits are allowed after
the carry manifest gate; pushes/hosted need the operator's word at that point.
Build under an isolated /scratch target after mount/space preflight; native
builds use the zynk account/pinned SDK and execute as zevs. Record ambient HOME
and TMPDIR for every native run and the actual user-service environment. Never
override them to canonical paths in native evidence. Owned M2 hooks and jobs
follow the kickoff's append/backup/remove-only custody; no credential copy or
default-root DB in fixtures. Record v3 before/after hashes. Pin agent versions
per cohort row and re-pin at P10.

Submit one frozen SHA for consolidated Gate-2, then Claude arranges the bounded
specification-bound Gate-3. Freeze through consolidated verdicts; probes use
isolated copies. Full Major evidence runs once after code approval per P10.
Stop on evidentiary failures; pure tooling/hygiene fixes are retained/reported,
not silently retried or sent back through Gate-1. Layer C is off.

M3 and later require a separate kickoff. No main move, install for real use,
tag, publish, release, live v3 change or A2 resume is authorized by M2. Known
proof gaps refuse, never fall back to labels, another transport or an
unreported session. No cross-host work in M2; never change Rex host entries.
