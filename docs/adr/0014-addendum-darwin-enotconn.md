# ADR 0014 Addendum — Darwin ENOTCONN

Gate-2 approved the Darwin extension in `msg_515e8cf9d4d2f900` for
`dfc1605161269c8466f72c99bc3ab4658b827683`. The native socket observation
found that Darwin can return `ENOTCONN` from a pre-dispatch write after
the daemon sends an early refusal and closes. The complete response
remained readable in all 80 such observations.

On Darwin, an initial `exchange_frame` write for Hello or automatic
IssueId that fails with `ENOTCONN` permits the response read defined by
[ADR 0014](0014-early-overload-refusals.md). The client reads once within the
existing enclosing deadline and 8 MiB decoder cap. It checks protocol,
major version, instance, namespace and command, and accepts a `failed`
response with a non-empty refusal code. Otherwise it returns the original
write error. It never resends the request. Submit and reconcile writes
keep their existing dispatch and error handling.
