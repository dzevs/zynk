# Owned V4 Rollback

Scope: V5 section 64, ADR 0007, ADR 0020 and M3 Gate-1 D-A. This is an
owned two-host rehearsal, not permission to install a service, change a
live CLI path, move an operator cohort or promote a branch.

## 1. Start The Owned Services

- Record the exact v4 artifact and previous absolute CLI selection for
  each fixture member. Record the preserved world's paths/hashes without
  writing them. Use new private v4 config, state and socket directories
  and unique test unit names. For a reopen, keep the original store host
  and configured instance. Never point a v4 unit at a v3 ledger or copy
  a live SQLite file between hosts.
- On Linux use an owned transient systemd user unit; on Mac use an owned
  GUI launchd job with its plist outside the installed jobs directory.
  Both run the isolated absolute binary with `server run --instance NAME`.
  Select the fixture with `ZYNK_CONFIG`, `ZYNK_STATE` and
  `ZYNK_SOCKET`; leave native HOME and TMPDIR alone.
- Start the attached service, then the holder. Use only the existing Rex
  registration and the dedicated pair described in ADR 0020. Check
  `status --json` for ready, correct instance/socket, the Rex scope and
  link availability. Check `db status --json` for migration 11, its
  checksum and WAL/NORMAL. An occupied path or changed identity is a
  refusal, not a reason to reuse a different store or stop another job.

## 2. Select The Fixture Cohort

- Select the fixture's Claude, Codex, Pi and agy contacts together on both
  hosts. Use their explicit v4 binary and namespace, never an installed
  `zynk` alias and never a v3 integration hook. Record how to restore each
  prior selection. Use the normal session-scoped approvals where needed.
- Verify the configured CLI and local trace reads with the isolated
  services first. This rehearsal does not substitute shell or read-only
  fixtures for the real pane/kind and four-agent acceptance in P10.
  A cohort still on v3 stays on v3, with no automatic bridging either way.

## 3. Roll Back The Fixture

- Stop new sends for the fixture. For uncertain deliveries, preserve IDs
  and reconcile explicitly while the link is available. Never resend as
  part of rollback. Invoke `server stop` on the owned holder and then the
  attached service using their exact v4 selectors. Remove only the
  recorded fixture job/unit and owned integration entries, if any. Verify
  listener, Mach registration, forward and process absence. A preserved
  custody conflict is a stop for the operator, not a stale-unlink signal.
- Restore only the fixture's previous CLI selections. Where released v3
  exists, verify the same absolute executable and prior world remain
  intact. macOS has no released v3 installation under the M2 disposition;
  restore the prior no-selection state there, not a synthetic v3 daemon.
  Check the old v4 selection now refuses `local_zynk_unavailable`, with
  no new row or fallback. Do not delete either world's files.
- To inspect the retained v4 history later, reopen that same store and
  configured instance through an explicit owned v4 service (link can
  stay off). Check its local `trace` and `db status` against the recorded
  rows; no import, queue or replay is required. A different request epoch
  after restart is expected. Neither `db adopt` (which moves a foreign bundle
  aside and starts an empty v4 store without importing history) nor merging the
  databases is a rollback step. Use `zynk db backup` when you want an online
  verified snapshot of a native v4 store.

Actual user cohorts move only after approved cutover. A real hook or CLI
change, service installation, preservation/promotion ref, push, tag or
release each remains gated. No Mac machine restart is part of rollback.
