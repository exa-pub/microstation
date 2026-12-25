#!/usr/bin/env python3
"""An update over the air on any board, in m5emu: the station finds the newer release by its
own board id, downloads its package over WiFi, installs it in the other slot, restarts into it on
trial and confirms it. One run per flash layout is enough (tests/e2e_update.py has the hard cases,
on the Core2): an S3 with 8, 16 and 32 MB, a P4.

    STATION_BOARD=cores3 python3 tests/update_board.py              # build, then run
    STATION_BOARD=cores3 python3 tests/update_board.py --no-build
    STATION_BOARD=epaper-1in54-v2 python3 tests/update_board.py --to s3-epaper
                                    # the newer release is the board's shared image, and the flash has no id

The server is laid out as GitHub's releases, redirects included, and also has another board's
manifest with a newer version. WiFi comes from the console (`console-join`). Needs m5emu ($M5EMU,
tools/ci/m5emu.sh) and for a P4 its co-processor's firmware (tests/harness/board.py). About five
minutes. Evidence: tests/evidence/update_board/<id>/.
"""
import os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tests", "harness"))
sys.path.insert(0, os.path.join(ROOT, "tools", "boarddesc"))
import board  # noqa: E402
import m5emu  # noqa: E402
os.environ.setdefault("M5EMU", m5emu.m5emu_path())
os.environ["STATION_CONSOLE"] = board.CONSOLE
from m5emu_harness import Emu  # noqa: E402

ID = board.ID
OLD, NEW = "1.4.0", "1.5.0"
# what the newer release was built as: the board's own image or a shared one
TO = sys.argv[sys.argv.index("--to") + 1] if "--to" in sys.argv else ID
HOST = os.environ.get("STATION_TEST_HOST", "172.17.0.1")
PORT = int(os.environ.get("UPDATE_PORT", "18521"))
OUT = os.path.join(ROOT, ".target", "update-board", ID)
WWW = os.path.join(OUT, "www")
EVIDENCE = os.path.join(ROOT, "tests", "evidence", "update_board", ID)
FWPACK = os.path.join(ROOT, ".target", "fwpack", "release", "fwpack")
AP_SSID, AP_PASSWORD = "M5EMU", "m5emu-wifi"   # m5emu's test access point


def fwpack(*args):
    subprocess.run([FWPACK, *args], check=True, stdout=subprocess.DEVNULL)


def build():
    env = dict(os.environ, STATION_API_BASE="off", STATION_TIME_HOST=HOST, STATION_TIME_PORT=str(PORT), STATION_TIME_PATH="/",
               STATION_UPDATE_URL=f"http://{HOST}:{PORT}/releases", STATION_UPDATE_FIRST_S="20", STATION_UPDATE_HEALTH_S="60",
               STATION_DIM="off")
    env.setdefault("CARGO_TARGET_DIR", os.path.join(ROOT, ".target", "boards", f"fw-{board.SOC}"))
    os.makedirs(OUT, exist_ok=True)
    for v, image in ((NEW, TO), (OLD, ID)):
        subprocess.run([os.path.join(ROOT, "firmware", "build.sh"), image, "--features", "console-join"],
                       env=dict(env, STATION_FW_VERSION=v, OUT=os.path.join(OUT, f"{v}.bin")), check=True, stdout=subprocess.DEVNULL)
    subprocess.run(["cargo", "build", "-q", "--release", "--locked", "--target-dir", os.path.join(ROOT, ".target", "fwpack")],
                   cwd=os.path.join(ROOT, "tools", "fwpack"), check=True)


def publish():
    """GitHub's layout (firmware/release.sh): the package by its release, the manifest in the latest one."""
    shutil.rmtree(WWW, ignore_errors=True)
    release, latest = os.path.join(WWW, "releases", "download", f"v{NEW}"), os.path.join(WWW, "releases", "latest", "download")
    os.makedirs(release)
    os.makedirs(latest)
    pkg = os.path.join(release, f"{ID}-{NEW}.gbfw")
    fwpack("pack", "--image", os.path.join(OUT, f"{NEW}.app.bin"), "--chip", board.SOC, "--board", ID, "--build", NEW, "-o", pkg)
    manifest = os.path.join(latest, f"manifest-{ID}.json")
    fwpack("manifest", "--base-url", f"http://{HOST}:{PORT}/releases/download/v{NEW}", "-o", manifest, pkg)
    with open(manifest) as f:
        other = f.read().replace(ID, "other-board").replace(NEW, "1.6.0")
    with open(os.path.join(latest, "manifest-other-board.json"), "w") as f:
        f.write(other)
    return os.path.getsize(pkg)


def run():
    size = publish()
    requests = os.path.join(EVIDENCE, "requests.log")
    server = subprocess.Popen([sys.executable, os.path.join(ROOT, "crates", "fwupdate", "emu", "serve.py"), WWW, "--port", str(PORT),
                               "--bind", HOST, "--redirects", "--log", requests], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    slot = "%#x" % board.PARTITIONS["ota_1"][0]
    notes, pos = [], 0
    try:
        with Emu([os.path.join(OUT, f"{OLD}.bin")], device=board.DEVICE, args=["--seed", "1", *board.EMU_ARGS],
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
            # (the network of the settings, not asked for again)
            wait(r'wifi: connected ssid="M5EMU"')
            wait(rf"fwupdate: firmware {re.escape(NEW)} confirmed")
    finally:
        server.terminate()
        server.wait()
    with open(requests) as f:
        served = [(p, int(s)) for p, s in re.findall(r"^GET (\S+?)\?\S* status=200 sent=(\d+)", re.sub(r" from=0", "", f.read()), re.M)]
    want = [f"/assets/releases/latest/download/manifest-{ID}.json", f"/assets/releases/download/v{NEW}/{ID}-{NEW}.gbfw"]
    if [p for p, _ in served[:2]] != want or served[1][1] != size or written != size - 128:
        sys.exit(f"FAIL {ID}: the server saw {served}, wanted {want}; {written} bytes written of a package of {size}")
    return notes + [f"          {p}: {n} bytes" for p, n in served[:2]]


def main():
    if "--no-build" not in sys.argv:
        build()
    shutil.rmtree(EVIDENCE, ignore_errors=True)
    os.makedirs(EVIDENCE)
    notes = run()
    text = "\n".join([f"{ID} ({board.SOC}, {board.FLASH_SIZE >> 20} MB)", *notes, "update_board: ok"])
    with open(os.path.join(EVIDENCE, "result.txt"), "w") as f:
        f.write(text + "\n")
    print(text)


if __name__ == "__main__":
    main()
