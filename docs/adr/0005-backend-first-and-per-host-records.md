# ADR 0005: Backend First and Host-Local Message Records

Status: consolidated in frozen V4-SPEC-V5 (da59f5e7), 2026-12-09.
M0 approved; M1 does not implement the real Rex adapter.

This supersedes the recognition/session/status and transport statements in
ADRs 0002 and 0003, which retain their original decision context. Authority:
V4-IDENTITY-FROM-BACKEND-DELTA-V1 (87333479),
V4-BACKEND-FIRST-DELTA-V2 (ac0230b2),
V4-P6-BACKEND-HOST-DELTA-V4 (8dc59273), and
V4-LEDGER-PER-HOST-DELTA-V2 (3f8d90e8).

Read the pinned backend's docs, installed guide, server and block APIs before
adding an owned mechanism. A named gap requires evidence and a causal test.
Rex supplies inventory, program kind/owner, status, resume records, input,
events, restore and host transport. Zynk does not recognize executables or
argv. Native birth-pinned caller-to-root/owner placement and Darwin per-message
Mach ingress remain only for the evidenced missing caller-authentication API.

Agent kind/owner come from program_status. Claude and Pi sessions come from
live reported program_resume_records, never detected or saved intent. Pi
reports an ID in its session directory and a path elsewhere. Codex's measured
missing resume report keeps only its minimal SessionStart binding. Claude/Pi
M0 hooks are comparison observers, not session authority or fallback.
Pi's session appears only after the first prompt; follow program_resume_changed
and refuse an earlier agent send, rather than manufacture a session.

Every participating host runs its own Rex and zynk, with a local ledger and
local order. The origin records the attempt before contact; the destination
deduplicates/records before input. No cross-host consensus, replication, sync,
offline queue, independent SSH bridge or transport fallback exists. A Rex link
held by either side carries both directions, including the label-less peer.
Host registries are operator-owned. Never use REX_SERVER or ad-hoc addresses.

Same-uid processes are trusted. Add no zynk key, secret or crypto handshake.
Protocol/version, Rex host/instance IDs and tunnel.info check misrouting only;
distinguish independently verified facts from the peer's announcement.
The label-less side's origin host ID is announced rather than independently authenticated. That is accepted (G12, same uid trusted).

Rex restart orphans the forward's tunnel block. Re-establish it through the
documented same-forward takeover and verify reach before reporting a live link.

M0-specific hook/config/lifecycle authorizations were measurement scope only.
M1 uses the fake adapter implementing G03-G11 operations and measured partial
inventory, delayed Pi session, lost ACK and orphaned forward states. Build only
G13-G18 engine gaps; add evidence/register review before any additional path.
No live zynk v3 runtime, DB, hook or binary is changed in M1.

The M1 fake suite supplies partial, reordered, ambiguous and replaced observation
snapshots; it does not implement an API parser, event cache or native walk.
Captured owner/session/root facts are checked again after the status read, and
neither force nor an old blocked record grants identity. The Pi control starts
with owner-only evidence and refuses until a reported live session is present.
The restart control distinguishes an existing tunnel block from a live carrier;
reconnection never replays a failed request. Default inbox controls rotate root
generation and backend instance while retaining the same endpoint address.
Real event handling, forward takeover and native root custody remain M2/M3.
