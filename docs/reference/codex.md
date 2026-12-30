# Codex

How the core launches Codex and checks its permissions.

## Codex launch options

| Purpose | Native setting |
| --- | --- |
| Prompt on stdin | `exec` with prompt argument `-` |
| Model | `--model` |
| Reasoning effort | `model_reasoning_effort` config override |
| Workspace | Child working directory selected by the caller |
| Work outside Git | `--skip-git-repo-check` for authorized workspaces |

Every `exec` launch passes `--ignore-rules`. User and project execpolicy `.rules` files therefore cannot allow commands outside the sandbox. A CLI without this option fails the help check.

### Credential routing

- Restricted Codex runs and the account probe that reads the user's Codex home pin the
  credential-routing endpoints with `--config`: `chatgpt_base_url` to Codex's default
  `https://chatgpt.com/backend-api/` and an empty `openai_base_url`, which Codex reads
  as unset.
- User and profile configuration cannot redirect these endpoints; managed requirements
  still apply.
- App Server refreshes the model catalog with the account's credential at startup, so
  the account probe turns off API-key model discovery: a cached API key fetches nothing.
- A ChatGPT login keeps Codex's catalog routing and cache.
- Account checks, inventory, model listing and the app-tools preflight open the user's
  own Codex databases, as every normal `codex` start does.
- Codex can migrate them, write logs, index sessions or move a corrupt database to its
  backup folder.
- An empty directory would make App Server index every saved session first.
- Residual risk: the account probe reads the user's own Codex configuration, and a
  `model_providers.openai.model_catalog_url` set there receives that refresh with the
  ChatGPT login token, exactly as it does for plain `codex`.
- Codex accepts only its ChatGPT host allowlist there: `chatgpt.com`, `chat.openai.com`,
  `chatgpt-staging.com` and their subdomains, staging hosts included
  ([allowlist](https://github.com/openai/codex/blob/rust-v0.174.0/codex-rs/http-client/src/chatgpt_hosts.rs)).
- The wrapper keeps Codex's routing here instead of pinning it.
- The realtime endpoint keys are not pinned: an empty value would replace
  the endpoint, and no launch starts a realtime session.

### Restricted profiles

- `prompt_only` disables shell access and other host integrations. Codex
  runs without the user config of its
  [account folder](discovery-and-versions.md#account-folder). The wrapper refuses workspaces with project
  `.codex` configuration so it can avoid loading their hooks or tool servers.
- Both restricted profiles pass `features.image_generation=false`. Only an
  [image generation run](native-tools.md#codex-image-generation) passes `true`, in its own
  App Server launch. Image input keeps its launch.
  [Codex feature declaration](https://github.com/openai/codex/blob/rust-v0.178.0/codex-rs/features/src/lib.rs#L2240-L2245)
- Restricted turns (every `codex exec` run and image input) offer no sub-agent tools.
  They pass `agents.enabled=false`, `features.multi_agent_v2=false` and
  `features.multi_agent=false`; the last one alone lets the model's catalog entry turn
  sub-agents on.
  [Codex selection](https://github.com/openai/codex/blob/rust-v0.180.0/codex-rs/core/src/config/mod.rs)
- Managed Codex requirements still take precedence. Configured and chat runs keep your own
  setup.
- A session started by an earlier release keeps the old tool descriptions in its history;
  its resumed turns run with sub-agents disabled.
- `workspace_read` enables Codex's bounded shell profile.
- Agent commands may read the approved workspace and Codex's `:minimal` runtime system
  paths.
- The temporary directories (`/tmp`, `/var/tmp` and `TMPDIR`) are denied, except for a
  workspace inside them.
- The native sandbox probe allowed the workspace read and denied writes, a read outside
  the workspace, a symlink escape and a loopback connection.

### Retention and resume

| Session | Native flags |
| --- | --- |
| Ephemeral | `--ephemeral` |
| Persistent | Omit `--ephemeral` |
| Resume | All fresh-run options, `-C <cwd>`, then `resume <id> -` |


- The restrictions are sent again on each turn. The live spike resumed both profiles and an outside read on `workspace_read` resume stayed denied.
- This was verified only for sessions the library created: whether the re-sent
  restrictions override a wider sandbox that another client saved with the session is
  not proven.
- Never combine `--sandbox` with the `workspace_read` permission keys: together, an
  outside read succeeded on resume.
- An unknown thread exits with `no rollout found for thread id` and no stdout.
- Denied commands emit no `command_execution` event in `exec --json`, so the stream
  cannot show a sandbox denial.

### Events and interactive launch

- `exec --json` emits structured work events and completed messages for `prompt_only`
  and `workspace_read` runs.
- Interactive `user_cli` sessions start a private `codex app-server --listen stdio://`
  with telemetry disabled.
- The core sends explicit workspace roots and sets the approval policy and reviewer for
  the requested mode.
- It checks effective permissions and locality before sending a turn.
- Chat can stream answer deltas.
- Chats follow sub-agent threads. Their approvals reach the app; see [sub-agents](chat-events.md#sub-agents).
- With `sub_agents`, the library sets `agents.max_concurrent_threads_per_session`, or with `False` the switches that restricted turns use. Codex gets no depth setting; the library counts the depth. See [watching sub-agents](chat-events.md#watching-sub-agents).

[Non-interactive mode](https://learn.chatgpt.com/docs/non-interactive-mode)
[Configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference)
[Permission profiles](https://learn.chatgpt.com/docs/permissions)
[App Server](https://learn.chatgpt.com/docs/app-server)
