# Agent Subprocess

Run Codex and Claude Code from applications or scripts through language SDKs.
The Python SDK ships today.
C# and Node.js are planned, in that order.

| Library does | Your app does |
| --- | --- |
| Run official installed CLIs on the worker host | Host supplies the installed binary, account setup and workspace |
| Build requests from supported settings and translate provider events | Select provider, model, effort, permissions, working directory and starting prompt |
| Start one bundled core per operation | Wait for results or follow runs |
| Manage subprocess startup, stdout and stderr draining, deadlines and cleanup | Durable background execution belongs to the caller's worker system |
| Expose language-native types, async iteration and cancellation | For chat, own history, transcript, rendering and approval decisions |
| Show the exact action when a CLI requests a human decision | Answer approval requests, validate workspace paths, decide who can start jobs and filter what users can see |
| Expose validated structured output and supported task reports | Verify reports that would trigger an action |

```mermaid
flowchart LR
    app["Your app"] --> sdk["SDK"]
    sdk --> core["Rust core"]
    core --> cli["Official CLI"]
```

## Intended uses

| Application | Example |
| --- | --- |
| Personal web app (Python today, Node.js when its SDK ships) | Send page context and the owner's question to an installed CLI, stream updates and own chat history and rendering |
| Script | Ask the CLI to read and follow `task.md` or supply the prompt directly, then receive final text and a status it can handle in code |
| Coding studio | Embed the real CLIs as a chat sidebar. Users talk to the CLI in a workspace. |
| Future .NET service or background worker | Run data analysis in a specified workspace, forward progress and return text or a validated object for the next step |

The CLI edits files and runs commands in the workspace. The coding studio shows each requested approval and owns the window, transcript and decision. The same session continues in the CLI's own terminal.

For the .NET service or background worker, the app owns scheduling, concurrency and retries.

## Goals and session contract

- One Rust core with one process runner and a provider adapter for each CLI.
  Thin, idiomatic SDKs behave the same in every language. A provider change is made in one place.
- Each SDK starts the bundled core for one operation and exchanges versioned JSON lines over stdio.
  Hosts need no runtime beyond the one their application already uses.
- Fail explicitly when a requested capability lacks a verified mapping.
  Model names and efforts are provider-specific.

The caller gets the same session contract in every language.

### Prompt sources

| Source | Behavior |
| --- | --- |
| Literal text | Send text directly |
| Trusted prompt file | Load the file into the request |
| `Read task.md and follow its instructions.` | CLI opens the file itself, requiring workspace read permission |

### Runs and results

- Waiting and streaming observe the same run. Cancellation or a deadline ends it.
- Emit started, available activity or tool status, user-visible answer updates, optional task reports and one terminal outcome, including on timeout or cancellation.
- Advertise whether the provider emits text deltas or complete messages.
- Return terminal status. On success, return final text. Include validated structured output when requested and available metadata such as native session ID, actual model and usage.
- Success requires provider completion and a usable result. Keep diagnostic output distinct from answer text.
- Distinguish missing CLIs, unsupported settings, login or quota failures, provider or protocol errors, timeouts and cancellation.

### Interactive sessions

- Keep a chat open for many turns and accept one message at a time.
- Deliver answer updates, tool calls with diffs and command output, plans, usage, the native session ID and a title.
- For a tool, command, file change, question or plan exit requiring a decision, give the app one request with the exact action.
- Use the CLI's own history. A fresh Codex thread can have an ID before its first turn creates a saved rollout.
- Offer resume after a completed turn and handle `session_not_found` if the native record is missing.
- Resume saved sessions by ID in the CLI or through the library. The library does not list or read either CLI's history.
- Session IDs are opaque and provider-specific. Resuming requires a persistent native session and explicit ID. Jobs start fresh by default.

### Task reports

- Expose validated reports through an explicit reporting channel when supported.
  Reports describe milestones such as `data_loaded` or `checks_finished`, are model-reported and may be absent.
- The caller defines allowed names and fields. Verify any report that would trigger an action.
- Use a final JSON schema for machine-readable handoffs. Ordinary prose, incomplete JSON and tool output remain data.

## Provider and application boundaries

- Keep credentials with the official CLI. Account or billing-mode changes require explicit caller decisions.
- A local CLI still sends prompts and selected context to its configured provider. Subscription-backed integration is for personal automation under your own account.
  See the [personal use note](docs/guides/setup.md#personal-use) for the provider terms.
- Default to the access needed for the prompt mode. Deny unattended approval requests and reject permission policies the adapter cannot enforce before launch.
- A `cwd` controls where the process starts, including data-only directories outside Git.
  File, shell, network and plugin access depend on provider settings and host isolation.
- Verify permission claims on each supported CLI and OS, including inherited hooks, plugins and tool servers.
- Pass subprocess arguments directly and keep raw output out of default logs.
  The caller validates workspace paths, decides which users can start jobs and filters what they can see.
- Treat user input and model output as data at the application boundary.
- Later, applications can expose approved web fetch and VM operations through provider-supported tool integrations. The app selects and authorizes those capabilities.
- Queues, agent assignment, remote execution and VM management belong to the consuming orchestrator.

### Configured access

Interactive sessions and qualified configured one-turn runs use the `user_cli`
access profile. The CLI loads the user's settings, instruction files, skills, hooks,
MCP servers and plugins.

- The CLI acts with the permissions of the chosen approval mode and forwards manual approval requests to the app. This profile adds no sandbox.
- The profile differs from a terminal start in documented ways:
  - The app acknowledges workspace trust in place of a trust dialog.
  - Telemetry is off.
  - The CLI gets only an allowlisted environment plus the variable names the app lists.
- The core checks the effective mode and ends the session on a mismatch.
  See the status table for the modes introduced in versions 0.5.0 and 0.5.1.
- The app supplies any independent isolation it needs.

| Codex mode | Sandbox |
| --- | --- |
| `auto_review` | Codex's own `workspace-write` sandbox |
| `full_access` | Disables Codex's sandbox |

[Session contract](docs/reference/chat-modes.md#workspace-and-modes)

## Status

| Release | Delivered |
| --- | --- |
| Python 0.3 | Headless jobs |
| 0.4.0 | One Rust core, Python SDK on it with the same public API |
| 0.5.0 | Explicit resume, interactive sessions, `ask`, `accept_edits` and `plan` |
| 0.5.1 | `auto_review` and `full_access` for both providers, ephemeral chat |
| 0.6.0 | Final JSON Schema output, opt-in Codex task reports and explicit Claude answer deltas on [verified routes](docs/reference/structured-output.md#provider-schema-support) |
| 0.7.0 | Configured ephemeral runs, native deltas and `auto_deny` for both providers on macOS, Linux and Windows |
| 0.8.0 | Configured Claude `auto_approve` for eligible workspace file tools on those platforms |
| 0.9.0 | Host authentication for both CLIs and native workspace trust maintenance on Linux, macOS and Windows |
| 0.10.0 | Opt-in Linux CLI installation, Claude GUI sign-in on Linux and Windows, detailed authentication inventory |
| 0.11.0 | Claude GUI sign-in in macOS Aqua sessions |
| 0.12.0 | Typed run usage, native Claude turn limit on macOS, CLI model catalogs and Codex family selectors in configured runs |
| 0.13.0 | App-only Claude runs and sessions, app system prompt, chat turn usage, reported authentication source, Claude image input, subscription usage guard, macOS arm64 CLI installation |
| 0.14.0 | Codex image input |
| 0.15.0 | Configured Codex `auto_approve` for new files and edits inside the workspace |
| 0.16.0 | CLI update check and update for official installs, CLI installation on Windows, Claude image input with every model |
| 0.17.0 | Codex image generation with template images, sub-agent approvals and stop in chats, restricted Codex runs without sub-agent tools |
| 0.18.0 | New repository layout with `src/core` and `src/sdks`, core source sorted by topic, the core leaves the host's terminal by itself on macOS and Linux |
| 0.19.0 | One naming for both model lists, Codex short names in chats and restricted runs, sub-agent work in chats, SDK checks moved to the core |
| 0.20.0 | Claude sign-in with a link and a pasted code, new Claude models and short bracketed suffixes of letters and digits without a library update |
| 0.21.0 | Context use and compactions of chats as events, compaction on request, own context window size |
| 0.22.0 | Every call uses the account folder the app sets with `CLAUDE_CONFIG_DIR` or `CODEX_HOME` |
| 0.22.1 | An early stop of a Claude turn works, and a chat no longer hangs on Windows with Python 3.11 or 3.12 |
| 0.23.0 | The account status tells when a Claude sign-in ends and, on request, whose account it is |
| 0.24.0 | An app or the administrator can keep every Claude call local: no remote settings, no remote control |
| 0.25.0 | An app can run restricted Claude prompts with its own API key instead of a signed-in plan |
| 0.26.0 | An app or the administrator can keep restricted Codex runs and Codex account calls local too |
| 0.27.0 | An app can shorten a restricted Claude chat with `compact()` and go on in it, with local calls only too |
| 0.28.0 | An app can update Claude Code and sign in through the browser or a terminal with local calls only, and check for Codex updates |
| 0.29.0 | An app can update Codex with local calls only, and the new version has to show that it is closed |
| 0.30.0 | An app can test which features work with the installed CLI and account, with a number of prompts known beforehand |
| 0.31.0 | Restricted Codex runs show the answer word by word, and restricted Codex chats can be compacted |
| 0.32.0 | An app can delete and archive saved Codex and Claude Code chats, and the self test removes its own |

### Verification goals and limits

For headless jobs (done in Python 0.3), run the same small read-only task with both providers in a
temporary workspace. Use inline and file-backed prompts. Confirm model and effort
selection, final text, live events and actionable errors.

- Exercise cancellation, deadlines and process cleanup with fake CLIs.
- Check that restricted runs deny writes and cannot activate inherited hooks or MCP servers.
- Verify on macOS, Windows and Linux. Use Haiku for every live Claude Code test.

The Rust core (shipped in 0.4.0) must pass the shared protocol conformance suite. Run offline fake-CLI
tests on all three operating systems and record live provider checks separately.

Provider support for interactive sessions is on only when its checks pass.
Persistent Claude terminal handoff passed in both directions with a pre-trusted workspace.
[Handoff evidence](docs/evidence/interactive.md#claude-code-terminal-handoff)

- Claude task reports were still unqualified in 0.6.0 (#142).
- Codex deltas without user CLI setup come only from restricted runs, on the isolated thread.
- Claude reports are supported on macOS for fresh ephemeral, fresh persistent and resumed `prompt_only` runs.
- Both providers support schemas on those routes on macOS, Linux x64 and Windows 11.
  [Schema support](docs/reference/structured-output.md#provider-schema-support)

In app-only Claude runs and sessions, the core forwards only allowed calls to the app's own MCP servers.
See [app tools](docs/reference/app-tools.md#app-tools).

For other release details, see [workspace trust verification](docs/evidence/trust.md#workspace-trust-qualification),
[provider setup](docs/guides/setup.md#install-the-provider-cli),
[Claude Code sign-in](docs/guides/sign-in.md#claude-code-sign-in),
[feature support](docs/reference/support-table.md#feature-support),
[image input](docs/reference/images.md#provider-image-support) and
[approval policies](docs/reference/auto-approve-scope.md#optional-approval-policies).

## Next steps (in delivery order)

1. Prove the same package can drive an app's streamed assistant and a background worker. Keep the web transport and rendering in the app.
2. Add the C# SDK first because the first interactive consumer is a C# application.
3. Add the Node.js SDK. Both SDKs inherit the released features from the core.
4. Document how a consuming project can enable bounded tools and pass visible tool status or validated results through the session. Establish the permission boundary before adding examples that use a network service or VM.

See the [architecture plan](docs/architecture/README.md) for design and order.

## Ongoing requirements

Maintain a versioned compatibility guide with invocation examples, supported
settings, event samples, permission limits and real-runtime checks.

Keep each SDK free of runtime dependencies beyond its language's standard library.
The core adds a dependency only when a verified need justifies it.

Ship each SDK as an importable package that bundles the core binary for its
platform. The core runs per operation, with no separate service. An interactive chat
is one operation that lasts as long as the chat.

The [integration documentation](docs/README.md) describes the current
contract and the checks needed before another project can rely on it.

## Reference application

The Corduno documentation assistant is the reference for embedded chat.
Its local bridge uses Codex App Server and Claude Code stream JSON to update the browser.

Evidence:

- [Provider compatibility guide](docs/reference/support-table.md#feature-support) records CLI references and separates the reference app's evidence from this library's verification.
- [Corduno documentation provider evidence](https://github.com/getcorduno/documentation/blob/59f041cd0061105c63e58772fa54e1b0d82bbb71/evidence/providers.md)
