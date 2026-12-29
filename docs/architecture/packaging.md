# Packaging and core resolution

How releases bundle and locate the core.

## Packaging and core resolution

| Ecosystem | Package | Core location |
| --- | --- | --- |
| Python | One wheel per platform tag | `agent_subprocess/_core/agent-subprocess-core[.exe]` |
| Node.js (planned) | One TypeScript package tarball for all systems | `core/<platform>-<arch>/` inside the package |
| .NET (planned) | One NuGet package | `runtimes/{rid}/native/` |

Python resolves the core relative to the module. There is no console script.

### Planned Node.js resolver

Before registry publishing, each GitHub Release carries one installable tarball with the cores of all targets.
A missing core is a `core_error` that names the expected path.

### Planned .NET resolver

1. Check `runtimes/{rid}/native/` below the app base directory.
2. Check the base directory itself.

This covers framework-dependent and RID-specific publish. Tests will cover both layouts.

A package build target sets the Unix executable bit at build and publish time.
Startup therefore works from read-only output.

### Targets and releases

The targets are macOS arm64, Linux x64 and arm64 (static musl), and Windows
x64 and arm64. Each target gets a smoke test that installs the
packaged artifact on a clean machine without Rust and runs a fake CLI.

Core, protocol and every SDK shipped at that point release together under
one version number. Each SDK pins the exact core version it bundles.

Artifacts go to GitHub Releases only. The project does not publish to
PyPI, npm or NuGet.
