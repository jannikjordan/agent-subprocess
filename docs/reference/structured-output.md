# Structured output

Request a final object validated against a JSON schema.

```python
from agent_subprocess import Client, Prompt, RunRequest

async def count_items(workspace):
    request = RunRequest(
        provider="claude", model="haiku", cwd=workspace,
        prompt=Prompt.text("Return the number of items in this list: apple, pear."),
        output_schema={
            "type": "object",
            "properties": {"count": {"type": "integer"}},
            "required": ["count"],
            "additionalProperties": False,
        },
    )
    result = await Client().run(request)
    if result.status == "succeeded":
        return result.structured_output
    raise RuntimeError(result.error.code)
```

Set `RunRequest.output_schema` on a verified route.

## Result types

- The SDK snapshots the mapping once when preparing the operation.
- Successful runs return `RunResult.structured_output` as a dict.
- Numbers are Python `int` for integral values and `decimal.Decimal` for fractions.
- Schemas accept finite `float` values via their shortest decimal spelling, as well as
  `int` and `Decimal` within the wire limits.
- Request and result reprs omit both payloads.
- [Schema subset and numeric limits](../protocol/structured-output.md#structured-output)

## Supported routes

- Pass the schema on every invocation that needs a validated object.
- Use `feature_status` with the selected retention and resume settings.
- Both providers support schemas for fresh ephemeral `prompt_only` runs on macOS, Linux
  x64 and Windows 11.
- Fresh persistent and resumed `prompt_only` runs support schemas with either provider
  on the same platforms.

The result has `structured_output=None` when the run fails or the caller
omits the schema. A supported request that lacks a conforming final
object fails with `output_invalid`. A core that lacks the wire feature
fails with `core_error` before the SDK sends the request.

## Preflight

- For schema, report and explicit delta requests, Python checks the selection before
  creating a handle or starting the core.
- Catch `RunSettingError(ValueError)` around `await client.run(request)`, entry to
  `async with client.start(request)`, or direct `Session(request, executable)`
  construction.
- Building `RunRequest` alone does no work.
- The exception has read-only `code` and `message`, with `str(error) == error.message`.
- A valid excluded selection uses `unsupported_setting`; invalid selector domains and
  retention pairs use `invalid_request`.
- Messages name the feature, the reason and complete replacement settings.
- A missing evidence cell explicitly names the required build and worker, so changing a
  local flag alone may not enable it.

- Preflight reads feature presence before visiting either payload, even when a malformed
  schema or report spec would fail conversion.
- It checks the deadline and selector domains first.
- It emits no event and leaves no handle to clean up.
- Once a handle exists, discovery, compatibility and runtime failures remain failed
  results with one terminal event.
- `Session.wait()` returns that result.
- Bare legacy requests retain their existing result path.
- [Provider availability](#provider-schema-support)

## Linux storage requirement

- On Linux, Codex also needs a private schema-file base outside the workspace on ext4,
  btrfs, xfs or tmpfs.
- If temporary storage is on OverlayFS and no safe fallback works, `wait()` returns
  `provider_error` with the cause and fix: mount a tmpfs for `TMPDIR` or set `TMPDIR` to
  a native volume.
- [Storage permissions and identity
  checks](#linux-schema-file-storage)

## Provider schema support

All rows used `prompt_only`. The version numbers record the live checks.

| Date | Retention | OS | Claude | Codex |
| --- | --- | --- | --- | --- |
| 2026-12-15 | Fresh ephemeral | Apple Silicon macOS | 2.1.347, `haiku` | 0.177.4, `gpt-6-luna`, low effort |
| 2026-12-15 | Fresh ephemeral | Linux x64 (Debian 13) | 2.1.348, `haiku` | 0.177.4 |
| 2026-12-16 | Fresh ephemeral | Windows 11 | 2.1.348 | 0.177.4 |
| 2026-12-21 | Fresh persistent and explicit resume | macOS arm64 | 2.1.353, `haiku` | 0.179.0, `gpt-6-luna`, low effort |
| 2026-12-21 | Fresh persistent and explicit resume | Linux x64 | 2.1.353 | 0.179.0 |
| 2026-12-21 | Fresh persistent and explicit resume | Windows 11 | 2.1.353 | 0.178.0 |

- Each qualified run validates the schema supplied for that invocation.
- Requests for `output_schema` outside verified routes return `unsupported_setting`.
- [Qualification](../evidence/output.md#persistent-and-resumed-structured-output)

### Claude validation

- Claude Code print mode accepts an inline `--json-schema` argument.
- The schema can appear in the process list.
- Use schemas without secrets.
- The core validates terminal `structured_output` from the primary init's session and
  ignores nested and replayed records after applying tool checks.
- [Claude Code CLI reference](https://code.claude.com/docs/en/cli-reference)

### Codex validation

- Codex exec takes `--output-schema` with a private file outside the workspace.
- The core validates the final assistant item's complete object.
- Persistent and resumed candidates require the launched exec process to identify the
  thread and emit one ordered turn containing the assistant item.
- It removes the schema file after process settlement and before the terminal result.
- A forced core exit or refused cleanup can leave private residue.
- [Codex non-interactive
  mode](https://learn.chatgpt.com/docs/non-interactive-mode#create-structured-outputs-with-a-schema)

## Linux schema-file storage

- Codex structured output needs a temporary base outside the workspace on ext4, btrfs,
  xfs or tmpfs.
- OverlayFS is accepted for ancestors only.
- In a container with `/tmp` on the OverlayFS root, mount a tmpfs for `TMPDIR` or set
  `TMPDIR` to a native ext4, btrfs or xfs volume.
- The directory must be owned by the process user with mode `0700`, or be a trusted
  sticky directory such as a root-owned `1777` temporary directory.
- Ancestors must also pass the ownership and permission checks.

The core tries other temporary bases when a candidate fails. If none works
and an OverlayFS base was rejected, the `provider_error` message names
OverlayFS and these fixes. This runtime failure is returned by `wait()`;
static feature availability does not inspect temporary mounts.

- The refusal is conservative.
- A freshly created upper-layer file avoids lower-layer copy-up, but the helper also
  binds the base and its ancestors.
- It does not establish layer layout or effective mount options at runtime.
- The kernel's [inode
  properties](https://docs.kernel.org/filesystems/overlayfs.html#inode-properties)
  depend on layer layout and xino, with fallback on inode overflow.
- [redirect_dir](https://docs.kernel.org/filesystems/overlayfs.html#renaming-directories)
  also changes lower or merged directory rename behavior, with defaults from kernel and
  module settings.
- A successful sample on one mount cannot prove the required identity guarantee for
  every supported mount.

- The filesystem check keeps storage on the verified identity model.
- Retained handles and device/inode comparisons bind the launch path to the original
  objects and reject replacements.
- Ownership, modes, ACL checks and no-follow traversal protect the namespace from other
  principals.
- Cleanup checks identity before unlinking, so it refuses a replacement instead of
  removing it.
- The process account and host administrators remain trusted.

Run the real OverlayFS regression on Linux with an existing OverlayFS
directory outside the workspace:

```sh
AGENT_SUBPROCESS_OVERLAY_TEST_BASE=/path/to/overlay-directory \
  cargo test --locked --manifest-path src/core/Cargo.toml -p agent-subprocess-core \
  system::platform::schema_file::tests::linux_real_overlay_base_refuses_without_residue --lib
```

- The test creates a private base owned by the process user with mode `0700`.
- Its ancestors, including the supplied directory, must be owned by root or the process
  user and have no group/other write bits, unless they are trusted sticky directories
  such as root-owned `1777` `/tmp`.
- A `0775` ancestor fails with a precondition error.
- An explicit non-OverlayFS directory also fails.
- Without the variable, the test tries `/tmp` and skips if it is not OverlayFS.
