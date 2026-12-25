#!/usr/bin/env python3
"""publish.py against a GitHub in memory, and plan.py's choice of images for a change:
`python3 tools/ci/test_publish.py`. No network."""
import json, os, subprocess, sys, tempfile, unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import plan, publish  # noqa: E402

BOARDS = plan.usable()
OLD = ["core2-v13", "epaper-1in54-v2"]  # the stations from before there were ids


class GitHub:
    """The repository's releases: tag → {prerelease, draft, latest, assets: name → bytes}."""
    def __init__(self):
        self.issues, self.annotations, self.fail_uploads = {}, [], 0  # number → texts; what the failed job says
        self.releases = {"rc": self.new(prerelease=True)}

    def new(self, prerelease=False, draft=False):
        return {"prerelease": prerelease, "draft": draft, "latest": False, "assets": {}}

    def gh(self, *args):
        match args:
            case ["api", "--paginate", path, *_] if "/releases?" in path:
                return "\n".join(json.dumps({
                    "tag_name": tag, "prerelease": r["prerelease"], "published_at": "2026-12-22T00:00:00Z",
                    "assets": [[n, len(b)] for n, b in r["assets"].items()],
                }) for tag, r in self.releases.items() if not r["draft"])
            case ["api", path, "--jq", _] if "/issues?state=open" in path:
                return "\n".join(map(str, self.issues))
            case ["api", "--paginate", path, "--jq", _] if path.endswith("/actions/runs/7/jobs?per_page=100"):
                return json.dumps([11, "boards (s3-round)", "https://job"])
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
            case ["release", "create", tag, "--draft", "--target", "sha", *rest]:
                self.releases[tag] = self.new("--prerelease" in rest, draft=True)
            case ["release", "edit", tag, "--draft=false", latest]:
                self.releases[tag].update(draft=False, latest=latest == "--latest")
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


def build(dist, version):
    """What release.sh leaves for every image."""
    v = version[1:]
    def write(name, text="x"):
        with open(os.path.join(dist, name), "w") as f:
            f.write(text)
    for id in plan.IMAGES:
        boards = [b["id"] for b in BOARDS if id == b["image"]]
        write(f"{id}-{v}.gbfw")
        write(f"{id}-{v}.manifest.json", json.dumps({"releases": [{"image": id, "version": v, "boards": boards}]}))
    for id in OLD:
        write(f"{id}-{v}.gbfw")
        write(f"manifest-{id}.json", json.dumps({"board": id, "releases": [{"version": v}]}))
    for b in BOARDS:
        write(f"{b['image']}-{v}-boot-{b['flashMb']}mb.bin")
    for i in plan.IMAGES:
        write(f"{i}-{v}.elf")
    for id in OLD:
        write(f"{id}-{v}-full.bin")


class Publish(unittest.TestCase):
    def setUp(self):
        self.github = GitHub()
        for name, by in (("gh", self.github.gh), ("fetch", self.github.fetch)):
            self.enterContext(mock.patch.object(publish, name, by))
        self.enterContext(mock.patch.object(publish.time, "sleep"))
        self.enterContext(mock.patch.object(publish.subprocess, "run", self.github.run))

    def publish(self, version, without=()):
        with tempfile.TemporaryDirectory() as d:
            build(d, version)
            for name in without:
                os.remove(os.path.join(d, name))
            publish.release(version, d, "sha", None)
            publish.rc(version, d)

    def offered(self, name="manifest.json"):
        return publish.version_of(self.github.fetch(f"{publish.DOWNLOAD}/rc/{name}"))

    def listed(self):
        return {r["tag_name"]: r for r in json.loads(self.github.releases["rc"]["assets"]["releases.json"])}

    def test_order(self):
        tags = ["v0.4.0", "v0.4.1-rc.2", "v0.4.1-rc.10", "v0.4.1", "v0.10.0-rc.1"]
        self.assertEqual(sorted(reversed(tags), key=publish.order), tags)
        self.assertIsNone(publish.order("rc"))

    def test_candidates_then_the_release(self):
        self.publish("v0.6.0-rc.1")
        self.publish("v0.6.0-rc.2")
        r = self.github.releases["v0.6.0-rc.2"]
        self.assertEqual((r["prerelease"], r["draft"], r["latest"]), (True, False, False))
        boots = {f"{b['image']}-0.6.0-rc.2-boot-{b['flashMb']}mb.bin" for b in BOARDS}
        self.assertEqual(set(r["assets"]), {
            *(f"{id}-0.6.0-rc.2.gbfw" for id in [*plan.IMAGES, *OLD]), "manifest.json", *(f"manifest-{id}.json" for id in OLD),
            *(f"{id}-0.6.0-rc.2-full.bin" for id in OLD), *boots, "debug-symbols-0.6.0-rc.2.zip", "checksums.txt"})
        self.assertEqual(r["assets"]["checksums.txt"].count(b"\n"), len(r["assets"]) - 1)
        self.publish("v0.6.0")
        r = self.github.releases["v0.6.0"]
        self.assertEqual((r["prerelease"], r["draft"], r["latest"]), (False, False, True))
        self.assertEqual({self.offered(n) for n in ("manifest.json", *(f"manifest-{id}.json" for id in OLD))}, {"v0.6.0"})
        # every board finds its image in the one manifest
        releases = json.loads(r["assets"]["manifest.json"])["releases"]
        self.assertEqual({(x["image"], id) for x in releases for id in x["boards"]}, {(b["image"], b["id"]) for b in BOARDS})
        # a release promoted from an older candidate takes nothing back
        self.publish("v0.6.1-rc.1")
        self.publish("v0.5.9")
        self.assertEqual(self.offered(), "v0.6.1-rc.1")

    def test_nothing_without_every_file(self):
        for name in ("s3-oled-0.6.0.gbfw", "p4-0.6.0.manifest.json", "s3-round-0.6.0-boot-8mb.bin", "core2-v13-0.6.0-full.bin",
                     "manifest-epaper-1in54-v2.json", "s3-compact-0.6.0.elf"):
            with self.assertRaisesRegex(SystemExit, name):
                self.publish("v0.6.0", [name])
        self.assertNotIn("v0.6.0", self.github.releases)
        # a usable board in no image, or in two
        for image, boards in (("s3-compact", []), ("s3-oled", ["sticks3"])):
            with tempfile.TemporaryDirectory() as d:
                build(d, "v0.6.0")
                with open(os.path.join(d, f"{image}-0.6.0.manifest.json"), "w") as f:
                    json.dump({"releases": [{"image": image, "version": "0.6.0", "boards": boards}]}, f)
                with self.assertRaisesRegex(SystemExit, "sticks3"):
                    publish.release("v0.6.0", d, "sha", None)

    def test_a_failed_upload_is_tried_again_and_a_draft_finished(self):
        self.github.fail_uploads = 3
        self.publish("v0.6.0-rc.1")
        self.assertFalse(self.github.releases["v0.6.0-rc.1"]["draft"])
        self.github.fail_uploads = 100
        with self.assertRaises(subprocess.CalledProcessError):
            self.publish("v0.6.0")
        self.assertTrue(self.github.releases["v0.6.0"]["draft"])
        self.assertEqual(self.offered(), "v0.6.0-rc.1")
        self.github.fail_uploads = 0
        self.publish("v0.6.0")
        self.assertFalse(self.github.releases["v0.6.0"]["draft"])
        self.publish("v0.6.0")  # (a run again: nothing to do)

    def test_the_installers_list(self):
        old = self.github.releases["v0.5.0"] = self.github.new()
        old["assets"] = {n: b"x" for n in ("cores3-0.5.0-full.bin", "cores3-0.5.0.gbfw", "manifest-cores3.json", "checksums.txt")}
        self.publish("v0.6.0-rc.1")
        listed = self.listed()
        self.assertEqual(list(listed), ["v0.6.0-rc.1", "v0.5.0"])
        self.assertEqual([a["name"] for a in listed["v0.5.0"]["assets"]], ["checksums.txt", "cores3-0.5.0-full.bin"])
        self.assertNotIn("images", listed["v0.5.0"])
        new = listed["v0.6.0-rc.1"]
        self.assertEqual({(i, id) for i, ids in new["images"].items() for id in ids}, {(b["image"], b["id"]) for b in BOARDS})
        names = {a["name"] for a in new["assets"]}
        self.assertIn("s3-compact-0.6.0-rc.1.gbfw", names)
        self.assertIn("s3-compact-0.6.0-rc.1-boot-8mb.bin", names)
        self.assertFalse(any(n.endswith("-full.bin") or n.startswith(("manifest", "core2")) for n in names))
        # (from the releases' manifests again, if the list is lost)
        del self.github.releases["rc"]["assets"]["releases.json"]
        self.publish("v0.6.0-rc.2")
        self.assertEqual(self.listed()["v0.6.0-rc.1"], new)
        with self.assertRaises(SystemExit):
            publish.index("v0.6.0-rc.9")

    def test_a_red_daily_run_is_one_issue(self):
        a, b, c, d = "a" * 40, "b" * 40, "c" * 40, "d" * 40
        publish.report("7", True, a, "")
        self.assertEqual(self.github.issues, {})
        self.github.annotations = ["cores3 smoke test: no boot line", "Process completed with exit code 1."]
        publish.report("7", False, b, a)
        publish.report("7", False, c, b)
        first, second = self.github.issues[1]
        self.assertIn(f"compare/{a}...{b}", first)
        self.assertIn(f"compare/{b}...{c}", second)
        self.assertIn("- [boards (s3-round)](https://job)\n  - cores3 smoke test: no boot line", first)
        self.assertNotIn("Process completed", first)
        publish.report("7", True, d, c)
        self.assertEqual(self.github.issues, {})


class Plan(unittest.TestCase):
    """The images of a pull request, by the files it changes."""
    def images(self, *changed):
        diff = subprocess.CompletedProcess([], 0, "\n".join(changed))
        with mock.patch.object(plan.subprocess, "run", return_value=diff):
            return plan.changed()

    def test_shared_code_is_every_images(self):
        for f in ("firmware/src/main.rs", "crates/station/src/lib.rs", "drivers/bus/halbus/src/lib.rs", "tools/ci/plan.py",
                  "tools/boarddesc/src/desc.rs", "firmware/Cargo.toml", ".github/workflows/boards.yml", "tests/boards.py", "boards/gone/board.toml"):
            self.assertEqual(self.images(f), plan.IMAGES, f)

    def test_nothing_without_an_input_of_the_images(self):
        self.assertEqual(self.images("README.md", "firmware/README.md", "web/flash/public/js/app.js", "crates/station/tests/chat.rs"), [])

    def test_the_images_a_change_touches(self):
        self.assertEqual(self.images("boards/sticks3/board.toml", "boards/core2-v13/board.toml"), ["esp32-touch-rect", "s3-compact"])
        self.assertEqual(self.images("ui/round/src/lib.rs"), ["s3-round", "p4"])
        self.assertEqual(self.images("drivers/display/st7305/src/lib.rs"), ["s3-epaper"])
        self.assertEqual(self.images("drivers/power/axp192/src/lib.rs"), ["esp32-touch-rect"])


if __name__ == "__main__":
    unittest.main(buffer=True)
