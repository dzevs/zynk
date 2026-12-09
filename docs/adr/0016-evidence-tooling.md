# ADR 0016: Native Evidence and Public-History Gates

Date: 2026-12-09. G19 author tooling; implemented, pending Gate-2 verification.
Authority: frozen M1 P10/sections 70-71; msg_ba3e006e814f8954 approves the G19
plan and requires tree/history privacy checks and worktree-scoped hooks.

Node builtin modules implement fresh author tools, not a product dependency or
new backend mechanism. No upstream helper, workflow or scanner is imported.
`check` remains strict lint plus the complete default Rust and tool suites.
Per msg_3808027498855f95, nextest0.9.146 runs each test in its own process,
with zero retries, all() and no fail-fast. Doctests remain cargo test --doc.
The two exact-child stale-socket/overload controls remain as defence in depth;
all cases, expected values and existing per-case deadlines stay unchanged.
`parity` adds named contract subsets, never substitutes for the unfiltered
suite. `full` runs default and optional fastembed hermetic suites; it needs
the pinned ORT native dependency provisioned before an offline invocation.
It never downloads or runs a model. Run `cargo fetch --locked` first, and the
initial opt-in build without offline mode when provisioning ORT. An unavailable
dependency is a failure, never a skip or a model fallback.

`gate` scans every selected public working-tree file, every historical path,
unique historical blob and commit message reachable from HEAD on this orphan
lineage. Gitleaks scans both the materialized public tree and the same complete
HEAD history, with default rules, no ignore file, baseline or inline allowance.
The additional private-content rules have no path/self-exemption. Synthetic
fixture values are composed at runtime, so policy/tests need no exception.
The provenance shape and carried artifact hashes, application license and
no-multiplexer dependency boundary are checked too. History is not rewritten
to repair a disclosure; any historical finding stops publication for review.

The pre-commit and commit-msg files are invoked explicitly through `just
pre-commit` and `just commit-message FILE`. No `git config`, shared hooks-path
change or hook bypass is made. An existing checkout-relative hooksPath also
finds these files in the v4 checkout only; main's files/config stay unchanged.
The commit hook requires an explicit absolute isolated Cargo target.
The runner removes every inherited GIT_* selector before invoking checks;
fixtures independently do the same and explicitly name only their owned Git
directory/work tree. Identity/config choices are scoped command arguments,
not reintroduced environment selectors. An actual disposable-hook regression
checks ref, tree, index, config and file isolation. This corrects the local
pre-commit fixture incident recorded under msg_ca995a12965b0910; no history
repair or publication permission is inferred from a passing harness.

`release-audit` builds and tests the actual default release binary. It runs in
a private runtime with a legacy-socket tripwire and byte sentinels, verifies
static/config/F4/removed-test-mode refusals and no state mutation, and checks
standalone native dependencies and Mac arm64/minos 15.0. M1 server run must
still refuse backend_unsupported: no fake release input or invented backend
identity. This Darwin Unix refusal is NOT M2's per-message Mach authority
proof. Harness fixtures are explicitly not product-release evidence.

Full Major evidence runs only after code Gate-2/Gate-3 approval at the final
SHA, once per milestone. The operator separately authorizes the candidate
push and one hosted attempt. CI definitions do not authorize their execution,
main promotion, installation, publication or a live-runtime change.

The read-only workflow pins actions, versions and download checksums. It uses
Linux x86_64 and macOS 15 arm64; SDK15.5 and minos15.0 are asserted, with no
newer-SDK fallback. Native Mac local builds remain on the build account and
execution on the real account. Hosted jobs execute in their own runner user.
Author-tool targets are separate from the product target. No persistent
credentials, secrets, self-hosted runner, deploy or release step is defined.

Primary version sources (read 2026-12-09):
- https://github.com/casey/just/releases/tag/1.59.0 (SHA256SUMS)
- https://github.com/gitleaks/gitleaks/releases/tag/v8.30.1 (checksums.txt)
- https://github.com/nextest-rs/nextest/releases/tag/cargo-nextest-0.9.146
- https://nexte.st/docs/ci-features/archiving/ (native build/run account split)
- https://github.com/actions/checkout/tree/d23441a48e516b6c34aea4fa41551a30e30af803
- https://github.com/actions/setup-node/tree/249970729cb0ef3589644e2896645e5dc5ba9c38
- https://github.com/actions/runner-images/blob/d92e4bae841790a9fe83513785674146a7ca64d6/README.md
- https://github.com/actions/runner-images/blob/d92e4bae841790a9fe83513785674146a7ca64d6/images/macos/macos-15-arm64-Readme.md
