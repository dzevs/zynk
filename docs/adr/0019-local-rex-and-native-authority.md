# ADR 0019: Local Rex Delivery and Native Authority

Status: implementing M2 under V4-SPEC-V5, msg_ce1a672c91e8caf0 and
msg_431aaea2a471d8fc. Darwin caller dispatch, Codex hook custody and the
user-service and ordinary-tab cohort still have their own M2 acceptance.

Pin Rex CLI/server 1.0.1/API31 at fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0.
Use its documented local CLI with no autostart, target selectors or arbitrary
RPC. The `server.version`, `server.status` and `server.whoami` observations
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

As soon as native owner classification succeeds, the sole writer confirms
a pin under the verified Rex host, instance, block and kernel root
generation, including before any session or hook check that can refuse the
caller. Target resolution and the binding observer pin the owners they
already verify. The pin holds only the owner PID, birth, UID and creation
time. It stores no session, argv or credential and is never a positive
admission or session-restore premise. A cleared Codex status quarantines
the witness; only a fresh real hook can establish a new binding.

An unchanged Codex owner does not need a writer round trip during binding
observation. The observer queues a best-effort pin only for a verified
replacement; a pin failure cannot suspend or revoke an unchanged binding.
The roster verifies the full Rex inventory first. A pin failure leaves
the affected route visible as unverified with no agent label and does not
remove other routes. A send still needs verified custody.

An already verified replacement at the effect boundary, a verified
owner outside the caller's tree, and a failed retirement recheck retain
the observed exact owner scope on a best-effort refusal path. None can
admit the sender, type anything, or retire other scopes.

A caller in a block that now reports Plain is still refused with
`sender_identity_unverified` if its current native ancestry matches a live
pin in that exact scope. A daemon restart cannot turn that owner into a shell.
An old Rex instance or root can neither match nor create authority. Linux
birth is boot-relative, so the Rex instance scope also prevents an old
boot's numeric PID and birth from matching. The writer prunes only after a
positive instance or root change, or on a kernel-proven dead or replaced
owner. It retires only exact older scopes captured before the fresh Rex
recheck, so delayed observations cannot erase an independently recorded
newer scope. No cross-block mutex is held over observations or writes.
Unreadable facts do not evict pins. The 1,024-row bound is enforced
inside the writer transaction; a needed slot fails with `owner_pin_limit`
when all rows remain live. A read/write/custody error fails closed with
`owner_pin_unavailable`. The existing `status --json` and
`db status --json` diagnostics expose migration 10 and its checksum.
Residual: if no running daemon verified an owner before its status was
cleared, there is no earlier observation to pin. Zynk cannot infer the
agent from argv or its executable. Authority: msg_3287d1cdf6cc439e and
msg_1e21fbf85160ca59.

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
