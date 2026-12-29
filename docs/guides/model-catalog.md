# Choose a model

Read the model catalog and select a native model for a run.

## Model catalog and family selectors

Read the catalog from the installed CLI.

```python
providers = await client.list_providers(operation="run", include_models=True)
for info in providers:
    for model in info.models or ():
        print(model.id, model.display_name, model.family, model.is_latest)
```

Omitting `operation` selects run inventory when `include_models=True`.
Auth and interactive inventory ignore the flag.

| Field | Meaning |
| --- | --- |
| `ModelInfo.id` | Launches this model |
| `display_name` | Name for people, e.g. `GPT-<version> Sol` or `Claude Opus <version>` |
| `family` | Short name such as `sol` or `opus`. `None` for an ID of another shape |
| `is_latest` | The `family` name selects this model |
| `is_default` | The CLI's own default |
| `effort_levels` | CLI-reported effort levels |
| `context_window` | `None` if CLI omits it |

- Launch with `id`, or with `family` for the latest one. See
  [where Codex short names work](#codex-family-selection).
- Each model is listed once, in the CLI's order. A variant such as `[1m]` has its own ID.
  Any short suffix of letters and digits is accepted.
- Claude's `default` entry is not listed; `is_default` marks the model it stands for.
- Older Claude CLIs do not say which model that is, so no model is marked. Omitting
  `model` still takes the CLI's default.

| Inventory state | Meaning |
| --- | --- |
| `models=None` | Unrequested or unavailable |
| `models=()` | CLI returned an empty catalog |
| `model_catalog_error` | Probe failed. Installation and account facts remain |

## Codex family selection

| Selector in a Codex `RunRequest` or `SessionRequest` | Meaning |
| --- | --- |
| Bare lowercase word, e.g. `model="luna"` | Newest eligible family ID |
| Alphabetic ID with `model_literal=True` | Literal |
| ID with digits, dots or hyphens | Literal |

| Where short names work | Catalog read |
| --- | --- |
| Restricted runs (`prompt_only`, `workspace_read`) | After the account check, before `exec` |
| [Configured runs](configured-runs.md), ephemeral only | Before the thread opens |
| Image input and image generation | With the catalog the run reads |
| Chats (`open_session`) | Once per open or resume |

- Each use reads its own catalog. A mode change or an accepted plan keeps the ID.
- For restricted runs the user's Codex configuration can shape the list, although the run
  itself ignores it. A model the run does not know then fails with Codex's own error.
- `app_tools` is Claude only.
- Use `feature_status` to check eligibility.

These failures arrive before the prompt is sent:

- Unreadable catalog
- Missing family
- Ambiguous order
- Unsupported effort

A run reports them as `RunResult.error`. A chat reports `unsupported_setting` with the
same word as `reason`.

## Result fields

| Field | Value |
| --- | --- |
| `resolved_model`, Codex family | Concrete ID, even if run later fails |
| `resolved_model`, literal Codex or Claude name (e.g. `haiku`) | Supplied selector |
| `resolved_model`, omitted or unresolved | `None` |
| `actual_model` | Provider-observed model, when available |

## Upgrade from 0.18

`ModelInfo.model` and `ModelInfo.aliases` are gone.

| Before | After |
| --- | --- |
| `entry.model` | `entry.id` |
| `name in entry.aliases` | `entry.family == name and entry.is_latest` |
| `"default" in entry.aliases` | `entry.is_default` |
| Claude entry `Default (recommended)` | The entry with `is_default` set |
| Display name as the CLI wrote it | Built from the ID, such as `Claude Opus <version>` |
