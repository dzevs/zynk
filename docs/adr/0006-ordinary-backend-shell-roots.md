# ADR 0006: Ordinary Backend Shell Roots

Status: M0 implementation approved in msg_ea21a900d042ba75; frozen V5 section24.

Rex's documented default Mac shell runs below a uid0 login process. Direct
shell-none probes do not establish that the operator's ordinary tabs work.
The actual process API supplies that root's PID/UID/image but no native birth
or parent-to-server proof. Keep native facts for this named G01 gap.

Use the typed SDK KERN_PROC_PID shim only when PROC_PIDTBSDINFO denies access,
preserving full microsecond birth, PPID and UID. Where both APIs work, a native
control compares them. Never guess SDK offsets or lower timestamp precision.

An authenticated block's uid0 root may be a system helper only if its current
PID/UID and native image match that block's Rex record, the native birth matches
the private inventory capture, and its PID/birth-pinned ancestry reaches the
current authenticated Rex server's PID/birth. No hardcoded login path is used.
It is never the caller or agent owner. Both still require the execution UID.
Missing, stale, reused, wrong-block, image-mismatched or outside-server roots
refuse. All existing proof, sequence and pre-effect revalidation fences stay.

All six normal default-shell cohorts passed M0, not only direct-root fixtures.
That is native feasibility, not completed product adapter acceptance. M2 keeps
this normal-tab path in native identity/input/dialog coverage. No Rex shell
configuration is modified to evade the root proof.
