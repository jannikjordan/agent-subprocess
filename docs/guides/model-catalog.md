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

| Selector in configured Codex `RunRequest` | Meaning |
| --- | --- |
| Bare lowercase word, e.g. `model="luna"` | Newest eligible family ID |
| Alphabetic ID with `model_literal=True` | Literal |
| ID with digits, dots or hyphens | Literal |

Restricted runs accept literal IDs and refuse family selectors.

These failures return a typed `RunResult.error` before sending the prompt:

- Unreadable catalog
- Missing family
- Ambiguous order
- Unsupported effort

## Result fields

| Field | Value |
| --- | --- |
| `resolved_model`, Codex family | Concrete ID, even if run later fails |
| `resolved_model`, literal Codex or Claude name (e.g. `haiku`) | Supplied selector |
| `resolved_model`, omitted, unresolved or older core | `None` |
| `actual_model` | Provider-observed model, when available |
