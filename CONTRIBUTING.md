# Contributing to v4

Discuss contract changes before implementation. Describe the problem,
expected behavior, affected paths and proposed evidence. Follow WORKFLOW.md
for Light, Standard and Major review and the separate operator gates.

Use the toolchain in rust-toolchain.toml and the author tools pinned in
scripts/ci-tools.mjs. Set an absolute isolated CARGO_TARGET_DIR outside the
checkout and a short owned TMPDIR for isolated Unix-socket fixtures. Preserve
native HOME and TMPDIR for host evidence; use explicit ZYNK_CONFIG, ZYNK_STATE
and ZYNK_SOCKET paths to isolate runtime state. Native Mac checks require arm64,
SDK 15.5 and deployment target 15.0.

Write a failing control for changed behavior, then run the focused checks.
Before review, run just check and just gate. Keep logs from failures and
their corrections. Run additional native, optional-feature, release or
performance evidence when the approved proposal requires it.

Keep changes small and relevant. Use lowercase conventional subjects with
feat, fix, refactor, test, docs or chore. Preserve provenance declarations,
body purity, one-effect behavior and existing deadlines. Do not add hidden
fallbacks, replay unknown sends or treat an author check as review approval.

Never test against another user's service or an installed runtime. Tests
must own their temporary files, sockets, children and database. Do not
commit local configuration, personal contacts, credentials or real host
labels. Report sensitive defects through SECURITY.md.

Submit the exact SHA, diff, test commands/exits and relevant red/green logs.
Freeze that candidate during review. Push, promotion, version changes,
installation and release need an explicit operator decision. Automation
updates are reviewed changes and do not grant those permissions.
