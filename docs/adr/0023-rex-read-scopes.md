# ADR 0023: Rex reads use one control connection per phase

Status: implementing the read-cost Gate-1 approved after pane identity.

At six sessions and six terminal blocks, a warm Whoami started 35 Rex CLI
processes and local Submit started 68. Each inventory alone started
10 + 2S processes. Serial CLI startup under contention exhausted the four
second read budget while Rex itself remained responsive. Measurements of
the existing native control client showed that an ephemeral connection,
including the native peer scan, cost much less than repeated CLI startup.

Use the existing authenticated local Unix `rex.control.v1` transport for
typed local reads. Each admission, resolution or revalidation phase owns
its connection and absolute deadline. There is no shared read stream,
pool, multiplexing or cache of catalog, status, process or identity facts.
Only the last verified socket locator is retained across phases. Every
phase authenticates the current native peer and server on its connection.
Version and connection principal are immutable connection facts checked
once; status and native facts remain fresh observations.

Before a request names a session, request `session.attach_all` with
`event_scope=session`. This supplies method access without joining a session
or taking any block ownership, as documented by the
[Rex API](https://www.superlogical.com/rex/docs/reference/api).

CLI bootstrap discovers the locator. A stale locator or failed native
connection may cause one CLI rediscovery before proof reads, under the same
deadline. Established reads are never retried. Input keeps its separate,
non-reconnecting connection and existing effect/uncertainty rules. Neither
READ_LIMIT, the target slot nor the outer call budget is widened.

Keep both complete normalized catalog reads: Rex API31 has no catalog
generation, and a server instance is not a topology generation. Keep the
status recheck after refusal-pin persistence. Only the consecutive duplicate
source validation is removed. Local read and input scopes use the existing
foreground counter so background link probes yield and resume on scope
completion, error or cancellation; holder lifecycle work is not cancelled.

Link inspection uses the same transport for its local RPCs. Registered
linked reads still use `rex -S` through the typed CLI boundary. The CLI-only
forward inventory also stays on that path: two local forward queries remain
on an attached inspection. No registry or carrier ownership rule changes.

Linux enumerates the server's descriptors to find its primary listener.
A descriptor can vanish between enumeration and readlink. Skip only
NotFound from the entry or query, count it toward MAX_FDS, and propagate
all other errors. Success still requires a live matching listener inode;
a vanished listener refuses. Darwin's peer proof uses credentials on its
held Unix stream and native process snapshots, without descriptor listing.

The cooperative operator model and pane/kind contract are unchanged.
There are no session, resume, hook or same-UID forgery mechanisms here.
Deterministic process-count, FD-race and protocol controls guard the design;
native Linux/Mac measurements at 1, 6 and 15 endpoints cover Whoami, local
Submit and remote Submit in both directions under declared owned load.

Read admission covers setup and each active RPC, rather than the lifetime of
an idle scope. Link setup/RPCs and link CLI operations share the existing
eight-slot link budget and sixteen-slot total budget. An idle link scope
holds no worker lease while its dependent CLI work runs, so link work never
nests a lease from that pool and always leaves eight slots for local callers.
The shared slot is released before its link slot, including cancellation.

Admit before dialing or scanning the native peer. Run the bounded native
scan off the daemon IO thread and retain its admission until the scan ends,
even if its waiter is cancelled. Failed cached setup releases admission before
the one CLI locator bootstrap, under the original deadline. An expired dial
is returned directly; no expired diagnostic or second bootstrap replaces it.

Probes check foreground activity before hello and every subsequent RPC,
including handshake and attachment prerequisites. Already-issued work runs
to its reply or deadline; the next request yields. Local opening errors retain
`control.open` attribution, and an attachment failure retains
`session.attach_all` rather than naming a later method that never started.

Every production Control opening uses that same admitted dial, including
startup, source revalidation and input preparation. The opening lease covers
dial, native scan and authentication; it is released before dependent reads,
so there is no nested lease from the same pool. The daemon blocking pool has
capacity for its one lifetime writer, one serialized model call and sixteen
admitted scans (eighteen threads maximum). Eight held link scans therefore
leave eight actual execution slots for local scans, as well as admission.

Unstarted scans are aborted when their waiter disappears. A queued job holds
only a weak pending handoff; cancellation promptly closes its unclaimed socket
and releases admission. It checks the original deadline before native work begins;
a running scan retains its strong lease until completion. Admission and every
RPC recheck the absolute deadline after waits. The underlying socket also
refuses writes after expiry, including a request after attachment. No new
budget or replay path is introduced. Opening and cold CLI discovery preserve
more specific prerequisite context and otherwise report `control.open/local`.

Replies are checked against the absolute deadline after the socket read and
JSON decode, before they can authorize further work. Input receipt creation
also checks that deadline. A final status reply at or after expiry cannot
produce a submitted proof: after Enter the outcome is unknown and the same
ID reconciles without input; before Enter it remains Enter-withheld. A valid
proof obtained before expiry remains valid if persistence or cleanup is late.
Accepted input does not await graceful socket cleanup before returning its
proof. These checks keep the existing four-second read and five-second target
budgets, with no retry or replay.

The peer carrier also checks the exchange deadline after reading and
decoding a frame. An expired Resolve reply cannot authorize a Submit or
seal its origin intent. After Submit dispatch, an Outcome or Refused first
observed at expiry leaves the origin unknown and releases the slot. A
timely matching receipt survives delayed persistence. An explicit same-ID
Query can later record the destination's retained result without input.

Opt-in debug diagnostics record request ID, role, phase and elapsed time for
source proof, remote preflight, revalidation, input and the peer round trip.
They contain no message body and add no cache or scheduling policy.


After a timely peer Hello, holder lock admission and outbound path
verification must also finish before the original Hello deadline. Recheck
that deadline before returning the exchange for Resolve. Explicit same-ID
reconciliation checks its enclosing deadline before persisting a Query
reply. A reply first accepted after that deadline leaves the recorded
unknown result available for a later explicit reconciliation. An absent
destination result also keeps the original unknown result.
