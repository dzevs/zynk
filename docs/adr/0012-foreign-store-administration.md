# ADR 0012: Foreign Store Administration Through the Sole Writer

Status: disposition approved in msg_322987e8b1dd1265; implementation pending
Gate-2/Gate-3. Date: 2026-12-09. V5 sections 8/14/37/39/56; G13-G15.

The CLI cannot repair a refused foreign path if the daemon never serves it.
It must not become an offline second writer. Keep one actor and both custody
leases alive in a classified-foreign administrative state instead. Unsafe
custody, a mismatched identity or newer native lineage is still fatal.

Status is running but not ready, exits 1, names the unavailable foreign path
and `zynk db adopt`. A successful db status inspection exits 0 but ready=false.
No WAL/NORMAL assertion is made about the foreign file. All application
commands, including historical reads and request-ID issuance, refuse
store_unavailable before backend resolution or input. There is no native
ledger in which to record those refusals. Stop and protocol negotiation remain
control-plane operations.

Only explicit adopt/backup/import can relocate a foreign bundle. Reuse the
owner-authored plan, atomic no-replace moves, member identity, rescan and
rollback checks. No default/v3 discovery, copy-unlink fallback, schema import,
automatic repair or migration of the foreign file. The outcome names its
preserved location and says imported=false; import retains its warning.
Successful explicit relocation is the intent to initialize a fresh empty v4
store through the reviewed migrations. The same actor and DB lease cover both.
Native stores refuse these commands. A failed fresh initialization retains the
backup and asks for a daemon restart, never claims rollback or content import.

The actor has one bounded queue and one current-thread runtime on one blocking
worker. This keeps the carried non-Send inspection callbacks local while the
socket LocalSet continues serving bounded IO. A Send-bound experiment did not
resolve opaque-future lifetime errors and was discarded. No unsafe Send marker,
classifier simplification, extra writer, queue, child process or dependency.
The foreground runtime reserves two blocking slots: this actor and the one
optional model call. Shutdown stops waiting at its deadline; a started blocking
actor cannot be forcibly aborted. Runtime shutdown_timeout and process exit
remain the final bound. No caller can steal its lease while it is still alive.

Tests cover foreign bytes across all refusals/restarts, second-writer denial,
alias success with no import, unsafe-custody negatives, no-replace/custody/
rollback races and bounded writer join. M1's release still has no real backend
adapter and refuses server run until M2; these are the generic service tests,
not a live runtime switch.

## Addendum (2026-12-15): Online Native Backup and Removal of `db import`

Status: Gate-1 approved (Standard).

The original ADR routed `db adopt`, `db backup` and `db import` to the same
foreign-bundle relocation handler, leaving live native v4 stores without an
online backup command and exposing a misleading `db import` name that started
an empty store.

This addendum amends the DB administration verbs as follows:

- `zynk db backup [--json]` is an online consistent snapshot of a **native** v4
  store. It writes `<state>/backups/messages-<UTC yyyymmddThhmmssZ>.db` (dir
  `0700`, file `0600`, never overwriting; same-second collisions use a numeric
  suffix via atomic no-replace rename). The copy runs off the daemon event loop
  on a separate `read_only` + `PRAGMA query_only = 1` connection using SQLite's
  online backup API with `sqlite-vec` loaded so WAL delivery and the sole
  writer are never stalled and vector tables survive intact. The staged copy is
  verified with native classification and `PRAGMA quick_check` (`ok`), reports
  path, size, SHA-256, message/conversation counts and duration, and leaves no
  partial file on failure. On a foreign store, `db backup` refuses
  (`store_unavailable`) with guidance to use `zynk db adopt`.
- Foreign-bundle relocation keeps exactly one explicit verb: `zynk db adopt
  [--json]`, with unchanged non-destructive relocation and fresh empty v4 store
  initialization.
- `zynk db import` is removed from the CLI and IPC surface. Invoking it refuses
  as an unknown command (exit 2) with guidance: "v4 has no history import
  command; adopt moves a foreign file aside and starts an empty store".
