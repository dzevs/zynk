# V4 project guide

Zynk is a standalone message service over Rex. Read WORKFLOW.md for review
and operator gates, AGENTS.md for operating rules, and docs/adr/ for binding
decisions. This file describes the current source tree, not installation
approval.

## Build and checks

Rust is pinned by rust-toolchain.toml. The crate uses edition 2021 and builds
one zynk binary. Default builds keep embedding off; fastembed is optional.
Linux x86_64 and macOS arm64 are supported. Native Mac evidence uses SDK 15.5
and MACOSX_DEPLOYMENT_TARGET=15.0; build.rs requires an explicit SDKROOT.

Set an absolute isolated CARGO_TARGET_DIR before building or committing.
Use a short owned TMPDIR for isolated socket-fixture runs. Preserve native HOME and TMPDIR
when gathering host evidence; use explicit ZYNK_CONFIG, ZYNK_STATE and
ZYNK_SOCKET paths for runtime isolation and record the actual environment.

| Command | Purpose |
| --- | --- |
| just check | Strict fmt/Clippy, complete default nextest suite, doctests and script tests |
| just gate | Public tree, scoped history, secrets, provenance, license and source checks |
| just parity | Additional named contract subsets |
| just full | Complete default and optional fastembed hermetic suites |
| just release-audit | Build and observe the actual standalone release artifact |
| just pre-commit | Run the checkout's normal pre-commit checks explicitly |
| just commit-message FILE | Validate a proposed commit message |

Tool versions and download checksums are pinned in scripts/ci-tools.mjs.
The optional build's native dependency must be provisioned before offline
checks; see docs/EMBEDDINGS.md. Tests do not download or run a model.

## Modules and invariants

- core defines configuration, messages, headers and the one-effect engine.
- authority proves native callers, process placement and live Rex ownership.
- adapters implements bounded Rex reads, control input and owned links.
- store owns migrations, one SQLite writer, history and indexing.
- bridge validates peer frames and explicit outcome queries.
- service owns admission, local IPC, link lifecycle and shutdown.
- cli parses commands, formats responses and manages skill integrations.

Identity is pane plus agent kind from live program_status. Resume records,
agent conversation IDs and hooks do not authenticate a party. All four
integrations are skill-only. The legacy codex-session-start entry returns
an immediate successful no-op. See ADR 0022 for launch and shared-daemon
limits; current owner pins do not prove historical generation continuity.

Keep body text and its hash free of headers or transport metadata. A
positive outcome means submitted only. Preserve unknown delivery and use
explicit same-ID queries without replay. Live blocked status is a refusal
unless an explicit audited force applies; force never overrides ownership.

Use a Rex CLI reporting API31 or newer and a server that supports API31 and
the required methods and fields. Local reads use request-scoped direct
API31 control connections. Linked reads use the configured Rex route.
Capability results are scoped to the executable and server epoch, while
operation proofs use live observations. Keep deadlines, admission reserves
and input fences intact. Diagnostics use bounded Zynk text.

SQLite uses WAL and synchronous=NORMAL. Only the writer mutates the store;
historical readers do not create state. Foreign databases fail closed and
can move only through explicit administration. V3 history is never imported
automatically. Keep the carried migration and native-artifact hashes in
docs/EXTRACTION*.tsv valid; new schema contracts require Major review.
