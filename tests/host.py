#!/usr/bin/env python3
"""Every host test of the repository's crates and tools, in one command.

    python3 tests/host.py            # the quick tier: all but the slow suites (seconds after a build)
    python3 tests/host.py all        # every suite (the slow ones run in real time: minutes)
    python3 tests/host.py nettcp ui  # only the crates and tools whose path contains a word
    python3 tests/host.py docs       # only the docs check (tools/doccheck.py: sizes and links)
    python3 tests/host.py shard 2/3  # CI: one of three parallel parts (the docs check runs in part 1)

Each crate's test binaries are built with `cargo test --no-run` (one target directory for all,
$HOST_TEST_TARGET_DIR, default .target/host-test; no debug info and no incremental cache: about
a fifth of the disk) and then run side by side, from the crate's directory as `cargo test`
would. Doc-tests are not run. The slow suites are listed below; they are what a
change to that crate's area, and a release, runs (`all`).

Several invocations at once (other worktrees, other agents) are fine: each worktree has its own
target directory, cargo locks it while it builds, and what the tests of different processes
share (the build server's cache below tools/buildsrv/target, the emulator's PKI in the temp
directory) is safe for concurrent use. A loaded machine makes the run slower, not red.
"""
import concurrent.futures, json, os, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TARGET = os.environ.get("HOST_TEST_TARGET_DIR", os.path.join(ROOT, ".target", "host-test"))
LEAN = {"CARGO_INCREMENTAL": "0", "CARGO_PROFILE_DEV_DEBUG": "0", "CARGO_PROFILE_TEST_DEBUG": "0"}

# path -> cargo test arguments
CRATES = {
    "ui/touch-rect": [], "ui/epaper": [], "ui/compact": [], "ui/round": [], "ui/oled": [],
    "ui/headless": [],
    "crates/uifocus": ["--features", "scenes"],
    "crates/apprt": [], "crates/appsvc": [], "crates/audiokit": [], "crates/callaudio": [],
    "drivers/audio/aw87559": [], "drivers/audio/aw88298": [],
    "drivers/audio/es7210": [], "drivers/audio/es7243e": [], "drivers/audio/es8156": [],
    "drivers/audio/es8311": [],
    "drivers/audio/es8388": [], "drivers/audio/es8389": [], "drivers/audio/pcm5122": [],
    "drivers/audio/tas2780": [], "drivers/audio/tlv320aic3x": [], "drivers/audio/xmos": [],
    "drivers/bus/halbus": [], "drivers/display/dcs-qspi": [], "drivers/display/dcs-spi": [],
    "drivers/display/rgb-panel": [], "drivers/display/dsi-panel": [], "drivers/touch/cst3530": [], "drivers/display/ssd1306": [],
    "drivers/display/ssd16xx": [], "drivers/display/st7305": [],
    "drivers/input/buttons": [], "drivers/led/lp5562": [], "drivers/led/ws2812": [],
    "drivers/misc/aw9523b": [], "drivers/misc/bm8563": [], "drivers/misc/ch32v003-io": [],
    "drivers/misc/m5ioe1": [], "drivers/misc/pcf85063a": [], "drivers/misc/pi4ioe5v6408": [],
    "drivers/misc/shtc3": [], "drivers/misc/si5351": [], "drivers/misc/tca9554": [],
    "drivers/misc/tca9555": [], "drivers/power/axp192": [], "drivers/power/axp2101": [],
    "drivers/power/lipo-gauge": [], "drivers/power/m5pm1": [], "drivers/touch/axs15231b": [], "drivers/touch/cst816": [],
    "drivers/touch/cst92xx": [], "drivers/touch/ft6336u": [], "drivers/touch/gt911": [],
    "drivers/touch/spd2010": [], "drivers/touch/st77922": [], "drivers/touch/touchpoints": [],
    "drivers/touch/tt21100": [], "drivers/testkit": [],
    "crates/chachapoly": ["--features", "mbedtls"], "crates/convo": [], "crates/esphosted": [], "crates/fwupdate": [],
    "crates/grokclient": [], "crates/grokpb": [], "crates/grokvoice": [], "crates/nettcp": [],
    "crates/shell": [], "crates/sonic": ["--features", "sim"],
    "crates/station": [], "crates/stationsim": [], "crates/tlsrec": [], "crates/uikit": [],
    "crates/uimodel": [], "crates/vfs": [], "crates/wakeword": [],
    "tools/boarddesc": [], "tools/buildsrv": [], "tools/callreplay": [], "tools/fakegrok": [], "tools/fwpack": [], "tools/grokctl": [],
    "tools/hostsim": [], "tools/reel": [],
}
# A second build of a crate whose default features differ from what the firmware links.
SHIPPED = {
    "crates/convo": ["--no-default-features", "--test", "avatar"],  # no JPEG avatars
}
# Test binaries that take 8 s or more (measured 2026-12-12 on the build machine, 8 cores); they
# run in real time against in-process servers, or fuzz the flash filesystem.
SLOW = {
    "crates/convo": {"idle", "greeting", "slow_watch", "call", "voice_send"},
    "crates/grokvoice": {"call"},
    "crates/sonic": {"modem"},
    "crates/station": {"apps", "chat", "cloud", "flows", "speech", "update", "wake"},
    "crates/stationsim": {"screens"},
    "crates/vfs": {"flash_fuzz", "flash_powerloss"},
    "tools/grokctl": {"live"},
    "tools/hostsim": {"e2e"},
}

# Seconds to build each crate's tests from a cold target directory, in the order above (measured
# 2026-12-13 on the build machine, 8 cores); `shard` balances CI's parallel parts by them. A crate
# missing here counts as small.
WEIGHT = {
    "crates/station": 178, "crates/convo": 108, "tools/hostsim": 37, "crates/stationsim": 35,
    "tools/grokctl": 32, "crates/appsvc": 31, "crates/grokvoice": 26, "crates/grokclient": 14,
    "tools/fakegrok": 12,
}

# Run after the rest, alone.
ALONE = {("tools/grokctl", "live")}


# Binaries of the tools that other tests start (hostsim's e2e: FAKEGROK_BIN, BUILDSRV_BIN), from
# their own test builds: else such a test builds them again with other features, and the next
# run rebuilds both.
TOOL_BINS = {}


def build(path, args):
    """The crate's test binaries: [(name, executable)]."""
    env = dict(os.environ, CARGO_TARGET_DIR=TARGET, **LEAN)
    p = subprocess.run(["cargo", "test", "--no-run", "--message-format=json", *args],
                       cwd=os.path.join(ROOT, path), env=env, capture_output=True, text=True)
    if p.returncode != 0:
        sys.stderr.write(p.stderr[-4000:])
        raise SystemExit(f"host.py: {path}: build failed")
    out = []
    for line in p.stdout.splitlines():
        try:
            m = json.loads(line)
        except ValueError:
            continue
        if m.get("reason") == "compiler-artifact" and m.get("executable"):
            if m["profile"]["test"]:
                out.append((m["target"]["name"], m["executable"]))
            elif m["target"]["kind"] == ["bin"]:
                TOOL_BINS[m["target"]["name"].upper() + "_BIN"] = m["executable"]
    return out


def run(path, name, exe):
    # (as under `cargo test`: a test that builds another tool, hostsim's e2e, builds it here)
    env = dict(os.environ, CARGO_MANIFEST_DIR=os.path.join(ROOT, path), CARGO_TARGET_DIR=TARGET,
               **LEAN, **TOOL_BINS)
    t0 = time.time()
    p = subprocess.run([exe, "-q"], cwd=os.path.join(ROOT, path), env=env,
                       capture_output=True, text=True)
    return path, name, p.returncode, time.time() - t0, p.stdout + p.stderr


def shard(spec):
    """The crates of part k of n: heaviest first, each to the lightest part so far."""
    k, n = (int(x) for x in spec.split("/"))
    if not 1 <= k <= n:
        raise SystemExit(f"host.py: no shard {spec}")
    parts = [[0, []] for _ in range(n)]
    for path in sorted(CRATES, key=lambda p: -WEIGHT.get(p, 5)):
        part = min(parts, key=lambda q: q[0])
        part[0] += WEIGHT.get(path, 5)
        part[1].append(path)
    return parts[k - 1][1]


def main():
    words = sys.argv[1:]
    every = "all" in words
    words = [w for w in words if w != "all"]
    part = None
    if "shard" in words:
        i = words.index("shard")
        spec = words[i + 1] if i + 1 < len(words) else ""
        part = shard(spec)
        words = words[:i] + words[i + 2:]
    unknown = [w for w in words if w != "docs" and not any(w in p for p in CRATES)]
    if unknown:
        raise SystemExit(f"host.py: no crate or tool matches {' '.join(unknown)}")
    crates = {p: a for p, a in CRATES.items()
              if (not words or any(w in p for w in words)) and (part is None or p in part)}
    docs_failed = 0
    if (not words and (part is None or spec.startswith("1/"))) or "docs" in words:
        docs_failed = subprocess.run([sys.executable, os.path.join(ROOT, "tools", "doccheck.py")]).returncode
    t0 = time.time()
    jobs = []
    for path, args in crates.items():
        for name, exe in build(path, args):
            if every or name not in SLOW.get(path, ()):
                jobs.append((path, name, exe))
        if path in SHIPPED:
            jobs += [(path, name + " (shipped)", exe) for name, exe in build(path, SHIPPED[path])]
    built = time.time() - t0
    failed = []

    def report(path, name, code, secs, out):
        if code != 0:
            failed.append((path, name))
            sys.stdout.write(out[-6000:])
        if code != 0 or secs > 5:
            print(f"{'FAILED' if code else 'slow  '} {path} {name} ({secs:.1f} s)")

    alone = [j for j in jobs if j[:2] in ALONE]
    with concurrent.futures.ThreadPoolExecutor(os.cpu_count() or 4) as pool:
        for r in pool.map(lambda j: run(*j), [j for j in jobs if j[:2] not in ALONE]):
            report(*r)
    for j in alone:
        report(*run(*j))
    print(f"host.py: {len(jobs)} test binaries of {len(crates)} crates and tools, "
          f"{len(failed)} failed; build {built:.0f} s, run {time.time() - t0 - built:.0f} s"
          f"{'' if every else ' (quick tier: `all` adds the slow suites)'}")
    sys.exit(1 if failed or docs_failed else 0)


if __name__ == "__main__":
    main()
