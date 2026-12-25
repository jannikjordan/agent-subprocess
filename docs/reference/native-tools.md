# Native tools

Native tool eligibility, restrictions and candidate behavior.

- An empty `native_tools` list adds no tools to a restricted run.
- Claude accepts `web_search` for fresh ephemeral `prompt_only` runs on macOS, Linux and
  Windows and `workspace_read` runs on macOS.
- Discovery reports `live_verified=False` for these candidates.
- Persistent runs, resume, configured runs and combinations with structured output, task
  reports or explicit answer deltas are closed.

- Restricted Codex runs refuse `web_search` before launch.
- Restricted Codex runs offer no [sub-agent tools](codex.md#restricted-profiles).
- The `features.shell_tool=false` setting can remove the shell command tools.
- Model metadata can still select Code Mode and expose its separate `exec` tool.
- `codex features list` reports configuration flags, so it cannot verify the absence of
  `exec` from the tools offered to the model.
- See the [Codex configuration
  reference](https://learn.chatgpt.com/docs/config-file/config-reference), [tool mode
  selection](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/core/src/tools/mod.rs#L82-L104)
  and [Code Mode
  registration](https://github.com/openai/codex/blob/rust-v0.179.0/codex-rs/core/src/tools/spec_plan.rs#L1273-L1357).

- For Claude, startup checks that the installed CLI declares the required options before
  sending the prompt.
- The core monitors incoming tool events and checks the registry, permission mode and
  MCP list as soon as init arrives.
- The core drains native output before reporting success.
- Ask the model to use search when selecting this tool.
- An unexpected tool call can happen before the core sees it and stops the run.
- Stopping the process tree cannot undo effects that have already occurred.

The table describes candidate behavior for qualification. Provider retention,
limits and any tool-specific charges under the library's profiles still need
verification. Tool output and delegated context can add to model usage.

| Name | Provider candidates | Data and effects to verify |
| --- | --- | --- |
| `web_search` | Claude `WebSearch` | Claude sends queries to Anthropic and returns titles and URLs. Requests to public sites originate at the provider. |
| `web_fetch` | Claude `WebFetch` | Fetches URL content. Closed until private-network denial across DNS and redirects is enforceable. |
| `image_generation` | Codex native generation | Prompt goes to OpenAI. Output saved under `$CODEX_HOME/generated_images`. Artifact publication stays closed. |
| `sub_agents` | Codex delegation and Claude `Agent` | Delegated prompts and context can use additional quota. Delegation stays closed pending child restrictions and cancellation. |
| `codex_browser_use` | Deferred | Can expose browser state. Browser reach, data transfers and usage need qualification. |
| `codex_computer_use` | Deferred | Can expose desktop state. Desktop access, data transfers and usage need qualification. |
| `codex_memories` | Deferred | Can persist context. Local and provider retention need qualification. |
| `codex_view_image` | Deferred | Can read local image content. Verify readable paths and what goes to inference. |

- Codex has no qualified independent fetch selector.
- Restricted Codex exec emits an image tool marker without image bytes or a saved path.
- Delegation needs enforceable child filesystem, network, tool and approval restrictions and cancellation.

Upstream references include the [Codex configuration
reference](https://learn.chatgpt.com/docs/config-file/config-reference),
[Codex native registration](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/core/src/tools/spec_plan.rs),
[Claude tools](https://code.claude.com/docs/en/tools-reference) and
[Claude subagents](https://code.claude.com/docs/en/sub-agents).

OpenAI documents [hosted Codex search](https://learn.chatgpt.com/docs/web-search)
and its [Responses API actions](https://developers.openai.com/api/docs/guides/tools-web-search).
See the [Codex image tool destination](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/skills/src/assets/samples/imagegen/SKILL.md#L34-L41)
and [exec image-event mapping](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/exec/src/event_processor_with_jsonl_output.rs#L347-L352).

## One-shot native tool selections

`RunRequest(native_tools=...)` accepts a list or tuple of distinct registered
tool names and stores an immutable tuple. Check [native tool
availability](#native-tools) before requesting a tool.
`SessionRequest` recognizes the field and rejects nonempty selections on
interactive `user_cli` routes.

- A refused selection raises `RunSettingError` on run entry or `SessionError` on
  interactive entry.
- The error carries a `tool`, `reason` and `remedy`.
- Malformed selections use `invalid_request`.
- Closed tool cells use `unsupported_setting`.

An image selection requires `artifact_dir`. The result contract exposes
`RunResult.artifacts`, a tuple of `RunArtifact` records with an absolute
`path`, `media_type` and `byte_count` for each published file. All
`image_generation` routes are currently closed.
