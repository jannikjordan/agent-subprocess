import hashlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import call, patch

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "release" / "release.py"
SPEC = importlib.util.spec_from_file_location("release_script", SCRIPT)
release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release)

import asset_catalog  # noqa: E402
import github_release  # noqa: E402
import release_git  # noqa: E402
import release_notes  # noqa: E402

BEFORE = "a" * 40
AFTER = "b" * 40
NEW_METADATA = "src/sdks/python/pyproject.toml"
OLD_METADATA = "pyproject.toml"
TAG = "v0.2.1"
REPO = "example/agent-subprocess"
TREE = f"https://github.com/{REPO}/blob"
SHORT_NOTES = "### Added\n\n- Café release notes.\n"
NOTES = f"{SHORT_NOTES}\n[Full changelog]({TREE}/{AFTER}/CHANGELOG.md#021)\n"
CHANGELOG = f"""# Changelog

## 0.2.10

Other notes

## 0.2.1

### Added

- Café release notes. Detail stays in the changelog.

## 0.2.0

Older notes
"""


NO_UPGRADE = "No changes needed in consuming projects."
UPGRADE_GROUP = "### Upgrade notes\n\n- Remove `option`. Otherwise the call raises `TypeError`.\n- Catch `NewError`.\n\n"


class ReleaseNotesTest(unittest.TestCase):
    def test_the_repository_changelog_opens_0_13_0_with_its_upgrade_notes(self):
        changelog = (SCRIPT.parents[2] / "CHANGELOG.md").read_text(encoding="utf-8")
        notes = release_notes.release_notes(changelog, "0.13.0", REPO, AFTER)
        headings = [line for line in notes.splitlines() if line.startswith("### ")]
        self.assertEqual(
            headings, ["### Upgrade notes", "### Added", "### Fixed", "### Changed", "### Maintenance"]
        )
        self.assertIn("remove `host_policy_attested` from `RunRequest`", notes.split("### Added")[0])
        self.assertNotIn("### Upgrade notes", release_notes.release_notes(changelog, "0.12.0", REPO, AFTER))

    def test_bracketed_labels_split_references_and_hashtag_continuations(self):
        source = """## 0.2.1

### Added

- See [the [API] guide](docs/guide.md) and [the reference][SDK] for
#usage examples. Details follow.

[sdk]:
  docs/sdk.md "SDK guide"
"""
        self.assertIn(
            f"- See [the [API] guide]({TREE}/{AFTER}/docs/guide.md) and "
            f'[the reference]({TREE}/{AFTER}/docs/sdk.md "SDK guide") for #usage examples.',
            release_notes.release_notes(source, "0.2.1", REPO, AFTER),
        )

    def test_migrated_usage_fragments_preserve_source_and_consumer_scope(self):
        root = SCRIPT.parents[2]
        body = (root / "CHANGELOG.md").read_text(encoding="utf-8")
        for name in ("250.added.md", "265.fixed.md"):
            path = root / "docs/changes" / name
            if path.exists():
                body += path.read_text(encoding="utf-8")
        self.assertIn("One-shot runs expose typed `RunUsage` and terminal summaries", body)
        self.assertIn("SDK request tags follow events, approval receipts, and results", body)
        self.assertIn(
            "Late Codex App Server usage updates clear omitted token counts in usage events "
            "and terminal summaries", body,
        )

    def test_links_code_continuations_and_fenced_examples(self):
        source = """## 0.3.0

~~~markdown
## 0.2.1
### Fixed
- Example.
~~~

## 0.2.1

### Added

- See [guide](docs/read.md "A title. With punctuation") before
running ``run(`a. b`)`` and reading [the reference][SDK]. Details follow.

- Use [shortcut] and [SDK][].

[sdk]: docs/sdk.md 'SDK. Guide'
[shortcut]: <docs/the guide.md>
"""
        self.assertEqual(
            release_notes.release_notes(source, "0.2.1", REPO, AFTER),
            f"""### Added

- See [guide]({TREE}/{AFTER}/docs/read.md "A title. With punctuation") before running ``run(`a. b`)`` and reading [the reference]({TREE}/{AFTER}/docs/sdk.md 'SDK. Guide').
- Use [shortcut](<{TREE}/{AFTER}/docs/the guide.md>) and [SDK]({TREE}/{AFTER}/docs/sdk.md 'SDK. Guide').

[Full changelog]({TREE}/{AFTER}/CHANGELOG.md#021)
""",
        )

    def test_summarizes_wrapped_bullets_under_the_four_release_headings(self):
        changelog = """## 0.2.1

Released 2026-12-20.

- Also changed outside a heading.

### Verification

- Verified on Linux! More evidence.

### Added

- Added `call("Ready? Yes.")` in 0.2.1
  for [SDK v2. Stable](docs/sdk_(stable).md). (#12)
  More details here.
  - Nested evidence stays in the changelog.

### Changes for consumers

Use the upgrade guide.

- Rebuild the SDK.

### Fixed

- Fixed startup
"""
        self.assertEqual(
            release_notes.release_notes(changelog, "0.2.1", REPO, AFTER),
            f"""### Added

- Added `call("Ready? Yes.")` in 0.2.1 for [SDK v2. Stable]({TREE}/{AFTER}/docs/sdk_(stable).md).

### Fixed

- Fixed startup

### Changed

- Also changed outside a heading.
- Rebuild the SDK.

[Full changelog]({TREE}/{AFTER}/CHANGELOG.md#021)
""",
        )

    def test_rejects_a_section_without_change_bullets(self):
        with self.assertRaisesRegex(ValueError, "needs a change bullet"):
            release_notes.release_notes("## 0.2.1\n\nReleased today.", "0.2.1", REPO, AFTER)


class ChangelogTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.changelog = self.root / "CHANGELOG.md"
        self.changelog.write_text(CHANGELOG, encoding="utf-8", newline="\n")
        self.fragments = self.root / "docs/changes"
        self.fragments.mkdir(parents=True)
        metadata = self.root / NEW_METADATA
        metadata.parent.mkdir(parents=True)
        metadata.write_text('[project]\nversion = "0.3.0"\n', encoding="utf-8", newline="\n")

    def run_changelog(self, *args):
        return subprocess.run(
            [sys.executable, str(SCRIPT), "changelog", *args],
            cwd=self.root, capture_output=True, encoding="utf-8",
        )

    def test_fragment_length_and_sentences(self):
        name = "limit.fixed.md"
        for note in ("a" * 139 + ".", "[" + "a" * 139 + "](https://example.com/long/path).",
                     "Use version 0.15.0 and `code.names`.",
                     "First sentence. Second sentence.", "First sentence. Second sentence",
                     "**Images:** " + "a" * 131 + ".",
                     "First sentence. Second sentence. [Guide](docs/guide.md)",
                     "Works in GUIs, e.g. in VS Code. Browser sign-in stays off.",
                     "Works in GUIs, etc. in VS Code. Browser sign-in stays off.",
                     "Works in GUIs vs. Linux. Browser sign-in stays off.",
                     "Fixes it. Restart. (#12).", "Fixes it. Restart. (#12, #13)",
                     "Fixes it. Restart. #12", "Fixes it. Restart. [Guide](docs/g.md).",
                     "Fixes it. Restart. [Guide](docs/g.md), [Details](docs/d.md).",
                     "**Images**: " + "a" * 131 + ".",
                     "Use **" + "a" * 135 + "**.",
                     "[`" + "a" * 139 + "`](docs/g.md)."):
            self.assertIn(note, release_notes.fragment_body({name: note}))
        with self.assertRaisesRegex(ValueError, r"limit.fixed.md.*141.*140"):
            release_notes.fragment_body({name: "a" * 140 + "."})
        with self.assertRaisesRegex(ValueError, r"limit.fixed.md.*at most two sentences"):
            release_notes.fragment_body({name: "First sentence. Second sentence. Third sentence."})
        with self.assertRaisesRegex(ValueError, r"limit.fixed.md.*at most two sentences"):
            release_notes.fragment_body({name: "First sentence. Second sentence. Third sentence"})
        with self.assertRaisesRegex(ValueError, r"limit.fixed.md.*at most two sentences"):
            release_notes.fragment_body({name: "First sentence. Second sentence. See [Guide](docs/g.md)."})
        with self.assertRaisesRegex(ValueError, r"limit.fixed.md.*141.*140"):
            release_notes.fragment_body({name: "[" + "a" * 140 + "](https://example.com/long/path)."})

    def test_collection_writes_utf8_even_with_a_cp1252_console(self):
        (self.fragments / "none.upgrade.md").write_text(NO_UPGRADE + "\n", encoding="utf-8")
        fragment = self.fragments / "encoding.fixed.md"
        summary = "Preserve the UTF-8 text 東京."
        fragment.write_bytes(f"{summary}\n".encode("utf-8"))
        with patch.dict(os.environ, PYTHONIOENCODING="cp1252"):
            collected = self.run_changelog()
        self.assertEqual(collected.returncode, 0, collected.stderr)
        self.assertIn(summary, collected.stdout)
        self.assertIn(summary.encode("utf-8"), self.changelog.read_bytes())
        self.assertFalse(fragment.exists())

    def test_preview_and_release_use_the_same_sorted_fragments(self):
        for name, line in (
            ("tool.added.md", "Add tools."),
            ("247.added.md", "Add sign-in. [#247](https://example.com/issues/247)"),
            ("auth.security.md", "Redact credentials."),
            ("option.upgrade.md", "Remove `option`. Otherwise the call raises `TypeError`."),
        ):
            (self.fragments / name).write_text(line + "\n", encoding="utf-8", newline="\n")
        added = "Add sign-in. [#247](https://example.com/issues/247)"
        upgrade = "### Upgrade notes\n\n- Remove `option`. Otherwise the call raises `TypeError`.\n\n"
        body = f"{upgrade}### Added\n\n- {added}\n- Add tools.\n\n### Security\n\n- Redact credentials.\n"
        preview = self.run_changelog("--dry-run")
        self.assertEqual(preview.returncode, 0, preview.stderr)
        self.assertEqual((preview.stdout, preview.stderr), (f"## Unreleased\n\n{body}", ""))
        self.assertEqual(self.changelog.read_text(encoding="utf-8"), CHANGELOG)
        self.assertEqual(len(list(self.fragments.iterdir())), 4)

        collected = self.run_changelog()
        self.assertEqual(collected.returncode, 0, collected.stderr)
        self.assertEqual(list(self.fragments.iterdir()), [])
        updated = self.changelog.read_text(encoding="utf-8")
        self.assertEqual(
            updated,
            CHANGELOG.replace("## 0.2.10", collected.stdout + "\n## 0.2.10", 1),
        )
        self.assertEqual(
            release_notes.release_notes(updated, "0.3.0", REPO, AFTER),
            f"{body}\n[Full changelog]({TREE}/{AFTER}/CHANGELOG.md#030)\n",
        )

    def test_invalid_fragments_leave_changelog_and_other_fragments_in_place(self):
        good = self.fragments / "247.fixed.md"
        good.write_text("Fix sign-in.\n", encoding="utf-8", newline="\n")
        for name, text, error in (
            ("unknown.other.md", "Unexpected.", "Unknown changelog group"),
            ("empty.added.md", " \n", "one nonempty line"),
            ("multiline.added.md", "First.\nSecond.\n", "one nonempty line"),
            ("blank-line.added.md", "First.\n\n", "one nonempty line"),
            ("missing-group.md", "Missing group.", "Invalid changelog fragment"),
            ("nested.fixed.md", "- A list item.", "without a list marker"),
            ("numbered.fixed.md", "1. A list item.", "without a list marker"),
        ):
            with self.subTest(name=name):
                invalid = self.fragments / name
                invalid.write_text(text, encoding="utf-8", newline="\n")
                collected = self.run_changelog()
                self.assertEqual(collected.returncode, 1)
                self.assertIn(error, collected.stderr)
                self.assertEqual(self.changelog.read_text(encoding="utf-8"), CHANGELOG)
                self.assertTrue(good.is_file())
                self.assertTrue(invalid.is_file())
                invalid.unlink()

    def test_collection_needs_upgrade_notes_and_the_preview_only_warns(self):
        fragment = self.fragments / "auth.fixed.md"
        fragment.write_text("Fix sign-in.\n", encoding="utf-8", newline="\n")
        preview = self.run_changelog("--dry-run")
        self.assertEqual((preview.returncode, preview.stdout), (0, "## Unreleased\n\n### Fixed\n\n- Fix sign-in.\n"))
        self.assertIn("Warning: No upgrade notes. Add docs/changes/<slug>.upgrade.md", preview.stderr)
        collected = self.run_changelog()
        self.assertEqual((collected.returncode, collected.stdout), (1, ""))
        self.assertIn("No upgrade notes. Add docs/changes/<slug>.upgrade.md", collected.stderr)
        self.assertEqual(self.changelog.read_text(encoding="utf-8"), CHANGELOG)
        self.assertTrue(fragment.is_file())

    def test_a_release_can_consist_of_upgrade_notes_only(self):
        (self.fragments / "none.upgrade.md").write_text(NO_UPGRADE + "\n", encoding="utf-8", newline="\n")
        collected = self.run_changelog()
        self.assertEqual(collected.returncode, 0, collected.stderr)
        self.assertEqual(
            release_notes.release_notes(self.changelog.read_text(encoding="utf-8"), "0.3.0", REPO, AFTER),
            f"### Upgrade notes\n\n- {NO_UPGRADE}\n\n[Full changelog]({TREE}/{AFTER}/CHANGELOG.md#030)\n",
        )

    def test_refuses_to_overwrite_a_version_or_cut_an_empty_release(self):
        self.assertIn("No changelog fragments", self.run_changelog().stderr)
        previous = CHANGELOG.replace("## 0.2.10", "## 0.3.0")
        self.changelog.write_text(previous, encoding="utf-8", newline="\n")
        fragment = self.fragments / "auth.fixed.md"
        fragment.write_text("Fix sign-in.", encoding="utf-8", newline="\n")
        self.assertIn("already has a section", self.run_changelog().stderr)
        self.assertEqual(self.changelog.read_text(encoding="utf-8"), previous)
        self.assertTrue(fragment.is_file())


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.plan = root / "plan.json"
        self.output = root / "output"
        self.assets = root / "assets"
        self.assets.mkdir()
        self.names = sorted(asset_catalog.asset_names("0.2.1"))
        for name in self.names:
            (self.assets / name).write_bytes(name.encode())
        self.write_sums(self.names)
        self.sdist = self.assets / "agent_subprocess-0.2.1.tar.gz"
        environment = {
            "GITHUB_EVENT_NAME": "pull_request_review",
            "GITHUB_SHA": BEFORE,
            "GITHUB_REPOSITORY": REPO,
        }
        self.enterContext(patch.dict(os.environ, environment))
        self.git_output = {
            ("rev-parse", "HEAD"): AFTER,
            ("show", f"{AFTER}:CHANGELOG.md"): CHANGELOG,
            ("ls-tree", "-r", "-z", AFTER, "--", "docs/changes", "changes"): "",
        }
        self.set_version(AFTER, "0.2.1")
        self.published_tags = ["v0.2.0"]
        self.git = self.enterContext(patch.object(release_git, "git", self.read_git))
        self.target = None
        # GitHub's readers may not list a tag right after it was created.
        self.lists_new_tags = True
        self.tag_reply = None
        # The fake repository: its releases and their assets by name.
        self.releases = []
        self.attached = {}
        self.upload_limit = None
        self.github = self.enterContext(
            patch.object(github_release, "github", side_effect=self.gh)
        )

    def write_sums(self, names):
        sums = "".join(
            f"{hashlib.sha256((self.assets / name).read_bytes()).hexdigest()}  {name}\n"
            for name in names
        )
        (self.assets / "SHA256SUMS").write_text(sums, encoding="utf-8", newline="\n")

    def attach(self, name, data=None, state="uploaded"):
        """Put an asset on the fake release, by default the local bytes."""
        if data is None:
            data = (self.assets / name).read_bytes()
        self.attached[name] = {
            "id": len(self.attached) + 100,
            "name": name,
            "state": state,
            "digest": None
            if state != "uploaded"
            else "sha256:" + hashlib.sha256(data).hexdigest(),
        }

    def existing(self, draft, **changes):
        """Add a release as the workflow would have left it."""
        self.target = {"type": "commit", "sha": AFTER}
        entry = {
            "id": 7,
            "draft": draft,
            "name": TAG,
            "body": github_release.draft_body(NOTES, AFTER),
            "author": "github-actions[bot]",
            **changes,
        }
        self.releases.append(entry)
        return entry

    def publish(self):
        github_release.prepare(self.plan, self.output, main_sha=AFTER)
        with redirect_stdout(io.StringIO()):
            github_release.publish(self.plan, self.assets, main_sha=AFTER)

    def commands(self):
        """The writing GitHub calls, in order."""
        found = []
        for args, _ in self.github.call_args_list:
            if args[:2] == ("release", "upload"):
                found.append("upload")
            elif args[:2] == ("api", "--method"):
                found.append(f"{args[2]} {args[3].removeprefix(f'repos/{REPO}/')}")
        return found

    def assert_complete_and_public(self):
        self.assertEqual([entry["draft"] for entry in self.releases], [False])
        self.assertEqual(set(self.attached), {*self.names, "SHA256SUMS"})
        for name, asset in self.attached.items():
            data = (self.assets / name).read_bytes()
            self.assertEqual(asset["digest"], "sha256:" + hashlib.sha256(data).hexdigest())

    def set_version(self, revision, version, path=NEW_METADATA, metadata=None):
        """Lay out the package metadata of `revision` at `path` only."""
        for candidate in (NEW_METADATA, OLD_METADATA):
            self.git_output["ls-tree", "--full-tree", "--name-only", revision, "--", candidate] = (
                candidate if candidate == path else ""
            )
        self.git_output["show", f"{revision}:{path}"] = (
            metadata or f'[project]\nversion="{version}"'
        )

    def read_git(self, *args):
        if args not in self.git_output:
            raise subprocess.CalledProcessError(1, ["git", *args])
        return self.git_output[args]

    def gh(self, *args, stdin=None):
        if args == ("api", f"repos/{REPO}/git/matching-refs/tags/{TAG}"):
            refs = [
                {
                    "ref": f"refs/tags/{TAG}0",
                    "object": {"type": "commit", "sha": BEFORE},
                }
            ]
            if self.target is not None and self.lists_new_tags:
                refs.append({"ref": f"refs/tags/{TAG}", "object": self.target})
            return json.dumps(refs)
        if args == ("api", f"repos/{REPO}/git/tags/{BEFORE}"):
            return json.dumps({"object": {"type": "commit", "sha": AFTER}})
        if args == (
            "api", f"repos/{REPO}/releases?per_page=100", "--paginate", "--jq",
            '.[] | select(.draft == false) | .tag_name',
        ):
            return "\n".join(self.published_tags + [TAG for row in self.releases if not row["draft"]])
        if args[:3] == ("api", f"repos/{REPO}/releases?per_page=100", "--paginate"):
            self.assertIn(f'.tag_name == "{TAG}"', args[4])
            # Like gh, keep non-ASCII separators literal in the JSON.
            return "\n".join(
                json.dumps(entry, ensure_ascii=False) for entry in self.releases
            )
        if args[:4] == ("api", "--method", "POST", f"repos/{REPO}/git/refs"):
            self.assertEqual(json.loads(stdin), {"ref": f"refs/tags/{TAG}", "sha": AFTER})
            self.assertIsNone(self.target)
            if self.tag_reply is not None:
                return self.tag_reply
            self.target = {"type": "commit", "sha": AFTER}
            return json.dumps({"ref": f"refs/tags/{TAG}", "object": self.target})
        if args[:4] == ("api", "--method", "POST", f"repos/{REPO}/releases"):
            fields = json.loads(stdin)
            self.assertEqual(
                fields,
                {
                    "tag_name": TAG,
                    "target_commitish": AFTER,
                    "name": TAG,
                    "body": github_release.draft_body(NOTES, AFTER),
                    "draft": True,
                },
            )
            self.assertEqual(self.target["sha"], AFTER)
            return json.dumps(self.existing(draft=True))
        if args[:4] == ("api", "--method", "PATCH", f"repos/{REPO}/releases/7"):
            fields = {"tag_name": TAG, "target_commitish": AFTER, "body": NOTES, "draft": False}
            self.assertEqual(json.loads(stdin), fields)
            self.releases[0].update(fields)
            return json.dumps({"html_url": "https://example.com/release"})
        if args[:3] == ("api", "--method", "DELETE"):
            asset_id = int(args[3].removeprefix(f"repos/{REPO}/releases/assets/"))
            (name,) = [n for n, a in self.attached.items() if a["id"] == asset_id]
            del self.attached[name]
            return ""
        if args[:2] == ("api", f"repos/{REPO}/releases/7/assets?per_page=100"):
            return "\n".join(map(json.dumps, self.attached.values()))
        if args[:5] == ("release", "upload", TAG, "--repo", REPO):
            for index, path in enumerate(map(Path, args[5:])):
                self.assertNotIn(path.name, self.attached, "assets are never replaced")
                if index == self.upload_limit:
                    # The runner dies mid-upload and leaves an empty asset.
                    self.upload_limit = None
                    self.attach(path.name, state="starter")
                    raise subprocess.CalledProcessError(1, ["gh", *args])
                self.attach(path.name)
            return ""
        self.fail(f"Unexpected GitHub command: {args}")

    def test_entrypoint_prepares_the_exact_tag_and_notes(self):
        args = [
            str(SCRIPT),
            "prepare",
            "--plan",
            str(self.plan),
            "--output",
            str(self.output),
            "--main-sha",
            AFTER,
        ]
        with patch.object(sys, "argv", args):
            self.assertEqual(release.main(), 0)
        self.assertEqual(self.output.read_text(encoding="utf-8"), f"publish=true\nsha={AFTER}\n")
        self.assertEqual(
            json.loads(self.plan.read_text(encoding="utf-8")),
            {"tag": TAG, "commit": AFTER, "notes": NOTES},
        )
        self.assertEqual(self.commands(), [])

    def test_already_published_version_skips_the_changelog(self):
        self.set_version(AFTER, "0.2.0")
        del self.git_output["show", f"{AFTER}:CHANGELOG.md"]
        github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.assertFalse(self.plan.exists())
        self.assertEqual(self.output.read_text(encoding="utf-8"), "publish=false\n")
        self.assertEqual(self.commands(), [])

    def test_missing_sdk_metadata_fails(self):
        del self.git_output["show", f"{AFTER}:{NEW_METADATA}"]
        self.set_version(AFTER, "0.2.1", OLD_METADATA)
        with self.assertRaises(subprocess.CalledProcessError):
            github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.github.assert_not_called()

    def test_malformed_new_metadata_does_not_fall_back(self):
        self.set_version(AFTER, "", metadata="[project\nversion=")
        # A valid root file at the same revision must stay unread.
        self.git_output["ls-tree", "--full-tree", "--name-only", AFTER, "--", OLD_METADATA] = OLD_METADATA
        self.git_output["show", f"{AFTER}:{OLD_METADATA}"] = '[project]\nversion="0.2.1"'
        with self.assertRaises(ValueError):
            github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.assertFalse(self.plan.exists())

    def test_invalid_versions_fail(self):
        for version in ("0.2.1-rc1", "00.2.1"):
            with self.subTest(version=version):
                self.set_version(AFTER, version)
                with self.assertRaisesRegex(ValueError, "version"):
                    github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.assertFalse(self.plan.exists())
        self.github.assert_not_called()

    def test_missing_empty_or_duplicate_changelog_entries_fail(self):
        for changelog in (
            "## 0.2.10\n\nOther notes",
            "## 0.2.1",
            CHANGELOG + "\n\n## 0.2.1",
        ):
            with self.subTest(changelog=changelog):
                self.git_output["show", f"{AFTER}:CHANGELOG.md"] = changelog
                with self.assertRaisesRegex(ValueError, "exactly one nonempty"):
                    github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.assertFalse(self.plan.exists())
        self.assertEqual(self.commands(), [])

    def test_unpublished_downgrade_is_rejected(self):
        self.published_tags = ["v0.1.0", "v0.2.10", "v0.2.0"]
        self.set_version(AFTER, "0.2.9")
        with self.assertRaisesRegex(ValueError, "below published version 0.2.10"):
            github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.assertFalse(self.plan.exists())
        self.assertEqual(self.commands(), [])

    def test_untrusted_events_and_mismatched_checkouts_fail(self):
        with patch.dict(os.environ, GITHUB_EVENT_NAME="pull_request"):
            with self.assertRaisesRegex(ValueError, "requires a Release workflow event"):
                github_release.prepare(self.plan, self.output, main_sha=AFTER)
        for sha in (None, BEFORE, "HEAD"):
            with self.subTest(sha=sha):
                with self.assertRaisesRegex(ValueError, "pinned main commit"):
                    github_release.prepare(self.plan, self.output, main_sha=sha)
        self.assertFalse(self.plan.exists())
        self.github.assert_not_called()

    def test_publish_uploads_to_a_draft_before_it_goes_public(self):
        self.publish()
        self.assertEqual(
            self.commands(),
            ["POST git/refs", "POST releases", "upload", "PATCH releases/7"],
        )
        self.assert_complete_and_public()

    def test_publish_reuses_a_matching_tag(self):
        self.target = {"type": "commit", "sha": AFTER}
        self.publish()
        self.assertEqual(
            self.commands(), ["POST releases", "upload", "PATCH releases/7"]
        )

    def test_publish_does_not_wait_for_a_new_tag_to_be_listed(self):
        self.lists_new_tags = False
        self.publish()
        self.assert_complete_and_public()

    def test_a_tag_created_elsewhere_stops_the_release_at_once(self):
        for ref, kind, sha in (
            (f"refs/tags/{TAG}", "commit", BEFORE),
            (f"refs/tags/{TAG}", "tag", AFTER),
            (f"refs/tags/{TAG}0", "commit", AFTER),
        ):
            with self.subTest(ref=ref, kind=kind, sha=sha):
                self.github.reset_mock()
                self.tag_reply = json.dumps(
                    {"ref": ref, "object": {"type": kind, "sha": sha}}
                )
                with self.assertRaisesRegex(ValueError, "pinned commit"):
                    self.publish()
                self.assertEqual(self.commands(), ["POST git/refs"])

    def test_an_answer_without_the_new_tag_stops_the_release(self):
        for reply, error in (("", ValueError), ("{}", KeyError)):
            with self.subTest(reply=reply):
                self.github.reset_mock()
                self.tag_reply = reply
                with self.assertRaises(error):
                    self.publish()
                self.assertEqual(self.commands(), ["POST git/refs"])

    def test_a_tag_that_moves_while_releases_are_listed_stops_the_release(self):
        for moved in ({"type": "commit", "sha": BEFORE}, None):
            with self.subTest(moved=moved):
                self.target = {"type": "commit", "sha": AFTER}

                def move(*args, stdin=None):
                    if args[1].endswith("/releases?per_page=100") and ".tag_name ==" in args[-1]:
                        self.target = moved
                    return self.gh(*args, stdin=stdin)

                self.github.side_effect = move
                with self.assertRaisesRegex(ValueError, "pinned commit"):
                    self.publish()
                self.assertEqual(self.commands(), [])

    def test_a_tag_another_writer_creates_first_stops_the_release(self):
        def lose_the_race(*args, stdin=None):
            if args[:4] == ("api", "--method", "POST", f"repos/{REPO}/git/refs"):
                self.target = {"type": "commit", "sha": BEFORE}
                raise subprocess.CalledProcessError(1, ["gh", *args])
            return self.gh(*args, stdin=stdin)

        self.github.side_effect = lose_the_race
        with self.assertRaises(subprocess.CalledProcessError):
            self.publish()
        self.assertEqual(self.commands(), ["POST git/refs"])

    def test_an_annotated_tag_can_point_to_a_resumable_draft(self):
        self.existing(draft=True)
        self.target = {"type": "tag", "sha": BEFORE}
        for name in (*self.names, "SHA256SUMS"):
            self.attach(name)
        self.publish()
        self.assertEqual(self.commands(), ["PATCH releases/7"])
        self.assertIn(
            call("api", f"repos/{REPO}/git/tags/{BEFORE}"), self.github.call_args_list
        )

    def test_publish_rejects_conflicting_and_foreign_releases(self):
        self.target = {"type": "commit", "sha": BEFORE}
        with self.assertRaisesRegex(ValueError, "different commit"):
            self.publish()
        for changes in (
            {"author": "someone"},
            {"name": "other"},
            {"body": "Other notes"},
        ):
            with self.subTest(changes=changes):
                self.releases.clear()
                self.existing(draft=True, **changes)
                with self.assertRaisesRegex(ValueError, "not created by this workflow"):
                    self.publish()
        self.releases.clear()
        self.existing(draft=True)
        self.existing(draft=True)
        with self.assertRaisesRegex(ValueError, "Several releases"):
            self.publish()
        self.assertEqual(self.commands(), [])

    def test_a_draft_of_another_commit_triggers_no_writes(self):
        for target in (None, {"type": "commit", "sha": AFTER}):
            with self.subTest(target=target):
                self.releases.clear()
                self.existing(draft=True, body=github_release.draft_body(NOTES, BEFORE))
                self.target = target
                with self.assertRaisesRegex(ValueError, r"Recover a failed release.*docs/maintain/release-recovery\.md"):
                    self.publish()
                self.assertEqual(self.commands(), [])
        # Even this commit's draft is not resumed once its tag is gone.
        self.releases.clear()
        self.existing(draft=True)
        self.target = None
        with self.assertRaisesRegex(ValueError, "without its tag"):
            self.publish()
        self.assertEqual(self.commands(), [])

    def test_json_lines_split_only_on_newlines(self):
        records = [{"body": "a\x85b\u2028c"}, {"body": "d"}]
        output = "\n".join(json.dumps(r, ensure_ascii=False) for r in records)
        self.assertEqual(github_release.json_lines(output), records)
        self.assertEqual(github_release.json_lines(""), [])

    def test_interrupted_upload_is_resumed_from_its_draft(self):
        self.upload_limit = 3
        with self.assertRaises(subprocess.CalledProcessError):
            self.publish()
        self.assertEqual([entry["draft"] for entry in self.releases], [True])
        self.assertEqual(len(self.attached), 4)
        self.github.reset_mock()
        self.publish()
        unfinished = [c for c in self.commands() if c.startswith("DELETE")]
        self.assertEqual(len(unfinished), 1)
        self.assertEqual(self.commands()[1:], ["upload", "PATCH releases/7"])
        self.assert_complete_and_public()

    def test_conflicting_bytes_stop_before_any_write(self):
        self.existing(draft=True)
        self.attach(self.names[0])
        self.attach("SHA256SUMS", data=b"sums of another build")
        with self.assertRaisesRegex(ValueError, "differs from this build"):
            self.publish()
        self.assertEqual(self.commands(), [])
        self.attached.clear()
        self.attach("stray.whl", data=b"stray")
        with self.assertRaisesRegex(ValueError, "unexpected asset"):
            self.publish()
        self.assertEqual(self.commands(), [])

    def test_published_release_with_an_unfinished_upload_is_left_alone(self):
        github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.existing(draft=False)
        self.attach(self.names[0], state="starter")
        github_release.publish(self.plan, self.assets, main_sha=AFTER)
        self.assertEqual(self.commands(), [])

    def test_release_stays_a_draft_when_the_remote_set_is_incomplete(self):
        fake = self.gh

        def lose_uploads(*args, stdin=None):
            if args[:2] == ("release", "upload"):
                return ""
            return fake(*args, stdin=stdin)

        self.github.side_effect = lose_uploads
        with self.assertRaisesRegex(ValueError, "still incomplete"):
            self.publish()
        self.assertNotIn("PATCH releases/7", self.commands())

    def test_publish_rejects_a_changed_plan(self):
        github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.plan.write_text(
            json.dumps({"tag": TAG, "commit": AFTER, "notes": "Other notes"}),
            encoding="utf-8",
            newline="\n",
        )
        with self.assertRaisesRegex(ValueError, "pinned metadata"):
            github_release.publish(self.plan, self.assets, main_sha=AFTER)
        self.assertEqual(self.commands(), [])

    def test_rerun_uploads_only_the_missing_assets(self):
        self.existing(draft=True)
        self.attach("SHA256SUMS")
        self.publish()
        self.assertEqual(self.commands(), ["upload", "PATCH releases/7"])
        self.assert_complete_and_public()

    def test_assets_must_match_their_checksums(self):
        github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.sdist.write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "does not match"):
            github_release.publish(self.plan, self.assets, main_sha=AFTER)
        (self.assets / "extra.whl").write_bytes(b"extra")
        with self.assertRaisesRegex(ValueError, "release set"):
            github_release.publish(self.plan, self.assets, main_sha=AFTER)
        self.assertEqual(self.commands(), [])

    def test_a_consistent_but_incomplete_asset_set_is_rejected(self):
        github_release.prepare(self.plan, self.output, main_sha=AFTER)
        for name in self.names:
            if name != self.sdist.name:
                (self.assets / name).unlink()
        self.write_sums([self.sdist.name])
        with self.assertRaisesRegex(ValueError, "release set"):
            github_release.publish(self.plan, self.assets, main_sha=AFTER)
        self.assertEqual(self.commands(), [])

    def test_manual_runs_rehearse_the_checkout_without_credentials(self):
        os.environ["GITHUB_EVENT_NAME"] = "workflow_dispatch"
        self.set_version("HEAD", "0.2.1")
        self.git_output["show", "HEAD:CHANGELOG.md"] = CHANGELOG
        with self.assertRaisesRegex(ValueError, "dry runs"):
            github_release.prepare(self.plan, self.output, main_sha=AFTER)
        github_release.prepare(self.plan, self.output, dry_run=True)
        self.assertEqual(
            json.loads(self.plan.read_text(encoding="utf-8")),
            {"tag": TAG, "commit": AFTER, "notes": NOTES},
        )
        output = io.StringIO()
        with redirect_stdout(output):
            github_release.publish(self.plan, self.assets, dry_run=True)
        self.assertIn("SHA256SUMS", output.getvalue())
        self.assertTrue(output.getvalue().endswith(NOTES))
        with self.assertRaisesRegex(ValueError, "dry runs"):
            github_release.publish(self.plan, self.assets, main_sha=AFTER)
        self.github.assert_not_called()

    def test_only_a_main_release_dispatch_can_reconcile(self):
        for workflow, ref in (("Publish release", "main"), ("Release", "dev"), ("Release", "main")):
            with self.subTest(workflow=workflow, ref=ref), patch.dict(
                os.environ, GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_WORKFLOW=workflow,
                GITHUB_REF=f"refs/heads/{ref}",
            ):
                if (workflow, ref) == ("Release", "main"):
                    metadata = github_release.current_metadata(False, AFTER)
                    self.assertEqual(metadata["commit"], AFTER)
                else:
                    with self.assertRaisesRegex(ValueError, "dry runs"):
                        github_release.current_metadata(False, AFTER)

    def test_rehearsal_falls_back_to_unreleased_notes(self):
        os.environ["GITHUB_EVENT_NAME"] = "workflow_dispatch"
        self.set_version("HEAD", "0.2.2")
        self.git_output["show", "HEAD:CHANGELOG.md"] = CHANGELOG.replace(
            "## 0.2.10", "## Unreleased\n\n- Next.\n\n## 0.2.10"
        )
        github_release.prepare(self.plan, self.output, dry_run=True)
        plan = json.loads(self.plan.read_text(encoding="utf-8"))
        self.assertEqual(plan["tag"], "v0.2.2")
        self.assertEqual(
            plan["notes"],
            f"### Changed\n\n- Next.\n\n[Full changelog]({TREE}/{AFTER}/CHANGELOG.md#unreleased)\n",
        )

    def test_a_version_neutral_main_tip_publishes_once_after_a_dropped_bump(self):
        # The workflow selects the latest main tip after the bump event was
        # displaced. GITHUB_SHA still refers to an unrelated review event.
        self.publish()
        self.assert_complete_and_public()
        self.github.reset_mock()
        github_release.prepare(self.plan, self.output, main_sha=AFTER)
        self.assertTrue(self.output.read_text(encoding="utf-8").endswith("publish=false\n"))
        github_release.publish(self.plan, self.assets, main_sha=AFTER)
        self.assertEqual(self.commands(), [])


# Host Git settings such as commit signing or hooks must not reach the fixture.
ISOLATED_GIT = {
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
}


class RevisionVersionTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.enterContext(patch.dict(os.environ, ISOLATED_GIT))
        self.git("init", "-q", "--template=")

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
            cwd=self.root,
            encoding="utf-8",
        ).strip()

    def commit(self, path, text):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text, "utf-8", newline="\n")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", path)

    def release_cli(self, *args):
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args], cwd=self.root, capture_output=True,
            encoding="utf-8",
        )

    def changelog_check(self, base, head, source, *, target="main", branch="release/0.3.0"):
        return self.release_cli(
            "check-changelog", "--base", base, "--head", head, "--release-source", source,
            "--base-branch", target, "--head-branch", branch,
        )

    def test_rehearsal_prefers_pending_fragments_before_and_after_a_bump(self):
        self.commit("CHANGELOG.md", CHANGELOG)
        self.commit("docs/changes/412.fixed.md", 'Fixed [start](docs/start.md "Start. Here").\n')
        for version in ("0.2.1", "0.3.0"):
            self.commit(NEW_METADATA, f'[project]\nversion="{version}"\n')
            result = self.release_cli("prepare", "--dry-run", "--plan", "plan", "--output", "output")
            self.assertEqual(result.returncode, 0, result.stderr)
            plan = json.loads((self.root / "plan").read_text(encoding="utf-8"))
            self.assertEqual(plan["tag"], f"v{version}")
            self.assertIn(f'/blob/{plan["commit"]}/docs/start.md "Start. Here"', plan["notes"])
            self.assertNotIn("Full changelog", plan["notes"])

    def test_the_same_fragment_name_in_both_folders_is_refused(self):
        self.commit("CHANGELOG.md", CHANGELOG)
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        base = self.git("rev-parse", "HEAD")
        self.commit("changes/412.fixed.md", "Fix one issue.\n")
        self.commit("docs/changes/412.fixed.md", "Fix another issue.\n")
        head = self.git("rev-parse", "HEAD")
        result = self.changelog_check(base, head, head, target="dev", branch="fix/x")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Changelog fragment 412.fixed.md exists in both folders.", result.stderr)

    def test_a_file_or_symlink_in_place_of_a_fragment_folder_is_refused(self):
        self.commit("CHANGELOG.md", CHANGELOG)
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        base = self.git("rev-parse", "HEAD")
        blob = self.git("hash-object", "-w", "CHANGELOG.md")
        for folder in ("docs/changes", "changes"):
            for mode in ("100644", "120000"):
                with self.subTest(folder=folder, mode=mode):
                    self.git("reset", "-q", "--hard", base)
                    # Through the index, so that Windows needs no symlink rights.
                    self.git("update-index", "--add", "--cacheinfo", f"{mode},{blob},{folder}")
                    self.git("commit", "-q", "-m", folder)
                    head = self.git("rev-parse", "HEAD")
                    result = self.changelog_check(base, head, head, target="dev", branch="fix/x")
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(f"Invalid changelog fragment: {folder}.", result.stderr)

    def test_ci_requires_exact_release_collection_and_prevents_regular_deletions(self):
        self.commit("CHANGELOG.md", CHANGELOG)
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        main = self.git("rev-parse", "HEAD")
        path = "docs/changes/412.fixed.md"
        self.commit("docs/changes/none.upgrade.md", NO_UPGRADE + "\n")
        self.commit(path, "Fix the issue.\n")
        dev = self.git("rev-parse", "HEAD")
        self.assertEqual(self.changelog_check(main, dev, dev, target="dev", branch="fix/sign-in").returncode, 0)
        self.git("rm", path)
        self.git("commit", "-qm", "regular deletion")
        result = self.changelog_check(dev, "HEAD", dev, target="dev", branch="fix/sign-in")
        self.assertIn("Only a release can remove fragments", result.stderr)
        self.git("checkout", "--detach", dev)
        self.commit(NEW_METADATA, '[project]\nversion="0.3.0"\n')
        self.assertIn("still has changelog fragments", self.changelog_check(main, "HEAD", dev).stderr)
        collected = self.release_cli("changelog")
        self.assertEqual(collected.returncode, 0, collected.stderr)
        # A locale-dependent read would corrupt the "Café" in release history.
        with patch("io.text_encoding", side_effect=lambda encoding, *_: encoding or "cp1252"):
            generated = (self.root / "CHANGELOG.md").read_text(encoding="utf-8")
        self.commit("CHANGELOG.md", generated.replace("Fix the issue.", "Handwritten."))
        self.assertIn("must collect every source fragment", self.changelog_check(main, "HEAD", dev).stderr)
        self.commit("CHANGELOG.md", generated)
        result = self.changelog_check(main, "HEAD", dev)
        self.assertEqual(result.returncode, 0, result.stderr)
        for target, branch in (("dev", "release/0.3.0"), ("main", "fix/sign-in")):
            with self.subTest(target=target, branch=branch):
                result = self.changelog_check(main, "HEAD", dev, target=target, branch=branch)
                self.assertEqual(result.returncode, 1)
                self.assertIn("Only a release/* branch targeting main", result.stderr)

    def test_collection_and_guard_accept_crlf_changelogs(self):
        self.git("config", "core.autocrlf", "false")
        self.commit("CHANGELOG.md", CHANGELOG.replace("\n", "\r\n"))
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        main = self.git("rev-parse", "HEAD")
        self.commit("docs/changes/none.upgrade.md", NO_UPGRADE + "\r\n")
        self.commit("docs/changes/412.fixed.md", "Fix the issue.\r\n")
        dev = self.git("rev-parse", "HEAD")
        self.commit(NEW_METADATA, '[project]\nversion="0.3.0"\n')

        collected = self.release_cli("changelog")
        self.assertEqual(collected.returncode, 0, collected.stderr)
        generated = (self.root / "CHANGELOG.md").read_bytes()
        self.assertNotIn(b"\r\n", generated)
        self.assertTrue(generated.endswith(CHANGELOG.split("\n\n", 1)[1].encode("utf-8")))
        for newline in ("\n", "\r\n"):
            with self.subTest(newline=newline):
                self.commit("CHANGELOG.md", generated.decode("utf-8").replace("\n", newline))
                result = self.changelog_check(main, "HEAD", dev)
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_version_neutral_ci_requires_byte_identical_changelog_apart_from_crlf(self):
        self.git("config", "core.autocrlf", "false")
        self.commit("CHANGELOG.md", CHANGELOG)
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        base = self.git("rev-parse", "HEAD")

        self.commit("docs/changes/412.fixed.md", "Fix the issue.\n")
        result = self.changelog_check(base, "HEAD", base, target="dev", branch="fix/changelog")
        self.assertEqual(result.returncode, 0, result.stderr)

        crlf = CHANGELOG.replace("\n", "\r\n")
        self.commit("CHANGELOG.md", crlf)
        committed = subprocess.check_output(["git", "show", "HEAD:CHANGELOG.md"], cwd=self.root)
        self.assertEqual(committed, crlf.encode("utf-8"))
        result = self.changelog_check(base, "HEAD", base, target="dev", branch="fix/changelog")
        self.assertEqual(result.returncode, 0, result.stderr)

        for invalid in (
            CHANGELOG.replace("# Changelog", "# Project changelog"),
            CHANGELOG.replace("# Changelog\n", "# Changelog\n\n<!-- Note -->"),
            CHANGELOG.replace("Older notes", "Older notes "),
            CHANGELOG.removesuffix("\n"),
        ):
            with self.subTest(invalid=invalid):
                self.commit("CHANGELOG.md", invalid)
                result = self.changelog_check(base, "HEAD", base, target="dev", branch="fix/changelog")
                self.assertEqual(result.returncode, 1)
                self.assertIn("Keep CHANGELOG.md byte-identical", result.stderr)

    def test_a_version_bump_without_upgrade_notes_fails_the_release_checks(self):
        self.commit("CHANGELOG.md", CHANGELOG)
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        main = self.git("rev-parse", "HEAD")
        self.commit("docs/changes/412.fixed.md", "Fix the issue.\n")
        dev = self.git("rev-parse", "HEAD")
        self.git("rm", "-q", "docs/changes/412.fixed.md")
        section = f"## 0.3.0\n\n{release_notes.FRAGMENT_MARKER}\n\n### Fixed\n\n- Fix the issue.\n\n"
        self.commit("CHANGELOG.md", CHANGELOG.replace("## 0.2.10", section + "## 0.2.10"))
        self.commit(NEW_METADATA, '[project]\nversion="0.3.0"\n')
        result = self.changelog_check(main, "HEAD", dev)
        self.assertEqual(result.returncode, 1)
        self.assertIn("No upgrade notes. Add docs/changes/<slug>.upgrade.md", result.stderr)

    def test_released_sections_can_only_gain_missing_upgrade_notes(self):
        self.commit("CHANGELOG.md", CHANGELOG)
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        main = self.git("rev-parse", "HEAD")
        added = CHANGELOG.replace("### Added\n", UPGRADE_GROUP + "### Added\n")

        def check(text, base):
            self.git("checkout", "-q", "--detach", base)
            self.commit("CHANGELOG.md", text)
            return self.changelog_check(base, "HEAD", base, target="dev", branch="docs/upgrade-notes")

        for text in (added, added.replace("\n", "\r\n")):
            accepted = check(text, main)
            self.assertEqual(accepted.returncode, 0, accepted.stderr)
        for name, text in (
            ("another change", added.replace("Older notes", "Old notes")),
            ("not first", CHANGELOG.replace("changelog.\n\n", "changelog.\n\n" + UPGRADE_GROUP)),
            ("empty", CHANGELOG.replace("### Added\n", "### Upgrade notes\n\n### Added\n")),
            ("prose", added.replace("- Catch", "Catch")),
            ("twice", CHANGELOG.replace("### Added\n", UPGRADE_GROUP * 2 + "### Added\n")),
            ("another group", CHANGELOG.replace("### Added\n", "### Fixed\n\n- New.\n\n### Added\n")),
            ("new section", CHANGELOG.replace("## 0.2.10", f"## 0.2.11\n\n{UPGRADE_GROUP}## 0.2.10")),
        ):
            with self.subTest(name=name):
                self.assertIn("Keep CHANGELOG.md byte-identical", check(text, main).stderr)

        self.git("checkout", "-q", "--detach", main)
        self.commit("CHANGELOG.md", added)
        dev = self.git("rev-parse", "HEAD")
        for name, text in (
            ("changed", added.replace("Catch", "Ignore")),
            ("removed", CHANGELOG),
            ("extended", added.replace("- Catch", "- Read this.\n- Catch")),
            ("second group", CHANGELOG.replace("### Added\n", UPGRADE_GROUP * 2 + "### Added\n")),
        ):
            with self.subTest(name=name):
                self.assertIn("Keep CHANGELOG.md byte-identical", check(text, dev).stderr)

        # Main gets the section with the next release.
        self.git("checkout", "-q", "--detach", dev)
        self.commit("docs/changes/none.upgrade.md", NO_UPGRADE + "\n")
        source = self.git("rev-parse", "HEAD")
        self.commit(NEW_METADATA, '[project]\nversion="0.3.0"\n')
        collected = self.release_cli("changelog")
        self.assertEqual(collected.returncode, 0, collected.stderr)
        self.git("add", "-A")
        self.git("commit", "-qm", "collect")
        result = self.changelog_check(main, "HEAD", source)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(UPGRADE_GROUP, (self.root / "CHANGELOG.md").read_text(encoding="utf-8"))

    def test_reads_both_layouts_from_a_subdirectory(self):
        middle = "sdks/python/pyproject.toml"
        self.commit(OLD_METADATA, '[project]\nversion="0.1.9"\n')
        (self.root / OLD_METADATA).unlink()
        self.commit(middle, '[project]\nversion="0.2.0"\n')
        (self.root / middle).unlink()
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        (self.root / "core").mkdir()
        previous = os.getcwd()
        os.chdir(self.root / "core")
        try:
            self.assertEqual(release_git.revision_version("HEAD"), "0.2.1")
            self.assertEqual(release_git.revision_version("HEAD~1"), "0.2.0")
            self.assertEqual(release_git.revision_version("HEAD~2"), "0.1.9")
        finally:
            os.chdir(previous)

    def test_catch_up_uses_the_first_parent_tip_after_a_version_neutral_commit(self):
        (self.root / "CHANGELOG.md").write_text(CHANGELOG, encoding="utf-8", newline="\n")
        self.commit(NEW_METADATA, '[project]\nversion="0.2.0"\n')
        self.commit(NEW_METADATA, '[project]\nversion="0.2.1"\n')
        bump = self.git("rev-parse", "HEAD")
        self.commit("README.md", "Version-neutral update.")
        tip = self.git("rev-list", "--first-parent", "-1", "HEAD")
        self.assertNotEqual(bump, tip)
        with patch.object(release_git, "git", self.git), patch.object(
            github_release, "github", side_effect=["v0.2.0", "v0.2.0\nv0.2.1"]
        ):
            self.assertEqual(
                github_release.release_metadata(tip, REPO),
                {
                    "tag": TAG,
                    "commit": tip,
                    "notes": f"{SHORT_NOTES}\n[Full changelog]({TREE}/{tip}/CHANGELOG.md#021)\n",
                },
            )
            self.assertIsNone(github_release.release_metadata(tip, REPO))
