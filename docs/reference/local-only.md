# Local calls only

Keep every operation of the library on this computer: no remote control, no background or cloud work, no hooks or connectors of the account. This page lists what the mode offers, what your host must own and what it cannot promise.

## What your host must own

The library cannot protect itself from someone who controls what it runs. The administrator must own and protect:

- the core and the provider programs, with their folders
- the environment the core starts in
- the policy file

The core does not check who owns a program. Discovery also finds programs in the person's own folder, so a person who can write there decides what runs.

The app's own tool servers are programs of the application too. The core starts them, but does not check what they do or send.

`local_only_status()` therefore lists program ownership as not checked. Give the application's users separate system accounts and no shell, if they must not start programs of their own.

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
| Windows | None yet. `local_only=True` is refused (`local_only_refused`), `require_local_only=True` too (`local_only_required`) |

The core reads the file at every start. It walks from `/` without following links. Every folder and the file must be owned by root and closed to writes of others, ACLs included.

With the mode on, the policy location must be on ext4, btrfs, xfs, tmpfs or an overlay on Linux, or on APFS or HFS on macOS. Elsewhere a policy file or a client option gives `policy_invalid`, and a host with neither is not affected.

A file that is there and unreadable, damaged, linked twice, not a plain file, owned by someone else or writable for others refuses every start with `policy_invalid`.

Without one of the two options, a host without an `agent-subprocess` folder there is not affected, whatever the folders above look like.

With an option, or with a folder that exists or cannot be looked at, every folder on the way must pass the checks above. Only then does a missing file mean that there is no policy.

`await client.local_only_status()` reads the current state: whether the mode is on and whether the policy or the client turned it on.

It has one row per function: closed by a switch, closed because no call starts it, or not checked. With the mode off it claims nothing as closed. A switch is checked at every run, before the prompt.

## What the mode offers

| Call | In the mode |
| --- | --- |
| Claude `prompt_only` and `workspace_read` runs, resume and [`compact()`](requests.md#compact-a-restricted-chat) of chats the mode started, app tools | Offered, with text, resume, answer deltas, output schema, reports, turn limits, run usage, tool inventory report, usage guard. The app's tool servers are not checked |
| Claude status, usage and model reading, sign-out, sign-in by code | Offered |
| Every Codex call | Refused: Codex is not qualified for the mode yet |
| Interactive chats and `user_cli` runs | Refused |
| Images, image generation, web search and other provider tools | Refused |
| Workspace trust changes, CLI install and update, other sign-in methods | Refused |
| An `executable` with extra arguments | Refused |
| A route that is not listed | Refused |

A refusal has the code `local_only_refused` and names the function and the rule. It comes before anything is started, and `feature_status` gives the same first reason.

A run row also refuses a listed plan that the mode refuses. An open row lists `local_only` in `deferred_checks`, because the start still checks what the question does not tell: the plan and extra `executable` arguments.

A stored answer, such as a listed `ProviderInfo`, is a snapshot: the start decides again. A listing reports installing as refused with the reason `local_only` and checks no prerequisite.

Only personal Claude plans run in the mode. Organization settings can override the library's switches and run a hook while the CLI starts, so Team and Enterprise accounts are refused.

## Resume

The mode resumes only a chat that it started itself. When a persistent run in the mode succeeds, the core keeps an entry beside its session claims: provider, account folder, workspace, permissions and session ID, never any content.

A persistent run needs an existing account folder, which a signed-in account has. A resume needs the same values, and they are checked again before the process starts and before the prompt goes out.

A chat from before, from another tool or without the mode is refused with `local_only_refused`, and so is one whose first run failed or was stopped. An entry lasts as long as the claims do.

A persistent run or chat without the mode that continues such a chat removes its entry before the prompt. It fails if the entry cannot be removed. Another tool that continues the chat is not detected.

`compact()` rewrites the stored chat. The core removes the entry before the process starts and writes it again once every process has ended, also after a stop, a timeout or a failed compaction, and when the command was never sent. It is open then whether the chat was shortened; it can be continued, and every resume proves itself again. The entry stays away, and the chat cannot be resumed in the mode, when the CLI contradicted the proof or left it incomplete after the command went out, when a process did not end or when the core did not live to see the end. If the entry cannot be removed, nothing starts.

A chat whose entry could not be written answers normally and cannot be resumed in the mode.

The entry keeps foreign sessions out. It is no protection against code that runs as the same user.

## Limits

- A daemon or a remote control that you or another program started as the same user is neither stopped nor searched.
- On macOS, a helper process that detaches completely cannot be proven ended.
- The guarantee covers the functions listed here as they were qualified. A newer CLI that does not give the proof the mode needs is refused.
- A core that predates the mode refuses a client that sets one of the options.
- Before each start of Claude Code the library reads the organization cache and the managed settings, and checks them again.
- A write by the same user between that check and the CLI's own read is not detected.
- Account calls (status, usage, models, sign-out, sign-in) have the check before the start, but not the proof that a run gives before its prompt.
- A report that contradicts the proof fails the run, also after the result, and keeps no entry.
- Claude Code reports its built-in tools only after the prompt. An unasked tool ends the run before any answer is passed on.
- The administrator's managed settings pass only where they repeat a switch, are stricter or are harmless.
- A `managed-mcp.json` is refused, because Claude Code does not combine it with this mode.
