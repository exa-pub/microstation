#!/usr/bin/env python3
"""publish.py against a GitHub in memory, and plan.py's choice of images for a change:
`python3 tools/ci/test_publish.py`. No network."""
import json, os, subprocess, sys, tempfile, unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import plan, publish  # noqa: E402

BOARDS = plan.usable()
TESTED = publish.hardware()
OTHERS = [id for id in BOARDS if id not in TESTED]


class GitHub:
    """The repository's releases: tag → {prerelease, draft, assets: name → bytes}."""
    def __init__(self):
        self.issues, self.annotations = {}, []  # number → texts; what the failed job says
        self.releases, self.ids, self.deleted, self.fail_uploads = {"rc": {"prerelease": True, "draft": False, "assets": {}}}, {}, [], 0

    def gh(self, *args):
        match args:
            case ["api", "--paginate", path, *_] if "/releases?" in path:
                return "\n".join(json.dumps({
                    "tag_name": tag, "prerelease": r["prerelease"], "published_at": "2026-12-22T00:00:00Z",
                    "assets": [[n, self.ids.setdefault((tag, n), len(self.ids) + 1), len(b)] for n, b in r["assets"].items()],
                }) for tag, r in self.releases.items() if not r["draft"])
            case ["api", "-X", "DELETE", path]:
                tag, name = next(k for k, v in self.ids.items() if v == int(path.rsplit("/", 1)[1]))
                del self.releases[tag]["assets"][name]
                self.deleted.append((tag, name))
            case ["api", path, "--jq", _] if "/issues?state=open" in path:
                return "\n".join(map(str, self.issues))
            case ["api", "--paginate", path, "--jq", _] if path.endswith("/actions/runs/7/jobs?per_page=100"):
                return json.dumps([11, "boards (esp32s3 1/9)", "https://job"])
            case ["api", path, "--jq", _] if path.endswith("/check-runs/11/annotations"):
                return "\n".join(self.annotations)
            case ["issue", "create", "--title", publish.ISSUE, "--body", body]:
                self.issues[1] = [body]
            case ["issue", "comment", number, "--body", body]:
                self.issues[int(number)].append(body)
            case ["issue", "close", number, "--comment", _]:
                del self.issues[int(number)]
            case ["release", "view", tag, "--json", "assets"]:
                return json.dumps({"assets": [{"name": n, "size": len(b)} for n, b in self.releases[tag]["assets"].items()]})
            case ["release", "create", tag, *rest]:
                self.releases[tag] = {"prerelease": False, "draft": "--draft" in rest, "assets": {}}
            case ["release", "edit", tag, "--draft=false", "--latest"]:
                self.releases[tag]["draft"] = False
            case ["release", "upload", tag, *files, "--clobber"]:
                if self.fail_uploads:
                    self.fail_uploads -= 1
                    raise subprocess.CalledProcessError(1, "gh")
                for f in files:
                    with open(f, "rb") as h:
                        self.releases[tag]["assets"][os.path.basename(f)] = h.read()
            case _:
                raise AssertionError(args)

    def fetch(self, url):
        tag, name = url[len(publish.DOWNLOAD) + 1:].split("/")
        r = self.releases.get(tag)
        return None if not r or r["draft"] else r["assets"].get(name)

    def run(self, args, **_):  # (`gh release view TAG --json isDraft`)
        r = self.releases.get(args[3])
        return subprocess.CompletedProcess(args, 0 if r else 1, json.dumps({"isDraft": r["draft"]}) if r else "", "")


def build(dist, version, ids):
    """What release.sh leaves for `ids`."""
    v = version[1:]
    for id in ids:
        for name, text in ((f"{id}-{v}-full.bin", "full"), (f"{id}-{v}.gbfw", "package"), (f"{id}-{v}.elf", "elf"),
                           (f"manifest-{id}.json", json.dumps({"releases": [{"version": v}]}))):
            with open(os.path.join(dist, name), "w") as f:
                f.write(text)


class Publish(unittest.TestCase):
    def setUp(self):
        self.github = GitHub()
        for name, by in (("gh", self.github.gh), ("fetch", self.github.fetch)):
            self.enterContext(mock.patch.object(publish, name, by))
        self.enterContext(mock.patch.object(publish.time, "sleep"))
        self.enterContext(mock.patch.object(publish.subprocess, "run", self.github.run))

    def candidate(self, version):
        """ci.yml's part: the boards tested on hardware."""
        with tempfile.TemporaryDirectory() as d:
            build(d, version, TESTED)
            self.github.releases[version] = {"prerelease": True, "draft": False, "assets": {}}
            files = [f for id in TESTED for f in publish.board_files(d, version, id)]
            with open(os.path.join(d, "checksums.txt"), "w") as f:
                f.writelines(publish.sums(files))
            publish.upload(version, [*files, os.path.join(d, "checksums.txt")])
            publish.rc(d)

    def boards(self, version, ids=OTHERS):
        with tempfile.TemporaryDirectory() as d:
            build(d, version, ids)
            publish.boards(version, d)
        publish.prune()

    def stable(self, version, ids=BOARDS):
        with tempfile.TemporaryDirectory() as d:
            build(d, version, ids)
            publish.stable(version, d, "sha", None)
            publish.rc(d)

    def offered(self, id):
        return publish.offered([id])[id]

    def images(self, tag):
        return {publish.of_board(n, tag) for n in self.github.releases[tag]["assets"] if n.endswith("-full.bin")}

    def test_order(self):
        tags = ["v0.4.0", "v0.4.1-rc.2", "v0.4.1-rc.10", "v0.4.1", "v0.10.0-rc.1"]
        self.assertEqual(sorted(reversed(tags), key=publish.order), tags)
        self.assertIsNone(publish.order("rc"))

    def test_candidates_get_the_boards_and_old_ones_lose_them(self):
        for n in range(1, 5):
            self.candidate(f"v0.4.1-rc.{n}")
        self.boards("v0.4.1-rc.1")
        self.assertEqual(self.images("v0.4.1-rc.1"), set(BOARDS))
        checksums = self.github.releases["v0.4.1-rc.1"]["assets"]["checksums.txt"].decode()
        self.assertEqual(checksums.count("-full.bin\n"), len(BOARDS))
        # (the boards tested on hardware are further already)
        self.assertEqual((self.offered("cores3"), self.offered("core2-v13")), ("v0.4.1-rc.1", "v0.4.1-rc.4"))
        # one board does not build any more: its last package stays, `rc` still names it
        rest = [id for id in OTHERS if id != "cores3"]
        self.boards("v0.4.1-rc.2", rest)
        self.assertEqual(self.github.deleted, [])
        self.boards("v0.4.1-rc.3", rest)
        self.assertEqual(self.images("v0.4.1-rc.1"), {*TESTED, "cores3"})
        self.assertEqual(self.offered("cores3"), "v0.4.1-rc.1")
        self.assertIn("cores3-0.4.1-rc.1.gbfw", self.github.releases["v0.4.1-rc.1"]["assets"])
        self.boards("v0.4.1-rc.4")
        self.assertEqual(self.offered("cores3"), "v0.4.1-rc.4")
        self.assertEqual([self.images(f"v0.4.1-rc.{n}") == set(BOARDS) for n in (3, 4)], [False, True])
        self.assertEqual([self.images(f"v0.4.1-rc.{n}") for n in (1, 2)], [set(TESTED)] * 2)

    def test_a_stable_release_is_complete_and_kept(self):
        self.candidate("v0.4.1-rc.1")
        self.boards("v0.4.1-rc.1")
        with self.assertRaisesRegex(SystemExit, "cores3"):
            self.stable("v0.4.1", [id for id in BOARDS if id != "cores3"])
        self.assertNotIn("v0.4.1", self.github.releases)
        # an upload that fails is tried again; the release is public once complete
        self.github.fail_uploads = 3
        self.stable("v0.4.1")
        r = self.github.releases["v0.4.1"]
        self.assertFalse(r["draft"])
        self.assertEqual(len(r["assets"]), 3 * len(BOARDS) + 3)
        self.assertEqual({self.offered(id) for id in BOARDS}, {"v0.4.1"})
        # nothing goes back, nothing of a stable release goes
        self.boards("v0.4.1-rc.1")
        self.assertEqual(self.offered("cores3"), "v0.4.1")
        for n in range(1, 5):
            self.candidate(f"v0.4.2-rc.{n}")
            self.boards(f"v0.4.2-rc.{n}")
        self.assertEqual(len(r["assets"]), 3 * len(BOARDS) + 3)
        self.assertTrue(all(t.startswith("v0.4.") and "-rc." in t and not n.startswith(tuple(TESTED)) for t, n in self.github.deleted))

    def test_a_draft_left_by_a_failed_try_is_finished(self):
        self.github.fail_uploads = 100
        with self.assertRaises(subprocess.CalledProcessError):
            self.stable("v0.4.1")
        self.assertTrue(self.github.releases["v0.4.1"]["draft"])
        self.github.fail_uploads = 0
        self.stable("v0.4.1")
        self.assertFalse(self.github.releases["v0.4.1"]["draft"])

    def test_index_and_pick(self):
        self.candidate("v0.4.1-rc.1")
        with mock.patch("builtins.print") as out:
            publish.pick(None)
            out.assert_called_once_with("v0.4.1-rc.1", "")
        self.boards("v0.4.1-rc.1")
        with mock.patch("builtins.print") as out:
            publish.pick(None)
            out.assert_not_called()
        publish.index("v0.4.1-rc.1")
        listed = json.loads(self.github.releases["rc"]["assets"]["releases.json"])
        self.assertEqual([r["tag_name"] for r in listed], ["v0.4.1-rc.1"])
        self.assertEqual(len(listed[0]["assets"]), len(BOARDS) + 1)
        with self.assertRaises(SystemExit):
            publish.index("v0.4.1-rc.9")
        self.stable("v0.4.1")  # (no daily run: the range of the next one starts at the candidate)
        self.candidate("v0.4.2-rc.1")
        self.candidate("v0.4.2-rc.2")
        with mock.patch("builtins.print") as out:
            publish.pick(None)
            out.assert_called_once_with("v0.4.2-rc.2", "v0.4.1-rc.1")

    def test_a_red_daily_run_is_one_issue(self):
        publish.report("7", True, "v0.4.1-rc.1", "")
        self.assertEqual(self.github.issues, {})
        self.github.annotations = ["cores3.bringup failed", "Process completed with exit code 1."]
        publish.report("7", False, "v0.4.1-rc.2", "v0.4.1-rc.1")
        publish.report("7", False, "v0.4.1-rc.3", "v0.4.1-rc.2")
        first, second = self.github.issues[1]
        self.assertIn("compare/v0.4.1-rc.1...v0.4.1-rc.2", first)
        self.assertIn("compare/v0.4.1-rc.2...v0.4.1-rc.3", second)
        self.assertIn("- [boards (esp32s3 1/9)](https://job)\n  - cores3.bringup failed", first)
        self.assertNotIn("Process completed", first)
        publish.report("7", True, "v0.4.1-rc.4", "v0.4.1-rc.3")
        self.assertEqual(self.github.issues, {})


class Plan(unittest.TestCase):
    """The images of a pull request, by the files it changes."""
    BRINGUP, PROD = {*plan.REPRESENTATIVES, *plan.IMAGES}, {*plan.TIGHTEST, *plan.IMAGES}

    def images(self, *changed, features=("", "")):
        def git(*args):
            if args[0] == "diff":
                return "\n".join(changed)
            return "[features]\n" + features[args[1].startswith("HEAD:")]
        with mock.patch.object(plan, "git", git):
            shards, _ = plan.shards(plan.load_boards(), "changed")
        return [{id for s in shards for id in s[kind].split()} for kind in ("bringup", "prod")]

    def test_shared_code_links_the_representatives(self):
        shared = [self.BRINGUP, self.PROD]
        for f in ("firmware/src/main.rs", "crates/station/src/lib.rs", "drivers/bus/halbus/src/lib.rs", "tools/ci/plan.py",
                  "firmware/src/assemble/soc_esp32p4.rs", "drivers/audio/es8311/src/lib.rs"):
            self.assertEqual(self.images(f), shared, f)
        self.assertEqual(self.images(*(f"boards/{id}/board.toml" for id in plan.load_boards())), shared)

    def test_nothing_without_an_input_of_the_images(self):
        self.assertEqual(self.images("README.md", "firmware/README.md", "web/flash/public/js/app.js", "crates/station/tests/chat.rs"),
                         [set(), set()])

    def test_the_boards_a_change_touches(self):
        bringup, prod = self.images("boards/sticks3/board.toml", "boards/core2-v13/board.toml")
        self.assertEqual(bringup - self.BRINGUP, {"sticks3"})
        self.assertEqual(prod - self.PROD, {"sticks3"})  # (the Core2's: ci.yml)
        bringup, prod = self.images("drivers/display/st7305/src/lib.rs")
        users = {id for id, b in plan.load_boards().items() if "st7305" in b["chips"]}
        self.assertTrue(users)
        self.assertEqual((bringup, prod), (self.BRINGUP | users, self.PROD))
        bringup, _ = self.images("firmware/Cargo.toml", features=("board-tab5-p4x = []\n", "board-tab5-p4x = ['x']\n"))
        self.assertEqual(bringup - self.BRINGUP, {"tab5-p4x"})


if __name__ == "__main__":
    unittest.main(buffer=True)
