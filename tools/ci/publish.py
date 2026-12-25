#!/usr/bin/env python3
"""Releases on GitHub (.github/workflows; docs/decisions/release-channels.md says why).

    publish.py release VERSION DIST --target SHA [--notes-from TAG] [--dry-run]
        the release VERSION, a pre-release if it is a candidate, with the files of every image and
        `manifest.json`, by which stations find theirs: refused while one is missing. A draft until all of them are up, so nobody sees half of it
    publish.py rc VERSION DIST
        the update manifests into the rolling release `rc`, each only if it is newer, and the
        installer's list of releases (`releases.json`), VERSION among them
    publish.py report RUN true|false SHA SINCE
        the daily run's result (green?) at a commit: a red one opens an issue or adds to it, a
        green one closes it

DIST holds what firmware/release.sh makes of every image (firmware/images.txt). Needs gh with
GH_TOKEN and GH_REPO.
"""
import hashlib, json, os, re, subprocess, sys, tempfile, time, urllib.error, urllib.request, zipfile

import plan

REPO = os.environ.get("GH_REPO", "exa-pub/microstation")
DOWNLOAD = f"https://github.com/{REPO}/releases/download"
TAG = re.compile(r"v(\d+)\.(\d+)\.(\d+)(?:-rc\.(\d+))?")
ISSUE = "The daily run of every board is red"
DRY = "--dry-run" in sys.argv


def order(tag):
    """Semver order: a release after its candidates. None: not a version."""
    m = TAG.fullmatch(tag)
    return m and (int(m[1]), int(m[2]), int(m[3]), int(m[4]) if m[4] else float("inf"))


def gh(*args):
    return subprocess.run(["gh", *args], check=True, stdout=subprocess.PIPE, text=True).stdout


def change(*args):
    if DRY:
        print("would run: gh", *args)
    else:
        gh(*args)


def releases():
    """Every published version: {tag, prerelease, published_at, assets: {name: size}}, newest first."""
    jq = ".[] | select(.draft | not) | {tag_name, prerelease, published_at, assets: [.assets[] | [.name, .size]]}"
    out = [json.loads(line) for line in gh("api", "--paginate", f"repos/{REPO}/releases?per_page=100", "--jq", jq).splitlines()]
    for r in out:
        r["assets"] = dict(r["assets"])
    return sorted((r for r in out if order(r["tag_name"])), key=lambda r: order(r["tag_name"]), reverse=True)


def upload(tag, files):
    """`files` into the release, replacing what has the same name; waits out GitHub's rate limits."""
    print(f"{tag}: {len(files)} files, {sum(map(os.path.getsize, files)) / 1e6:.1f} MB")
    if DRY:
        return
    for wait in (20, 60, 180, 600, None):
        try:
            gh("release", "upload", tag, *files, "--clobber")
            break
        except subprocess.CalledProcessError:
            if wait is None:
                raise
            print(f"upload failed, again in {wait} s", flush=True)
            time.sleep(wait)
    have = {a["name"]: a["size"] for a in json.loads(gh("release", "view", tag, "--json", "assets"))["assets"]}
    wrong = [f for f in files if have.get(os.path.basename(f)) != os.path.getsize(f)]
    if wrong:
        sys.exit(f"publish.py: not on {tag} as built: {wrong}")


def fetch(url):
    """A published file, None if there is none."""
    for wait in (2, 10, 30, None):
        try:
            with urllib.request.urlopen(url, timeout=30) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            if wait is None:
                raise
        except OSError:
            if wait is None:
                raise
        time.sleep(wait)


def version_of(manifest):
    """The tag of the release that an update manifest offers."""
    return "v" + json.loads(manifest)["releases"][0]["version"]


def boards_of(manifest):
    """What `manifest.json` says: image → its boards."""
    return {r["image"]: r["boards"] for r in json.loads(manifest)["releases"]}


def read(dist, name):
    with open(os.path.join(dist, name)) as f:
        return f.read()


def old_boards():
    """Those whose stations from before there were ids ask for a manifest and a package by name."""
    return [b["id"] for b in plan.usable() if plan.descriptor(b["id"])["station"].get("without_id")]


def expected(dist, version):
    """The names of a release's files but `manifest.json`, and what is missing in DIST."""
    v = version[1:]
    names = {f"{i}-{v}.gbfw" for i in plan.IMAGES}
    names |= {f"{b['image']}-{v}-boot-{b['flashMb']}mb.bin" for b in plan.usable()}
    names |= {n for id in old_boards() for n in (f"{id}-{v}.gbfw", f"manifest-{id}.json", f"{id}-{v}-full.bin")}
    parts = {f"{i}-{v}.{what}" for i in plan.IMAGES for what in ("elf", "manifest.json")}
    return names, [n for n in sorted(names | parts) if not os.path.exists(os.path.join(dist, n))]


def merge(dist, version):
    """`manifest.json` in DIST, of the images' parts: every usable board is in it, each once."""
    parts = [json.loads(read(dist, f"{i}-{version[1:]}.manifest.json")) for i in plan.IMAGES]
    text = json.dumps({"format": 1, "releases": [r for p in parts for r in p["releases"]]}, indent=1) + "\n"
    listed = [id for ids in boards_of(text).values() for id in ids]
    wrong = [b["id"] for b in plan.usable() if listed.count(b["id"]) != 1]
    if wrong:
        sys.exit(f"publish.py: no {version}: in no image or in several: {', '.join(wrong)}")
    with open(os.path.join(dist, "manifest.json"), "w") as f:
        f.write(text)


def release(version, dist, target, notes_from):
    names, missing = expected(dist, version)
    if missing:
        sys.exit(f"publish.py: no {version} without {', '.join(missing)}")
    merge(dist, version)
    exists = False
    if not DRY:
        view = subprocess.run(["gh", "release", "view", version, "--json", "isDraft"], capture_output=True, text=True)
        exists = view.returncode == 0
        if exists and not json.loads(view.stdout)["isDraft"]:
            print(f"Release {version} already exists, skipping.")
            return
    # the symbols of all images in one archive
    files = [os.path.join(dist, n) for n in ["manifest.json", *sorted(names)]]
    files.append(os.path.join(dist, f"debug-symbols-{version[1:]}.zip"))
    with zipfile.ZipFile(files[-1], "w", zipfile.ZIP_DEFLATED) as z:
        for i in plan.IMAGES:
            z.write(os.path.join(dist, f"{i}-{version[1:]}.elf"), f"{i}-{version[1:]}.elf")
    sums = os.path.join(dist, "checksums.txt")
    with open(sums, "w") as out:
        for f in files:
            with open(f, "rb") as h:
                out.write(f"{hashlib.file_digest(h, 'sha256').hexdigest()}  {os.path.basename(f)}\n")
    candidate = "-rc." in version
    if not exists:  # (a draft is what an earlier try left)
        change("release", "create", version, "--draft", "--target", target, "--title", version, "--generate-notes",
               *(["--prerelease"] if candidate else []), *(["--notes-start-tag", notes_from] if notes_from else []))
    upload(version, [*files, sums])
    change("release", "edit", version, "--draft=false", "--latest=false" if candidate else "--latest")
    print(f"{version}: {len(plan.IMAGES)} images, {len(plan.usable())} boards")


def rc(version, dist):
    # (the manifests name the packages by their own release's URL)
    names = ["manifest.json", *(f"manifest-{id}.json" for id in old_boards())]
    now = {n: fetch(f"{DOWNLOAD}/rc/{n}") for n in names}
    newer = [n for n in names if not now[n] or order(version_of(read(dist, n))) > order(version_of(now[n]))]
    if newer:
        upload("rc", [os.path.join(dist, n) for n in newer])
    print(f"rc: {len(newer)} of {len(names)} manifests are newer")
    index(version)


def index(version):
    """The Worker of web/flash reads this file: GitHub's own list is megabytes and rate limited. Of
    a release, what the installer can write: `images` (their boards), or the full images of single
    boards (v0.5.0 and older, the first candidates of v0.6.0)."""
    images = {r["tag_name"]: r["images"] for r in json.loads(fetch(f"{DOWNLOAD}/rc/releases.json") or b"[]") if "images" in r}
    for _ in range(6):  # (GitHub's list may trail)
        listed = releases()
        if any(r["tag_name"] == version for r in listed):
            break
        time.sleep(10)
    else:
        sys.exit(f"publish.py: {version} is not in GitHub's list")
    out = []
    for r in listed:
        tag = r["tag_name"]
        if tag not in images and "manifest.json" in r["assets"]:
            images[tag] = boards_of(fetch(f"{DOWNLOAD}/{tag}/manifest.json"))
        own = images.get(tag)
        kind = r"-boot-\d+mb\.bin|\.gbfw" if own else r"-full\.bin"
        ids = own or {b["id"] for b in plan.usable()}
        wanted = re.compile(rf"checksums\.txt|({'|'.join(map(re.escape, ids))})-{re.escape(tag[1:])}({kind})")
        out.append({"tag_name": tag, "prerelease": r["prerelease"], "published_at": r["published_at"],
                    **({"images": own} if own else {}),
                    "assets": [{"name": n, "size": size} for n, size in sorted(r["assets"].items()) if wanted.fullmatch(n)]})
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "releases.json")
        with open(path, "w") as f:
            json.dump(out, f, separators=(",", ":"))
        upload("rc", [path])
    print(f"releases.json: {len(out)} releases")


def report(run, green, sha, since):
    url = f"https://github.com/{REPO}/actions/runs/{run}"
    issue = gh("api", f"repos/{REPO}/issues?state=open&creator=github-actions[bot]", "--jq",
               f'[.[] | select(.title == "{ISSUE}") | .number][0] // empty').strip()
    if green:
        if issue:
            change("issue", "close", issue, "--comment", f"Green at {sha}: {url}")
        return
    text = [f"[The run]({url}) at {sha} failed."]
    if since:
        text.append(f"New since the run before: [{since[:7]}...{sha[:7]}](https://github.com/{REPO}/compare/{since}...{sha}).")
    text.append("")
    jobs = gh("api", "--paginate", f"repos/{REPO}/actions/runs/{run}/jobs?per_page=100", "--jq",
              '.jobs[] | select(.conclusion | IN("failure", "cancelled", "timed_out")) | [.id, .name, .html_url]')
    for id, name, link in map(json.loads, jobs.splitlines()):
        what = gh("api", f"repos/{REPO}/check-runs/{id}/annotations", "--jq",
                  '.[] | select(.annotation_level == "failure") | .message | split("\n")[0]').splitlines()
        what = [w for w in what if not w.startswith("Process completed")]
        text.append(f"- [{name}]({link})" + "".join(f"\n  - {w}" for w in what))
    body = "\n".join(text)
    print(body)
    if issue:
        change("issue", "comment", issue, "--body", body)
    else:
        change("issue", "create", "--title", ISSUE, "--body", body)


def main():
    args = [a for a in sys.argv[1:] if a != "--dry-run"]
    options = {}
    for name in ("--target", "--notes-from"):
        if name in args:
            at = args.index(name)
            options[name] = args[at + 1]
            del args[at:at + 2]
    match args:
        case ["release", version, dist] if order(version) or DRY:
            release(version, dist, options["--target"], options.get("--notes-from"))
        case ["rc", version, dist] if order(version):
            rc(version, dist)
        case ["report", run, green, sha, since]:
            report(run, green == "true", sha, since)
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main()
