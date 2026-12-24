# Maintain workspace trust

Inspect, grant and revoke native trust in a worker profile.

## Maintain native workspace trust

| Async Client method | Action |
| --- | --- |
| `inspect_workspace_trust` | Inspect |
| `grant_workspace_trust` | Grant |
| `revoke_workspace_trust` | Revoke |

⚠️ Native trust persists in the selected worker profile. Later sessions can load workspace settings, instructions, hooks and tool servers based on it.
Each configured run still needs `workspace_trusted`.

## Choose a folder

Pass an existing, canonical, absolute path to the exact folder the provider will trust.

| Refused path type | Examples |
| --- | --- |
| Roots | Home and filesystem roots |
| Aliases | Workspace aliases, ambiguous keys, redirected subfolders |
| Checkouts | Linked checkouts; main checkout with any registered linked checkout (grant) |

A scope error can provide an effective root for display and a new request.

### Inherited trust

- Trust can cover descendants. A linked checkout created after a main-checkout grant can inherit trust.
- Both providers report `future_linked_checkouts="may_inherit"` in the main-checkout grant preview. Show this effect at confirmation.
- Revoking a main checkout can remove inherited trust from registered linked checkouts.
- Codex verifies expected inherited trust loss in parent and sibling readbacks.

## Hold an exclusive maintenance window

- Before each call, exclude all native, IDE, background, SDK and manual writers to the profile and aliases.
- Protect against workspace and profile path replacement. Hold exclusion through readback and helper shutdown.

### Sidecar lock

| Operation | Lock behavior |
| --- | --- |
| Inspect or preview | No creation or acquisition |
| Mutation | Sidecar serializes library writers |

- ⚠️ The host must enforce the wider window.
- Keep the empty sidecar beside the resolved store, for example `.agent-subprocess-config.toml.lock`, so overlapping calls lock the same file.
- New locks use OS-assigned permissions. Existing locks keep their permissions.

## Preview and confirm

For each mutation, preview the selected action with `dry_run=True`. Show the user:

- Workspace and profile paths, rendered literally with direction isolation.
  Do not parse markup or control sequences.
- The action, prior and proposed stored and effective decisions.
- Any inherited source and effect on future checkouts.
- `report.preview_note`, when present.
- The effect of splitting hard links, if `report.splits_hard_links` is true.

Ask for explicit confirmation of that preview. Keep paths, tokens and reports out of logs.
The host holds exclusive maintenance windows for each call.

```python
preview = await client.grant_workspace_trust(
    "codex", folder, maintenance_window=True, dry_run=True
)
# Display preview.report and obtain explicit confirmation before applying.
if confirmed:
    result = await client.grant_workspace_trust(
        "codex", folder, maintenance_window=True, consent=True,
        preview_token=preview.report.preview_token,
    )
```

## Apply or reverse a change

```mermaid
flowchart TD
    A["Exclusive window: preview"] --> B["User reviews and confirms"]
    B --> C["Reacquire window if released"]
    C --> D{"Preview current and same action?"}
    D -->|Yes| E["Apply"]
    D -->|No| A
```

The host may release the window during user review. Reacquire before apply.

| Situation | Action |
| --- | --- |
| Stale preview or action change | Fresh preview and confirmation |
| Reverse change | Preview inverse against current state; ask again |
| Revoke | Removes stored positive trust; preserves explicit denial |
| Moved or deleted folder | Native or manual stale-entry cleanup |

## Recover after a failure

Read both result states, including `WorkspaceTrustError.result`.

| State | Action |
| --- | --- |
| `helper_state="unconfirmed"` | Keep profile admission closed |
| Confirmed teardown, mutation `unknown` | Inspect again under verified window; decide whether to preview again |

⚠️ Avoid automatic mutation retries after cancellation, caller loss or an uncertain result.

### macOS helper limits

- Core polls helper descendants during Codex trust operations.
- If a descendant leaves the helper process group and the core observes it, or settlement is unconfirmed, readback is skipped and mutation is unknown.
- ⚠️ A descendant can run after the operation ends, including one reparented before observation.
- Helpers launched by `launchd` are outside the process tree.

The [core protocol](../protocol/workspace-trust.md#workspace-trust) describes the wire format.
The [2026-12-18 live checks](../evidence/trust.md#live-signed-in-checks-2026-12-18)
record the tested CLI versions and results for each operating system.

See the [native trust stores](../reference/workspace-trust.md) for provider versions, qualification and store behavior.
