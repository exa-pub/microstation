#!/usr/bin/env python3
"""Release files on GitHub (.github/workflows; docs/decisions/release-channels.md says why).

    publish.py stable VERSION DIST --target SHA [--notes-from TAG] [--dry-run]
        the release VERSION with every usable board's files: refused while one is missing. A draft
        until every file is up, so nobody sees half of it.
    publish.py boards VERSION DIST [--dry-run]
        the emulator-tested boards' files into the candidate VERSION, for the boards that built
    publish.py rc DIST [--dry-run]
        DIST's update manifests into the rolling release `rc`, each only if it is newer
    publish.py index VERSION
        the installer's list of releases (`releases.json` in `rc`), VERSION among them
    publish.py prune [--dry-run]
        the emulator-tested boards' files out of old candidates
    publish.py pick [TAG]
        the candidate for the daily run, the newest unless it had one, and the candidate of the
        run before; nothing if there is nothing new
    publish.py report RUN true|false TAG SINCE
        the daily run's result (green?): a red one opens an issue or adds to it, a green one closes it

DIST holds what firmware/release.sh and tools/ci/boards.sh make. The boards are the checked-out
commit's (tools/ci/plan.py). Needs gh with GH_TOKEN and GH_REPO.
"""
import concurrent.futures, glob, hashlib, json, os, re, subprocess, sys, tempfile, time, urllib.error, urllib.request, zipfile

import plan

REPO = os.environ.get("GH_REPO", "exa-pub/microstation")
DOWNLOAD = f"https://github.com/{REPO}/releases/download"
TAG = re.compile(r"v(\d+)\.(\d+)\.(\d+)(?:-rc\.(\d+))?")
# candidates that keep the emulator-tested boards' files: the newest, and the one before for
# stations that are downloading from it
KEEP = 2
BATCH = 40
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
        print("would run: gh", *args[:4], "..." if len(args) > 4 else "")
    else:
        gh(*args)


def releases():
    """Every published version: {tag, prerelease, published_at, assets: {name: (id, size)}}, newest first."""
    jq = ".[] | select(.draft | not) | {tag_name, prerelease, published_at, assets: [.assets[] | [.name, .id, .size]]}"
    out = []
    for line in gh("api", "--paginate", f"repos/{REPO}/releases?per_page=100", "--jq", jq).splitlines():
        r = json.loads(line)
        if order(r["tag_name"]):
            r["assets"] = {name: (id, size) for name, id, size in r["assets"]}
            out.append(r)
    return sorted(out, key=lambda r: order(r["tag_name"]), reverse=True)


def assets(tag):
    """A release's (or draft's) files: name → size."""
    return {a["name"]: a["size"] for a in json.loads(gh("release", "view", tag, "--json", "assets"))["assets"]}


def upload(tag, files):
    """`files` into the release, replacing what has the same name; waits out GitHub's rate limits."""
    print(f"{tag}: {len(files)} files, {sum(map(os.path.getsize, files)) / 1e6:.0f} MB")
    if DRY:
        return
    for at in range(0, len(files), BATCH):
        batch = files[at:at + BATCH]
        for wait in (20, 60, 180, 600, None):
            try:
                gh("release", "upload", tag, *batch, "--clobber")
                break
            except subprocess.CalledProcessError:
                if wait is None:
                    raise
                print(f"upload failed, again in {wait} s", flush=True)
                time.sleep(wait)
    have = assets(tag)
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


def offered(ids):
    """What `rc` offers now: board → tag."""
    def tag(id):
        text = fetch(f"{DOWNLOAD}/rc/manifest-{id}.json")
        return id, text and "v" + json.loads(text)["releases"][0]["version"]
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        return {id: t for id, t in pool.map(tag, ids) if t}


def board_files(dist, version, id):
    v = version[1:]
    return [os.path.join(dist, n) for n in (f"{id}-{v}-full.bin", f"{id}-{v}.gbfw", f"manifest-{id}.json")]


def split(dist, version):
    """The usable boards whose files are all in DIST, and the others."""
    ids = plan.usable()
    whole = [id for id in ids if all(map(os.path.exists, board_files(dist, version, id)))]
    return whole, [id for id in ids if id not in whole]


def symbols(dist, version, name, ids):
    """The ELFs of `ids` in one archive (they leave DIST)."""
    path = os.path.join(dist, f"{name}-{version[1:]}.zip")
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        for id in ids:
            elf = os.path.join(dist, f"{id}-{version[1:]}.elf")
            z.write(elf, os.path.basename(elf))
            os.remove(elf)
    return path


def sums(files):
    out = []
    for f in sorted(files):
        with open(f, "rb") as h:
            out.append(f"{hashlib.file_digest(h, 'sha256').hexdigest()}  {os.path.basename(f)}\n")
    return out


def hardware():
    return [id for id, b in plan.load_boards().items() if b["release"]]


def stable(version, dist, target, notes_from):
    whole, missing = split(dist, version)
    if missing:
        sys.exit(f"publish.py: no {version} without the files of {', '.join(missing)}")
    if not DRY:
        view = subprocess.run(["gh", "release", "view", version, "--json", "isDraft"], capture_output=True, text=True)
        exists = view.returncode == 0
        if exists and not json.loads(view.stdout)["isDraft"]:
            print(f"Release {version} already exists, skipping.")
            return
    tested = hardware()
    files = [f for id in whole for f in board_files(dist, version, id)]
    files.append(symbols(dist, version, "debug-symbols", tested))
    files.append(symbols(dist, version, "debug-symbols-boards", [id for id in whole if id not in tested]))
    path = os.path.join(dist, "checksums.txt")
    with open(path, "w") as f:
        f.writelines(sums(files))
    if DRY or not exists:  # (a draft is what an earlier try left)
        change("release", "create", version, "--draft", "--target", target, "--title", version, "--generate-notes",
               *(["--notes-start-tag", notes_from] if notes_from else []))
    upload(version, [*files, path])
    change("release", "edit", version, "--draft=false", "--latest")
    print(f"{version}: {len(whole)} boards")


def boards(version, dist):
    tested = hardware()
    whole, missing = split(dist, version)
    whole = [id for id in whole if id not in tested]
    if not whole:
        sys.exit("publish.py: no board's files")
    # (no manifests: stations read those in `rc`)
    files = [f for id in whole for f in board_files(dist, version, id)[:2]]
    zipped = symbols(dist, version, "debug-symbols-boards", whole)
    # The checksums first: an image is on offer as soon as it is there. The symbols last: they
    # say that the candidate has its boards (`pick`).
    old = (fetch(f"{DOWNLOAD}/{version}/checksums.txt") or b"").decode().splitlines(keepends=True)
    new = sums([*files, zipped])
    names = {line.split()[1] for line in new}
    path = os.path.join(dist, "checksums.txt")
    with open(path, "w") as f:
        f.writelines([line for line in old if line.split()[1] not in names] + new)
    upload(version, [path])
    upload(version, files)
    upload(version, [zipped])
    rc(dist, whole)
    if missing := [id for id in missing if id not in tested]:
        print(f"::warning::{version} has no files of {', '.join(missing)}")


def rc(dist, ids=None):
    found = {os.path.basename(p)[len("manifest-"):-len(".json")]: p for p in glob.glob(os.path.join(dist, "manifest-*.json"))}
    now = offered(found)
    newer = []
    for id, path in sorted(found.items()):
        with open(path) as f:
            tag = "v" + json.load(f)["releases"][0]["version"]
        if (ids is None or id in ids) and (id not in now or order(tag) > order(now[id])):
            newer.append(path)
    if newer:
        upload("rc", newer)
    print(f"rc: {len(newer)} of {len(found)} manifests are newer")


def index(version):
    """The Worker of web/flash reads this file: GitHub's own list is megabytes with every board's
    assets, and rate limited."""
    def listed():
        return [{"tag_name": r["tag_name"], "prerelease": r["prerelease"], "published_at": r["published_at"],
                 "assets": [{"name": n, "size": size} for n, (_, size) in sorted(r["assets"].items())
                            if n == "checksums.txt" or n.endswith("-full.bin")]} for r in releases()]
    now = listed()
    for _ in range(6):  # (GitHub's list may trail; another run may publish at the same time)
        have = now
        if any(r["tag_name"] == version for r in have):
            with tempfile.TemporaryDirectory() as d:
                path = os.path.join(d, "releases.json")
                with open(path, "w") as f:
                    json.dump(have, f, separators=(",", ":"))
                upload("rc", [path])
        time.sleep(5)
        now = listed()
        if now == have and any(r["tag_name"] == version for r in now):
            print(f"index: {len(now)} releases")
            return
    sys.exit(f"publish.py: {version} is not in GitHub's list")


def of_board(name, tag):
    """The board whose image or package `name` is, or None."""
    m = re.fullmatch(rf"([a-z0-9_-]+)-{re.escape(tag[1:])}(?:-full\.bin|\.gbfw)", name)
    return m and m[1]


def extra(r, tested):
    """The files that `boards` put into a candidate."""
    return {n: a for n, a in r["assets"].items()
            if n == f"debug-symbols-boards-{r['tag_name'][1:]}.zip" or of_board(n, r["tag_name"]) not in (None, *tested)}


def prune():
    tested = hardware()
    candidates = [r for r in releases() if r["prerelease"] and "-rc." in r["tag_name"]]
    old = [r for r in candidates if extra(r, tested)][KEEP:]
    ids = {of_board(n, r["tag_name"]) for r in old for n in extra(r, tested)} - {None}
    use = offered(ids)  # (a board that did not build since: its manifest still names the old package)
    count = size = 0
    for r in old:
        for name, (id, bytes) in extra(r, tested).items():
            if use.get(of_board(name, r["tag_name"])) != r["tag_name"]:
                change("api", "-X", "DELETE", f"repos/{REPO}/releases/assets/{id}")
                count, size = count + 1, size + bytes
    print(f"prune: {count} files, {size / 1e6:.0f} MB, from {len(old)} candidates")


def pick(tag):
    candidates = [r for r in releases() if r["prerelease"]]
    done = [r["tag_name"] for r in candidates if f"debug-symbols-boards-{r['tag_name'][1:]}.zip" in r["assets"]]
    if tag:
        if not any(r["tag_name"] == tag for r in candidates):
            sys.exit(f"publish.py: no candidate {tag}")
    elif not candidates or candidates[0]["tag_name"] in done:
        return
    else:
        tag = candidates[0]["tag_name"]
    print(tag, next((t for t in done if order(t) < order(tag)), ""))


def report(run, green, version, since):
    url = f"https://github.com/{REPO}/actions/runs/{run}"
    issue = gh("api", f"repos/{REPO}/issues?state=open&creator=github-actions[bot]", "--jq",
               f'[.[] | select(.title == "{ISSUE}") | .number][0] // empty').strip()
    if green:
        if issue:
            change("issue", "close", issue, "--comment", f"Green for {version}: {url}")
        return
    text = [f"[The run]({url}) for {version or 'the newest candidate'} failed."]
    if since:
        text.append(f"New since the run before: [{since}...{version}](https://github.com/{REPO}/compare/{since}...{version}).")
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
        case ["stable", version, dist] if order(version) or DRY:
            stable(version, dist, options["--target"], options.get("--notes-from"))
        case ["boards", version, dist] if order(version) or DRY:
            boards(version, dist)
        case ["rc", dist]:
            rc(dist)
        case ["index", version]:
            index(version)
        case ["prune"]:
            prune()
        case ["pick", *tag] if len(tag) < 2:
            pick(tag[0] if tag else None)
        case ["report", run, green, version, since]:
            report(run, green == "true", version, since)
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main()
