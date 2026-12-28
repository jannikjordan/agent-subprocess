"""Protocol 1 frame codec: strict, bounded, and free of I/O.

Outbound functions turn public models into complete request frames before
anything is written. Inbound classes turn bytes from the core into public
models and check order and identity. Every failure is a `WireError` whose
code is the public error code the SDK reports: `invalid_request` for a
request that cannot be represented, `core_error` for anything the core sent.

Frame contents can hold prompts and answers. Messages never quote them, and
every `WireError` is raised outside the `except` block that caught the
underlying exception, so no traceback or exception chain carries them.
"""
