# V4 development and review workflow

An operator assigns implementation and review roles and authorizes external
or irreversible actions. The implementer authors and verifies the change;
Gate-2 reviews the exact implementation; independent Gate-3 reviewers check
its declared scope. Nobody approves their own work.

## Plan and tier

Record the goal, base SHA, paths, contracts, risks and required evidence before
implementation. A reviewer confirms the tier or raises it. The current
operator decision overrides generic defaults; never downgrade silently.

| Tier | Scope and gates |
| --- | --- |
| Light | Bounded docs or fixes without a contract change; first reviewer reply is Gate-1, followed by just check, just gate and Gate-2 diff review |
| Standard | Bounded behavior or tooling; short Gate-1 proposal, red-first evidence, Gate-2 and one bounded read-only Gate-3 with an arbiter and at most three lanes |
| Major | Identity, wire/schema, architectural or release-line changes; full Gate-1 and frozen acceptance specification, Gate-2 and specification-bound Gate-3 |

Each tier retains the operator gate for push, merge, promotion, tags, version
changes, installation, publication and release. A proposal or passing check
does not grant those actions. Hosted CI runs only after the applicable push
decision; it is evidence, not permission to merge.

## Implement and verify

Use an assigned branch and a worktree under `.worktrees/<type>/<slug>/` in
the primary checkout. Keep CARGO_TARGET_DIR absolute and isolated. Use a
short owned TMPDIR for isolated socket fixtures. Keep installed runtimes, databases,
config and other projects untouched. Write red controls before changed
behavior and keep the failed log. Use precise staged paths, signed lowercase
conventional subjects and the normal hooks; no bypass is allowed.

Run just check and just gate on the final candidate. Gate-1 states any extra
native, optional-feature, release-audit, fault or performance evidence.
Standard evidence is a plain command/exit/count record plus red/green logs;
use a simple signed manifest when required. Release audit is needed when
update/release behavior changes, not for every docs change.

Major evidence runs once on the code-approved final SHA: required Linux and
native Mac lanes, full default/optional suites, release audit, declared native
P10 rows and bounded faults, then authorized hosted checks and the signed
completion record. The acceptance specification controls the exact matrix;
fixtures never substitute for real native acceptance. Additional evidence
machinery is opt-in rather than an implicit requirement.

Declare CPU measurement schedules and resource counts before measuring.
Use owned load and record host context; never ask another project to pause.
Native Mac evidence uses the pinned SDK 15.5 and deployment floor 15.0;
preserve native HOME and TMPDIR, record the actual environment and preserve build/executor separation where
required. Review mutations use separate copies and targets so a shared cache
cannot silently substitute an old artifact.

## Review and stops

Submit one exact signed SHA with its diff and evidence. Freeze the branch and
worktree through the consolidated verdict. Reviewers experiment in isolated
copies. Changes after a verdict form one bounded successor with the required
delta review. Unreviewed work is IMPLEMENTED / PENDING VERIFICATION.

A failed gate is a stop, not a reason to bypass it. Deterministic author-tool
or fixture hygiene can be corrected with the failed log and diagnosis retained;
no assertion may be weakened. Product failures, flakes and uncertain evidence
need one reviewer disposition before another attempt. Escalate repeated stops
or an exceeded agreed budget to the operator instead of silently retrying.

Use the audited messaging conversation for proposals and verdicts. Discover
the installed surface and target before sending; a submission receipt does
not prove comprehension. Address the same messaging world as the request.

## Public history and promotion

just gate scans tracked/indexed files plus non-ignored untracked working bytes and validates
provenance manifests, public content, default secret rules, application
license and dependency sources. Historical checks cover the complete v4
lineage before promotion and the validated old-main-excluded range after it.
The pinned root, parent order and tree equality prevent a different history
from becoming an implicit exclusion. See ADR 0016's promotion addendum.

The planned promotion is a separately approved two-parent commit: pinned
old main first, reviewed v4 tip second, and exactly the v4 tip's tree.
Preservation of v3/maintenance belongs to that gate. No automatic bridge,
history import or live path switch accompanies a source change.

V4 Checks runs Linux and macOS 15 arm64 jobs plus check-required. Both native
jobs must execute and pass for promotion; an unacquired Mac runner is not
floor evidence. The exact frozen promotion candidate needs its native Mac
check and a green hosted floor before it can move forward. The unchanged
pull_request synthetic-merge edge is documented in the ADR addendum; any
workflow remedy needs its own reviewed decision.
