# Images

Image request validation, delivery and cleanup.

## Image input

Restricted runs accept images on the hosts listed under
[provider status](#provider-image-support). The rules for the attachments
and for cleanup are the same for both providers.

```mermaid
flowchart TD
    attach[Validate image attachments] --> profile[Check route and model]
    profile --> record[Send images before prompt]
    record --> confirmed{Native confirmation?}
    confirmed -->|yes| prompt[Send prompt]
    confirmed -->|no| refuse[Refuse run]
```

Claude checks replayed type and bytes. Codex checks recorded image parts, with the encoding limits described below.

### Attachments

- Attach an ordered sequence of `ImageInput` objects to a nonempty `Prompt.text` or
  `Prompt.from_file`.
- `ImageInput.from_bytes` copies the bytes at construction.
- `ImageInput.from_path` reads a regular file once with the application's access,
  refuses links, special files and unqualified filesystems, and retains only bytes.
- On Windows, other programs can write into the path's folders during the read, but cannot
  rename, remove or replace them or the file.
- The SDK keeps source paths and image data out of representations.
- Linux requires metadata-only file handles, a trusted procfs reopen, and
  descriptor-based `statmount` support to verify locality before filesystem metadata
  calls.
- Use `from_bytes` on macOS and wherever these checks are unavailable.

### Validation limits

- Each run accepts up to four attachments, at most 1 MiB decoded per image and 1.5 MiB
  total base64.
- The validator accepts single PNG and supported JPEG rasters within 4,096 pixels on
  either axis and 4,194,304 pixels overall.
- The PNG validator accepts only critical raster chunks.
- A malformed envelope fails with `invalid_request`.
- Closed routes and cores without `image_input` return `unsupported_input` before
  provider launch.
- A qualified route rejects malformed media as `invalid_request` and validator failures
  as `image_validation_failed`.

### Claude model

- Claude accepts the same model selectors as text runs, including an omitted model.
- The held message must report a nonempty model in its `init` record.
  Otherwise the core returns `unsupported_input` before sending the prompt.
- After prompt release, the next `init` must report the same model.
  A mismatch fails with `protocol_error`.
- When available, `actual_model` reports the model named in Claude's released turn initialization.
- Image input has separate qualification from native image generation.
- The usage guard and image input cannot be combined.

### Claude replay

- Claude receives the images before the prompt and replays them after its own
  conversion.
- The core sends the prompt only if every image came back in order with the same type
  and bytes.
- Otherwise the run ends with `unsupported_input` and no inference.
- Claude Code 2.1.357 converts images over 2,000 pixels on one side or over 500 KiB,
  although the validator accepts them, so scale them down first.
- The same code ends a run whose images were not accepted within 30 seconds of the
  launch.
- A failure that Claude reports itself before that, such as a missing sign-in or a
  crash, keeps its own code.

- The replay proves what Claude Code accepted, not what the model received.
- After the prompt was sent, Claude Code itself can still strip an image from the
  request, and the provider can drop or refuse one.
- A provider refusal keeps its own error code.
- The core cannot see an image that was dropped.
- Compaction is turned off for these runs, and a compaction record fails the run.

## Codex image runs

- Codex runs images through its App Server instead of `codex exec`, in an ephemeral
  thread without tools, MCP servers, environments or a workspace path.
- The core refuses the run before it sends an image if Codex does not confirm that
  isolation, or if Codex's model catalog does not list image input for the model.
- An omitted model or effort takes the catalog's default, not the value from
  `config.toml`.

### Codex confirmation

- Codex records the images first, without a turn.
- The core sends the prompt only after Codex accepted them and reported one message with
  every image in its place.
- Codex may return an image in another encoding, so the core compares the number and
  kind of the parts and refuses one that carries the bytes of another attached image.
- It cannot detect a swap of images that Codex re-encoded.
- A missing image, or no confirmation within 30 seconds of the launch, ends the run with
  `unsupported_input`, and the prompt is not sent.

### Codex turn

- After that the 30 seconds no longer apply.
- A compaction fails the run with `protocol_error` and any tool use with
  `permission_denied`, both without an answer.
- If Codex switches to another model, `actual_model` names it, and a model not listed
  with image input fails the run with `protocol_error`.
- The answer arrives as one snapshot at the end.

### Codex configuration and retention

These runs differ from Codex text runs:

- App Server loads `config.toml`.
- The core overrides three values that can lose or inflate images:
  `features.unified_image_budget`, `model_auto_compact_token_limit` and
  `model_post_turn_compact_threshold_percent`.
- Settings such as `model_verbosity`, `personality` and `model_context_window` can still
  apply.
- A very small context window can force a compaction, which fails the run.
- The thread has short instructions of its own instead of Codex's.
- Hooks from the user or a project do not run. Hooks that an administrator
  manages do.
- A managed policy can turn the image budget off. Codex then reports large
  records, and the run fails with `protocol_error` above 8 MiB.
- Codex can keep thread IDs and configuration rows in its own log and state
  databases. The [live rows](../evidence/tools-and-images.md#codex-images) found no image,
  prompt, instructions or thread ID there.

Codex marks the isolation and the image report as experimental. If a release
drops one of them, image runs end with `unsupported_input` before the prompt
and text runs are unaffected. The core cannot see what the provider does with an
image after the request.

## Cleanup

- An unsettled image process or verified private residue produces `image_cleanup_error`.
- If cleanup is the only failure, `RunResult.error.code` is also `image_cleanup_failed`.
- Existing primary errors such as timeout or cancellation are preserved.
- The core reports unconfirmed cleanup after its bounded grace period and keeps
  ownership of the process tree and its resources while it continues settlement.
- A forced core exit can prevent the cleanup field from reaching the SDK.

## Provider image support

- Claude accepts images on fresh ephemeral restricted `prompt_only` runs.
- This works on macOS, Linux and Windows with Claude Code 2.1.357 or newer.
- Any model accepted by Claude Code can be selected. All current models are live-tested on macOS, only Haiku on Linux and Windows ([evidence](../evidence/tools-and-images.md#image-input-qualification)).
- The core sends the images first, in a message that starts no inference, and sends the
  prompt only after Claude replayed every image unchanged.
- Images cannot be combined with the subscription usage guard.
- To create images, see [Codex image generation](native-tools.md#codex-image-generation).
- Codex also takes images as [templates](native-tools.md#template-images) for a new image.

- Codex accepts images on the same kind of run.
- This works on macOS, Linux and Windows with codex-cli 0.180.0 or newer.
- The run uses a Codex App Server with an isolated ephemeral thread.
- The core puts the images into the thread without a turn, and starts the turn with the
  prompt only after Codex reported that it recorded every image.

Codex limits:

- Any model that Codex's own catalog lists with image input can be selected.
  Only `gpt-6-luna` is live-tested.
- In the live rows `gpt-6-luna` misread stills of 512x256 pixels, with
  `codex exec` as well. The cause is not known. That Codex kept the images is
  no proof of a right answer.
- Codex marks the two App Server features behind this route as experimental.
  If a release drops one, image runs are refused before the prompt is sent.
- The usage guard, chat, persistent, resumed and `user_cli` runs do not
  accept images.

[Codex image runs](#codex-image-runs)
[Live witnesses](../evidence/tools-and-images.md#image-input-qualification)
