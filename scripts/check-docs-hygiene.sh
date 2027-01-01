#!/usr/bin/env bash
set -euo pipefail

python3 -I -S - "$0" <<'PY'
import os
import re
import sys
from functools import cache
from html import unescape
from pathlib import Path
from urllib.parse import unquote, urlsplit

os.chdir(Path(sys.argv[1]).resolve().parents[1])
root = Path.cwd()
limits = {
    Path("AGENTS.md"): 150,
    Path(".agent/rules/ng-gateway.md"): 100,
    **{Path(f"docs/adr/ADR-{i:03}.md"): 80 for i in range(1, 7)},
}
for directory, dirs, files in os.walk(".", onerror=sys.exit):
    dirs[:] = [d for d in dirs if d not in {".git", "target", "dist", "node_modules", "third-party", "vendor"}]
    if directory != "." and "AGENTS.md" in files:
        limits[Path(directory, "AGENTS.md")] = 60

active = {
    *limits,
    *Path(".agent/rules").glob("*.md"),
    *Path("docs/adr").glob("*.md"),
    Path(".github/commit-convention.md"),
    Path(".github/contributing.md"),
}

# Rule 2b applies only to live product docs. Rules and ADRs name the bans.
live_docs = set(Path("docs/architecture").glob("*.md"))
live_docs.update(Path("docs/development").glob("*.md"))
# Drop native-abi.md exclusion at S4.4
live_docs.discard(Path("docs/architecture/native-abi.md"))
# Stage 6 (S6.1) 启用
# live_docs.update(Path(".").glob("README*.md"))
active.update(live_docs)
legacy_terms = re.compile(
    r"ByteBudget|ByteLease|DataLease|ng_gateway_plugin_v5|EXPECTED_SCHEMA_HASH|"
    r"\bStdResult\b|\bAnyhowResult\b|retained_driver_fields|X-Gateway-Contract"
)

retired = re.compile(
    r"docs/archive\b|ng-gateway-xtask/verification\b|roadmap/(?:evidence|recovery)\b|"
    r"docs/architecture/(?:build-artifacts|collection|delivery|engineering|runtime|versions-and-digests|native-abi)\.md|"
    r"docs/release/qualification\.md"
)


def prose(text):
    closing = None
    for line in text.splitlines():
        line = re.sub(r"^(?: {0,3}> ?)+", "", line)
        if closing:
            if closing.fullmatch(line):
                closing = None
        elif fence := re.match(r"^ {0,3}(`{3,}|~{3,})", line):
            # Shorter fences inside a Markdown example do not close it.
            mark = fence[1]
            closing = re.compile(r" {0,3}" + mark + mark[0] + r"*[ \t]*")
        elif not line.startswith(("    ", "\t")):
            yield line


code_span = re.compile(r"(?<![`\\])(`+)(?!`)(.+?)(?<!`)\1(?!`)")
destination = r'(?P<href><[^>\n]*>|(?:\\.|[^\\\s()]|\((?:\\.|[^\\()])*\))+)'
inline = re.compile(
    r"(?<!\\)\[(?P<label>(?:\\.|[^\[\]\\]|\[[^\[\]]*\])*)\]\(\s*" + destination
    + r"""(?:\s+(?:"[^"]*"|'[^']*'|\([^)]*\)))?\s*\)"""
)
definition = re.compile(r"(?m)^ {0,3}\[[^\]\n]+\]:\s*" + destination)
heading = re.compile(r"(?m)^ {0,3}#{1,6}[ \t]+(.+)$|^(\S.*)\n {0,3}(?:=+|-+)[ \t]*$")


@cache
def markdown(path):
    text = path.read_text(encoding="utf-8")
    body = "\n".join(prose(text))
    body = re.sub(r"<!--.*?-->", "", body, flags=re.S)
    visible = code_span.sub("", body)
    links = []
    for pattern in (inline, definition):
        for match in pattern.finditer(visible):
            href = match["href"]
            if href.startswith("<"):
                href = href[1:-1]
            links.append(unescape(re.sub(r"\\([^\w\s])", r"\1", href)))

    anchors = set()
    for match in heading.finditer(body):
        title = re.sub(r"[ \t]+#+[ \t]*$", "", match[1]) if match[1] else match[2]
        title = inline.sub(r"\g<label>", title)
        title = re.sub(r"\[([^\]]+)\]\[[^\]]*\]", r"\1", title)
        title = re.sub(r"(?<!\w)(_{1,2})(\S(?:.*?\S)?)\1(?!\w)", r"\2", title)
        title = re.sub(r"<[^>]*>", "", title).strip()
        slug = re.sub(r"[^\w -]", "", unescape(title).lower()).replace(" ", "-")
        anchor, suffix = slug, 0
        while anchor in anchors:
            suffix += 1
            anchor = f"{slug}-{suffix}"
        anchors.add(anchor)
    return text, links, anchors


def valid_link(source, href):
    url = urlsplit(href)
    if url.scheme or url.netloc:
        return url.scheme != "file"
    path = unquote(url.path)
    target = (source.parent / path if path else source).resolve()
    if not target.is_relative_to(root) or not target.exists():
        return False
    target = target.relative_to(root)
    if retired.search(str(target)):
        return False
    if url.fragment and target.suffix.lower() in {".md", ".markdown"}:
        _, _, anchors = markdown(target)
        return unquote(url.fragment) in anchors
    return True


errors = []
for path in sorted(active):
    if not path.is_file() or not path.resolve().is_relative_to(root):
        errors.append(f"{path}: missing or outside the repository")
        continue
    text, links, _ = markdown(path)
    lines = len(text.splitlines())
    if path in limits and lines > limits[path]:
        errors.append(f"{path}: {lines} lines exceed the limit of {limits[path]}")
    for match in retired.finditer(text):
        errors.append(f"{path}: retired path {match.group()}")
    if path in live_docs:
        for match in legacy_terms.finditer(text):
            errors.append(f"{path}: retired term {match.group()}")
    for href in links:
        if not valid_link(path, href):
            errors.append(f"{path}: broken link {href}")

if errors:
    sys.exit("\n".join(errors))
print(f"Documentation hygiene passed for {len(active)} files")
PY
