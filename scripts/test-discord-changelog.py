#!/usr/bin/env python3
"""Discord changelog messages: section bounds, reader text, the 2000-character limit, no pings.

python3 -B scripts/test-discord-changelog.py
"""

import importlib.util
import json
from pathlib import Path
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("discord_changelog", Path(__file__).with_name("discord-changelog.py"))
dc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(dc)

CHANGELOG = """# Changelog

## [Unreleased]

- unreleased entry (#1300-aaaa)

## [0.5.0] - 2026-12-05

### Fixed

- Fix one (#1240-7217).
- Fix two. (#1151-1bf7, #1152-8424)
- Fix three (#1256-d8b7, #42, thanks to @someone).
- Fix four, see the #1240-7217 entry above.

<!-- internal: #1257-b351 #1258-c0de
#1259-beef -->

## [0.4.32] - 2026-12-01

- older entry
"""


class DiscordChangelogTests(unittest.TestCase):
    def test_story_ids_and_internal_comments_are_removed(self):
        messages = dc.build_messages(CHANGELOG, "v0.5.0", "o/r")
        self.assertEqual(
            messages,
            [
                "# ego v0.5.0\n<https://github.com/o/r/releases/tag/v0.5.0>\n\n### Fixed\n\n"
                "- Fix one.\n- Fix two.\n- Fix three (#42, thanks to @someone).\n"
                "- Fix four, see the #1240-7217 entry above."
            ],
        )

    def test_missing_section_falls_back_to_the_release_link(self):
        messages = dc.build_messages(CHANGELOG, "v9.9.9", "o/r")
        self.assertEqual(len(messages), 1)
        self.assertIn("See the release notes: https://github.com/o/r/releases/tag/v9.9.9", messages[0])

    def test_long_section_keeps_every_line_in_order_under_the_limit(self):
        lines = [f"- entry {i:04d} " + "x" * 80 for i in range(300)]
        messages = dc.split_messages("\n".join(lines))
        self.assertGreater(len(messages), 10)
        self.assertTrue(all(len(m) <= 2000 for m in messages))
        self.assertEqual("\n".join(messages).splitlines(), lines)

    def test_overlong_line_is_cut_without_losing_text(self):
        line = "y" * 4500
        messages = dc.split_messages(f"head\n{line}\ntail")
        self.assertTrue(all(len(m) <= 2000 for m in messages))
        self.assertEqual("".join(messages).replace("\n", ""), f"head{line}tail")

    def test_post_disables_mentions_and_link_previews(self):
        sent = []

        class Response:
            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def urlopen(request, timeout):
            sent.append(json.loads(request.data))
            return Response()

        with patch.object(dc.urllib.request, "urlopen", urlopen):
            dc.post("https://discord.invalid/hook", "@everyone fixed")
        self.assertEqual(sent[0]["allowed_mentions"], {"parse": []})
        self.assertEqual(sent[0]["flags"], 4)


if __name__ == "__main__":
    unittest.main()
