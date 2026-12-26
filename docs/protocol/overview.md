# Core protocol

Status: version 1. The Rust core implements it and the Python SDK speaks it
from 0.4. The [conformance suite](conformance.md#conformance-suite) took its reference
behavior from the Python package 0.3, which ran the session logic in
process.

The JSON Schemas in [`src/protocol/schema`](../../src/protocol/schema) are the
normative message definitions. These pages explain how the messages fit
together. Where the two disagree, fix whichever is wrong in the same change.

## Overview

The SDK starts one core process per operation by absolute path, without arguments.
The SDK and core exchange JSON lines over the core's stdin and stdout.
The core starts and owns the provider CLI.

```mermaid
sequenceDiagram
    participant SDK
    participant Core
    participant CLI as Provider CLI
    SDK->>Core: Start process
    Core-->>SDK: hello
    SDK->>Core: run
    Core->>CLI: Start provider
    loop Progress
        CLI-->>Core: Native output
        Core-->>SDK: event
    end
    Core->>CLI: Confirm cleanup
    Core-->>SDK: finished
```

A release core launched with arguments writes one stderr line and exits with status 2 before `hello`.
It reads no stdin and starts no provider.
Debug builds do the same except for the [discovery probe](runners.md#runners).

An operation can be a run, provider inventory, interactive session, authentication, workspace trust or CLI installation.

1. The core writes `hello`.
2. The SDK checks `hello`, then sends its operation frame, such as `run`, `list_providers` or `open_session`.
3. For a run, the core writes zero or more `event` frames. For an
   [interactive session](sessions.md#interactive-sessions), the SDK sends commands
   and the core writes `session_event` frames.
4. The core writes one `finished` frame after provider cleanup and exits.
5. At any time after the operation message, the SDK can write `cancel` or
   close the core's stdin to request cancellation.

## Read the contract

| Topic | Page |
| --- | --- |
| Transport and handshake | [Framing](transport.md) |
| Feature negotiation | [Versioning](versioning.md) |
| Run request and result | [Run messages](run.md) |
| Public delivery | [Events](events.md) |
| Cleanup and cancellation | [Deadlines](deadlines.md) |
| Interactive session lifecycle | [Sessions](sessions.md) |
| Approval requests | [Approvals](approvals.md) |
| Account setup | [Authentication](auth.md) |
| SDK verification | [Conformance cases](conformance.md) |

See the [SDK author index](../README.md#sdk-author) for every topic.
