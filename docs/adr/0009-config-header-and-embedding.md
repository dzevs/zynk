# 0009: Per-Host Header Config and Explicit Embedding

Status: operator-decided, implementation pending verification.
Authority: msg_74242a345e318cac, 2026-12-09, relaying sysadmin
msg_2f0eaddc34040a62. This supersedes earlier default-fake/header-config text
where different; the frozen V5 source and review artifacts remain unchanged.

Config holds only zynk's instance, header, retrieval embedding and backend
adapter settings. There is one instance source, never a CLI override.

Header config selects full or compact and a validated field list. There is no
verbose or max_width config/env setting. Sender/non-agent marking is mandatory;
cross-host origin and destination hosts are mandatory. Compact keeps type and
message ID. Reply and note are ordinary selectable fields. The receiving host
renders its own wire header, so header settings are per host. Stored body,
SHA-256, FTS and trace metadata are independent of every header selection.

Embedding defaults to off. Release config accepts only off or fastembed; the
fake provider is cfg(test) only, as is the fake input adapter. Off creates no
jobs/vec table, never ranks with random hash vectors and never deletes old
explicitly built indexes. Ordinary queries say they are FTS/BM25. An explicit
vector or hybrid request while off fails with embeddings_off. Enabled embedding
retains the carried vector/RRF behavior. Fastembed and any backfill are explicit;
startup/provider changes never silently enqueue historical bodies or download
a model. CLI/config golden fixtures pin all of these decisions.

Installation/skill/hook status remains M2, not an M1 integration side effect.

Schema spelling: instance (default "default"), header.style full/compact and
header.fields with to/cwd/type/id/conversation/trace/reply/note. The default
field list is to,cwd,type,id,conversation,trace. Sender is always present and
cross-host names are automatic, so neither has a disabling field. Compact adds
type/id regardless of the list. Unknown or duplicate fields refuse config.
The carried full-box drawing helpers keep their internal width budget; this is
not a user setting or environment override. Instance identifiers are 1-64 ASCII
letters/digits/underscore/dot/hyphen (not . or ..), never a filesystem path.

Review precision msg_a876ddd35b12d2db: backend.name accepts rex only in the
current milestone. Future adapter names fail config check with config_invalid;
their variants and capability claims enter only in their own milestones.

## 2026-12-15: readable pane display and observed working directories

On the receiving host, local Rex parties display their bare block ID in the
header. A remote party displays the configured Rex link label (or peer instance
name) followed by `/rex/` and its block ID. Without a configured name, the full
canonical address remains the fallback. The stored and JSON pane, endpoint
anchor and reply target remain canonical; display text never selects a route.

Operator clarification, 2026-12-16: sender and target cwd are best-effort
pane metadata from the existing process observation: foreground.cwd first,
then child.cwd (the pane shell) if the foreground cwd is absent or unreadable.
Only basic path sanity applies: absolute, bounded, without control characters.
There is no PID/UID owner matching for cwd and no additional native or Rex read.
Cwd never establishes authority or changes the native caller/owner/kind proof.
Existing source cwd and target foreground_cwd columns retain these per-message
anchors; body/hash/FTS content remain independent of the header.

Branch and short commit ID are best effort local git reads from that cwd. The
two reads run concurrently within at most 25 ms and are skipped with less than
100 ms of the existing proof budget left. Git absence, detached branch, errors
or expiry leave the affected fields absent. No extra Rex read, budget widening,
cache, migration or protocol change is introduced.

## 2026-12-16: local pane label and short ID display

On the receiving host, local Rex parties replace the bare `block:<uuid>` header
display with `<label> (<short>)` when the Rex block has a non-default label
(for example `claude sysadmin (301fae)  cwd: ~`), or `<short>` when the label
is empty or the Rex default `shell` (for example `claude 301fae`). `<short>` is
the last 6 lowercase hex characters of the block UUID. Neither session names
nor the local host ID appear in local party lines. Remote/linked parties keep
the configured Rex link label rule (`<label>/rex/<block_id>`, falling back to
the canonical address). Both sender and target labels come from the live Rex
catalog read at send time (`route.label`) without extra Rex calls; labels are
display-only and never enter canonical panes, JSON fields, replies or history.

## 2026-12-16: re-audit fixes

This supersedes the clause “no additional native or Rex read” in the cwd
clarification, and the clause “labels are display-only and never enter
canonical panes, JSON fields, replies or history” in the local pane label
section.

Use `foreground.cwd` first, then `child.cwd`. When both Rex values are absent
or invalid, Linux reads the verified caller's cwd for the sender. For the
target and `pane list` or `pane get`, Linux uses the first readable valid cwd
among the foreground process's direct children, in ascending PID order.
The fallback uses procfs. Darwin uses the Rex values. Cwd remains metadata
for display and retrieval, independent of the native caller and owner proof.

`inbox` and `thread` use the header's party formatter. The text shows the
agent, live label and short block ID. An empty or `shell` label leaves the
agent and short ID. JSON adds `from_target` and `to_target` with the stored
block ID, short ID and live local label or null. One bounded Rex catalog
listing supplies the labels. Remote and unavailable labels are null, and
non-v4 panes have null targets. Stored addresses and endpoint anchors retain
their existing values.

## Reply addresses (2026-12-16)

The remote display rule now uses `NAME::block:<uuid>` with the receiving
host's configured peer name. The sender and optional Reply field share
that token. An unusable name or an exact local label collision uses the
canonical `HOST/rex/block:<uuid>` token. The full box preserves the address
when shortening cwd text and expands its internal width only if a
canonical address needs the space.

An inbox or thread target also includes `address`, a local block ID or the
same remote token used in headers. When the bounded catalog read is
unavailable, remote targets use the canonical form. The stored pane and
other target fields retain their existing values.
