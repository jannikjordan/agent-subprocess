# Local calls only

Keep every operation of the library on this computer: no remote control, no background or cloud work, no hooks or connectors of the account. This page lists what the mode offers, what your host must own and what it cannot promise.

## Turn it on

| Way | Effect |
| --- | --- |
| `Client(local_only=True)` | Turns the mode on for this client. No parameter, variable or setting turns it off again |
| `Client(require_local_only=True)` | Refuses every start unless the host's policy file turned the mode on (`local_only_required`) |
| Policy file | Turns the mode on for every client of the host, older SDKs included |

The policy file and the client add up, and the stricter wins. The file holds exactly one key, `local_only = true` or `local_only = false`:

| System | File |
| --- | --- |
| Linux | `/etc/agent-subprocess/policy.toml` |
| macOS | `/private/etc/agent-subprocess/policy.toml` |
| Windows | None yet. Both client options are refused |

The core reads the file at every start. It walks from `/` without following links, and every folder and the file must be owned by root and closed to writes of others, ACLs included. A file that is there and unreadable, damaged, owned by someone else or writable for others refuses every start with `policy_invalid`. Only a file that is verifiably missing in a root-owned folder means that there is no policy.

`await client.local_only_status()` reads the current state: whether the mode is on, whether the policy or the client turned it on, and one row per function, closed by a switch, closed because no call starts it, or not checked.

## What the mode offers

| Call | In the mode |
| --- | --- |
| Claude `prompt_only` and `workspace_read` runs, their chats by resume, app tools | Offered, with text, resume, answer deltas, output schema, reports and the usage guard |
| Claude status, usage and model reading, sign-out, sign-in by code | Offered |
| Every Codex call | Refused: Codex is not qualified for the mode yet |
| Interactive chats and `user_cli` runs | Refused |
| Images, image generation, web search and other provider tools | Refused |
| Turn limits, run usage and tool inventory reports | Refused |
| Workspace trust changes, CLI install and update, other sign-in methods | Refused |
| An `executable` with extra arguments | Refused |
| A route that is not listed | Refused |

A refusal has the code `local_only_refused` and names the function and the rule. It comes before anything is started, and `feature_status` answers the same way.

Only personal Claude plans run in the mode. Organization settings can override the library's switches and run a hook while the CLI starts, so Team and Enterprise accounts are refused.

## What your host must own

The library cannot protect itself from someone who controls what it runs. The administrator must own and protect:

- the core and the provider programs, with their folders
- the environment the core starts in
- the policy file

Give the application's users separate system accounts and no shell, if they must not start programs of their own.

## Limits

- A daemon or a remote control that you or another program started as the same user is neither stopped nor searched.
- On macOS, a helper process that detaches completely cannot be proven ended.
- The guarantee covers the functions listed here as they were qualified. A newer CLI that does not give the proof the mode needs is refused.
- A core that predates the mode refuses a client that sets one of the options.
- Before every start of Claude Code the library reads the account folder's organization cache and the managed settings, and looks at both again right before the process starts. A write by the same user between that last look and the CLI's own read is not detected.
- Claude Code reports its built-in tools only after it received the prompt. A run that reports a tool nobody asked for ends before any of its answer is passed on.
- Managed settings of the host's administrator are accepted where they repeat a switch of the mode, are stricter or are harmless. A `managed-mcp.json` is refused, because Claude Code does not combine it with this mode.
