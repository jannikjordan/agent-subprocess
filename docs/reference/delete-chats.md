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
| `deleted` | Codex confirmed it and no chat of the call is stored any more |
| `not_found` | This account folder held no such chat before anything was asked |
| `archived` | The chat and its sub-agents are in Codex's archive |
| `already_archived` | They were there before the call |
| `error` | See `result.error`. Where known, `result.error.remaining` names the chats of the call that are still stored or not archived |

`session_busy` means that someone writes to the chat: this library, another Codex process or an unfinished delete.

## Sub-agents

A delete or archive covers the chat's sub-agents as far as Codex knows them. The chat itself is
certainly gone after `deleted`. Codex lists sub-agents from its own database, and one whose record
and file it can no longer read is not listed and stays.

Codex archives sub-agents only together with their chat. A chat that is archived while a sub-agent of
it is not ends with an error that names the sub-agent.

## A delete that did not finish

After a failure whose outcome is open, such as a deadline or a CLI that stopped, call `delete_chat`
again with the same ID and folder. It finishes the delete.

Until then the library refuses every other write to the chat and to its sub-agents: resume, `compact()`,
chats and `archive_chat()`. The record of the unfinished delete lies beside the writer claims, per
account folder. Two accounts that share their chats through a linked `sessions` folder do not see each
other's records: the other account can still open such a chat until the delete is finished.

If the record cannot be read, the error names its file. Remove that file from the library's claims
folder and call `delete_chat` again.

## Limits

- No Codex process outside the library may have the chat open. Codex refuses where it sees this.
- `sessions` and `archived_sessions` may each be a link, as shared accounts have them. A chat deleted
  there is gone for every account that shares it. Any other link below them, and folders that another
  user can write, are refused.
- Codex keeps log rows that name the ID (`logs_2.sqlite`).
- With [local calls only](local-only.md), only chats that the mode started can be deleted or archived.
  Without the mode, such a chat is deleted like any other and its record of the mode goes with it,
  as a resume without the mode takes the record away too.
