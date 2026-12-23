#!/usr/bin/env python3
"""Behavioral checks for check-changelog.py against a real temporary Git history.

python3 -B scripts/test-check-changelog.py
"""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

# A caller's exported GIT_DIR or GIT_WORK_TREE (a release run from an archived snapshot,
# a Git hook) would send every fixture command into the caller's repository.
for name in subprocess.run(["git", "rev-parse", "--local-env-vars"],
                           check=True, capture_output=True, text=True).stdout.split():
    os.environ.pop(name, None)

CHECKER = Path(__file__).with_name("check-changelog.py")
CARGO = '[workspace]\n\n[workspace.package]\nversion = "{}"\nedition = "2024"\n'


class ChangelogCheck(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.git("init", "-q")
        self.git("config", "user.email", "test@example.invalid")
        self.git("config", "user.name", "Test")
        self.commit("chore(release): prepare 0.1.0", version="0.1.0")
        self.commit("feat(cli): add the run command (#100-aaaa)")
        self.commit("chore(deps): bump a dependency (#101-bbbb)")
        self.commit("fix(cli)!: refuse empty prompts (#102-cccc)")
        self.commit("chore(release): prepare 0.2.0", version="0.2.0")

    def tearDown(self):
        self.temporary.cleanup()

    def git(self, *args):
        subprocess.run(["git", *args], cwd=self.root, check=True, capture_output=True)

    def commit(self, subject, version=None):
        if version:
            (self.root / "Cargo.toml").write_text(CARGO.format(version), encoding="utf-8")
            self.git("add", "Cargo.toml")
        self.git("commit", "-q", "--allow-empty", "-m", subject)

    def check(self, changelog, *args):
        (self.root / "CHANGELOG.md").write_text(changelog, encoding="utf-8")
        return subprocess.run(
            ["python3", "-B", str(CHECKER), *args, "--root", str(self.root)],
            text=True, capture_output=True,
        )

    def changelog(self, unreleased="", release="- Add `ego run`. (#100-aaaa)\n- Refuse empty prompts. (#102-cccc)\n", heading="## [0.2.0] - 2026-11-02"):
        return f"# Changelog\n\n## [Unreleased]\n\n{unreleased}\n{heading}\n\n{release}\n## [0.1.0] - 2026-11-01\n\n- First release.\n"

    def test_complete_changelog_passes_with_history(self):
        result = self.check(self.changelog(), "release", "--history")
        self.assertEqual(result.returncode, 0, result.stderr)

    # Catches: a release ships while changes still wait under Unreleased.
    def test_unreleased_entries_block_the_release(self):
        result = self.check(self.changelog(unreleased="- Pending change.\n"), "release")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Unreleased", result.stderr)

    # Catches: the Cargo version is released without its own dated, non-empty section.
    def test_missing_undated_or_empty_section_blocks_the_release(self):
        cases = {
            "missing": self.changelog(heading="## [0.1.9] - 2026-11-02"),
            "undated": self.changelog(heading="## [0.2.0]"),
            "empty": self.changelog(release="<!-- internal: #100-aaaa #102-cccc -->\n"),
        }
        for name, text in cases.items():
            with self.subTest(name):
                result = self.check(text, "release")
                self.assertNotEqual(result.returncode, 0, name)
                self.assertIn("0.2.0", result.stderr)

    # Catches: a feat or fix (including a breaking `!` one) is silently left out.
    def test_unlisted_feature_or_fix_story_blocks_the_release(self):
        result = self.check(self.changelog(release="- Add `ego run`. (#100-aaaa)\n"), "release", "--history")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("#102-cccc", result.stderr)
        self.assertNotIn("#101-bbbb", result.stderr)

    # Catches: an explicitly internal change still forces a public entry.
    def test_internal_marker_accounts_for_a_story(self):
        release = "- Add `ego run`. (#100-aaaa)\n<!-- internal: #102-cccc -->\n"
        result = self.check(self.changelog(release=release), "release", "--history")
        self.assertEqual(result.returncode, 0, result.stderr)

    # Catches: --since is ignored and earlier, already released stories are demanded.
    def test_since_moves_the_previous_release_point(self):
        since = subprocess.run(["git", "rev-parse", "HEAD~2"], cwd=self.root, check=True, capture_output=True, text=True).stdout.strip()
        release = "- Refuse empty prompts. (#102-cccc)\n"
        self.assertNotEqual(self.check(self.changelog(release=release), "release", "--history").returncode, 0)
        result = self.check(self.changelog(release=release), "release", "--history", "--since", since)
        self.assertEqual(result.returncode, 0, result.stderr)

    # Catches: a pinned release audit reading the newer working-tree changelog.
    def test_ref_reads_changelog_and_version_from_the_pinned_release(self):
        path = self.root / "CHANGELOG.md"
        path.write_text(self.changelog(), encoding="utf-8")
        self.git("add", "CHANGELOG.md")
        self.git("commit", "-qm", "docs: record the release")
        self.commit("fix(cli): change later behavior (#103-dddd)", version="0.3.0")
        result = self.check(self.changelog(unreleased="- Pending change.\n"),
                            "release", "--history", "--ref", "HEAD~1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0.2.0 is ready for release", result.stdout)

    # Catches: release notes publish the private internal marker.
    def test_extract_prints_the_section_without_internal_markers(self):
        release = "- Add `ego run`. (#100-aaaa)\n<!-- internal: #102-cccc -->\n"
        result = self.check(self.changelog(release=release), "extract", "--version", "0.2.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "- Add `ego run`. (#100-aaaa)\n")


    # Catches: the fixture commits and writes config into the caller's repository when
    # the caller exports GIT_DIR and GIT_WORK_TREE (42 commits on ego master, 2026-12-17).
    def test_fixture_leaves_the_callers_exported_repository_untouched(self):
        with tempfile.TemporaryDirectory() as directory:
            caller = Path(directory)
            subprocess.run(["git", "init", "-q"], cwd=caller, check=True)
            subprocess.run(["git", "-c", "user.name=c", "-c", "user.email=c@c", "commit", "-q",
                            "--allow-empty", "-m", "caller base"], cwd=caller, check=True)
            config = (caller / ".git" / "config").read_bytes()
            env = {**os.environ, "GIT_DIR": str(caller / ".git"), "GIT_WORK_TREE": str(caller)}
            run = subprocess.run(
                [sys.executable, "-B", str(Path(__file__).resolve()),
                 "ChangelogCheck.test_complete_changelog_passes_with_history"],
                cwd=caller, env=env, text=True, capture_output=True,
            )
            self.assertEqual(run.returncode, 0, run.stderr)
            log = subprocess.run(["git", "log", "--all", "--format=%s"], cwd=caller,
                                 check=True, capture_output=True, text=True).stdout
            self.assertEqual(log, "caller base\n")
            self.assertEqual((caller / ".git" / "config").read_bytes(), config)


if __name__ == "__main__":
    unittest.main()
