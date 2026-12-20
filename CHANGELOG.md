# Changelog

## Unreleased

V4 is a standalone Apache-2.0 message service over Rex.
The source version remains 4.0.0-dev.0 pending a separate release gate.

- Native pane and agent-kind identity for claude, codex, pi and agy on Linux
  x86_64 and macOS arm64, with skill-only integrations.
- A local SQLite ledger, explicit request IDs, truthful unknown outcomes
  and query-only reconciliation without input replay.
- Opt-in cross-host delivery over owned Rex forwards, with one effect and
  independently retained host ledgers.
- Explicit blocked-target refusal and audited force, configurable headers,
  lexical retrieval and optional local embeddings.
- Bounded direct local Rex reads, local capacity reserves and sanitized
  CLI/control refusal diagnostics.
- Rex admission checks the required API capabilities. The CLI must report
  API31 or newer, and native control negotiates API31.
- Ambiguous Rex discovery defers to runtime checks with visible scoped
  warnings and status. Confirmed carrier custody survives transient CLI
  replacement re-proof without repeating creation.
- Public-tree and v4-history checks for the planned promotion boundary.

V3 and v4 are separate messaging worlds, without a bridge or automatic
history import. For 3.x history, use the v3.2.0 tag. The promotion plan
preserves the 3.x branch as v3/maintenance under its own operator gate.
