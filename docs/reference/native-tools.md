# Native tools

Native tool eligibility, restrictions and candidate behavior.

- An empty `native_tools` list adds no tools to a restricted run.
- Claude accepts `web_search` for fresh ephemeral `prompt_only` runs on macOS, Linux and
  Windows and `workspace_read` runs on macOS.
- Codex accepts `image_generation` for fresh ephemeral `prompt_only` runs on macOS, Linux
  and Windows. See [Codex image generation](#codex-image-generation).
- Discovery reports `live_verified=False` for a candidate without a recorded live test.
- Persistent runs, resume, configured runs and combinations with structured output, task
  reports or explicit answer deltas are closed.

- Restricted Codex runs offer no web search and refuse `web_search` before launch. Codex's
  web tool also opens and clicks pages, a domain limit holds only for the search, its
  events are incomplete and Codex does not report which tools it offers.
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
| `image_generation` | Codex native generation | Prompt goes to OpenAI. The library writes checked PNG files to `artifact_dir`. Codex may keep its own copy. |
| `sub_agents` | Codex delegation and Claude `Agent` | Delegated prompts and context can use additional quota. Delegation stays closed pending child restrictions and cancellation. |
| `codex_browser_use` | Deferred | Can expose browser state. Browser reach, data transfers and usage need qualification. |
| `codex_computer_use` | Deferred | Can expose desktop state. Desktop access, data transfers and usage need qualification. |
| `codex_memories` | Deferred | Can persist context. Local and provider retention need qualification. |
| `codex_view_image` | Deferred | Can read local image content. Verify readable paths and what goes to inference. |

- Codex has no qualified independent fetch selector.
- Restricted Codex exec emits an image tool marker without image bytes. Image generation uses App Server instead.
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

## Codex image generation

Turn a text prompt into PNG files with codex-cli 0.180.0 or newer and a ChatGPT login.

```python
result = await client.run(RunRequest(
    "codex",
    workspace,
    Prompt.text("Draw a red bicycle on a white background."),
    native_tools=["image_generation"],
    artifact_dir=output_directory,
))
for artifact in result.artifacts:
    print(artifact.path, artifact.byte_count)
```

- `artifact_dir` is an absolute path to an existing directory.
- Each run publishes its files in one new `images-<random>` folder, or nothing.
- Check `len(result.artifacts)`: the model decides how many images it makes.
- `result.text` can be empty, and it is no proof of what an image shows.
- The model rewrites your prompt for the image model.
- The model must be listed with image input.
- [Live evidence](../evidence/tools-and-images.md#codex-image-generation) covers one image on macOS, Linux and Windows.

### Template images

Add up to four images to the prompt as templates for the new image.

```python
result = await client.run(RunRequest(
    "codex",
    workspace,
    Prompt.text("Recolor this icon in green.", images=[ImageInput.from_path(icon)]),
    native_tools=["image_generation"],
    artifact_dir=output_directory,
))
```

- Templates follow the [image input limits and checks](images.md#provider-image-support).
- A generated PNG can be a template. Codex gets it without its content credentials and other extra chunks.
- The 1 MiB limit per input image holds. A detailed image can need a smaller copy or JPEG.
- Codex has to confirm every template before the prompt goes out.
- A new encoding passes that check. It only refuses a missing image or one in another's place.
- Plan one image per run with templates. A later call can take earlier results in their place.
- The model is told the exact number of templates to pass to the image tool.
- We cannot prove that Codex used a template. It reports no proof for inline images.
- The model decides the tool arguments, so a result can ignore a template.
- [Live evidence](../evidence/tools-and-images.md#codex-template-images) covers one template on macOS, Linux and Windows.
- Query it with `selected=("image_input",)` and `native_tools=["image_generation"]`.

### Run limits

| What | Limit |
| --- | --- |
| Image calls | 10 |
| One image | 32 MiB, 8192 pixels per side, 16,777,216 pixels |
| All images | 128 MiB |

Before the prompt, the core checks:

- the pinned features and settings, as Codex reports them.
- that every configured MCP server is listed as disabled.
- that the thread has no environment, no history file and a read-only sandbox.

A server you configured for Codex is switched off for this run. A later settings change
or server start ends it.

⚠️ Limits of this route:

- Codex loads your `config.toml` and global `AGENTS.md`. A `$name` in the prompt can add an installed skill's text.
- A server added to the configuration during the check can start before the run stops.
- The checks are no list of the offered tools. A tool that a new Codex release adds can be offered.
- Codex reports calls as items. A call inside another tool can stay unseen.
- Codex may keep its own copy of an image. The library neither opens nor deletes it.
- A canceled or timed out run can still count an image against your limit.
- The image limit and content refusals are typed only in part.

| Failure | Code and reason |
| --- | --- |
| Image limit reached | `quota_exceeded`, `image_limit`, with `resets_at` when Codex sent one |
| Codex gave no typed reason | `image_generation_failed`, `request_failed` |
| The model made no image | `image_generation_failed`, `no_image` |
| Damaged, too large or not a still PNG | `image_generation_failed`, `invalid_image` |
| Files could not be written | `image_generation_failed`, `artifact_write` |
| Tools or settings not confirmed | `unsupported_setting`, `tools_not_isolated` |

### Left over folders

- A killed core can leave a `.agent-subprocess-<random>.partial` folder. Delete it when no run is active.
- A failed run can leave one too, if the folder cannot be removed. The error message says so.
- It can also leave a complete `images-<random>` folder that no result reported.
