#!/usr/bin/env python3
"""The CI's board plan, from boards/*/board.toml.

    python3 tools/ci/plan.py release        # the boards tested on hardware (JSON list): their release
                                            # files are in every candidate
    python3 tools/ci/plan.py files          # the build jobs of the other boards' release files (JSON
                                            # matrix), in every stable release and some candidates
    python3 tools/ci/plan.py boards         # every board: id, SoC, images, verified (JSON)
    python3 tools/ci/plan.py shards --scope changed|daily|all [--summary FILE]
                                            # the link jobs of a run (JSON matrix)

Release files: every usable board, that is, one that can show the setup's codes. The rule is the
board lists' (tools/boarddesc), which write the usable ones to web/flash/public/js/board-data.js.
Tested on hardware: `verified = "hardware"` in `[board]`.
Scopes; every bring-up image also gets the smoke test (tests/boards.py):
- `changed` (pull requests), from `git diff HEAD^1 HEAD` (the merge commit CI checks out): nothing
  if no input of the images changed, otherwise
  - the bring-up images of the representatives below;
  - both images of the boards whose `boards/<id>/` or feature in firmware/Cargo.toml changed;
  - the bring-up images of the boards with a part that a changed driver crate names (DRIVER_CHIPS);
  - the production images with the least room (TIGHTEST);
  - both images of every shared image (firmware/images.txt), run as each of its boards;
  A driver of more than MANY boards, or an edit of more than MANY boards, counts as shared code:
  the representatives stand for them;
- `daily`: every board's bring-up image. The release files are the production images (`files`);
- `all` ("Run workflow"): both images of every board.
  Both with the shared images' two.
Production images never include the boards tested on hardware: ci.yml builds those for every
version and pull request.
"""
import json, math, os, re, subprocess, sys, tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
# one of each SoC, audio topology and display class (docs/decisions/ci-boards.md)
REPRESENTATIVES = ["core2-v13", "core2-v11", "epaper-1in54-v2", "esp32-s3-box-3", "touch-lcd-1in83",
                   "magiclick-2p5", "touch-lcd-1in85c", "sensecap-watcher", "bread-s3-lcd", "t-circle-s3-v11",
                   "yunliao-s3", "bread-s3-oled64", "cores3", "lcd-ev-board", "atk-s3-box",
                   "p4-func-ev-v16"]
# production images: the least room in each size of OTA slot (3.6 MB, 4 MB), and one RISC-V link
TIGHTEST = ["amoled-1in43c", "amoled-2in16", "p4-func-ev-v16"]
MANY = 40
# the shared images (docs/decisions/shared-images.md): name -> SoC
with open(os.path.join(ROOT, "firmware", "images.txt")) as f:
    IMAGES = {name: {"esp32": "esp32", "s3": "esp32s3", "p4": "esp32p4"}[name.split("-")[0]] for name in f.read().split()}
# A driver crate (its directory) and the descriptor chips it drives, where the names differ
# (tools/boarddesc: dcs_table, touch_driver, line_host)
DRIVER_CHIPS = {
    "dcs-spi": ["ili9341", "ili9342c", "st7789", "st7789v2", "st7789p3", "st7796", "st7735s", "gc9107", "gc9309na",
                "nv3023", "nv3030b", "jd9853", "gc9a01", "gc9d01n"],
    "dcs-qspi": ["st77916", "co5300", "sh8601", "spd2010", "axs15231b", "st77922"],
    "rgb-panel": ["st7701s", "gc9503", "st7262"],
    "dsi-panel": ["ek79007", "ili9881c", "jd9365", "st7701s", "st7701", "hx8394", "st7102"],
    "ssd16xx": ["ssd1681", "ssd1677", "ssd1608", "ssd16xx", "ssd2683"],
    "ssd1306": ["ssd1306", "sh1106"],
    "ft6336u": ["ft6336u", "ft6206", "ft6236", "ft5x06", "ft5336", "ft3168", "ft6146"],
    "cst816": ["cst816", "cst816s", "cst816t", "cst816d", "cst820"],
    "gt911": ["gt911", "gt1151"],
    "cst92xx": ["cst9217", "cst9220"],
    "axp2101": ["axp2101", "tg28"],
    "tca9554": ["tca9554", "pca9554", "pca9557"],
    "tca9555": ["tca9555", "tca9535", "xl9555", "xl9535"],
    "ch32v003-io": ["ch32v003", "ch32v006"],
}
# links per shard: four at a time on a 4-vCPU runner, about 90 s each
LINKS_PER_SHARD = 16
# shards of one run at most (GitHub runs 20 jobs of a public repository at once)
MAX_SHARDS = 18
# boards per job of release files: a job compiles the dependencies once, then links four at a time
FILES_PER_SHARD = 12
USABLE = "web/flash/public/js/board-data.js"


def usable():
    """The ids of the boards with release files."""
    with open(os.path.join(ROOT, USABLE)) as f:
        return [json.loads(line.rstrip(",\n"))["id"] for line in f if line.startswith("  {")]


def load_boards():
    boards = {}
    with_files = set(usable())
    for id in sorted(os.listdir(os.path.join(ROOT, "boards"))):
        path = os.path.join(ROOT, "boards", id, "board.toml")
        if not os.path.exists(path):
            continue
        with open(path, "rb") as f:
            d = tomllib.load(f)
        soc = d["chip"]["soc"]
        boards[id] = {
            "soc": soc,
            "verified": d["board"].get("verified"),
            "usable": id in with_files,
            "chips": {p.get("chip") for p in d.get("wiring", {}).get("part", []) if p.get("chip")},
        }
    for b in boards.values():
        b["release"] = b["verified"] == "hardware"
    if missing := with_files - set(boards):
        sys.exit(f"plan.py: {USABLE} names boards that are not there: {sorted(missing)}")
    return boards


def files(boards):
    """The build jobs of the release files of the boards that ci.yml's release job does not build."""
    matrix = []
    for soc in sorted({b["soc"] for b in boards.values()}):
        ids = [id for id, b in boards.items() if b["soc"] == soc and b["usable"] and not b["release"]]
        n = math.ceil(len(ids) / FILES_PER_SHARD)
        matrix += [{"name": f"{soc} {k + 1}/{n}", "soc": soc, "boards": " ".join(ids[k::n])} for k in range(n)]
    return matrix


def firmware_deps():
    """The directories of the path dependencies of the firmware, transitively."""
    seen, stack = set(), ["firmware"]
    while stack:
        d = stack.pop()
        if d in seen:
            continue
        seen.add(d)
        with open(os.path.join(ROOT, d, "Cargo.toml"), "rb") as f:
            t = tomllib.load(f)
        tables = [t.get("dependencies", {}), t.get("build-dependencies", {})]
        tables += [v.get("dependencies", {}) for v in t.get("target", {}).values()]
        tables += list(t.get("patch", {}).values())
        for table in tables:
            for spec in table.values():
                if isinstance(spec, dict) and "path" in spec:
                    stack.append(os.path.normpath(os.path.join(d, spec["path"])))
    return sorted(seen - {"firmware"}, key=len, reverse=True)


def git(*args):
    return subprocess.run(["git", *args], cwd=ROOT, capture_output=True, text=True, check=True).stdout


def board_features(text):
    return {k[len("board-"):]: v for k, v in tomllib.loads(text)["features"].items() if k.startswith("board-")}


def touched(boards):
    """What the checked-out merge commit changes: (an input of the images?, {board: reason} for the
    boards changed themselves, the same for the users of changed drivers)."""
    changed = git("diff", "--name-only", "HEAD^1", "HEAD").split()
    deps = firmware_deps()
    relevant, own, users = False, {}, {}
    for f in changed:
        parts = f.split("/")
        if f.endswith(".md"):
            continue
        dep = next((d for d in deps if f.startswith(d + "/")), None)
        if parts[0] == "boards" and len(parts) > 2:
            if parts[1] in boards:
                own.setdefault(parts[1], f"boards/{parts[1]}/")
        elif f == "firmware/Cargo.toml":
            old, new = (board_features(git("show", f"{rev}:{f}")) for rev in ("HEAD^1", "HEAD"))
            for id in boards:
                if old.get(id) != new.get(id):
                    own.setdefault(id, f"its feature in {f}")
        elif parts[0] in ("firmware", ".github") or parts[:2] == ["tools", "ci"] or f == "tests/boards.py":
            pass
        elif dep is None or re.match(r"(tests|benches|examples)/", f[len(dep) + 1:]):
            continue
        elif dep.startswith("drivers/"):
            chips = set(DRIVER_CHIPS.get(os.path.basename(dep), [os.path.basename(dep)]))
            ids = [id for id, b in boards.items() if b["chips"] & chips]
            if len(ids) <= MANY:
                users.update(dict.fromkeys(ids, f"{dep}/"))
        relevant = True
    return relevant, own if len(own) <= MANY else {}, users


def shards(boards, scope):
    if scope == "changed":
        relevant, own, users = touched(boards)
        why = {**{id: "representative" for id in REPRESENTATIVES}, **users, **own} if relevant else {}
        room = {id: "least room" for id in TIGHTEST} if relevant else {}
        prod = {**room, **own}
    else:
        why = {id: "every board" for id in boards}
        prod = why if scope == "all" else {}
    prod = {id: w for id, w in prod.items() if not boards[id]["release"]}
    if why:
        shared = dict.fromkeys(IMAGES, "shared image")
        why, prod = {**shared, **why}, {**shared, **prod}
    socs = {**{id: b["soc"] for id, b in boards.items()}, **IMAGES}
    per = max(LINKS_PER_SHARD, math.ceil((len(why) + len(prod)) / MAX_SHARDS))
    matrix = []
    for soc in sorted({socs[id] for id in {**why, **prod}}):
        p, b = ([id for id in sorted(ids) if socs[id] == soc] for ids in (prod, why))
        n = math.ceil((len(p) + len(b)) / per)
        for k in range(n):
            matrix.append({
                "name": f"{soc} {k + 1}/{n}",
                "soc": soc,
                "prod": " ".join(p[k::n]),
                "bringup": " ".join(b[k::n]),
                "save": scope == "daily" and k == 0,
            })
    summary = [f"### {len(why)} bring-up and {len(prod)} production images ({scope}), {len(matrix)} shards", "",
               "| Board | SoC | Bring-up | Production |", "| --- | --- | --- | --- |"]
    summary += [f"| {id} | {socs[id]} | {why.get(id, '')} | {prod.get(id, '')} |" for id in sorted({**why, **prod})]
    return matrix, "\n".join(summary) + "\n"


def main():
    args = sys.argv[1:]
    boards = load_boards()
    if args[:1] == ["release"]:
        print(json.dumps([id for id, b in boards.items() if b["release"]]))
    elif args[:1] == ["files"]:
        print(json.dumps(files(boards)))
    elif args[:1] == ["boards"]:
        print(json.dumps({id: {k: v for k, v in b.items() if k != "chips"} for id, b in boards.items()}, indent=1))
    elif args[:1] == ["shards"] and "--scope" in args:
        scope = args[args.index("--scope") + 1]
        if scope not in ("changed", "daily", "all"):
            sys.exit("plan.py: --scope changed, daily or all")
        matrix, summary = shards(boards, scope)
        if "--summary" in args:
            with open(args[args.index("--summary") + 1], "a") as f:
                f.write(summary)
        print(json.dumps(matrix))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
