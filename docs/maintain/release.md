# Prepare a release

Collect changes, obtain owner approval and publish the next version.

## Release notes

1. Add one fragment per PR, or use the `no-changelog` label for a PR without a release note.
2. Name it `docs/changes/<issue-or-slug>.<group>.md`. Use lowercase letters, digits and hyphens for the issue or slug.
3. Write one fact per bullet in at most two short sentences, without a bullet marker in the fragment. Aim for under 90 visible characters, with a ceiling of 140.
4. Start with the topic in bold, such as **Images:** or **Codex sign-in:**. Upgrade notes start with a verb instead.
5. Link details in one issue, PR or docs page when needed. Write link paths from the repository root and count links by their label only.

Leave build and test details in the relevant docs or PR checks. Name platforms only where support is partial.

| Group | Purpose |
| --- | --- |
| `upgrade` | Required consuming project change |
| `added` | New feature |
| `fixed` | Fix |
| `changed` | Changed behavior |
| `security` | Security change |
| `maintenance` | Maintenance change |

Add an `upgrade` fragment in the same PR for every change a consuming project must make. This always includes removed or renamed public API, changed defaults, new errors and new minimum versions.

Use one fragment with its own slug per change. Start with a verb and give one step. The second sentence can explain what happens otherwise or warn the reader.

✅ Good fragment with a root-relative link:

```markdown
**Images:** Claude accepts PNG and JPEG in fresh `prompt_only` runs. [Guide](docs/guides/images.md)
```

| Example | Note |
| --- | --- |
| ✅ | Remove `host_policy_attested` from `RunRequest`. Python raises `TypeError` otherwise. |
| ❌ | Remove `host_policy_attested` from `RunRequest`, and Python raises `TypeError` and the core refuses older SDK requests carrying it. |

⚠️ Never cut a warning to fit the limit. Name the risk in the short line and link to the details.

Preview pending notes from the repository root:

```sh
python scripts/release/release.py changelog --dry-run
```

## Cut the release

```mermaid
flowchart TD
  A[Tested dev] --> B[Release branch]
  B --> C[Collect fragments]
  C --> D[Open release PR]
  D --> E[Checks pass]
  E --> F[Owner approves]
  F --> G[Merge to main]
  G --> H[Publish and sync dev]
```

1. Check the upgrade fragments for completeness. Collection and release checks fail without one.
   If no adaptation is needed, add exactly "No changes needed in consuming projects."
2. Cut a short-lived release branch from tested `dev`.
3. Update the version in `src/sdks/python/pyproject.toml` and `src/core/crates/core/Cargo.toml`.
   During `0.x`, use a minor version for new API behavior or breaking changes and a patch for compatible fixes.
4. Update the lockfile because CI builds with `--locked`. Wheel builds stop if core and package versions differ.

   ```sh
   cargo update --manifest-path src/core/Cargo.toml --workspace
   ```

5. From the repository root, collect the fragments. This writes the changelog section and deletes the fragments.

   ```sh
   python scripts/release/release.py changelog
   ```

6. Commit the version bump, new [changelog](../../CHANGELOG.md) section and consumed fragment deletions.
7. Check these files against the new entry and update stale content:
   - `README.md` and `VISION.md` status sections
   - `docs/` and example READMEs
   - `src/sdks/python/README.md`

   The release reviewer checks the same files before approval.

### Collection rules

- Only `release/*` PRs into `main` can collect fragments. Checks compare the result with fragments at the release branch's shared ancestor with `dev`.
- Upgrade notes appear first. Released sections are not validated against the new fragment length rule.
- Without a version bump, leave `CHANGELOG.md` byte-identical except CRLF normalization.
  The exception adds an "Upgrade notes" list first to a released section that lacks one.
- Add or edit release notes in `docs/changes/`. Fragment deletions reach `dev` through verified sync.
- If collection stops, restore the changelog and fragments from the pre-collection revision before retrying.

## Open the release PR

Before the first staged release, a maintainer creates `ci/bot-pr-base` at a common ancestor of main and dev preceding the release head.

```sh
git fetch origin main dev
staging_commit=$(git merge-base origin/main origin/dev)
git push origin "$staging_commit:refs/heads/ci/bot-pr-base"
```

Keep it available as a temporary destination for draft PRs.
Creating a bot PR requires it.
An existing ready release PR can be reused while it is absent.

1. Run **Open release PR** from the existing release branch.
   If the branch predates staged PR opening, merge current dev into it or recut it from dev first.

   ```sh
   gh workflow run open-release-pr.yml --ref release/X.Y.Z -f branch=release/X.Y.Z
   ```

2. The bot opens a draft against `ci/bot-pr-base`, changes its base to main and marks it ready.
3. The bot dispatches **Release checks** for its head. GitHub requests the code owner when the PR is marked ready.
   - On reuse, the bot restores the request if neither a pending request nor current-head approval exists.
4. Wait for `ci-ok (main)` on the final head before asking the owner to approve.
   The dispatch posts a commit status too because GitHub does not count dispatched checks toward a PR.
5. **Release** waits for passing checks on the approved head and merges with a merge commit.
   If its token cannot merge, the owner can merge manually once branch requirements pass.

## Publish and sync

A manual merge starts **Release** on push.
Pushes and approval runs reconcile the latest main version and sync main into dev, even after a refused approval merge.
The [sync](ci-and-dependencies.md#sync-main-into-dev) opens no PR and notifies only when it cannot finish.

**Publish release** pins the current first-parent tip of main when it starts.

| Package version | Action |
| --- | --- |
| Equals highest published version | Skip |
| Lower than highest published version | Fail |
| Unpublished newer version | Build, tag and publish |

A tag without a completed release still needs publication.
Publication uses generated lines from the pinned changelog and links the full version entry.
Later runs can catch up if Actions replaces a pending run or a version-neutral merge follows a bump.

Run **Publish release** manually on any branch for a rehearsal.
It checks assets and prints notes and asset list with a read-only token.
Rehearsals use pending fragments when present, including before collection on a release branch.

- [Release assets and CI](ci-and-dependencies.md#release-assets)
- [Recover a failed release](release-recovery.md)
