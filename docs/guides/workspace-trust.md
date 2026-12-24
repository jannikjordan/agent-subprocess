# Maintain workspace trust

Inspect, grant and revoke native trust in a worker profile.

## Maintain native workspace trust

The Python SDK exposes async `Client.inspect_workspace_trust`,
`Client.grant_workspace_trust` and `Client.revoke_workspace_trust`. Native
trust persists in the selected worker profile. Later provider sessions can
load workspace settings, instructions, hooks and tool servers based on
that trust. The separate `workspace_trusted` run acknowledgement still
applies to each configured run.

## Choose a folder

Pass an existing, canonical, absolute path to the exact folder the
provider will trust. The operation refuses the home and filesystem roots,
workspace aliases, ambiguous keys, redirected subfolders and linked
checkouts. A scope error can provide an effective root for display and a
new request.
A main checkout with any registered linked checkout cannot receive a
grant. Trust can cover descendants. A linked checkout created after a
main-checkout grant can inherit trust. Codex and Claude report
`future_linked_checkouts="may_inherit"` in the grant preview for a main
checkout. Show this effect when confirming a grant. Revoking a main checkout
can remove inherited trust from registered linked checkouts. Codex verifies
the expected loss of inherited trust in its parent and sibling readbacks.

## Hold an exclusive maintenance window

The host must exclude all writers to the profile and its aliases before
each call, including native, IDE, background, SDK and manual writers. Hold
that exclusion, including protection against workspace and profile path
replacement, through readback and helper shutdown. The sidecar serializes
library writes and the host must enforce the wider window. Inspection and
preview check the store without creating or acquiring a sidecar. The empty
sidecar persists beside the resolved store, for example
`.agent-subprocess-config.toml.lock`. Keep it in place so overlapping
calls lock the same file. New locks use OS-assigned permissions and
existing locks keep their permissions.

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

The host may release its window while the user reviews the preview.
Reacquire it before apply. A stale preview or action change requires a
fresh preview and confirmation. To reverse a change, preview the inverse
against the current state and ask again. Revoke removes stored positive
trust and preserves an explicit denial. A moved or deleted folder's
stale entry needs native or manual cleanup.

## Recover after a failure

Read both states on the result, including `WorkspaceTrustError.result`.
Keep profile admission closed while `helper_state` is `unconfirmed`.
On macOS, the core polls helper descendants during Codex trust operations.
If the core observes a descendant leave the helper's process group or
cannot confirm settlement, it skips readback and reports an unknown
mutation state. A descendant can keep running after the operation ends,
including one that reparented before the core observed it. Helpers
launched by `launchd` are outside the process tree.
After confirmed teardown, an `unknown` mutation permits a new
inspection under a verified window. Use that result to decide whether
to offer another preview. Avoid automatic mutation retries after
cancellation, caller loss or an uncertain result.

The [core protocol](../protocol.md#workspace-trust) describes the wire format.
The [2026-12-18 live checks](../verification.md#live-signed-in-checks-2026-12-18)
record the tested CLI versions and results for each operating system.

See the [native trust stores](../reference/workspace-trust.md) for provider versions, qualification and store behavior.
