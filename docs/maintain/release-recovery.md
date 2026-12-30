# Recover a failed release

Choose recovery based on the interrupted step.

## Recover a failed release

```mermaid
flowchart TD
  A[Release failed] --> B{Interrupted upload?}
  B -->|Yes| C[Rerun failed jobs with original artifacts]
  B -->|No| D[Rerun Release or dispatch on main]
  C --> E{Draft rejected?}
  E -->|Yes| F[Confirm draft ID and delete draft]
  E -->|No| G[Complete publication]
  F --> C
  D --> G
```

| Situation | Action |
| --- | --- |
| Interrupted merge | Rerun failed **Release**. Already merged approved heads skip the merge step but still reconcile. |
| Reconciliation fails after eligible owner review | Recovery workflow dispatches **Release** on main. |
| Maintainer-triggered publish and sync | Dispatch **Release** on main. |
| Write-free rehearsal | Use **Publish release**. |
| Dev sync only | Scheduled recovery uses the same fast-forward or [tested merge](ci-and-dependencies.md#sync-main-into-dev). |

A `sync/main` branch left by the earlier sync PR is replaced when dev holds its head or it only repeats a main commit.
Otherwise the main commit gets one comment; delete the branch once its commits are not needed.

After main advances past a sync workflow update, dispatch a fresh run on main
for a **Release** run started before that update.
The old workflow calls sync commands that the scripts on main no longer have.

```sh
gh workflow run release.yml --ref main
```

## Recover an interrupted upload

1. Use **Re-run failed jobs** while the original `release-plan` and `release-assets` artifacts remain.
2. The job uses the pinned main commit and same bundle, resumes its own draft and uploads missing files.
3. Each uploaded asset must match its SHA-256 digest before the draft goes public.

⚠️ **Re-run all jobs** selects the current main tip. If the tag or draft points to an older snapshot, use the original run.

Even at the same commit, a rebuild can produce different bytes.
Publication stops when an uploaded asset differs from the bundle.

## Remove a rejected draft

The job can stop for different bytes, an unexpected asset, a draft it did not create for this commit, or several releases for the tag.

1. List releases.

   ```sh
   gh api repos/jannikjordan/agent-subprocess/releases --jq '.[] | [.id, .draft, .tag_name, .author.login] | @tsv'
   ```

2. Confirm that the ID belongs to a draft (`true` in the second column) of the intended tag. Run this command, then enter the ID:

   ```sh
   read -r draft_id
   ```

3. Delete that draft and rerun.

   ```sh
   gh api --method DELETE "repos/jannikjordan/agent-subprocess/releases/$draft_id"
   ```

⚠️ Deleting a draft keeps the tag. Never move or delete the tag.

| Situation | Action |
| --- | --- |
| Published release rejected | Leave it as it is; fix forward with a new patch version. |
| GitHub 30-day rerun and build artifact retention window expired | Delete any leftover draft first, then fix forward with a new patch version. |
