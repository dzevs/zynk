# ADR 0011: Bounded Foreground IO Tasks

Status: M1 implementation, pending Gate-2/Gate-3. G15/G18, AC29/AC30.
Date: 2026-12-09.

One foreground Tokio current-thread runtime drives a LocalSet of at most 32
accepted message connections. SQLx owns its SQLite worker; one admitted writer
serializes all mutations. The optional model has its already-reviewed single
blocking call and retained permit. This is IO concurrency, not one OS thread
per client, and does not block the event loop on model computation.

The carried schema classifier includes snapshot-interleaving callbacks and
SQLx futures that are not all Send. Requiring thread migration at the generic
request boundary produced both a concrete non-Send callback error and nested
opaque-future lifetime errors. A safe boxed request boundary did not resolve
them. Keep the complete classifier and its fences unchanged, instead of adding
unsafe Send wrappers or weakening native recognition. LocalSet is the provided
Tokio 1.50 API for such tasks (task/local.rs:55-87,686-723). No new dependency,
authority mechanism or hidden process is introduced.

Every connection still has a bounded frame/call lifetime, 1 MiB request and
8 MiB reply caps, version/instance/namespace handshake, and caller-bound native
authority boundary. In M1 only a cfg(test) authority/adapter can produce agent
or input proof. Release server run refuses backend_unsupported until M2.
Worker saturation emits an explicit overload before dispatch; feedback itself
is bounded and never spawns an unbounded set of rejection tasks.

The foreground wrapper handles its own interrupt/terminate, stops admission,
signals connections and cancels indexing waits. The engine and writer have a
bounded shutdown. Runtime::shutdown_timeout ends waiting for a still-running
model; the CLI then exits the process. No model child, pipe protocol or forced
native cancellation is added. Process exit, not thread cancellation, ends a
native model call that never returns.

Namespace directories are owned 0700 and the socket is 0600. An owned lease is
matched before another descriptor is opened. A stale socket is reclaimed only
after an exclusive namespace lease, a failed liveness check and matching inode;
cleanup removes only the bound socket's owned inode, never a replacement.
The lease file is not deleted or automatically repaired. No v3 namespace,
foreign path, backend terminal or persistent service is discovered or stopped.
Liveness errors distinguish successful connect, unexpected error and timeout;
only connection-refused or missing socket allows the inode recheck. Stale-close
fixture assertions run in their own test process: another libtest thread's
child can retain a CLOEXEC listener until exec. This is test isolation, not a
relaxation of the production liveness gate.

The service obtains SQLite pragma readback through its writer, never reports a
reader connection's defaults as writer durability, and keeps explicit history
independent of backend availability. The implicit inbox and live effects still
require live authority; loss of proof cannot be cured by historical intent.
Queue capacity exhaustion reports overloaded; a closed writer reports
writer_unavailable instead. A failed reconciliation never claims that the
original attempt had no effect: its failure context stays unknown. The
current reconciliation operation itself never retypes input.

Local Unix clients (CLI reads and writes, including Darwin reads, and the
Linux Codex hook) do not send the Hello until custody is checked. Walk
directories by descriptor without following symlinks, hold the opened
directories across connect, and verify the directory and socket inodes
again before returning the stream. The immediate parent is owned 0700,
the socket is owned 0600, and the kernel peer UID must equal the client's
effective UID. Higher ancestors have no UID predicate; an unprivileged
user namespace can expose their owner as an unmapped overflow UID. They
still undergo the same no-follow and inode checks. Unsafe custody refuses
before dispatch. PermissionDenied from connect retains the one-time
approval hint. This is not a trust
boundary against the same UID. A valid response to the v4 Hello, not a
connected socket, establishes that a v4 daemon is running.

M2 hosted follow-up (msg_09439d4c5fb8b202): Darwin client custody calls
`getpeereid` directly for the effective peer UID. A peer can queue an early
refusal and close before credential lookup. In that schedule, Tokio's unused
`LOCAL_PEEREPID` query fails with `ENOTCONN` while `getpeereid` still gives the
peer UID. A failed UID query or a UID mismatch still refuses before request
bytes. The Linux lookup, path checks, Rex PID pin, and Mach caller authority
are unchanged. See [Apple's getpeereid(3) manual](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man3/getpeereid.3.html).

As defense in depth, Darwin `EPROTOTYPE` on a pre-dispatch frame write joins
`BrokenPipe` and `ConnectionReset` in the existing single bounded response
read (ADR 0014). [libuv's Darwin write path](https://github.com/libuv/libuv/blob/v1.51.0/src/unix/stream.c)
also handles this errno during socket teardown. It was not the reproduced
cause. Protocol and command validation, the deadline, and the no-resend rule
are unchanged; this does not permit reading an unverified peer's refusal.
