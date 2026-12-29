# Architecture

Agent Subprocess runs official, installed provider CLIs through one Rust core.
The Python SDK ships today. C# and Node.js are planned, in that order.

```mermaid
flowchart LR
    app["Application"] --> sdk["Python SDK"]
    sdk --> core["Rust core"]
    core --> codex["Codex CLI"]
    core --> claude["Claude Code CLI"]
```

The core and Python SDK support host authentication and native workspace trust maintenance.
The core offers opt-in CLI installation on Linux x86-64 and macOS arm64.
It provides detailed authentication inventory and Claude GUI sign-in on qualified Linux, macOS and Windows desktops.

Claude sign-in with a link and a pasted code is tested with a real code on Linux only.

See [feature support](../reference/support-table.md#feature-support) for configured runs, clean runs and interactive sessions.
See the [project vision](../../VISION.md) for the goals.

| Topic | Page |
| --- | --- |
| How the core, SDKs and protocol divide the work. | [Core design](design.md) |
| How the SDK and core exchange messages for runs and chats. | [Protocol and interactive sessions](protocol.md) |
| How operations settle and how the core handles failure. | [Deadlines and failure handling](lifecycle.md) |
| How the core cleans up provider processes on each operating system. | [Process containment](containment.md) |
| The security acceptance criteria for the core. | [Trust boundary](trust.md) |
| How releases bundle and locate the core. | [Packaging and core resolution](packaging.md) |
| How the core and SDKs are checked. | [Architecture testing](testing.md) |
| The implementation order and release milestones. | [Delivery plan](delivery-plan.md) |
