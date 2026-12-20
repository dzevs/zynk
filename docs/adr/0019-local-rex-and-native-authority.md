# ADR 0019: Local Rex Delivery and Native Authority

Status: implementing M2 under V4-SPEC-V5, msg_ce1a672c91e8caf0 and
msg_431aaea2a471d8fc. Darwin caller dispatch, Codex hook custody and the
user-service and ordinary-tab cohort still have their own M2 acceptance.

Pin Rex CLI/server 1.0.1/API31 at fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0.
Local read transport is superseded by [ADR 0023](0023-rex-read-scopes.md):
one authenticated Unix control connection per phase replaces per-read CLI
processes. CLI discovery, registered linked reads and forward inventory
retain their explicit CLI boundary. The native and input fences below stay;
the session-layer passages are superseded by ADR 0022.

Use documented typed CLI operations for bootstrap and links, with no
autostart or inherited target selector, and the authenticated control
connection for local reads. There is no generic caller RPC surface.
The `server.version`, `server.status` and `server.whoami` observations
verify the local backend; the whoami PID is a connection fact, never a caller
of zynk. Compare current host, instance and native server around observations.
Installed API31 schemas and M0 ordinary-tab records take precedence over later
examples in the [Rex API reference](https://www.superlogical.com/rex/docs/reference/api).

Build the local catalog from `session.list` and explicit `session.list_blocks`.
Compare bounded normalized complete reads; partial, duplicate or changing
data is not a new target. Detached terminals remain valid routes. `process`
and the native root birth pin bind generations, not labels or view revisions.
The foreground daemon owns one bounded `rex events --all --json` subscriber.
[Topology and terminal lifecycle events](https://www.superlogical.com/rex/docs/reference/events)
trigger fresh catalog, root, owner and resume-record reads for affected live
Codex bindings. Client/presentation notifications do not cause reconciliation.
Events never create identity or supply current status in place of a direct
read. Claude and Pi reports are not cached: the next admission reads the
current `program_resume_records`, including after `program_resume_changed`.
A dropped-event notice makes the full catalog dirty. A transient failed
read suspends the affected Codex binding, which is unusable while unconfirmed.
Recheck up to three sweeps (four seconds per sweep, 150 ms between retries).
Reconfirm only with unchanged epoch, root, native owner and exact helper
generation. A positive change, exhausted retry bound or subscriber loss
revokes. A new subscription cannot restore revoked proof; a fresh real hook
must run. A delayed check cannot overwrite a newer hook or revive old proof,
even when the session ID is unchanged.

Linux captures SO_PEERCRED, the original connector's SO_PEERPIDFD (Linux
6.5+) and native birth once at accept. A readable/failed process descriptor
or any changed native snapshot refuses on each caller-bound request. If the
kernel cannot supply the descriptor, caller-bound methods refuse; explicit
historical reads can still work. Darwin uses
the Mach message's kernel audit token and pidversion, with the SDK-typed
denied-only native fallback from ADR 0006. Unix never proves a Darwin
caller-bound method. Reread native ancestry links, not just endpoints, before
treating a walk as evidence. Only the same block's reported UID 0 root and its
native ancestry to the same-user Rex server can establish a system helper;
the caller and agent owner must each have equal real and effective UIDs,
both the nonzero execution UID. The ordinary Mac login helper was observed
with effective UID 0 and real UID 501 and remains only a scoped system root.

Agent kind and owner come from `program_status`; only live owner-scoped
`program_resume_records` establish Claude/Pi sessions. Pi before its first
report and Codex without the admitted SessionStart binding cannot send as an
agent. No M0 argv reader was imported. The existing Codex hints constrain a
proven session only. `ResolvedTarget` and `VerifiedSender` have no caller JSON
producer. The captured caller and owner/root facts remain attached to the
proof for pre-input revalidation; neither environment nor stored hints can
substitute for current native facts.

### Refusal-only owner pins

All native owner classification passes through refusal-only custody. It
stages the observed owner under the verified Rex host, instance, block
and kernel root generation before any later check. The sole writer must
confirm custody before issuing an agent proof or a roster's agent label.
The record holds the owner PID, birth, UID and creation time, never a
session, argv or credential. Neither pending nor durable evidence is a
positive admission or session-restore premise. A cleared Codex status
quarantines the witness; only a fresh real hook can bind a session.

Failed later reads, incomplete roster reads and owner changes at the
effect boundary still queue the already verified owner for the writer.
If the caller-constrained classification fails, classification without
the caller may pin an owner from that same status and root. The original
refusal still holds; the fallback cannot authorize input. The binding
observer queues its sightings without waiting. No storage error can
suspend or revoke an unchanged Codex binding. A pin failure in a complete
roster leaves only that route unverified, without an agent label.

An unconfirmed pin stays in a separate 1,024-entry memory set. The Rex
watch loop retries at most four entries per 250 ms tick, rotating through
the set. Only durable acknowledgement or native proof of owner death or
PID reuse removes an entry. The first persistence failure leaves a warning.
An in-flight write is shared by duplicate sightings, including strict
admission; cancelling a waiter does not drop the pin. The writer memoizes
up to 1,024 exact acknowledgements, and invalidates entries before it can
delete their durable rows. The memo never supplies an agent or session proof.

The Plain sender path and pre-paste recheck refuse with
`sender_identity_unverified` if native ancestry matches either set in the
exact scope. A Plain target with a live pinned owner, for example if Rex
clears the owner report while an agent is suspended with Ctrl-Z, refuses
with `target_not_found` and reason `live_agent_owner_without_current_status`.
The roster marks that route unverified, without an agent label. Checks
detect pending-to-durable races for that key only. At the input boundary,
Plain target pin lookups run during prepare and before paste, not before
Enter or after its ACK. Those later checks still verify live Rex instance,
root and owner equality without consulting the writer for a Plain target.

An old Rex instance or root can neither match nor create authority.
Linux birth is boot-relative, so the Rex instance scope also prevents
an old boot's numeric PID and birth from matching. The writer prunes on
proven instance/root change or native owner death or replacement. It
retires only exact older scopes captured before a fresh Rex recheck,
never as a side effect of an exact duplicate pin, which is read-only.
No cross-block mutex is held over observations or writes. Unreadable
facts do not evict pins. The durable 1,024-row bound is enforced in the
writer transaction. The existing `status --json` and `db status --json`
diagnostics expose migration 10 and its checksum.

Accepted residuals (msg_0f3ef33ff05e4654, refined by msg_0563123ac7aec8a7):

- If no running daemon verified an owner before status cleared, there is
  no earlier fact to pin. Zynk never guesses from argv or an executable.
- If the durable write fails and the daemon restarts before a retry
  succeeds, a clear during that window can leave no pin in the new run.
- Live pins are not evicted at capacity. The durable or pending limit
  refuses new proofs with `owner_pin_limit`; other custody failures use
  `owner_pin_unavailable`.
  If a pending observation cannot fit, warn and refuse Plain checks for
  its exact scope until fresh root/instance proof retires it. For a closed
  block there is no new root for that key, so the loss stays recorded in
  this daemon run until a Rex instance change is verified. Freeing a slot,
  persisting an owner pin, or proving that owner dead does not clear the
  lost key. A second 1,024-key bound tracks these losses; only overflow of
  that set warns and refuses all Plain checks for the rest of the daemon run.

## Input generation fence

At the exact Rex pin, ordinary clean exit retires the block. A kept-open or
failed command may retain an addressable block with no live root and can
acknowledge input. Undo holds the old process, or restores the dead block
without spawning a child. A new root under a restored block ID occurs across
server restart, where the old control connection is lost. This is not a
guarantee for unmeasured versions.

On startup and per effect connection, verify the pinned version and API.
Use one `rex.control.v1` client on the reported primary local Unix listener.
Do not reconnect, resume or resend. Await each dependent response.
Validate instance, live root PID/birth and the target owner on this connection
before paste, before Enter, and after the Enter press/release acknowledgements.
An agent owner must still match the proven agent's native process. Missing
authority cannot be repaired by force. The positive blocked policy and its
force audit apply before paste. The agent owner or its native descendant
must also be the Rex-reported foreground process. Suspending an ordinary
Claude, Codex or Pi tab leaves its reported owner intact but returns the
foreground to a shell. A pre-paste loss is `target_not_foreground` (or
`target_not_found` if the target proof disappeared), not an identity error
about the sender. After paste, lost target proof withholds Enter.

Classification itself comes from `program_status`. A failed target read
does not establish target identity, even though absence of a positive
blocked record is not a guard. A failed sender read does not set the
target's status-unavailable audit. Live resume records for programs other
than the supported agents do not disqualify a proven plain shell.

Use the documented `session.attach_all` read scope without a session
attachment, so a delivery never leaves a presentation client in a session.
Send a bounded WebSocket Close on normal completion; never flush a possibly
pending paste or key during error/timeout cleanup. The installed `modes`
read precedes paste on the same pinned connection. A rendered header/body
containing a line break requires bracketed paste; when off, return
`target_bracketed_paste_required` without writing. Single-line delivery
does not require that mode.

On explicit force, the sole writer conditionally commits the bounded
`v4_force_status` key in the attempt's linked message metadata before paste.
It publishes the committed value before acknowledging the write, so the
deadline refusal still includes it if the attempt stops waiting for the ACK.
Cancellation observed before commit rolls back the update.
The source's native ancestry, owner and live session (or current Codex
witness) and the target's foreground/root/instance/mode gate run again after
the commit, on the same connection. The final target status read decides
the blocked policy. Force overrides exactly one blocked kind, as recorded
in the committed audit. A newly blocked target with no matching audit or
with several distinct blocked kinds refuses before paste. A cleared dialog
can proceed without erasing the committed audit. Force never
bypasses the native checks. Local completion, crash recovery, dedup,
thread and query use the same committed status, independent of the body,
hash, protocol JSON and FTS. This is not extra power-loss durability.
Authority: msg_572df46f2f09daf4 and msg_66f90ef677eb4d69.

No paste bytes accepted means definite no input. Once paste bytes may have
reached Rex, loss of certainty is unknown. If a check after paste fails before
Enter, report that Enter was withheld and text may be left unsubmitted. An
acknowledgement from a dead or changed block never establishes submission.
Only a live, same-generation post-Enter check can mint the
`rex.block.event+send-key` proof (migration 0009). It is input acceptance,
not a receipt. An owner or dialog can change between a check and the next
operation; this is the accepted section 45 race, not a root-generation bypass.

## Native listener custody (section 12, G11)

On Linux the kernel peer must be the execution UID. The connected path must
equal the primary Unix listener reported by Rex. Require one listening stream
inode for that exact path in the bounded `/proc/net/unix` read, held open in the
authenticated server's bounded `/proc/PID/fd` scan. The kernel peer must be
that same server process or its older native parent. This covers Rex's
[documented socket activation](https://www.superlogical.com/rex/docs/linux/shared-server#starting-on-demand):
Linux peer credentials reflect the process that listened, while the Rex
child holds the same listener. No unit-name heuristic, systemd API or D-Bus
call is part of authentication. Unreadable or ambiguous facts refuse before
the WebSocket handshake. The Mac keeps the native server PID/birth/UID check.

On the same physical connection, confirm the pinned server version, primary
path, PID/instance and unchanged native peer/root facts before input. A
different listener, missing FD or unrelated peer is not a usable connection.
Authority: msg_81073071a2ad36fc.

G03/G06/G07/G10/G11 use the installed backend rather than a new transport.
Per msg_19af2bc313b99b13, the RFC6455 client is `tokio-tungstenite` 0.30.0,
default features off, `handshake` only. There is no dialer, TLS, WebSocket
extension, credential or route override. Frames/messages and the write
buffer are bounded. Added lock nodes: `tungstenite` 0.30.0,
`data-encoding` 2.11.1 and `const-oid` 0.10.3, besides the pinned Tokio
binding itself. `futures-util` 0.3.34 was already in the closure. A fresh
RustSec pin and both target license/source graphs are required with this
change; the bundled SQLite node remains `libsqlite3-sys` 0.39.1.

## Offline store startup

A pinned and authenticated Rex may bind a new store. If Rex is unavailable or
unsupported, only an existing native v4 store for the configured stable zynk
instance can start, under the same namespace and writer leases. Use the host
already bound in the store, never a configured guess or a different live host.
Explicit history works while degraded. `status` is running and non-ready
with exit 1 and no fabricated live Rex instance. Caller-bound effects,
`whoami` and the implicit inbox require live proof. Offline startup is not
foreign-store administration and does not relocate or create a database.

Both pinned Codex loaders read the managed stub from `~/.agents/skills`.
Status reports the installed stub and hook entry separately. Trust is
unknown: even an app-server started only for `hooks/list` writes profile
state before receiving an RPC, and the trust keys are not a public interface.
Approval happens in Codex's `/hooks` UI. Only an admitted live SessionStart
proves that a hook ran for a current session. See ADR 0007 and
msg_524ac023b939cb3e.

## 2026-12-20: Rex capability admission

This supersedes the exact Rex CLI/server release and commit requirement
in the decision, and the version-pin checks in the input-generation
and native-listener sections. Zynk accepts a CLI reporting API31 or
above and a Rex server whose supported range contains API31 and whose
required API capabilities are present. Local native control negotiates
exactly API31. Rex CLI calls use their own negotiated revision and must
supply the required documented methods and runtime result shapes.
Version, commit and dirty metadata describe the running build.

Check the required methods and fields on the authenticated local and
registered backend paths before use. Cache local admission results only
for the verified executable and server epoch. Cache linked success or
indeterminate admission for that executable and registered stamp. A linked
incompatibility is checked again on the next preflight. Transport and
deadline failures are never cached.
Run the same native listener, process, input and carrier custody
proofs on each operation that requires them. A missing capability
gives an exact local or peer diagnostic. Mixed Rex builds may coexist
when each satisfies its own role. Zynk's peer revision and Hello rules
continue to govern Zynk peers.

The read-only `help.all` response has a 4 MiB client bound. Rex can impose
its own smaller response ceiling. A missing, malformed, ambiguous or
oversize inventory yields a named warning and indeterminate admission
cached for that scope. The existing runtime proofs then check each
operation. A well-formed inventory can establish a missing method, a
definitively absent field in a closed schema, or an explicitly excluded
required input value. Open or unresolved schemas defer to runtime checks.
Other control and CLI responses retain their existing limits. An owned
session destroy sends only its exact session ID and uses Rex's immediate
close default.

A capability refresh completes its original identity bracket within the
original deadline after fetching the document. A waiting foreground
operation shares that result. If the CLI executable changes during a
confirmed carrier creation, reacquire it and re-prove the exact local
scope, registered peer and session before launch, cleanup or publication.
An unproved scope preserves the session and the possible child. An
uncertain create is never repeated.

## 2026-12-21: ambiguous discovery and shared attempts

This qualifies the help-inventory and foreground-sharing rules above.
Schema references use the nearest enclosing non-fragment schema resource.
Unsupported reference or dialect semantics remain indeterminate. Duplicate
JSON members make the help inventory ambiguous before conversion to a value.
A valid empty enum definitively excludes its required input literal.

An unusable native help response must first be correlated to its request.
An invalid frame or a transport capacity error with no proved response ID is
an uncached availability error. A correlated ambiguous inventory, a Rex
`too_large` response, or a bounded CLI help result follows indeterminate
admission and its scoped warning. The original response limits still apply.

Callers already joined to a capability attempt share its result, including
failure. A later independent call may retry a transient failure. The attempt
and all waiters retain their original deadlines. Status exposes capability
state for each observed scope: verified, indeterminate with its cause, or
unsupported. This presentation never grants authority.

With absent or invalid `RUST_LOG`, the foreground daemon writes Zynk-owned
warnings to stderr, which the service journal captures. It enables no debug
or dependency payloads. A valid explicit filter retains its operator meaning;
dependency debug and trace payloads remain excluded.
