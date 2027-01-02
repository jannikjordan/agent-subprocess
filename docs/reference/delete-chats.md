# Delete and archive a chat

Remove or archive one saved Codex chat by its ID. **A deleted chat cannot be restored.**

```python
result = await client.delete_chat("codex", session_id, cwd=workspace)
result = await client.archive_chat("codex", session_id, cwd=workspace)
```

Neither call sends a prompt, so neither costs usage. Both work signed out where Codex allows it.
Claude Code chats are not offered yet: both calls answer `unsupported_setting` for `claude`.

## Arguments

| Argument | Meaning |
| --- | --- |
| `session_id` | The full ID of one chat, as a result or event reported it. Names, short IDs, `last` and lists are refused |
| `cwd` | The chat's own working directory, which has to exist. Another folder is refused |
| `deadline_seconds` | The time for the whole call, 60 by default |

The account folder is the one of `CODEX_HOME`, as for every other call.

## Results

Check `result.outcome`.

| Outcome | Meaning |
| --- | --- |
| `deleted` | The chat is gone and this library was asked to delete it: no chat of the call is stored any more |
| `not_found` | This account folder held no such chat before anything was asked |
| `archived` | The chat and its sub-agents are in Codex's archive |
| `already_archived` | They were there before the call |
| `error` | See `result.error`. `result.error.remaining` names the chats of the call not proven deleted, or not archived, where known |

`session_busy` means that someone writes to the chat: this library, another Codex process or an unfinished delete.

## Sub-agents

A call asks Codex once, for the chat you name. Codex takes the chat's sub-agents with it. Each one the
library covers has to hang below this chat through chats that still exist. Otherwise nothing is sent,
and the error names the sub-agent.

A sub-agent that Codex starts between the last check and the request goes with the chat.

Where a sub-agent is still stored afterwards, the call ends with an error and
`result.error.remaining` names it. Call `delete_chat` with that ID. With
[local calls only](local-only.md), such a sub-agent can only be deleted without the mode.

The chat itself is certainly gone after `deleted`. Codex lists sub-agents from its own database,
and one whose record and file it can no longer read is not listed and stays.

Codex archives sub-agents only together with their chat. A chat that is archived while a sub-agent of
it is not ends with an error that names the sub-agent.

## A delete that did not finish

After a failure whose outcome is open, such as a deadline or a CLI that stopped, call `delete_chat`
again with the same ID and folder. It finishes the delete.

Until then the library refuses every other write to the chat and to its sub-agents: resume, `compact()`,
chats and `archive_chat()`.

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

- No Codex process outside the library may have the chat open. Codex refuses where it sees this.
- `sessions` and `archived_sessions` may each be a link, as shared accounts have them. A chat deleted
  there is gone for every account that shares it.
- Each chat file, its folders and the databases have to be plain files and folders of your own that no
  other account can write. Any other link below the two folders is refused.
- On Linux the account folder, the databases and the chat folders and files may be group-writable for
  your own private group, as a umask of 002 leaves them. The group and your account have to be in `/etc/group` and `/etc/passwd`, and the
  entry may have no access list.
- Otherwise, and always on macOS, take group write away: `chmod -R g-w` on the `sessions` folder.
- A folder mounted again inside the same file system is not noticed. Only an administrator can do that.
- These checks run right before each request. A program of your own account that swaps files in that
  very moment is not held off, as with the writer claims.
- Codex keeps log rows that name the ID (`logs_2.sqlite`).
- With [local calls only](local-only.md), only chats that the mode started can be deleted or archived.
- Without the mode, such a chat is deleted like any other. Its record of the mode goes with it, as a
  resume without the mode takes the record away too.
