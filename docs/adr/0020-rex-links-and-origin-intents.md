# ADR 0020: Rex Links and Origin Intents

Status: Implemented for M3; final two-host acceptance remains separately
gated. V5 sections 53-59 and 68, the
request-epoch/header/DB-admin decisions, and M2 authority still bind.
Authority: msg_5c61fd41b499335f (C1-C11), msg_c58d02d481b9b8c8 (D-D),
msg_8b9a8961ef4cf5d3 (exact 0011 and collision rule), and
msg_2e21a93f90071fbd (native carrier stop gate), and
msg_602c606d730c1227 (owned smoke disposition),
msg_55c89bd961c7ab98 (link readback budget), and
msg_47ec370031bcdf15 (M3 Gate-2 batch).

## Before Contact

0011 adds a bounded pre-contact origin phase. Only the sole writer admits
it, under an immediate transaction, after verifying source, request epoch
and key. One phase is one logical attempt. At most 32 persistent rows,
including abandoned ones; the failure-only offline transaction inserts and
consumes in one commit and adds none. A full bound refuses overloaded with
no remote contact. A rejected seal enqueue records the actual refusal
through its reserved completion, not cancellation.
The sealed tables exclude one another by exact origin host, zynk store
instance and request ID. Tests exercise both trigger directions, all
attempt roles and rollback. Carry raw SHA384 checksums for 0001-0010
unchanged. Status and db status show migration 11 and its checksum.

The request stores an intent digest, source snapshot and selector metadata,
not body text or a delivery-capable job. The new owner gets a single-use
handle and completion reserve only after commit. Duplicate calls return
the original result or the pending, unknown-effect observation. Publication
deletes the phase and inserts the original-ID origin attempt and immutable
message in the same transaction, before any Submit. That seal runs under
`synchronous=FULL` on the writer connection so a power loss cannot restore
the pre-contact intent after sending the copy. It restores NORMAL before
handing off the sealed attempt; ordinary acknowledgements and the final
result can still be lost on power loss. A failed write cannot
leave a message, a dedup alias or a copy to send. The origin target is a
checked descriptor, never a local ResolvedTarget. If abandoned, the reserved
completion path records definite no input without dispatch. On restart the
same ID/epoch/time become failed/shutting_down without contacting Rex.
The committed-message in_flight recovery remains unknown when needed.
After sealing, the exact stored canonical address is an equivalent retry
spelling with the same source and intent. It is matched against the
recorded generation, never resolved anew or accepted as another alias.

The failure-only offline projection requires an already bound store and
native local account custody, on Linux via the accepted PIDFD proof and
on Darwin only via the existing Mach audit proof. This is not placement.
It records no agent, session, endpoint, participant, message or inbox anchor.
An old or absent ID cannot gain delivery rights, nor can a previously
failed offline row be upgraded after Rex comes back.

Destination inputs remain on the existing local target fence and use the
destination writer. Its copy/dedup transaction precedes any input, and
its order is independent of the origin's. Body, hash, trace, effective
parent and canonical identities agree across both copies. No global
order, sync, replay worker or deferred jobs. Only explicit same-ID
reconciliation can query the peer's recorded result.

## Carrier Lifecycle

Link configuration is disabled by default. With it enabled, the holder
daemon owns an empty dedicated Rex session, visible as
`zynk-v4-link-INSTANCE-LABEL`, and a pinned foreground paired
`rex forward new -L ... -R ...` child. Match exact session/block/owner
IDs and paths, not the display label. The other side uses the existing
checked pair, never an inverse registration. Stop only the recorded owned
child, session and blocks, after closing app streams. Orphans may retain
sockets/IDs; they are not live. The maintenance loop retries safe startup
errors and, after an owned child exits, checks the exact last-observed
session, blocks, orphan paths and owner before starting the same forward
argv. An existing local outbound inode must match the path proved on a
previous native Hello; it is never unlinked by zynk. The new child is
pinned by PID/birth/UID. Both Rex generation and the new current owner
are read back, and the application still needs a fresh Hello before live.
A reconnect by the same child after Rex restarts also requires fresh facts.
Do not guess or retry a possibly leaked startup creation; report both the
startup and cleanup failure at shutdown. Never adopt an unproven session,
act on non-owned sessions or replay an old send.
Cold creation refuses an occupied forward tuple even if it is orphaned.
The holder also requires its local outbound path to be absent in the
owned directory. Cleanup checks the registered host again and operates
only on its exact session and observed block IDs; untracked blocks
prevent deletion of the session.

Shutdown drains admitted work first. Signal the pinned child with TERM;
on a bounded timeout explicitly kill and reap that same child, then run
the exact session cleanup under its own bound. Check that its local
outbound path is absent; if that cannot be confirmed, preserve the path
and report a custody conflict. Never unlink it in zynk. Release the
link's adapter and pin-writer owner before joining the database writer.
Carrier cleanup uses its own bound and gives no attempt more input time.

Use `zynk.v4.peer` revision 1, scoped Hello then Resolve/Submit or Query,
with the 1 MiB request/8 MiB reply bounds including the envelope. Admit an
application frame only after local forwarder custody and Rex tunnel-info
validation. C4 proved both native directions, EOF/EPIPE across installed
Rex restart, and exact orphan takeover. It did not transfer kernel proof
across hosts. The label-less side's origin host ID is announced rather
than independently authenticated. That is accepted (G12, same uid trusted).
No alternate transport, credentials or registry writes by the product.

On the holder, only a unique exact label from a complete registry can
select a Rex host. Check the result row of `hosts check`, not just exit
status. After correlating both forward directions with the current
session owner, connected client and tunnel.info, read back the pair and
Rex instance again. The attached side checks these facts on its own Rex.
The holder additionally reads the peer Rex scope through the verified
label; that readback alone grants neither native stream nor app authority.

Each exchange performs a fresh first/last Status-bracketed readback.
Only independent read-only operations inside the bracket run together,
on at most eight of the sixteen Rex subprocess slots. Local Rex callers
retain capacity even under overlapping link inspections. Startup brackets its cold
inventory read. The holder lock protects the exact owned snapshot and
its recheck, never a Rex subprocess. Readiness probes yield their reads
to foreground exchanges before starting a new subprocess, not by killing
an in-flight read. No probe result is reused as custody. The
four-second read deadline and five-second input slot are unchanged.
Read failures identify the local or registered-host operation without
including backend output. Foreground daemon logging can opt in to timing
with `RUST_LOG=zynk::rex_link=debug,zynk::rex_cli=debug` (numbered
inspections, lock wait and per-operation timings). Dependencies cannot
log below WARN even when a broader directive is supplied.

The optional `[backend.rex.link]` table specifies `role` (holder or
attached), `peer_instance`, `holder_dir` and `attached_dir`. Only a
holder sets `label`. The two directories name the local namespaces on
their respective hosts, with fixed `peer-in.sock` and `peer-out.sock`
leaves and a shared length limit for Darwin and Linux. The local Unix
walk checks ownership, exact modes and inode continuity. Each live
carrier also pins the local native peer's PID, birth and UID. Retain
Linux's socket PIDFD and use Darwin's live peer PID check here, not the
ordinary CLI's UID-only early-refusal custody.
On Darwin authenticate the live socket before reading or writing any
frame. Retain that exact fd; never reconnect it. Recheck the pinned
process before I/O and after receiving a frame. LOCAL_PEERPID can fail
with ENOTCONN after a reply and orderly close even while the process
is still live. It is not necessary to re-query that fd's immutable
peer identity to consume a reply already queued. A changed or dead
forwarder still invalidates the exchange.

The receiver checks Hello before Resolve and retains the native target
only for this exchange. A stream waiting for its next request after
Hello or Resolve cannot hold a permit past that five-second window.
Submit binds canonical creation time, body and immutable copy
fingerprint and its receiver budget is clamped to the earlier local
reply point. The writer checks expiry at admission and before commit;
the engine uses the same deadline for its local effect and completion.
Queries check the stable stores and immutable identifiers, not the
obsolete Rex instance of a recorded send. They only read the result.
Destination audit keeps the local forwarder, the Rex carrier and the
origin announcement separate; none is a local sender proof.
Immediately before Submit, the origin revalidates its existing native
caller, root, owner and current session or Codex binding. The destination
uses its own target proof and pin writer on a single native Control
connection. It runs the same foreground, mode, final-status and committed
force-kind checks before paste, then the same pre-Enter and post-ACK checks.

The origin budgets the encoded Submit before contacting the peer, then
bounds the resolved destination descriptor and projected reply before
sealing. It cannot submit without its durable reservation transition and copy.
Resolve and Submit consume the same authenticated, non-reconnecting
exchange. The effect flag is set only at the bounded Submit write,
after encoding, deadline and custody checks. A missing, malformed or
uncorrelated outcome after that is unknown, never a retransmission.
An exact receipt is recorded as destination-attested in both its F4 and
the delivery event's proof payload; it does not mint a local InputProof.
Query consumes a separate read-only exchange.

## Addressing and Errors

Canonical address first. `LABEL::SELECTOR` uses the exact registered
label; `peer::SELECTOR` means the admitted channel on the label-less
side, never a registry entry. Host ID and canonical address forms remain
available. `peer` is reserved in any case. If a qualified string is also
a live literal local label, report target_ambiguous and canonical
addresses, even if the qualifier is malformed. Use canonical addresses
for local labels containing `::` even when links are disabled. Failed
link lookup never falls through. History remains
visibly local. Invalid peer records use peer_record_invalid; a wrong peer
app/protocol/scope or unknown frame kind uses protocol_mismatch on a
verified channel. Peer-local backend refusals become the corresponding
host-scoped errors at origin, with `peer_code` retained; oversized
details are omitted without turning a known refusal into unknown. Missing
prerequisites use the section 56 codes, not fabricated submitted proof.
Real cohort movement, promotion and installs remain separately gated.
