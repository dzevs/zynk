# ADR 0016 addendum: promotion history scope

Date: 2026-12-15. This amends the history-scan portion of ADR 0016 for the
planned two-parent promotion; its other checks remain in force.

The pins in scripts/policy.mjs are immutable object IDs:

- PROMOTION_OLD_MAIN: 590c0f821cfc4e264c92bc911ccd2af35d9575c1
- V4_ORPHAN_ROOT: d4b2ae5fb3b360c9653d3d75ed72952a6c9be1b2

Before the old-main pin becomes an ancestor, scan the complete orphan
history. Once it is an ancestor, scan only commits not reachable from that
pin. A shallow repository, invalid pin or empty range refuses. Production
has exactly one root in the scanned set, the pinned v4 orphan root, both
before and after promotion. An independent side lineage refuses.

After promotion, exactly one scanned commit may have an excluded parent.
It must have exactly two ordered parents: the old-main pin first and a
scanned v4 commit second. Its tree must equal the second parent's tree.
Subsequent old-history merges and changes hidden in the promotion tree
refuse. These checks do not grant permission to create the promotion commit.

Working-tree scanning remains complete and unscoped. Historical path, blob
and message checks cover the entire selected v4 range, including deleted
content. Gitleaks receives that same validated range. Provenance, license,
dependency-source and default secret checks retain their existing rules.
There is no environment or command-line exclusion override.

The CI workflow is unchanged. It already fetches complete history. Its
pull_request checkout may be a synthetic merge whose generated subject is
not a conventional subject; the existing subject check can therefore refuse
that merge ref. This known edge is not waived or silently bypassed. Before
using that PR path, maintainers must separately review a checkout/validation
decision. Push checks on an explicitly reviewed candidate remain the
promotion evidence path.
