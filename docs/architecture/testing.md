# Architecture testing

How the core and SDKs are checked.

## Testing

- Provider-independent behavior uses the Rust `fake-cli`, so tests need no
  Python, Node or accounts. Cases cover argument construction, event
  decoding, error classification, discovery order, deadlines, cancellation,
  overflow, frame caps, handshake failures and process cleanup.
- Each SDK runs every conformance case through the real core with a small
  runner: `unittest` for Python. The planned runners are `node:test` and
  xUnit.
- The delegation tests check the installed core's `hello` through the public SDK. The fake CLI records the core as its parent.
- CI runs the core and the Python SDK on macOS 26 (Apple Silicon), Windows
  and Linux with Python 3.11 and 3.15.
- Build and publish jobs use 3.11. A later SDK adds its own runtime versions.
- Offline coverage on an OS is reported separately from live provider evidence.
- Live checks stay opt-in on an authorized host and record the installed CLI
  versions. Claude Code text deltas and snapshots stay in parity coverage.
  Live Claude Code checks use Haiku only.
