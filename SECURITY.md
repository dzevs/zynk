# Security and correctness reports

Do not publish credentials, private paths, account details or a working
exploit in an issue. Use the repository's private vulnerability-reporting
form when available. Otherwise ask the maintainers for a private channel
without including sensitive details in the request.

Include the exact version or commit, platform, Rex version/API revision,
expected and observed effects, and a minimal reproduction in an owned
fixture. Distinguish a definite refusal from an unknown outcome, retaining
the request ID when delivery is uncertain.

V4 supports Linux x86_64 and Apple Silicon macOS 15 or later with the pinned
Rex backend. It is a cooperative single-operator system: same-user agents
are trusted to cooperate. Native identity checks prevent incorrect pane
attribution and delivery; they do not defend against forgery by that user's
own processes. Supported use requires the agent to be the pane's foreground owner when it reports:
launch it directly from a shell, as the pane command, or via exec. A surviving
wrapper can retain its exited child's label and receive input meant for that
agent. See ADRs 0019, 0020, 0022 and 0023 for the concrete boundaries.

Rex owns reported agent state and resume. Current process pins do not prove
historical generation continuity. The label-less peer's origin host ID is
announced rather than independently authenticated within this same-user
model. Unknown delivery must never be silently retried.

Keep runtime directories private and the dependency lockfile intact. License,
source and advisory checks are described in docs/DEPENDENCIES.md. A clean
check is evidence for its exact source and advisory revision, not a promise
that every future vulnerability is known. Backports and support for 3.x
require separate maintainer decisions.
