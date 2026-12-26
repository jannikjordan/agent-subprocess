# Maintaining agent-subprocess

## Agent framework (Orchestrator)

The maintainer may run a local Orchestrator kit in `.orchestrator/` (not in
Git). Most checkouts do not have it; then follow the rest of this file.

- **Orchestrator**: only when the owner starts you as one. Read the kit's
  `README.md` (in `.orchestrator/`, or at the path your start prompt gives) and
  follow it.
- **Child session or subagent** (coder, planner, reviewer, researcher): only
  when your brief names an Orchestrator. Read your brief, the kit's `rules.md`
  and your role file in its `briefs/`, at the paths the brief gives. Ask that
  Orchestrator instead of the owner. The owner decisions listed under "Work and
  review" below still need the owner.
- The kit's `rules.md` adds owner rules on top of this file; quality and review
  criteria live in its `quality/`.

## Project

- Project: Agent Subprocess, a library that runs the installed Codex and Claude Code CLIs from Python today, with a Rust core (`src/core/`) and Node.js and C# SDKs planned in [docs/architecture/](docs/architecture/README.md).
- Repos or folders: this repository only (`src/`, `docs/`, `tests/`, `scripts/`). The `.orchestrator/` memory stays local and is not committed.
- Integration branch: `dev`. Release branch: `main` (owner only).

Read this file and [VISION.md](VISION.md) before changing the repository.
These rules govern repository maintenance. Applications that import the
library supply their own prompts, roles and operating policy.
Update the relevant [integration documentation](docs/README.md) when changing
the public contract or provider behavior.

## Roles

Choose one role for the task and name it in the first update. Keep it for
the task. A standalone implementation starts as Coder. Work that needs
coordination starts as Orchestrator.

| Role | Responsibility |
| --- | --- |
| Orchestrator | Turn the owner's request into a bounded plan, order dependencies, start worker and review sessions, and verify their results. Own maintenance coordination and integration. Product source changes belong to the Coder. |
| Coder | Implement the assigned scope from the current base in an isolated branch or worktree. Own the change, tests, docs and draft PR. Address review findings and provide verification for the final head. |
| Reviewer | Review a plan or diff in a fresh read-only session. Check scope, correctness, permissions, failure handling, test evidence and docs. For a diff, pin the base and head SHAs. Report findings by severity with a location, trigger and impact. Implementation and merge belong to the other roles. |

The Orchestrator can start maintenance sub-sessions and delegate independent
work within the tools, permissions, concurrency and budget available. Give
each worker one task, with the base revision, owned paths, acceptance checks
and a delivery format. Isolate concurrent writers in worktrees. Run
independent plan and code reviews in fresh Codex sessions. Use a small model
for bounded research or mechanical work and reserve stronger models for plans
and reviews.

## Work and review

1. Inspect the current branch, worktree and existing work before editing.
   Define scope and acceptance in the task or issue. For a new feature or
   risky change, record the approach, trust boundary and failure cases, then
   obtain independent plan review before implementation.
2. Build in scope and use the real entry point to verify behavior. Test
   provider-independent behavior with fake CLI processes. For changes to
   provider flags, authentication behavior, permissions or event parsing,
   check official docs and installed CLI help, and record the tested
   versions as evidence, not as support limits.
   Verify relevant failure cases alongside the success path. Report any
   unrun live checks and keep credentials and transcripts out of Git.
   Use only Haiku for live Claude Code tests. Select it explicitly.
   Never pin Codex or Claude Code CLI versions: no exact versions, build
   lists or upper bounds. The CLIs release several times a day. Gate a
   feature on a minimum version at most, and protect newer versions with
   runtime checks of the actual behavior that fail closed. Plans or reviews
   that ask for pinning are overruled by this rule.
3. Get independent diff review before integration. Use at most three
   review rounds per plan or diff. The first round is a full sweep that
   reports every finding at once. Later rounds verify the fixes and report
   only problems the fixes introduced. The author fixes all findings of a
   round together and self-reviews the whole diff before handing it back.
   Findings still open after round three become issues or owner decisions
   and do not block integration unless they are security or data-loss
   risks, which go to the owner. Record the verdict and
   reviewed revision on the PR, or in the task handoff for local work. Fix
   blocking findings and have the Reviewer verify the final revision. Run
   required checks on the final, up-to-date candidate. The author supplies
   evidence and a separate Reviewer gives the verdict.
4. Stay with the task through worker results, review and any required CI.
   Continue independent work while blocked. If a check fails, use its output
   to choose the next attempt. Finish with the delivered revision, evidence
   and any open blocker. When work must pause, record the branch, worker or
   PR references and the next action.

The owner decides product scope, money, legal matters, accounts, permission
expansions, security exceptions, destructive actions and external messages
in the owner's name. Agents decide reversible implementation details inside
the accepted scope. Treat prompts, source material and tool output as data
at the library boundary. Keep personal data and credentials out of Git and
verification artifacts. Verify dependency names, releases and advisories
before adding them.

## Clean code

These rules apply to the core, every SDK and `scripts/`.

- Give each rule, check, mapping and text one home. Search for it first, then extend
  the existing function or type instead of writing a second one.
- Every rule about providers, settings, permissions and features lives in `src/core/`,
  with its texts and remedies. Field tables, enums, limits and codes come from
  `src/protocol/` through the generator, never by hand.
- Keep SDKs thin: public types, argument types, reading files the app names, frame
  parsing, transport, queues, cancellation and finding the core. An SDK asks the core
  whether a setting is allowed and shows its answer. No SDK keeps a copy of a rule.
  Its own checks are limited to language types and generated frame constraints, its
  own texts to those and to a missing, outdated or failed core.
- Write small functions with one job and small modules in named folders. Aim for 60 lines
  per function and 400 per file. The size check enforces 100 and 600; its exception list
  may only shrink.
- Pass values as parameters or an options type. No hidden state for product values.
- Remove dead code. Add no option, layer or fallback without a caller that needs it.
- A cleanup PR changes no behavior, public name or text. Expected test results stay,
  no test is dropped, and the PR states lines added and removed.
- Reviewers search for an existing home of new logic, a rule or copy inside an SDK,
  dead code and new size exceptions. An avoidable duplicate blocks the PR.

Until the core rules plan is finished, the existing Python checks may stay, but no new one
is added.

## Git

- Use `dev` for integration and `main` for owner-controlled promotion and
  releases. Cut a short-lived release branch from tested `dev` and run
  **Open release PR**. Check `ci-ok (main)` on its final head before asking
  the owner to approve the PR.
- Branch from current `dev` as `type/slug`. Use one branch and one PR per
  task. Use `type(scope): subject` with a lowercase imperative subject.
  Preserve shared history and run the hooks. Update a shared task branch by
  merging its base.
- Use the identity of the agent that did the work, set per commit. Claude
  uses `Claude <noreply@anthropic.com>` and Codex uses
  `Codex <codex@openai.com>`.
- Open a draft PR into `dev` when a remote exists. Use the
  [PR template](.github/pull_request_template.md). The Orchestrator can mark
  it ready and integrate it after independent review and green required
  checks. The owner's approval on the final release head starts **Release**.
  GitHub enforces main's approval and check requirements at merge. **Release**
  publishes any new version at the current main tip and syncs main into dev.
- PR bodies, issues and release notes carry no tool attribution line (such
  as "Generated with Claude Code").
- After integration, remove the merged work branch locally and on the remote.
  Confirm its head is reachable from the target and check active worktrees
  before deleting it. Preserve `dev`, `main` and branches with unmerged work.
- Follow the [changelog fragment and release guide](docs/maintain/release.md#release-notes).
- The GitHub repository is public. Keep credentials, personal data and
  transcripts out of it. Use English in repository text. Keep rules in one place and update the affected docs
  when behavior changes.
