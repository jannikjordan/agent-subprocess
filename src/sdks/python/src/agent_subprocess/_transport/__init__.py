"""Run one operation on the core: locate it, start it and speak protocol 1.

One `CoreTransport` runs one operation on one core process. Its parts
follow docs/protocol/transport.md and docs/protocol/deadlines.md: the resolver (`resolve_core`), the launch
(`_spawn`), the single stdin writer (`_write`), the handshake (`_on_hello`),
the stdout reader (`_read`) and the decision (`decide`), which alone turns
the recorded facts into an outcome, watchdog included. Every path, internal
failures included, settles the operation exactly once. The process itself
has one owner from launch to reaping, `_CoreProcess`, whose thread reaps it
on every platform whether or not the caller's loop still runs; reaping never
delays the caller.

Loop shutdown (`asyncio.run` cancelling the remaining tasks) and any other
cancellation of the lifecycle count as a cancel of the operation: the
lifecycle stays the owner until the core exits or the watchdog expires, so
shutdown waits at most that long. On Windows expiry kills the core and the
lifecycle serves it until the exit confirms the kill. A POSIX core still
running at expiry, left to finish its own provider cleanup, and a Windows
core the OS refused to kill are let go: the SDK closes its pipes, forgets
the operation and leaves the process to its `_CoreProcess`.

Frames hold prompts and answers, so nothing here logs or raises their
contents. Core stderr is drained and discarded.
"""
