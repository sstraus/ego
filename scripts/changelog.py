"""Shared CHANGELOG section syntax for release tooling."""

import re

HEADING = re.compile(r"^## \[([^\]]+)\](?: - (\d{4}-\d{2}-\d{2}))?\s*$")
INTERNAL = re.compile(r"<!--\s*internal:.*?-->", re.S)
STORY_ID = r"\d{3,5}-[0-9a-f]{4}"


def sections(text):
    """Ordered (name, date, body) for every `## [name]` heading."""
    found, name, date, body = [], None, None, []
    for line in text.splitlines():
        match = HEADING.match(line)
        if match:
            if name is not None:
                found.append((name, date, "\n".join(body)))
            name, date, body = match.group(1), match.group(2), []
        elif name is not None:
            body.append(line)
    if name is not None:
        found.append((name, date, "\n".join(body)))
    return found


def section_body(text, version):
    """Return the section body, or None if the version does not exist."""
    return next((body for name, _, body in sections(text) if name == version), None)


def without_internal_comments(body):
    return INTERNAL.sub("", body)
