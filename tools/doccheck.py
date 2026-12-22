#!/usr/bin/env python3
"""Checks the repository's markdown docs: size, links, language.

    python3 tools/doccheck.py          # every tracked (or new, not ignored) .md file
    python3 tools/doccheck.py -v       # also list each file's size

Size counts the text of a file with the markdown syntax stripped and runs of white space
counted as one. Rules (see CLAUDE.md, "Docs rules"):
- size: at most HARD characters (a failure; the generated lists of boards do not count). Above the usual size of its kind (a module
  README, a decision, any other doc) a file is listed as advice only: size is a signal that
  something may not be useful, not a gate;
- links: every relative link (inline, reference or image) points at a file or directory that
  exists and is not ignored by git (part of the repository), and an #anchor into a markdown file
  names one of its headings;
- English only (no Cyrillic text).
Upstream files under vendor/ directories and product assets that are not docs are skipped.
Exit status 1 when a rule is broken.
"""
import os, re, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HARD = 5000
USUAL_README, USUAL_DECISION, USUAL_DOC = 1500, 2500, 3000
# Not limited in size: the lists of boards, generated from the descriptors (tools/boarddesc):
# this file, and the part of the README between these markers.
UNLIMITED = {"docs/catalog.md"}
GENERATED = re.compile(r"^<!-- boards:.*?^<!-- /boards -->$", re.M | re.S)
# Not docs: upstream files, test output, and files the firmware ships to the device (the
# bot's skill text, the app API reference served as /API.md, the device's own /README.md).
SKIP = re.compile(r"(^|/)vendor/[^/]+/|^tests/evidence/"
                  r"|^(crates/station/assets/skill|sdk/API|crates/shell/rom/README)\.md$")

FENCE = re.compile(r"^\s*(```|~~~)")
LINK = re.compile(r"!?\[((?:[^\]\\]|\\.)*)\]\(\s*<?([^)\s>]*)>?(?:\s+\"[^\"]*\")?\s*\)")
REFDEF = re.compile(r"^\s{0,3}\[[^\]]+\]:\s*<?(\S+?)>?(?:\s+.*)?$")
CODE = re.compile(r"`+[^`]*`+")


def files():
    out = subprocess.run(["git", "ls-files", "--cached", "--others", "--exclude-standard", "*.md"],
                         cwd=ROOT, capture_output=True, text=True, check=True).stdout
    return sorted(f for f in out.splitlines()
                  if not SKIP.search(f) and os.path.exists(os.path.join(ROOT, f)))


def usual(f):
    """The usual size of a file's kind: a module README, a decision record, any other doc."""
    if f.startswith("docs/decisions/"):
        return USUAL_DECISION
    if os.path.basename(f) == "README.md" and "/" in f and not f.startswith("docs/"):
        return USUAL_README
    return USUAL_DOC


def text_chars(src):
    """Characters of text with the markdown syntax stripped."""
    lines = []
    for line in src.splitlines():
        if FENCE.match(line) or re.match(r"^\s*\|?\s*:?-{3,}", line) or re.match(r"^\s*(---|\*\*\*)\s*$", line):
            continue
        if REFDEF.match(line):
            continue
        line = re.sub(r"<!--.*?-->", "", line)
        line = LINK.sub(lambda m: m.group(1), line)           # [text](url) -> text
        line = re.sub(r"^\s{0,3}#{1,6}\s+", "", line)          # headings
        line = re.sub(r"^\s*>\s?", "", line)                   # quotes
        line = re.sub(r"^\s*([-*+]|\d+[.)])\s+", "", line)     # list markers
        line = re.sub(r"(\*\*|__|`+)", "", line)               # strong, code
        line = re.sub(r"(?<!\w)[*_](?=\S)|(?<=\S)[*_](?!\w)", "", line)  # emphasis
        line = re.sub(r"\s*\|\s*", " ", line)                  # table cells
        lines.append(line)
    return len(re.sub(r"\s+", " ", " ".join(lines)).strip())


def slug(heading):
    """GitHub's anchor for a heading."""
    h = re.sub(r"`|\*\*|__", "", heading.strip()).lower()
    h = LINK.sub(lambda m: m.group(1), h)
    h = re.sub(r"[^\w\- ]", "", h)
    return h.replace(" ", "-")


def anchors(path):
    out, seen, fenced = set(), {}, False
    for line in open(path, encoding="utf-8"):
        if FENCE.match(line):
            fenced = not fenced
        m = None if fenced else re.match(r"^\s{0,3}#{1,6}\s+(.*?)\s*#*\s*$", line)
        if m:
            s = slug(m.group(1))
            n = seen.get(s, 0)
            seen[s] = n + 1
            out.add(s if n == 0 else f"{s}-{n}")
    return out


def links(src):
    """(line number, target) of every link outside code."""
    fenced = False
    for i, line in enumerate(src.splitlines(), 1):
        if FENCE.match(line):
            fenced = not fenced
            continue
        if fenced:
            continue
        line = CODE.sub("", line)
        m = REFDEF.match(line)
        if m:
            yield i, m.group(1)
        for m in LINK.finditer(line):
            yield i, m.group(2)


def check_link(f, target):
    if not target or re.match(r"^[a-z][a-z0-9+.-]*:", target, re.I):
        return None                                            # http:, mailto:, …
    path, _, anchor = target.partition("#")
    base = os.path.join(ROOT, f)
    dest = os.path.normpath(os.path.join(os.path.dirname(base), path)) if path else base
    if not dest.startswith(ROOT + os.sep) and dest != ROOT:
        return None                                            # GitHub pages: ../../releases
    if not os.path.exists(dest):
        return f"missing {path}"
    if subprocess.run(["git", "check-ignore", "-q", dest], cwd=ROOT).returncode == 0:
        return f"{path} is ignored by git: not part of the repository"
    if anchor and dest.endswith(".md") and anchor.lower() not in anchors(dest):
        return f"no heading #{anchor} in {os.path.relpath(dest, ROOT)}"
    return None


def main():
    verbose = "-v" in sys.argv[1:]
    errors, sizes = [], {}
    for f in files():
        src = open(os.path.join(ROOT, f), encoding="utf-8").read()
        n = sizes[f] = text_chars(GENERATED.sub("", src))
        if n > HARD and f not in UNLIMITED:
            errors.append(f"{f}: {n} characters of text (limit {HARD})")
        for i, target in links(src):
            e = check_link(f, target)
            if e:
                errors.append(f"{f}:{i}: broken link: {e}")
        for i, line in enumerate(src.splitlines(), 1):
            if re.search(r"[Ѐ-ӿ]", line):
                errors.append(f"{f}:{i}: Cyrillic text (the repository is English only)")
    over = sorted(f for f, n in sizes.items() if n > usual(f) and f not in UNLIMITED)
    if verbose:
        for f in sorted(sizes):
            print(f"{sizes[f]:6d} {f}")
    if over:
        print("advice: longer than usual for their kind; is every sentence useful?")
        for f in over:
            print(f"  {f}: {sizes[f]} characters (usual up to {usual(f)})")
    for e in errors:
        print(e)
    print(f"doccheck: {len(sizes)} files, {sum(sizes.values())} characters of text, "
          f"{len(over)} longer than usual, largest {max(sizes.values(), default=0)}; "
          f"{len(errors)} problems")
    sys.exit(1 if errors else 0)


if __name__ == "__main__":
    main()
