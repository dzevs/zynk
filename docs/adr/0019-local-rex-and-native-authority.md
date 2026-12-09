# ADR 0019: Local Rex Read Contract and Native Authority

Status: implementing M2 under V4-SPEC-V5 and msg_ce1a672c91e8caf0. Native
read/proof slice; daemon dispatch, registrar lifecycle, delivery and user
service acceptance remain subsequent M2 work.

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
`rex events --all --json` only invalidates observations. It does not create
identity or supply a current status in place of a direct read.

Linux SO_PEERCRED and native birth identify the accepted caller. Darwin uses
the Mach message's kernel audit token and pidversion, with the SDK-typed
denied-only native fallback from ADR 0006. Unix never proves a Darwin
caller-bound method. Reread native ancestry links, not just endpoints, before
treating a walk as evidence. Only the same block's reported UID 0 root and its
native ancestry to the same-user Rex server can establish a system helper;
the caller and agent owner must remain the nonzero execution UID.

Agent kind and owner come from `program_status`; only live owner-scoped
`program_resume_records` establish Claude/Pi sessions. Pi before its first
report and Codex without the admitted SessionStart binding cannot send as an
agent. No M0 argv reader was imported. The existing Codex hints constrain a
proven session only. `ResolvedTarget` and `VerifiedSender` have no caller JSON
producer. No input is implemented in this slice. The measured paste and Enter
see separate API calls; real wrong-generation input must stop M2.

Before M2 integration acceptance, verify the actual Codex skill path on both
installed versions, and run `hooks/list` only from an explicitly requested
status path with a deadline and a no-write/no-login/no-session control.
Record the exact permitted log exceptions. Unknown trust is not trusted.
