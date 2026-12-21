# ADR 0020: Rex Links and Origin Intents

Status: Implemented for M3; final two-host acceptance remains separately
gated. V5 sections 53-59 and 68, the
request-epoch/header/DB-admin decisions, and M2 authority still bind.
Authority: msg_5c61fd41b499335f (C1-C11), msg_c58d02d481b9b8c8 (D-D),
msg_8b9a8961ef4cf5d3 (exact 0011 and collision rule), and
msg_2e21a93f90071fbd (native carrier stop gate), and
msg_602c606d730c1227 (owned smoke disposition),
msg_55c89bd961c7ab98 (link readback budget), and
msg_47ec370031bcdf15 (M3 Gate-2 batch),
msg_930d527f42751144 (loaded preflight and readback), and
msg_de9bd9b6aa1654d7 (Gate-2 addendum), and
msg_e44f9dc8a83a234e (Darwin checkpoint and recovery follow-up).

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
message in the same transaction, before any Submit. On Linux the writer
seals with `synchronous=FULL` to sync its WAL commit. On macOS it also
sets `fullfsync=ON`, asking SQLite's Darwin VFS to flush the device cache.
Every writable Darwin store connection also enables and reads back
`checkpoint_fullfsync=ON` at its pinned open, before recovery,
migration or writes. Thus subsequent WAL checkpoints request a full
sync on both the WAL and the main database before WAL recycling, even
after the seal restores NORMAL and `fullfsync=OFF`. Explicit history and
inspection use read-only handles; the writable opener still disables
checkpoint-on-close. These barriers preserve the seal across power loss
when the filesystem and storage honor the requests; they are not a
power-loss guarantee for ordinary acknowledgements or the final result.
A failed write cannot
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
`zynk-link-INSTANCE-LABEL`, and a pinned foreground paired
`rex forward new -L ... -R ...` child. Match exact session/block/owner
IDs and paths, not the display label. The other side uses the existing
checked pair, never an inverse registration. Stop only the recorded owned
child, session and blocks, after closing app streams. Orphans may retain
sockets/IDs; they are not live. Safe startup and takeover failures retry
after 1, 2, 4 and then at most 8 seconds; a live child resets the backoff.
The ready probe retains its three-second cadence. Status shows away,
orphaned (an exited local child, not proof of the remote orphan), or
takeover-pending, the exact session when known, and the outbound path.
Recovery must first wait for Rex's away-to-orphaned interval (about 60
seconds measured on native Rex, not a guarantee). Until takeover and a
fresh Hello succeed, status remains not-live and remote sends refuse
explicitly; no send is held or replayed.
Keep the session ID in guarded state during a refresh. Stop is checked
before creating a session and again before launching either forward child.

Every successful outbound checked Hello updates the holder's custody
record with the peer Rex instance, session, block IDs, owner and local
outbound inode from that exchange. Readback alone leaves the record
unchanged. After the owned child exits, check that record against the exact
orphan pair before starting the same forward argv. If Rex omits
`last_owner`, the orphan precheck can use the recorded owner only when the
same host reports a different instance from the last checked Hello. A
present owner must match. Any remaining local outbound socket must match
the recorded inode. Zynk preserves a changed inode and refuses takeover.
Before launch, Rex must report neither the checked owner nor the last
verified pre-loss owner as connected. The holder pins the replacement
child by PID/birth/UID and requires the same Rex instance observed at
takeover, the same blocks, and a current owner different from both prior
owners. A fresh checked Hello records custody before the link is live.
If a child dies before its first proved readback or Hello, or a replacement
dies before its own Hello, do not adopt it again. Retire only the exact
owned session with the cleanup checks below. Report any retained
session, custody conflict or preserved path. When the child is reaped
and the session confirmed removed, a preserved endpoint is reported
separately; cold creation can retry only after a fresh check finds
the private endpoint absent. Unconfirmed shutdown of a
startup or takeover child preserves the session and is reported both in
status and at shutdown. Do not infer a leaked creation from a deadline,
capacity refusal or any other failure before the create subprocess
starts; an unconfirmed creation after it starts is preserved and not
retried. Never act on non-owned sessions or replay an old send.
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
with the 1 MiB request/8 MiB reply bounds including the envelope. Preflight
reserves 64 KiB for the unresolved destination descriptor, plus the
encoded envelope including worst-case parent and trace. Thus the remote
body allowance is below 960 KiB on the wire, and raw body size depends on
JSON escaping and metadata. Oversize refuses before peer contact. Admit an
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
On the holder, local server authentication overlaps the linked bracket.
An exact registered label is required before linked reads start. The first
linked Status runs alongside `hosts check`, then both finish before the
version, inventory, and dependent owner/tunnel reads. The last Status
runs alongside the final pair, registry and local Status rechecks only
after those middle reads finish. The attached side keeps its local proof
on the same server. Readbacks use at most eight of the sixteen Rex
subprocess slots, leaving capacity for local callers. Startup brackets its cold
inventory read. The holder lock protects the exact owned snapshot and
its recheck, never a Rex subprocess. Readiness probes yield their reads
to foreground exchanges before starting a new subprocess, not by killing
an in-flight read. No probe result is reused as custody. The
four-second read deadline and five-second input slot are unchanged.
Read failures identify the local or registered-host operation without
including backend output. Foreground daemon logging can opt in to timing
with `RUST_LOG=zynk::rex_link=debug,zynk::rex_cli=debug,zynk::rex_control=debug` (numbered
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
New sends and replies have three pre-Submit phases: own readback (4 s),
Hello including the peer's ingress readback (4 s + 500 ms), and Resolve
(4 s + 500 ms). The fixed margins cover transport on the two peer-dependent
phases. Each deadline starts with its own phase and is clipped to the
existing 35 s call deadline. Their aggregate ceiling is 13 s, not a
budget for input. Readiness and query-only reconciliation keep their
existing bounds. Failed preflight retains the existing typed code and
does not Submit; the receiver's action waits and deadline clamps and the
5 s P9 slot after the durable seal are unchanged.
An origin's Submit also expires five seconds from receiving Resolved;
seal or revalidation time cannot extend that earlier bound. If the
destination's post-Resolve action timer expires, it refuses
`deadline_exceeded` / `not_submitted` under the enclosing call deadline.
An EOF or a lost outcome after possible admission is not such a refusal.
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

## Known limitation (2026-12-15): restored owner before a checked Hello

The fail-closed C1 option remains in force. Consider a checked Hello on Rex
instance A with owner X, followed by a Rex restart to B with owner Y. In
case C-1, the still-live owned child has a verified readback of B/Y, but no
successful Hello updates the checked baseline before the child exits.
Rex retains `last_owner=Y` on both orphaned tunnels. In case C-2, the child
exits before any readback observes B/Y. Both cases refuse takeover before
spawning a replacement: a present `last_owner` must still match the last
checked owner X. A readback cannot replace the positive checked-Hello
baseline, even when it observed the owned pair before the loss.

While the peer zynk is reachable and the child is still alive, one successful
readiness probe at the existing three-second cadence refreshes the checked
baseline with a Hello. This normally heals the instance/owner change before
a later loss; the cadence is not a wall-clock availability guarantee. A peer
zynk outage combined with a Rex restart and child loss can leave the holder
permanently unavailable until manual recovery. In the settled unavailable
view, `zynk status --json` retains
the owned session ID and outbound path, reports `available=false`, and shows
`state=orphaned` for the exited child. While an automatic retry is refreshing,
status can instead show `state=takeover_pending` and a pending message. Both
views report `available=false`. The settled takeover refusal is
`Rex tunnel.info readback disagrees with the paired forwards`. Sends refuse;
none are held or replayed.

Manual recovery is an operator action. Record the exact owned session ID and
outbound path before stopping the owned v4 holder and its exact recorded
forward child. Graceful shutdown may already remove the session. Inspect only
that exact session if it remains, and verify that it contains only the owned
pair before deciding whether it still needs removal. Rex 1.0.1 documents
`rex --autostart=false -S REGISTERED_LABEL session kill FULL_SESSION_ID` for
ending that exact session and its programs. If the recorded private outbound
socket remains, keep the holder stopped and have the operator verify and
remove only that stale owned socket before restarting v4. Do not remove an
active or replaced endpoint. Recovery needs no Rex restart or host-entry edit;
fresh startup and a checked Hello must succeed before the link becomes live.

The new single-restore characterization retains both `last_owner=Y` values.
The older `orphan-no-last-owner` fixture represents the different omitted-owner
shape after another restore. Allowing an observed Y to satisfy the precheck
(option C2) remains deferred: it is a Major custody change requiring a separate
operator decision.

## Named peer reply addresses (2026-12-16)

The addressing rule also accepts the configured `peer_instance` as a
`NAME::SELECTOR` qualifier on either role. The holder still accepts its
registered label and the attached side still accepts literal `peer::`.
`HOST/rex/ENDPOINT` is canonical for both UUID and non-UUID host IDs.
The local host stays local. A remote canonical address selects only a
checked host with that exact ID. Reconciliation stays bound to the
recorded canonical host.

Headers and history display a named reply target as `NAME::block:<uuid>`.
A qualified selector still checks for literal local label collisions.
The display uses the canonical address when the named token matches a
local label in the catalog already read for the operation or when the
catalog is unavailable.

## 2026-12-16 recovery after external session removal

A reaped holder child with a positively absent session can cold-create a
carrier on the same registered peer host. Verify the absence of the exact
session ID through a successful catalog read bracketed by stable Rex
identity. Unrelated session-count changes do not invalidate that proof.
Require the forward tuple and private outbound path to be free and retain
the existing stop checks and uncertain-creation custody. For a session
that remains present, the existing orphan takeover rules and C1 apply.

The link becomes available after a fresh checked Hello on the new carrier.
The attached daemon can observe that Hello and recover in the same service
epoch. Remote submissions refuse before dispatch while the link is
unavailable. Local messaging continues during recovery. The holder can
also complete cleanup when the exact owned session is already absent,
with the existing checks on the child and outbound path.

## 2026-12-16 linked pane presentation

This supersedes the earlier named peer display rule for headers and human
history. Where a checked Rex catalog proves a unique selector, the remote
party displays as `<agent> <label> (NAME::<short>)`, or as
`<agent> NAME::<short>` for an empty or `shell` label. The Reply field uses
that token and the hosts line uses the routing and local instance names.
Use the canonical address when the hint or catalog is unavailable or a
literal local label shadows the token. Keep the whole address visible.
Local headers and full stored and JSON addresses keep their existing forms.
Every send and reply resolves its selector against a fresh catalog.

Peer revision 3 adds a bounded roster exchange after authenticated Hello
on both roles. Full rosters serve `who --linked` and a single filtered
exchange supplies optional human history presentation. History skips an
unavailable peer and caps a live peer lookup at 1250 ms within the call
budget. The sender presentation in Submit comes from the existing source
catalog and is scoped to the exact endpoint. It stays outside PeerMessage,
the durable identity and the request fingerprint. No store migration is
needed. Mixed peer revisions refuse before input. Roll out and roll back
the two hosts together.

## 2026-12-16 human history presentation cache

This supersedes the 1250 ms history roster lookup above. Human inbox and
thread read remote presentation from memory. Validated Submit hints and
checked full rosters feed up to 1024 exact blocks for the current carrier
and peer identity. Entries expire after five minutes. A change of carrier
or peer identity discards them, and exchanges from the retired scope
cannot refill the cache. The data conveys no routing or delivery authority.

A live link can refresh the roster at most every 45 seconds on the
readiness cadence, with demand in the last 90 seconds and no foreground
read. History never waits for a refresh. A cache miss or known-down link
uses `NAME::<short6>` without a label for the peer from the last checked
Hello in this daemon epoch. The six hex digits come from the stored block
ID. Use the canonical address for an unproved peer or when a literal local
label shadows the token. Send and reply resolve against the current catalog
and report ambiguity if a displayed suffix has more than one match. Stored
and JSON addresses keep their existing forms.

## 2026-12-16 retained peer display labels

This supersedes the previous five-minute label expiry and carrier-change
discard rules for human display. Keep the last confirmed label and kind
for up to 1024 exact blocks of the checked peer identity. A newer
authenticated Submit hint or complete roster confirms a replacement.
A complete roster removes missing blocks and replaces relabelled rows.
An unavailable row confirms presence and can keep the last known label
and kind. Unavailable panes never observed live on this host show a dash
for kind. Evict the least recently confirmed block when the cache fills.

Retain these display values through expiry, link loss and a carrier change
for the same peer. An identity change clears them. A checked carrier
generation fences older exchanges. After five minutes or while the link
is unavailable, the retained label accompanies the six-hex token.
The existing demand and refresh intervals still apply. The data is display
metadata. Send and reply still resolve from a fresh catalog.

Headers, human history and human linked rosters use the live local
candidate set to detect literal label collisions. An incomplete local
observation can preserve the canonical fallback. Legacy JSON history and
linked rosters detect collisions from the complete local catalog. A peer
Resolve miss names the configured peer and keeps its pre-dispatch refusal code.

## 2026-12-17 roster warmup after checked Hello

The first checked Hello of a presentation generation makes one full
background roster fetch due, independent of recent history demand. The
holder uses its checked probe exchange. On the attached side a matching
checked origin announcement wakes maintenance, which checks the reverse
Hello before requesting the roster. The existing four-second read limit
and foreground priority apply. Subsequent background refreshes use the
existing demand window and rate limit. History continues to read memory.

For retained labels and kinds, peer identity means the host ID and Zynk
instance ID. A Rex-only restart preserves these entries. Full Rex scope
and carrier still fence the presentation generation and suffix freshness.
The first complete checked roster prunes missing blocks. A changed host
ID or Zynk instance ID clears the retained entries.

## 2026-12-17 checked Hello publication and unavailable roster rows

Publish the checked origin announcement when the Hello reply is sent.
Publication and its maintenance wake share the current scope, carrier
generation and observation order. Completion of a later request on
that stream has no publication role. A local qualifier refusal gives
no evidence of link loss and leaves the checked generation in place.

This supersedes the unavailable-kind display rule above. In human
`who` and `who --linked`, show a dash for the kind of every unavailable
row, local and peer. Use the existing pane token and reason. Machine
rows and peer roster frames keep their existing fields.

## 2026-12-18 link readiness, pulse and audit

This supersedes “The ready probe retains its three-second cadence” in
Carrier Lifecycle and the three-second checked-baseline refresh in the
2026-12-15 known limitation. The holder still checks the owned child
every three seconds without a Rex call. The holder sends a Hello-only
pulse every 60 seconds on the checked forward. It checks the pinned
process, path and exact Hello scope. The attached receiver retains fresh
ingress checks and sends no idle reverse pulse.

The pulse never advances the takeover baseline. Only a full fresh
readback and timely checked Hello can do that. A relevant Rex session
event, lost or reconnected event stream, child or pin change, or failed
pulse prompts fresh verification. The readers use the default session
scope without joining sessions. They match the carrier's exact
session and blocks and give no readiness or custody evidence. Startup,
carrier recovery and due roster work retain full verification. A
five-minute full audit covers silent registry drift.
With a live child, failed background full checks back off from three seconds to a 60-second cap.

If an event is missed, a remote instance or owner change can take up to
the next 60-second pulse plus the bounded checks to detect in steady
conditions. The cadence is not a wall-clock availability guarantee.
Foreground actions retain their own fresh checks and budgets. The
existing orphan and cold-create proofs, explicit same-ID reconciliation,
and roster demand and freshness rules continue to apply.

## 2026-12-21: pending custody after executable replacement

A confirmed exact creation receipt may outlive a transient failure to
re-prove custody after a CLI replacement. Retain that receipt, the original
local and registered server scopes, and the owned child or no-child facts
in a pending state. Sends refuse and availability stays false while pending.
Retry only the bounded read-only custody proof on the existing holder
maintenance backoff. Healthy carriers gain no periodic work.

Before a first launch, prove the same exact session empty and its outbound
path absent, and close both server identity brackets. An explicit null or
empty blocks array can prove emptiness; a missing or malformed field cannot.
After launch, prove the same owned child and full carrier before publication.
Only a successful proof permits launch, publication or exact owned cleanup.
A scope change preserves the session and never adopts it into a new scope.
An uncertain create is never replayed, and pending recovery never creates
another session. The existing input fence, Hello and operation deadlines
continue to apply.

## 2026-12-21: durable creation receipts and orphan recovery

A holder saves private creation provenance at
`<state>/rex-link/holder-custody.json`: format version, holder host and zynk
instance, exact registered peer stamp, session and dial/listen block IDs,
configured pair paths and display label. The directory is owned and mode
0700; the record is an owned regular file, mode 0600. Sync a same-directory
temporary file, rename atomically and sync the parent before publishing live
availability. Save failure reports the exact resources and blocks publication.
Keep the prior receipt until its replacement is confirmed and durable;
failed shutdown cleanup keeps it. Healthy operation adds no receipt I/O.
The receipt is provenance, never live custody or authority to adopt by name.

This supersedes the manual-only recovery rule for a recorded carrier only.
After holder restart or confirmed child loss, require fresh proof of the
same registered peer scope, exactly its complete recorded pair and paths,
no live owner or connected last-owner client, and zero tunnel connections.
Close registry, local and peer identity brackets before removal. Delete
only that exact session; require positive absence and a free tuple before
ordinary new creation. Replace the receipt only after confirming the new
pair, and require a fresh checked Hello before availability. The attached
daemon can recover in its current epoch. Local messaging continues while
remote sends refuse explicitly; no input is queued or replayed.

An absent private outbound leaf remains the ordinary startup requirement.
The sole exception is receipt-backed recovery with no live owned child and
the full orphan proof above. The local path must equal the recorded and
configured dial-listen path, in the holder's non-symlink, owned 0700 carrier
directory. Require an owned, non-symlink socket and identical device/inode
and directory pins before, between and after two connects 25 ms apart.
Both connects must return ECONNREFUSED. A successful connect, another error,
timeout or path race preserves the node. Recheck its pin immediately before
the new forward launch. Rex performs the replacement; zynk never unlinks a
socket. [Rex forward documentation](https://www.superlogical.com/rex/docs/reference/cli#rex-forward-new)
and native probes of 1.0.1 and 1.1.0-preview confirm stale-node replacement
and live-listener refusal. This supersedes operator-only handling of a
retained socket solely for this proved case, never for an unrecorded carrier,
another path or the peer's reverse-listen socket.

Live, unknown-owner, connected, unavailable or expired evidence remains
retryable on the unhealthy 3/6/12/24/48/60-second backoff. Definitive receipt,
block, path or scope mismatches preserve terminally with exact diagnostics.
Explicit null and empty block lists are empty, not the recorded two-block
pair; missing or malformed lists give no empty-session authority. Pending
and owned cleanup also close registry/local/peer identity brackets before
block closure and session destruction; a proved change is not hidden by a
sibling read failure. Individual deadlines and the availability caveat stay.

On first upgrade there is no receipt for an older carrier. Graceful old-holder
cleanup permits normal creation and recording. If it fails and leaves an
occupied tuple without a receipt, preserve it with `missing custody record`;
an operator must authorize exact manual recovery. Never invent a receipt
from a catalog or label. Existing checked-custody and deferred C2 rules
otherwise remain unchanged. No SQLite, peer wire, Hello or input change.


## 2026-12-21: background recovery phase budgets

This supersedes the shared four-second background envelope for durable
carrier recovery and fresh creation. Use four separately bounded ten-second
background phases: orphan proof, exact retirement and absence, fresh
creation, and exact pending re-proof and forward launch. Proof and retirement
close their local, registry and peer identity brackets, and retirement opens
by re-proving the same scope. Creation retains its fresh preflight; its exact
receipt passes to pending, which re-proves the scope and empty session and
closes both identities before launch. Keep both complete orphan reads,
the stale-path proof, exact removal and absence reconciliation. A failed
phase preserves the existing retry and no-replay rules. The ten-second
bound applies only to background lifecycle work. Foreground READ_LIMIT
remains four seconds, and healthy carriers gain no work.

No holder or capability-cache mutex spans a phase's I/O. CLI admission
permits cover individual reads, with the existing local reserve; discovery
keeps its original bound. Local messaging, status and roster reads retain
their normal foreground budgets. Remote sends during recovery refuse
explicitly rather than waiting for its phases. Phase budgets are bounds on
individual attempts, not a wall-clock availability guarantee.

## 2026-12-21: linked header layout

For layout only, this supersedes the earlier clauses “the hosts line uses
the routing and local instance names” and “Local headers … keep their
existing forms”. The new local and cross-host layouts are specified in the
[2026-12-21 addendum to ADR 0009](0009-config-header-and-embedding.md#2026-12-21-message-header-layout).
Party forms, named and canonical tokens, collision rules and routing stay
unchanged.
