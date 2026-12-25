#!/usr/bin/env python3
"""An update over the air on any board, in m5emu: the station finds the newer release by its image,
downloads its package over WiFi, installs it in the other slot, restarts into it on trial and
confirms it. One run per flash layout is enough (tests/e2e_update.py has the hard cases, on the
Core2): an S3 with 8, 16 and 32 MB, a P4.

    STATION_BOARD=cores3 python3 tests/update_board.py              # build, then run
    STATION_BOARD=cores3 python3 tests/update_board.py --no-build
    STATION_BOARD=cores3 python3 tests/update_board.py --crash      # the newer one panics at its
                                        # start: the station goes back to the old one
    STATION_BOARD=core2-v13 python3 tests/update_board.py --from old.bin
                                        # from a merged image built before v0.6.0 (version 1.4.0,
                                        # with the environment below), which asks by its board's id

The release files are firmware/release.sh's, on a server laid out as GitHub's releases, redirects
included. It also has another image's manifest with a newer version, and in the image's own one a
newer version for other boards. WiFi comes from the console (`console-join`). Needs m5emu ($M5EMU,
tools/ci/m5emu.sh) and for a P4 its co-processor's firmware (tests/harness/board.py). About five
minutes. Evidence: tests/evidence/update_board/<id>/.
"""
import glob, json, os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tests", "harness"))
sys.path.insert(0, os.path.join(ROOT, "tools", "boarddesc"))
import board  # noqa: E402
import m5emu  # noqa: E402
os.environ.setdefault("M5EMU", m5emu.m5emu_path())
os.environ["STATION_CONSOLE"] = board.CONSOLE
from m5emu_harness import Emu  # noqa: E402

ID, IMAGE = board.ID, board.IMAGE
OLD, NEW = "1.4.0", "1.5.0"
CRASH = "--crash" in sys.argv
FROM = sys.argv[sys.argv.index("--from") + 1] if "--from" in sys.argv else None
HOST = os.environ.get("STATION_TEST_HOST", "172.17.0.1")
PORT = int(os.environ.get("UPDATE_PORT", "18521"))
OUT = os.path.join(ROOT, ".target", "update-board", ID)
WWW = os.path.join(OUT, "www")
RELEASE = os.path.join(WWW, "releases", "download", f"v{NEW}")
EVIDENCE = os.path.join(ROOT, "tests", "evidence", "update_board", ID)
AP_SSID, AP_PASSWORD = "M5EMU", "m5emu-wifi"   # m5emu's test access point
# who the station asks for: its image, before v0.6.0 its board
ASK = ID if FROM else IMAGE


def build():
    env = dict(os.environ, STATION_API_BASE="off", STATION_TIME_HOST=HOST, STATION_TIME_PORT=str(PORT), STATION_TIME_PATH="/",
               STATION_UPDATE_URL=f"http://{HOST}:{PORT}/releases", STATION_UPDATE_FIRST_S="20", STATION_UPDATE_HEALTH_S="60",
               STATION_DIM="off")
    env.setdefault("CARGO_TARGET_DIR", os.path.join(ROOT, ".target", "boards", f"fw-{board.SOC}"))
    shutil.rmtree(OUT, ignore_errors=True)
    os.makedirs(OUT)
    firmware = os.path.join(ROOT, "firmware")
    subprocess.run([os.path.join(firmware, "release.sh"), IMAGE, f"v{NEW}", RELEASE], check=True, stdout=subprocess.DEVNULL,
                   env=dict(env, TEST_RELEASES=env["STATION_UPDATE_URL"], TEST_FEATURES="console-join",
                            STATION_TEST_CRASH_ON_TRIAL="1" if CRASH else ""))
    if not FROM:
        subprocess.run([os.path.join(firmware, "build.sh"), ID, "--features", "console-join"], check=True, stdout=subprocess.DEVNULL,
                       env=dict(env, CARGO_PROFILE_RELEASE_DEBUG="0", STATION_FW_VERSION=OLD, OUT=os.path.join(OUT, f"{OLD}.bin")))


def publish():
    """The latest release's manifests: as they are, and what the station must leave alone."""
    latest = os.path.join(WWW, "releases", "latest", "download")
    os.makedirs(latest, exist_ok=True)
    for path in glob.glob(os.path.join(RELEASE, "manifest-*.json")):
        with open(path) as f:
            m = json.load(f)
        r = m["releases"][0]
        m["releases"].insert(0, dict(r, version="1.6.0", url="not-for-you.gbfw", boards=["other-board"]))
        if not FROM:
            with open(os.path.join(latest, os.path.basename(path)), "w") as f:
                json.dump(m, f)
        else:
            shutil.copy(path, latest)
    with open(os.path.join(latest, "manifest-other-image.json"), "w") as f:
        json.dump(dict(m, board="other-image", releases=[dict(r, version="1.6.0")]), f)
    return os.path.getsize(os.path.join(RELEASE, f"{ASK}-{NEW}.gbfw"))


def run():
    size = publish()
    requests = os.path.join(EVIDENCE, "requests.log")
    server = subprocess.Popen([sys.executable, os.path.join(ROOT, "crates", "fwupdate", "emu", "serve.py"), WWW, "--port", str(PORT),
                               "--bind", HOST, "--redirects", "--log", requests], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    slot = "%#x" % board.PARTITIONS["ota_1"][0]
    notes, pos = [], 0
    try:
        with Emu([FROM or os.path.join(OUT, f"{OLD}.bin")], device=board.DEVICE, args=["--seed", "1", *board.EMU_ARGS],
                 log_path=os.path.join(EVIDENCE, "console.log")) as emu:
            def wait(pattern, timeout=600):
                nonlocal pos
                rx, end = re.compile(pattern), time.time() + timeout
                while True:
                    log = re.sub(r"\x1b\[[0-9;]*m", "", bytes(emu.uart).decode(errors="replace"))
                    if m := rx.search(log, pos):
                        pos = m.end()
                        notes.append(f"{emu.emu_time():6.1f} s  {m.group(0).strip()}")
                        return m
                    if server.poll() is not None or time.time() > end:
                        sys.exit(f"FAIL {ID}: no {pattern!r}; tail:\n{log[-2500:]}")
                    time.sleep(0.1)

            wait(rf"boot: slot ota_0, firmware {re.escape(OLD)}")
            if board.EMU_ARGS:
                wait(r"wifi: co-processor up")
            else:
                emu.sleep_emu(5, timeout=300)
            emu.serial(f"join {AP_SSID}")
            wait(r"send the password as the next line")
            emu.serial(AP_PASSWORD)
            wait(r'wifi: connected ssid="M5EMU"')
            written = int(wait(r"update: writing (\d+) bytes").group(1))
            wait(rf"fwupdate: {re.escape(NEW)} staged in ota_1", timeout=1800)
            wait(rf"update: restarting into {re.escape(NEW)}")
            wait(rf"boot: Loaded app from partition at offset {slot}")
            wait(rf"boot: slot ota_1, firmware {re.escape(NEW)} on trial, boot 1 of 3")
            if CRASH:
                wait(rf"boot: slot ota_0, firmware {re.escape(OLD)}; update {re.escape(NEW)} \S+")
                wait(rf"fwupdate: firmware {re.escape(NEW)} .*; back on {re.escape(OLD)}")
            # (the network of the settings, not asked for again)
            wait(r'wifi: connected ssid="M5EMU"')
            if not CRASH:
                wait(rf"fwupdate: firmware {re.escape(NEW)} confirmed")
    finally:
        server.terminate()
        server.wait()
    with open(requests) as f:
        served = [(p, int(s)) for p, s in re.findall(r"^GET (\S+?)\?\S* status=200 sent=(\d+)", re.sub(r" from=0", "", f.read()), re.M)]
    want = [f"/assets/releases/latest/download/manifest-{ASK}.json", f"/assets/releases/download/v{NEW}/{ASK}-{NEW}.gbfw"]
    if [p for p, _ in served[:2]] != want or served[1][1] != size or written != size - 128:
        sys.exit(f"FAIL {ID}: the server saw {served}, wanted {want}; {written} bytes written of a package of {size}")
    return notes + [f"          {p}: {n} bytes" for p, n in served[:2]]


def main():
    if "--no-build" not in sys.argv:
        build()
    shutil.rmtree(EVIDENCE, ignore_errors=True)
    os.makedirs(EVIDENCE)
    notes = run()
    text = "\n".join([f"{ID} on {IMAGE} ({board.SOC}, {board.FLASH_SIZE >> 20} MB)", *notes, "update_board: ok"])
    with open(os.path.join(EVIDENCE, "result.txt"), "w") as f:
        f.write(text + "\n")
    print(text)


if __name__ == "__main__":
    main()
