# Dependency Audit

The application is Apache-2.0; dependencies retain their own licenses. No
upstream multiplexer implementation, Git patch, system-SQLite fallback or
second SQLite node is part of this product graph. See EXTRACTION.tsv,
EXTRACTION-ARTIFACTS.tsv, PROVENANCE.tsv and ADR 0015 for the source boundary.

The reviewed exact stack is SQLx 0.9.1, bundled libsqlite3-sys 0.39.1 (SQLite
3.54.1), sqlite-vec 0.1.9, serde_json 1.0.157 and Tokio 1.51.6. Feature choices
are unchanged, including default embedding off and explicit fastembed only.
Direct sha2 0.10.9 and SQLx's transitive 0.11 family coexist intentionally.
The lock contains no rsa, and the selected default/fastembed artifacts are
checked independently; no RustSec ignore is configured.

Rex is an external runtime dependency. The CLI must report API31 or newer.
Zynk checks the server's required methods and fields and uses API31 on
direct local control connections. Linked CLI calls use Rex's negotiated
revision. See [ADR 0019](adr/0019-local-rex-and-native-authority.md).

The advisory audit uses a fresh, separately pinned RustSec DB, with no ignore,
target exclusion or severity threshold. Record the source, lockfile and advisory
DB revision for each audit.
RUSTSEC-2024-0436 is the recorded informational unmaintained warning for
paste 1.0.15, in the optional fastembed closure only, not a hidden exception.

Run source and license checks separately for each supported target:

```sh
cargo deny --locked --all-features --target x86_64-unknown-linux-gnu check licenses sources
cargo deny --locked --all-features --target aarch64-apple-darwin check licenses sources
```

deny.toml lists the observed dependency-license choices; it grants no right to
relicense those crates. Binary distribution must retain applicable dependency
notices and required source-availability information, not just this SPDX list.
In the opt-in graph, option-ext 0.2.0 remains MPL-2.0. Its unchanged source is
available at https://crates.io/crates/option-ext/0.2.0. The separate-file/larger-
work and source-availability rules are described in Mozilla's MPL FAQ Q8/Q13:
https://www.mozilla.org/en-US/MPL/2.0/FAQ/. No MPL code is copied into zynk files.
The optional webpki root data keeps CDLA-Permissive-2.0, also listed explicitly.

The approved review tier determines the required native and release evidence.
A source/license check is not release approval; see WORKFLOW.md.
