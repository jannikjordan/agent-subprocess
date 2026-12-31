# Claude with an API key

A restricted Claude run can use an API key that your application hands over,
instead of the signed-in plan. The provider bills the key, not a subscription.

```python
from agent_subprocess import ApiKeyAuth, Client, Prompt, RunRequest

request = RunRequest("claude", cwd, Prompt.text("Summarize: ..."), auth=ApiKeyAuth(read_key))
result = await Client().run(request)
```

The default, `auth="subscription"`, is unchanged.

## What takes a key

| Request | With `ApiKeyAuth` |
| --- | --- |
| Claude `prompt_only`, ephemeral or persistent, fresh or resumed | Offered |
| `output_schema`, `reports`, `answer_deltas`, `run_usage`, `tool_inventory` | As for the plan |
| Codex, `workspace_read`, `user_cli`, app tools, native tools, images | Refused |
| Usage guard | Refused |
| Interactive chats | Refused |
| [Local calls only](local-only.md) | Refused |

A refusal comes before any process starts. `feature_status` answers for the same
table under the name `api_key_auth`. It does not check a key: that happens at
the start of a run.

A resume has to name `auth` again. Without it the run uses the plan.

## The key

- Pass the key as text or as a callable. A callable is asked once for each call
  that starts a run, before the core starts.
- The key is one line of printable ASCII, at most 4096 bytes. Strip the line end
  of a key read from a file.
- `repr` shows no key and `ApiKeyAuth` cannot be pickled.
- The key goes to the core on its standard input, then into the environment of
  Claude's status check and of the one process that answers. It goes into no
  argument, file, event, result, log or error of the library.
- The SDK drops its own copy once the request is written. No raw frame of such a
  run is traced.
- Other processes of the same user can read the environment of Claude Code.
- Where the output of the CLI repeats the exact key, the core puts
  `[key removed]` in its place. It does not filter a key split over several
  `answer_delta` events, or one shorter than 16 bytes.
- Claude Code gets `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST=1` beside the key.
  `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` is not set: it changes the permission mode,
  and a `prompt_only` run starts nothing that could read the key.
- Keys, tokens, endpoints and proxies of your own environment never reach a
  restricted run.
- An older core is refused before it sees the key.

## Proof before the prompt

The status check and the answering process both have to name the key and the
first party provider, with no token and no plan beside it. Otherwise the run
ends `auth_mismatch` and no prompt is sent.

A plan that is also signed in on the computer does not stand in the way:
Claude Code names no plan once it uses the key.

If what the CLI reports after the prompt no longer fits the proof, the run ends
`auth_mismatch` as well and `auth_source` is empty.

## Results

- `auth_source` is `api_key`.
- `usage_readings` stays empty. Tokens and cost are what Claude reports.

| Code | Claude reported | What to do |
| --- | --- | --- |
| `auth_mismatch` | It would not use the key alone | Check the CLI version and managed settings |
| `credentials_refused` | `authentication_failed` | Check the key and what it may use |
| `credit_exhausted` | `billing_error` | Add credit to the key's account |

A status 402 without a reason stays `provider_error`. A rate limit stays
`quota_exceeded`.

## Verification

Fake CLI tests cover the routes above. On 2026-12-31 the live check passed with
Claude Code 2.1.358 on Linux and Haiku: a fresh run, its resume and a refused
made-up key.

`tests/live/test_live_api_key.py` is that check. It takes the key from
`AGENT_SUBPROCESS_LIVE_API_KEY`, never from a file, and costs two short prompts.
