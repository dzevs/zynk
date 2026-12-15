# ADR 0002: Host-Local Authority

Status: frozen V4-SPEC-V5 sections 23-30; M0 native feasibility approved.
This M1 consolidation incorporates ADR 0005 and the accepted identity delta.

Linux requests use kernel SO_PEERCRED and PID/birth-pinned ancestry. Darwin uses
the carried per-message Mach audit token and pidversion proof, not Unix peer
credentials or a generic relay. A backend supplies live root/endpoint inventory;
native kernel facts confirm placement. Agent kind and owner come only from
that same block's backend app/effective_app and owner record. The caller must
equal or descend from that owner, with native UID/birth pinned. No executable,
name, argv/flag recognizer, environment or label is an authority mechanism.
Claude/Pi sessions come from live reported backend resume records; only the
evidenced Codex gap uses a SessionStart identity hook. Saved/detected intent
cannot become live. Shared-daemon callers are ordinary outside-owner refusals
(sender_identity_unverified), not a process-recognizer error class.

Owner-authored integrity functions are carried, including functions in mixed
files. Their history-backed manifest identifies source SHA/function and changes.
Only upstream-origin dependencies are independently replaced from the contract,
not translated line by line. The M0 helper/registrar and receiver are measurement
tools, not an expanded public API or message/receipt product.

Darwin's ordinary UID0 block helper is not the caller or owner: ADR 0006 requires
same-block backend image/PID/UID plus full native birth and Rex-server custody.
Kernel audit proof stays per-message; a forward's local peer PID never proves
an agent on a different host. Same UID is trusted, with no extra key or secret.

M1 tests use fake proof/adapter contracts only (G13-G18), without native ingress
reuse. M0 native G01/G02 primitives are selected by M2's manifest, not M1.
M0 transient registrar/lifecycle authorizations were scoped measurement tools,
not permission to install a product service. Preserve teardown/custody fences.

M1's sealed VerifiedSender has no release constructor and is not Deserialize.
The engine additionally checks complete live-session provenance and canonical
endpoint metadata; it does not promote a missing-session agent to a non-agent.
The only endpoint_verified send path is a separately proven non-agent value.
This completeness policy is not a substitute for M2's kernel/owner producer or
its pre-effect revalidation. Codex hints constrain the admitted session before
message persistence/input; absent hints remain absent, never synthetic proof.
