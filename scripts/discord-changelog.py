#!/usr/bin/env python3
"""Post the CHANGELOG section of a release to a Discord channel webhook.

python3 scripts/discord-changelog.py vX.Y.Z [--changelog PATH] [--repo OWNER/NAME] [--dry-run]

The webhook URL comes from DISCORD_WEBHOOK_URL. Story IDs such as `(#1240-7217)`
and `<!-- internal: ... -->` comments are removed: they mean nothing to readers.
"""

import argparse
import json
import os
from pathlib import Path
import re
import time
import urllib.error
import urllib.request

from changelog import STORY_ID, section_body, without_internal_comments


# Discord rejects message content above 2000 characters.
MAX_CHARS = 2000
# Discord sets SUPPRESS_EMBEDS with bit 2; otherwise every link gets a preview card.
SUPPRESS_EMBEDS = 1 << 2

# `(#1240-7217)` or `(#1151-1bf7, #1152-8424)`, with the space before it.
STORY_GROUP = re.compile(rf"[ \t]*\(#{STORY_ID}(?:,\s*#{STORY_ID})*\)")
# A story ID that shares parentheses with other text, such as a PR credit.
STORY_IN_GROUP = re.compile(rf"(?<=\()#{STORY_ID},\s*|,\s*#{STORY_ID}(?=[,)])")


def reader_text(section: str) -> str:
    """Drop internal comments and story IDs from a CHANGELOG section."""
    text = without_internal_comments(section)
    text = STORY_GROUP.sub("", text)
    while True:
        stripped = STORY_IN_GROUP.sub("", text)
        if stripped == text:
            break
        text = stripped
    return re.sub(r"\n{3,}", "\n\n", text).strip()


def split_messages(text: str, limit: int = MAX_CHARS) -> list[str]:
    """Split on line boundaries into messages of at most `limit` characters."""
    messages, current = [], ""
    for line in text.splitlines():
        # A single line longer than the limit is cut; Markdown lines are rarely this long.
        while len(line) > limit:
            if current:
                messages.append(current)
                current = ""
            messages.append(line[:limit])
            line = line[limit:]
        candidate = f"{current}\n{line}" if current else line
        if len(candidate) > limit:
            messages.append(current)
            current = line
        else:
            current = candidate
    if current.strip():
        messages.append(current)
    return [m.strip("\n") for m in messages if m.strip()]


def build_messages(changelog: str, tag: str, repo: str) -> list[str]:
    version = tag.removeprefix("v")
    url = f"https://github.com/{repo}/releases/tag/{tag}"
    section = reader_text((section_body(changelog, version) or "").strip()) or f"See the release notes: {url}"
    return split_messages(f"# ego {tag}\n<{url}>\n\n{section}")


def post(webhook: str, content: str) -> None:
    payload = json.dumps(
        {"content": content, "allowed_mentions": {"parse": []}, "flags": SUPPRESS_EMBEDS}
    ).encode("utf-8")
    for _ in range(5):
        request = urllib.request.Request(
            webhook,
            data=payload,
            headers={"Content-Type": "application/json", "User-Agent": "ego-release"},
        )
        try:
            with urllib.request.urlopen(request, timeout=30):
                return
        except urllib.error.HTTPError as error:
            if error.code != 429:
                raise SystemExit(f"Discord webhook returned HTTP {error.code}") from None
            time.sleep(float(json.load(error).get("retry_after", 1)))
    raise SystemExit("Discord webhook still rate limited after 5 attempts")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tag")
    parser.add_argument("--changelog", type=Path, default=Path("CHANGELOG.md"))
    parser.add_argument("--repo", default="sstraus/ego")
    parser.add_argument("--dry-run", action="store_true", help="print the messages only")
    args = parser.parse_args()

    messages = build_messages(args.changelog.read_text(encoding="utf-8"), args.tag, args.repo)
    if args.dry_run:
        print("\n\n----- message break -----\n\n".join(messages))
        return
    webhook = os.environ.get("DISCORD_WEBHOOK_URL")
    if not webhook:
        raise SystemExit("DISCORD_WEBHOOK_URL is not set")
    for message in messages:
        post(webhook, message)
        time.sleep(1)  # Stay under the per-webhook burst limit; keep message order.


if __name__ == "__main__":
    main()
