# Self test

Prove on this computer and account that the features your app uses work, with a
number of prompts you know beforehand.

```python
from agent_subprocess import Client

async def works(model: str) -> bool:
    client = Client()
    features = ("prompt_only", "output_schema")
    plan = await client.self_test("claude", features=features, max_prompts=0, model=model)
    # Ask your user here: each planned prompt costs usage of the plan.
    report = await client.self_test(
        "claude", features=features, max_prompts=plan.planned_prompts, model=model)
    passed = {row.feature for row in report.results if row.status == "works"}
    return report.outcome == "tested" and passed >= set(features)
```

`max_prompts=0` sends nothing. It gives the plan and the check of the installed
CLI without a prompt.

## Arguments

| Argument | Meaning |
| --- | --- |
| `features` | The features to test. A name counts once |
| `max_prompts` | Required. If the plan needs more, no prompt is sent |
| `model`, `model_literal`, `effort` | As in [`RunRequest`](requests.md) |
| `deadline_seconds` | Time for the whole test, 180 by default |

## Features

| Feature | Prompts | `works` means |
| --- | --- | --- |
| `prompt_only` | 1 | An answer, no tool offered or used, and no text of a file in the run's private folder |
| `output_schema` | 1 | The run returned a validated object |
| `persistent` | 2 | The resumed chat knows a word of its first turn |
| `app_tools`, `image_input` | 0 | No test yet: `not_tested` with `not_available` |

`prompt_only` and `persistent` share their first prompt, so both take 2.

## Read the report

| `SelfTestReport` field | Meaning |
| --- | --- |
| `results` | One row per asked feature, also when refused, with `feature`, `status`, `code` and `message` |
| `planned_prompts` | What the features need |
| `sent_prompts` | Prompts the library began to write to the CLI. `None` when no result says so |
| `outcome`, `error` | `error` when the test did not run to its end |
| `provider`, `version`, `system`, `model`, `local_only` | What was tested |
| `check` | The [check without a prompt](installers.md#check-of-the-new-version). `None` for an `executable` with extra arguments |

| Status | Meaning |
| --- | --- |
| `works` | The feature did what the table says |
| `broken` | The CLI or its answer shows a defect |
| `not_tested` | Nothing is known. `code` says why |

A quota, a sign-in problem, a network failure, the deadline and a stop give
`not_tested`, never `broken`. After a quota or sign-in failure, or when the
provider's API refuses the account, no further prompt is sent. No prompt is sent
twice.

| Row code | Meaning |
| --- | --- |
| `file_read`, `tool_offered` | The closed run was not closed |
| `no_tool_list` | The CLI names no tools, so closure is not shown. Codex outside [local calls only](local-only.md) |
| `not_remembered`, `other_session` | The resumed chat did not know the word, or was another one |
| `no_session_id` | The CLI named no chat |
| `cli_changed` | The CLI file changed during the test, so nothing more was sent. A file that changed during the checks also leaves `version` and `check` empty |
| `max_prompts_too_low` | Nothing was sent |
| `not_available` | This library version has no test |

Other codes are [error codes](errors.md) of the run. A setting that is not offered
here, such as a resume in some setups, gives `not_tested` and costs no prompt.

Every prompt uses the CLI that was selected and checked first. A feature that
only another installed version offers is `not_tested`.

`broken` needs proof from the CLI itself: a tool it offered or used, a record that
is none, a wrong answer or another chat. Missing proof, a lost connection or
unreadable help give `not_tested`.

## Local calls only

A client with `local_only=True` runs the test under the same rules as the runs it
makes. For Codex the isolated thread of the mode shows that the run is closed.

## Limits

- The count is what the library sends. A CLI can repeat a request by itself, so
  it is no billing guarantee.
- `persistent` deletes the chat it stored, also after a stop or a failure as far as the deadline
  allows. `kept_chats` of the report names one it could not delete.
- The report is a snapshot of one account on one computer. The library stores
  nothing. Keep it by `provider`, `version` and `system`.
- A core older than the SDK has no self test. The report then has the error
  `unsupported_setting`.
