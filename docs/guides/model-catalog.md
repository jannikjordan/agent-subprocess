# Choose a model

Read the model catalog and select a native model for a run.

## Model catalog and family selectors

Read the catalog from the installed CLI.

```python
providers = await client.list_providers(operation="run", include_models=True)
for info in providers:
    for model in info.models or ():
        print(model.id, model.display_name, model.effort_levels)
```

Omitting `operation` selects run inventory when `include_models=True`.
Auth and interactive inventory ignore the flag.

| Field | Meaning |
| --- | --- |
| `ModelInfo.id` | Model ID |
| `model` | Native launch selector |
| `display_name` | Display name |
| `effort_levels` | CLI-reported effort levels |
| `context_window` | `None` if CLI omits it |

| Inventory state | Meaning |
| --- | --- |
| `models=None` | Unrequested or unavailable |
| `models=()` | CLI returned an empty catalog |
| `model_catalog_error` | Probe failed. Installation and account facts remain |

## Codex family selection

Use `feature_status(operation="run", permissions="user_cli")` to check
eligibility for [configured runs](configured-runs.md). Each run checks its own catalog.

In a configured Codex `RunRequest`, a bare lowercase word such as
`model="luna"` selects the newest eligible ID for that family. Use
`model_literal=True` to pass an alphabetic ID verbatim. Values with digits,
dots or hyphens already pass through literally. Restricted runs accept literal IDs and refuse family selectors.

These failures return a typed `RunResult.error` before sending the prompt:

- Unreadable catalog
- Missing family
- Ambiguous order
- Unsupported effort

## Result fields

`RunResult.resolved_model` reports the concrete ID selected for a Codex
family, including if the run later fails. For literal Codex IDs and Claude
names such as `haiku`, it echoes the supplied selector. `actual_model`
reports the provider's observed model when available. `resolved_model`
is `None` when omitted, unresolved or returned by an older core.
