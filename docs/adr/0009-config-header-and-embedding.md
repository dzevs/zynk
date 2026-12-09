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
