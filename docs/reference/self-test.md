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
    return all(row.status == "works" for row in report.results)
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
| `results` | One row per feature, with `feature`, `status`, `code` and `message` |
| `planned_prompts` | What the features need |
| `sent_prompts` | Prompts the library was about to write to the CLI |
| `outcome`, `error` | `error` when the test did not run to its end |
| `provider`, `version`, `system`, `model`, `local_only` | What was tested |
| `check` | The [check without a prompt](installers.md#check-of-the-new-version). `None` for an `executable` with extra arguments |

| Status | Meaning |
| --- | --- |
| `works` | The feature did what the table says |
| `broken` | The CLI or its answer shows a defect |
| `not_tested` | Nothing is known. `code` says why |

A quota, a sign-in problem, a network failure, the deadline and a stop give
`not_tested`, never `broken`. After a quota or sign-in failure no further prompt
is sent. No prompt is sent twice.

| Row code | Meaning |
| --- | --- |
| `file_read`, `tool_offered` | The closed run was not closed |
| `no_tool_list` | The CLI names no tools, so closure is not shown. Codex outside [local calls only](local-only.md) |
| `not_remembered`, `no_session_id` | The chat could not be continued |
| `max_prompts_too_low` | Nothing was sent |
| `not_available` | This library version has no test |

Other codes are [error codes](errors.md) of the run. A setting that is not offered
here, such as a resume in some setups, gives `not_tested` and costs no prompt.

## Local calls only

A client with `local_only=True` runs the test under the same rules as the runs it
makes. For Codex the isolated thread of the mode shows that the run is closed.

## Limits

- The count is what the library sends. A CLI can repeat a request by itself, so
  it is no billing guarantee.
- `persistent` leaves one short chat in the history of the CLI.
- The report is a snapshot of one account on one computer. The library stores
  nothing. Keep it by `provider`, `version` and `system`.
- A core older than the SDK has no self test. The report then has the error
  `unsupported_setting`.
