# 0014: Preserve An Early Overload Refusal

Status: implemented and author-verified on Linux/macOS, pending Gate-2. 2026-12-09.
Authority: msg_486273a5d49f0207, following M1-OVERLOAD-TRANSPORT-STOP-V1.

At capacity the daemon writes one small refusal and closes without reading
the client. The client can then fail to finish Hello with BrokenPipe or
ConnectionReset before reading the already queued overloaded response.

Only a pre-dispatch exchange write with one of those two errors (or Darwin
`EPROTOTYPE`, see ADR 0011) performs one response read. It uses the existing
8 MiB decoder cap, protocol/major/instance/
namespace/command validation and the enclosing call's remaining deadline.
Recovery keeps only a scope-, protocol- and command-validated `failed` refusal
with a non-empty string `code`, and reports that code. Anything else, including
a success reply, preserves the original `local_zynk_unavailable` write error.
There is no resend, new timeout, server-side drain, peer wait or queue.
The actual Submit write keeps its existing delivery_unknown handling.

The causal controls use a queued refusal after peer close and a valid Hello
padded with JSON whitespace to the existing request cap while the daemon is
at capacity. No-response/misroute/oversize controls and the original CLI
capacity/F4/zero-dispatch assertions remain. The encoded-frame test entry
point is cfg(test), not a release IPC or identity producer.
