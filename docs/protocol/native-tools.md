# Native tool selections

Select native tools and publish image artifacts through opt-in request fields.

- The `native_tools` hello feature describes wire support.
- Send the optional unique array only when it is nonempty and the worker advertises the
  feature.
- An older worker receives no request bytes for a native tool operation.
- Availability comes from operation-scoped discovery.
- Claude search routes verify launch options at startup, check the init registry and
  monitor tool events.
- A mismatch or unexpected tool fails the run and settles the provider process tree.
- Monitored runs require complete native output before success.
- A call can occur before the core observes it.
- Restricted Codex requests for `web_search` fail with `unsupported_setting` before CLI
  launch.

- `artifact_dir` names the caller's destination for `image_generation` and requires the
  same hello feature.
- The terminal success shape can carry `artifacts` with `path`, `media_type` and
  `byte_count` for each published file.
- Only successful image requests with a destination can receive the member.
- The `image_generation` hello feature says the worker runs image generation. Without
  it, an SDK sends no request with `artifact_dir`.
- For Codex, `images` next to `image_generation` are templates for the new image.
- A core without templates refuses that request with `unsupported_input` before launch.
- A failed image request can carry `image_generation_failed`, or `quota_exceeded` with
  `tool` and an optional ISO `resets_at`.
- Native tool refusals carry `tool`, `reason` and `remedy` on `invalid_request`,
  `unsupported_setting` or `permission_denied`.
