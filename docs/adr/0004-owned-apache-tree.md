# ADR 0004: Owned Apache-2.0 Tree

Status: operator-decided P7, consolidated in frozen V4-SPEC-V5 section 63.

V4 is Apache-2.0, with no herdr implementation or herdr NOTICE in its tree. The
operator states the integrity mechanism is wholly his. Carry zynk-authored
ledger, identity, admission, hook authority, verification and identity hooks even
inside fork-derived files; do not rewrite owner functions for licensing reasons.

Check each function's introduction/history and dependency closure. Herdr-origin
helpers/types/config/session/platform/IPC/API plumbing are independently replaced
from v4 contracts. Resolve unclear helper provenance before importing it. A fresh
Cargo.toml selects dependencies, whose own licenses and audit obligations remain.
Historical v3 source, notices, tags and paused work are not modified or erased.

Before any local commit containing carried v3 code, Claude must approve the
history-backed per-function/artifact/dependency manifest. A function in an
initial public import is not automatically proven new: compare its upstream
counterpart/history and record the ownership evidence. Source paths, authorship,
blame, hashes, approved contract edits and excluded helpers remain auditable.
M0-authored glue is recorded separately from the owner code it carried.

The gate scans tracked and untracked, non-ignored files. It verifies that
each carried row points to a Rust file that
declares its symbol, including its module, trait/impl or nested function
scope. When a carried symbol moves or is renamed, the destination path
and the `destination_symbol=...; ` prefix on its change note state the
mapping explicitly. The original source symbol and fragment hash do not
change. Declaration checks do not replace the history and body review.
