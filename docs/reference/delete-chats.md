# Delete and archive a chat

Remove or archive one saved Codex or Claude Code chat by its ID. **A deleted chat cannot be restored.**

```python
result = await client.delete_chat(provider, session_id, cwd=workspace)
result = await client.archive_chat(provider, session_id, cwd=workspace)
```

`provider` is `codex` or `claude`, and an app switches nothing else. Names, results and errors are
the same for both.

Neither call sends a prompt, so neither costs usage. Both work signed out. For Codex the library asks
the CLI's App Server. For Claude Code it starts no CLI and changes the files itself, as the vendor's
SDK functions `deleteSession` and `archiveSession` do.

## Arguments

| Argument | Meaning |
| --- | --- |
| `session_id` | The full ID of one chat, as a result or event reported it. Names, short IDs, `last` and lists are refused |
| `cwd` | The chat's own working directory, which has to exist. Another folder is refused |
| `deadline_seconds` | The time for the whole call, 60 by default |

The account folder is the one of `CODEX_HOME` or `CLAUDE_CONFIG_DIR`, as for every other call.

## Results

Check `result.outcome`.

| Outcome | Meaning |
| --- | --- |
| `deleted` | The chat is gone and this library was asked to delete it: no chat of the call is stored any more |
| `not_found` | This account folder held no such chat before anything was asked |
| `archived` | The chat is marked as archived. For Codex, it and its sub-agents are in Codex's archive |
| `already_archived` | They were there before the call |
| `error` | See `result.error`. `result.error.remaining` names the chats of the call not proven deleted, or not archived, where known |

`session_busy` means that someone writes to the chat: this library, another Codex process, a
transcript of Claude Code that changed during the call, or an unfinished delete.

`Client.self_test()` deletes the chat it started itself. Where the CLI reported that chat and it
could not be deleted, for instance after the deadline, `SelfTestReport.kept_chats` names it. Remove
such a chat by hand: `codex delete <id>` for Codex, the files and folders [listed
below](#claude-code-what-is-removed) for Claude Code.

## Claude Code: what is removed

Only what carries the full ID, in the one project folder that holds it:

- `projects/<folder>/<id>.jsonl`, the transcript, which goes last
- `projects/<folder>/<id>/`, with sub-agent transcripts, tool results and the archive mark
- files named `projects/<folder>/<id>.jsonl.superseded-*` and folders named
  `<id>.superseded-<number>/`
- `file-history/<id>/` and `session-env/<id>/`

Names are compared exactly: another spelling of the ID is another entry and stays.

The records of the transcript must name this ID and the `cwd` of the call. A chat in two project
folders, a transcript without such a record or anything of the ID without a transcript, also only
in `file-history` or `session-env`, is refused as `unsupported_setting`, and nothing is touched.

Two empty files are written to `state/deleted-transcripts/` of the account folder, named as the
vendor's `deleteSession` names them. With them a running Claude Code stops saving the chat. A call
that deletes nothing takes back what it wrote. A chat that is resumed after such a note was written
is saved as usual, so a chat that still has its transcript is deleted like any other.

What stays: lines of `history.jsonl`, logs, `tasks/`, `dev-mods/`, `uploads/`, `image-cache/`,
the temporary folder (`claude-<uid>/<folder>/<id>/` below `/tmp`, `claude/` below the user's
temporary folder on Windows) and entries in `.claude.json`.

## Claude Code: the archive

`archive_chat` writes `projects/<folder>/<id>/archived.json`, the mark the vendor's
`archiveSession` writes, and leaves the transcript as it is. The Agent SDK lists the chat as
`archived` until a later prompt. `archive_chat` answers `already_archived` while the transcript
has no user record or queued command newer than the mark; with one it writes the mark again and
answers `archived`. Where such a record is newer than the time now, a clock is wrong: the call ends
with `provider_error` and writes nothing. The library offers no way back.

Claude Code's own `/resume` list does not show chats that the library started, archived or not, and
with telemetry off it has no archive. So for most chats only a program that reads the mark sees it.

## Sub-agents of Codex

A call asks Codex once, for the chat you name. Codex takes the chat's sub-agents with it.

Each sub-agent has to hang below this chat through chats that still exist. Otherwise nothing is sent,
and the error names it.

A sub-agent that Codex starts between the last check and the request goes with the chat.

Where a sub-agent is still stored afterwards, the call ends with an error and
`result.error.remaining` names it. Call `delete_chat` with that ID. With
[local calls only](local-only.md), such a sub-agent can only be deleted without the mode.

The chat itself is certainly gone after `deleted`. Codex lists sub-agents from its own database,
and one whose record and file it can no longer read is not listed and stays.

Codex archives sub-agents only together with their chat. A chat that is archived while a sub-agent of
it is not ends with an error that names the sub-agent.

## A delete that did not finish

After a failure whose outcome is open, such as a deadline, a CLI that stopped or a file that could
not be removed, call `delete_chat`
again with the same ID and folder. It finishes the delete.

Until then the library refuses every other write to the chat and to its sub-agents: resume, `compact()`,
chats and `archive_chat()`.

For Claude Code a repeat works in the same folders only. A transcript or another top entry of the
chat, or one of `projects`, `file-history` and `session-env`, that was replaced since is refused. What
lies in a folder named by the ID belongs to the chat and goes with it, also when it was added later.

A repeat works on the recorded chats and on nothing new. It asks nothing for a chat that now
belongs elsewhere, and sends nothing when the named chat is already gone.

Older versions of the library do not read the record. **Use one version for all apps of one user
before the first delete.**

The record lies beside the writer claims, per account folder. Two accounts that share their chats
through a linked `sessions` folder do not see each other's records. The other account can still open
such a chat until the delete is finished.

If the record cannot be read, the error names its file. Remove that file from the library's claims
folder and call `delete_chat` again.

## Limits

- No CLI outside the library may have the chat open. Codex refuses where it sees this. For Claude
  Code the library refuses only a transcript that changes while it looks.
- `sessions` and `archived_sessions` of Codex, and `projects`, `file-history` and `session-env` of
  Claude Code, may each be a link, as shared accounts have them. A chat deleted there is gone for
  every account that shares it. The Claude Code notes of a delete lie in the account folder of the
  call only.
- Each chat file, its folders and the databases have to be plain files and folders of your own that no
  other account can write. Any other link below these folders is refused, as is a file with a second
  hard link. Claude Code can link the edited files of a forked chat to those of its origin; such a
  chat is refused.
- On Linux your own private group may write the account folder, the databases and the chats, as a
  umask of 002 leaves them.
- That holds only where `/etc/group` and `/etc/passwd` name the group and your account, and the entry
  has no access list.
- Otherwise, and always on macOS, take group write away: `chmod -R g-w` on the `sessions` folder.
- A folder mounted again inside the same file system, below the folders of chats of either provider,
  is not noticed. Only an administrator can do that.
- These checks run right before each request. A program of your own account that swaps files in that
  very moment is not held off, as with the writer claims.
- Codex keeps log rows that name the ID (`logs_2.sqlite`).
- With [local calls only](local-only.md), only chats that the mode started can be deleted or archived.
- Without the mode, such a chat is deleted like any other. Its record of the mode goes with it, as a
  resume without the mode takes the record away too.
