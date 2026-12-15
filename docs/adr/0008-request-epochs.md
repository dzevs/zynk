# 0008: Issued Request IDs and Recovery Epochs

Status: accepted contract; implementation verification is milestone-gated.
Authority: msg_7e1e1f8ecd4f04e6, accepted msg_409e5cea5128fe65;
V4-REQUEST-EPOCH-DELTA-V1.md, SHA-256 d5b64ca6.

NORMAL cannot distinguish a never-recorded arbitrary ID from a record lost
in a power loss. Every daemon run therefore obtains a fresh random 256-bit
epoch. IDs are req4.<64 lowercase epoch hex>.<32 lowercase random nonce hex>.
These public values are identifiers, not credentials or secrets.

Look up the scoped recorded request first. Equal immutable payload dedups;
different payload conflicts. Only an absent ID from this run may start a new
attempt. An absent old-epoch ID or any absent --retry-request yields unknown
without input. No timestamp, clean-shutdown flag or restored intent permits
retyping. A deliberate new send uses a new ID and accepts possible duplication.

The read-only `zynk request-id [--json]` obtains an ID without a DB row, backend
effect or daemon autostart. Ordinary sends obtain one ID automatically. A
literal --request-id is a usage failure; malformed raw IPC is invalid_request_id.

This adds no fsync, FULL mode, cryptographic handshake or transport. Destination
copies preserve the origin's epoch. M3 reconciliation queries the existing
request; it does not resend input.
