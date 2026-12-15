# 0015: Patched Message-Store Dependencies

Status: implemented and author-verified on Linux/macOS, pending Gate-2. 2026-12-09.
Authority: msg_2f72a1a2c0ea2688 and the approved remediation plan verdict
msg_653d78f932a17f22. No live v3 change is part of this decision.

Select official SQLx 0.9.1, bundled libsqlite3-sys 0.39.1 (SQLite 3.54.1),
unchanged sqlite-vec 0.1.9, serde_json 1.0.157 and Tokio 1.51.6. Default
features and all existing feature choices stay unchanged. Rust1.98/SDK15.5/
arm64/minos15 remain pinned. No system SQLite, private C patch or Git source.
Direct sha2 stays 0.10.9 beside SQLx's transitive 0.11 family.

RUSTSEC-2026-0459, the three reported serde_json advisories and the Tokio
AsyncFd advisory motivate the updates. RSA leaves the new lock because
SQLx 0.9.1 makes MySQL RSA opt-in; no scoped audit exception is needed.
paste 1.0.15 / RUSTSEC-2024-0436 is informational and belongs only to the
optional fastembed closure, as reviewed. The fresh pinned advisory audit and
selected-artifact evidence are still required; exposure reasoning is no waiver.

SQLx's SqlSafeStr boundary requires AssertSqlSafe at exactly six carried
functions, recorded per source symbol in EXTRACTION.tsv. Only internally
composed SQL/validated identifiers are marked; dynamic values stay bound.
The same explicit marker is used for the named cfg(test) SQL fixtures. There
is no blanket wrapper or new input path. Fresh v4 prefix code uses SqlStr
and the low-level fixture migrator passes the unchanged ledger table name.
The fresh v4 history collector names the new owned SqliteArguments type
without the retired lifetime parameter; this compiler-only adaptation adds
no SQL-safety assertion or carried-function change.

## Migration Extraction Note

All seven committed migration byte strings are immutable. SHA384 continues
to hash raw UTF-8 bytes with no normalization, ignored characters or new
sqlx-toml feature. The ledger keeps its name, six columns and checksum BLOB.
The bootstrap, baseline 0001-0005, and v4 0006/0007 are not regenerated.

0006_v4_attempts.sql has committed SHA256
91d4aa48fe312212b463c2d679e73e5fe94857cd11a46c2f615c948df299729f.
Its reviewed proposal cdedaee6 had one extra trailing LF only. The disposition
explicitly preserves the committed bytes since d4b2ae5; it does not replace
them with that proposal or rewrite history. 0007 equals its reviewed artifact
504840c5802245301f1716ebb06c9df98c92531e25f5d712c1095b9ab40ffa5b.
The raw-SHA384 control pins all seven embedded checksums, including 0006/0007.
