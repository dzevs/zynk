# ADR 0010 Addendum — Plain-Text Lexical Queries and `--fts-syntax`

Refines [ADR 0010](0010-query-and-model-compute.md) for the lexical leg used by
`zynk query` in `auto`, `fts` and `hybrid` modes.

Passing raw user text directly to SQLite FTS5 `MATCH` causes ordinary queries
containing punctuation (`re-audit`, `apa masalahnya?`, `#565 duplicate`,
`status: done`, `tracker, page`, `it's late`, `C++ (test)`) to fail with
`invalid_query`, and silently reinterprets words such as `NOT` in `do NOT push`
as boolean operators.

- **Plain-text default:** In `auto`, `fts` and `hybrid`, the lexical leg splits
  input on whitespace and quotes each token as an FTS5 string literal (doubling
  any internal `"`), joined by single spaces (implicit `AND`). FTS5's
  `unicode61` tokenizer handles punctuation inside each quoted string. Input
  with no whitespace-delimited tokens is rejected as `invalid_query`.
- **`--exact`:** Unchanged; quotes the entire input as one FTS5 phrase.
- **`--fts-syntax`:** Explicit opt-in that passes raw FTS5 `MATCH` syntax to
  SQLite; malformed FTS5 expressions continue to return `invalid_query`.
  Combining `--fts-syntax` with `--exact` or `--mode vector` is a usage error
  at the CLI and `invalid_filter` on the daemon boundary.
- **Response transparency:** Successful lexical/hybrid JSON responses echo the
  effective FTS5 `MATCH` expression in `lexical_query` and include
  `filters.fts_syntax`. Vector-only responses omit `lexical_query`.

## 2026-12-16: re-audit fixes

This supersedes the sentence in the `--fts-syntax` bullet beginning
“Combining `--fts-syntax` with `--exact` or `--mode vector` is a usage error”.

`--exact` and `--fts-syntax` are mutually exclusive lexical constraints.
Either uses BM25 in `auto` and `fts`. Either with `vector` or `hybrid` is
invalid. The daemon returns `invalid_filter` before computing a query
vector. Auto responses identify the flag that required lexical ranking.
