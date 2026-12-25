#!/usr/bin/env python3
"""End-to-end tests of the firmware self-update on the real firmware images in m5emu: the real
second-stage bootloader, the real flash driver, real HTTP downloads from a static server
(`crates/fwupdate/emu/serve.py`) that redirects as GitHub Releases do (two 302s, the second to
a signed URL of about 1 KB), and `tools/fakegrok` as the backend and the bot.

Four images are built from one tree (`tests/run.sh update`): 1.4.0 (the merged image every
test starts from), 1.5.0, its release candidate 1.5.0-rc.1, and 1.6.0 that panics when it is
started on trial. Their packages and manifests are in tests/.cache/upd/; the server lays them out
as GitHub's releases: the stable channel's manifest in `releases/latest/download/`, the
candidates' in `releases/download/rc/`. The update timing of the images is the product's, except
for the first check (5 s after boot instead of 2-10 min) and the trial's deadline (60 s instead
of 10 min); a station restarts "when idle" as in the product (a minute after boot and after the
last touch, half a minute after the bot's last request).

Five scenarios: a real update, power cuts during the installation, a broken release that is
undone by itself, a package the bot uploads with the confirmation on the device, and "Release
candidates": switched on, a candidate taken, switched off, the release taken over it. (Resume after
dropped connections, Ask mode, refusals and "not idle" are covered on the host:
crates/station/tests/update.rs.)

Built on the stage-3 suite (its lab and runner). Evidence: tests/evidence/upd_<test>/ (uart0.log,
requests.log of the update server, screenshots, measurements.txt); what the last run printed:
tests/evidence/upd_results.txt.
"""
import os, re, shutil, socket, subprocess, sys, time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "harness"))
import board
import e2e_stage3 as s3
import e2e_cloud as cloud
from e2e_cloud import expect
from station import HOST_ADDR, ROOT, Failure, plain

PORT_BASE = int(os.environ.get("UPDATE_EMU_PORT", "18190"))      # one emulator per test: +0 .. +4
UPDATE_PORT = int(os.environ.get("UPDATE_PORT", "18198"))        # compiled into the images
# the package's name, and the manifest's ($UPDATE_ID=core2-v13: an image from before v0.6.0 reads its board's own)
ASK = os.environ.get("UPDATE_ID", board.IMAGE)
MANIFEST = f"manifest-{ASK}.json" if "UPDATE_ID" in os.environ else "manifest.json"
UPD = os.path.join(cloud.CACHE, "upd")                           # packages, manifests, ELF files
SERVE = os.path.join(ROOT, "crates/fwupdate/emu/serve.py")
VN, VN1, VN2 = "1.4.0", "1.5.0", "1.6.0"                         # running, newer, newer and broken
VRC = "1.5.0-rc.1"                                               # the candidate of 1.5.0
CHANNELS = {"stable": "releases/latest/download", "rc": "releases/download/rc"}
SLOT_OFFSET = {"ota_0": "0x20000", "ota_1": "0x420000"}
TS = r"INFO \((\d+)\) - "                                        # a log line's time stamp (ms since boot)

TESTS = []


def test(fn):
    TESTS.append(fn)
    return fn


def package(version):
    with open(os.path.join(UPD, f"{ASK}-{version}.gbfw"), "rb") as f: return f.read()


class Site:
    """The update source: a directory served on the address the images were built for, every
    file behind two redirects as on GitHub."""
    def __init__(self, lab_dir):
        self.root = os.path.join(lab_dir, "www")
        for path in CHANNELS.values():
            os.makedirs(os.path.join(self.root, path), exist_ok=True)
        self.log_path = os.path.join(lab_dir, "requests.log")
        self.proc = None
        for channel in CHANNELS:
            self.publish(VN, channel)        # nothing newer than what runs
        s = socket.socket()
        try:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind((HOST_ADDR, UPDATE_PORT))
        except OSError:
            raise Failure(f"port {UPDATE_PORT} is in use: another update test run is active") from None
        finally:
            s.close()
        cmd = [sys.executable, SERVE, self.root, "--port", str(UPDATE_PORT), "--bind", HOST_ADDR, "--log", self.log_path, "--redirects"]
        self.proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        end = time.time() + 20
        while True:
            try:
                socket.create_connection((HOST_ADDR, UPDATE_PORT), timeout=1).close()
                break
            except OSError:
                if self.proc.poll() is not None or time.time() > end:
                    self.close()
                    raise Failure("the update server did not start") from None
                time.sleep(0.05)

    def close(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try: self.proc.wait(5)
            except subprocess.TimeoutExpired: self.proc.kill()

    def publish(self, version, channel="stable"):
        """The channel's manifest lists exactly this release (the package first, the manifest
        last; the package beside it, as the manifest names it relatively)."""
        d = os.path.join(self.root, CHANNELS[channel])
        name = f"{ASK}-{version}.gbfw"
        if not os.path.exists(os.path.join(d, name)):
            shutil.copyfile(os.path.join(UPD, name), os.path.join(d, name))
        tmp = os.path.join(d, "manifest.tmp")
        shutil.copyfile(os.path.join(UPD, f"manifest-{version}.json"), tmp)
        os.replace(tmp, os.path.join(d, MANIFEST))

    def requests(self, what=""):
        """The server's log: [(path, from, status, bytes sent)] of the requests whose path
        contains `what` (the redirects left out: `redirects`)."""
        out = []
        if not os.path.exists(self.log_path): return out
        with open(self.log_path) as f:
            for line in f:
                m = re.match(r"GET (\S+)(?: from=(\d+))? status=(\d+)(?: sent=(\d+))?", line)
                if m and what in m.group(1) and m.group(3) != "302":
                    out.append((m.group(1), int(m.group(2) or 0), int(m.group(3)), int(m.group(4) or 0)))
        return out

    def packages(self): return self.requests(".gbfw")

    def redirects(self, what=""):
        """The paths that were answered with a redirect, of the requests whose path contains `what`."""
        if not os.path.exists(self.log_path): return []
        with open(self.log_path) as f:
            return [m.group(1) for m in (re.match(r"GET (\S+) status=302", line) for line in f) if m and what in m.group(1)]


class Lab(s3.Lab):
    """The stage-3 lab on the 1.4.0 image, with the update source beside it."""
    def __init__(self, name, port, settings=()):
        for f in (os.path.join(UPD, f"{ASK}-{v}.gbfw") for v in (VN, VN1, VN2, VRC)):
            if not os.path.exists(f): raise cloud.Skip(f"{f} is missing: run tests/run.sh update without SKIP_BUILD")
        super().__init__(name, port, settings=settings, prefix="upd_")
        try:
            self.site = Site(self.dir)
        except BaseException:
            super().__exit__(cloud.Skip, None, None)
            raise

    def __exit__(self, kind, exc, tb):
        try: self.site.close()
        finally: super().__exit__(kind, exc, tb)

    # ---------------------------------------------------------------- the console and the log
    def console(self, line, pattern=r"console: fwupdate: exit (\d+)", timeout=120):
        """A line on the firmware's serial console (the owner's): -> the log it produced."""
        mark = self.rig.mark()
        self.rig.emu.serial(line)
        m = self.wait(pattern, mark, timeout=timeout)
        return plain(bytes(self.rig.emu.uart[mark:m.end()]))

    def status(self):
        """`fwupdate status` on the console -> {key: value}."""
        text = self.console("fwupdate status")
        return dict(re.findall(r"console: ([a-z_]+): ([^\r\n]*)", text))

    def ms(self, pattern, since, timeout):
        """Wait for a log line and return (its time stamp in ms since that boot, the match)."""
        m = self.wait(TS + pattern, since, timeout=timeout)
        return int(m.group(1)), m

    def emu_wait(self, seconds):
        self.rig.emu.sleep_emu(seconds, timeout=max(120, seconds * 60))

    def sign_in_and_come_online(self):
        self.boot_signed_in()
        self.note("measurements.txt", f"signed in and online {self.emu_s():.0f} emulated s after power-on")

    def restart(self, what):
        """The reset button (flash kept): -> the log mark of the new boot."""
        mark = self.reset()
        self.note("measurements.txt", f"reset: {what}")
        return mark

    def progress(self, at_least, since, timeout=1800):
        """Wait until the download has got as far as `at_least` percent (asked on the console)."""
        self.wait(r"update: writing \d+ bytes", since, timeout=timeout)
        end = time.time() + timeout
        while True:
            state = self.status().get("state", "")
            m = re.match(r"downloading \S+ \((\d+)%\)", state)
            if m and int(m.group(1)) >= at_least: return int(m.group(1))
            if not m and "downloading" not in state:
                raise Failure(f"[{self.name}] the download is over before {at_least} % were seen: state {state!r}")
            if time.time() > end: raise Failure(f"[{self.name}] the download did not reach {at_least} % within {timeout} s: {state!r}")
            time.sleep(0.3)

    # ---------------------------------------------------------------- the steps of an update
    def staged(self, version, since, timeout=2400, slot="ota_1"):
        ms, m = self.ms(rf"fwupdate: {re.escape(version)} staged in {slot}", since, timeout)
        return ms, m

    def switched(self, version, since, timeout=1200):
        """Selected for the next boot, then the station's own restart: -> the mark of that."""
        self.wait(rf"fwupdate: {re.escape(version)} selected for the next boot", since, timeout=timeout)
        m = self.wait(rf"update: restarting into {re.escape(version)}", since, timeout=120)
        self.reboots += 1
        return m.end()

    def trial(self, version, since, attempt=1, slot="ota_1", timeout=600):
        """The bootloader starts the new slot and the firmware finds itself on trial."""
        b = self.wait(rf"boot: Loaded app from partition at offset {SLOT_OFFSET[slot]}", since, timeout=timeout)
        m = self.wait(rf"boot: slot {slot}, firmware {re.escape(version)} on trial, boot {attempt} of 3", b.end(), timeout=timeout)
        return m.end()

    def confirmed(self, version, since, timeout=900):
        ms, m = self.ms(rf"fwupdate: firmware {re.escape(version)} confirmed", since, timeout)
        return ms, m.end()

    def expect_running(self, version, slot):
        """Asked through the bot's shell: the version, the slot, nothing in progress."""
        out = self.fake.ok("fwupdate status")
        st = dict(re.findall(r"^([a-z_]+): (.*)$", out, re.M))
        expect((st.get("version"), st.get("slot"), st.get("state")) == (version, slot, "idle"),
               f"[{self.name}] `fwupdate status` says {out!r}, expected {version} in {slot}, idle")
        expect(self.fake.ok("cat /proc/fwupdate").startswith(f"version: {version}\nboard: core2-v13\nslot: {slot}\n"), "/proc/fwupdate differs from `fwupdate status`")
        version_line = self.fake.ok("cat /proc/version")
        expect(f"MicroStation {version} " in version_line and version_line.rstrip().endswith(f"slot {slot}"), f"/proc/version: {version_line!r}")
        return st

    def candidates(self, label, on):
        """Home -> Settings -> About: switch "Release candidates" to `on`; back home once the
        setting is saved."""
        rig = self.rig
        # (not open_settings: the list keeps its scroll position within a boot)
        mark = rig.mark()
        rig.key("C")
        self.wait(r"ui: route Settings", mark, timeout=60)
        rig.settle(5)
        rig.scroll_to_text("About")
        rig.tap_text("About")
        rig.wait_text("Check now", timeout=60)
        rig.scroll_to_text("Release candidates")
        rig.settle(3)
        mark = rig.mark()
        rig.tap_text("Release candidates")
        self.wait(r"station: settings saved", mark, timeout=120)
        rig.shot(label)
        self.back_home()
        st = self.status()
        expect(st.get("channel") == ("candidates" if on else "stable"), f"[{self.name}] channel after the switch: {st}")

    def about(self, label, version, slot, also=()):
        """Home -> Settings -> About: the board's name, the version line (and more) on the glass;
        back home."""
        rig = self.rig
        self.open_settings()
        rig.scroll_to_text("About")
        rig.tap_text("About")
        rig.wait_text("Check now", timeout=60)
        rig.settle(5)
        shot = rig.shot(label)
        for text in ("M5Stack Core2 v1.3", f"Version {version}", slot, *also):
            expect(rig.find_text(text, shot), f"[{self.name}] About does not show {text!r} ({shot})")
        self.back_home()
        return shot

    def finish(self, panics=0):
        """As every cloud test ends, except that a firmware that panics on purpose has logged
        its panic as an error."""
        if panics == 0: return super().finish()
        self.fake.assert_clean()
        st = self.rig.check_health(reboots=self.reboots, panics=panics)
        if self.findings: raise Failure(f"[{self.name}] " + "\n".join(self.findings))
        return st


def no_log(lab, pattern, since, what):
    m = re.search(pattern, lab.rig.log_plain(since))
    expect(m is None, f"[{lab.name}] {what}: the log has {m.group(0)!r}" if m else "")


def exec_long(fake, command, wait=2400):
    """A shell request that may take minutes (its soft time-out is not 30 s): -> the request id."""
    return fake.enqueue({"kind": "shell", "command": command, "timeout_ms": wait * 1000, "hard_timeout_ms": wait * 1000})


# ------------------------------------------------------------------------------------------ (a)
@test
def test_a_automatic_update(port):
    """A real automatic update 1.4.0 -> 1.5.0: found by the periodic check, downloaded over
    HTTP, written to the other slot, verified there, selected; the station restarts by itself
    when idle; the bootloader starts the new slot; the firmware confirms itself. Settings,
    the sign-in and the files survive. Heap and stack while it happens are written down."""
    with Lab("a_automatic_update", port) as lab:
        rig, fake, site = lab.rig, lab.fake, lab.site
        lab.sign_in_and_come_online()
        lab.expect_running(VN, "ota_0")
        lab.about("about_before", VN, "ota_0")
        # what must survive: a file, a setting, the session
        mark = rig.mark()
        fake.ok("echo kept > /home/kept.txt; backlight 40")
        lab.wait(r"station: settings saved", mark, timeout=120)
        idle = lab.mem("online, before the update")
        expect(site.packages() == [], f"a package was fetched although nothing newer is published: {site.requests()}")

        site.publish(VN1)
        boot = lab.restart("the first check of the new boot finds 1.5.0")
        t_write, m = lab.ms(r"update: writing (\d+) bytes", boot, 600)
        image_len = int(m.group(2))
        during = lab.mem("while 1.5.0 is downloaded and written")
        t_staged, _ = lab.staged(VN1, boot)
        after_download = lab.mem("1.5.0 staged")
        restart = lab.switched(VN1, boot)
        # the stack high-water marks of the boot that checked, downloaded and switched (the
        # heartbeat prints them at 5 s, 25 s, then every two minutes)
        stacks = re.findall(TS + cloud.STACK_RX, plain(bytes(rig.emu.uart[boot:restart])))
        if stacks:
            at, used, size, used1, size1 = (int(v) for v in stacks[-1])
            lab.note("measurements.txt", f"STACK {at / 1000:.0f} s into the boot that updated: main used {used} of {size} B, core 1 used {used1} of {size1} B")
        m = re.search(TS + r"fwupdate: 1\.5\.0 selected for the next boot", rig.log_plain(boot))
        t_selected = int(m.group(1))
        new = lab.trial(VN1, restart)
        t_confirmed, _ = lab.confirmed(VN1, new)
        lab.online(since=new)

        # ---- the new firmware, with everything the old one had
        st = lab.expect_running(VN1, "ota_1")
        expect(st.get("mode") == "automatic", f"mode: {st}")
        expect(fake.ok("cat /home/kept.txt") == "kept\n", "the file did not survive the update")
        expect(len(fake.get("logins")) == 1, "the station signed in again after the update")
        # (the brightness the bot set, and the WiFi network)
        rig.wait_log(r"station: settings loaded: volume \d+ brightness 40 saved networks 1", timeout=60, since=new)
        lab.about("about_after", VN1, "ota_1")
        # ---- what the update server saw: the manifest per check, the package once, whole
        pk = site.packages()
        size = len(package(VN1))
        expect(len(pk) == 1 and pk[0][1:] == (0, 200, size), f"package requests: {pk} (the package has {size} bytes)")
        # (through both redirects: the release URL, then the signed one)
        hops = site.redirects(".gbfw")
        expect(len(hops) == 2 and pk[0][0].startswith("/assets/") and len(pk[0][0]) > 900, f"package redirects: {hops}, then {pk[0][0][:80]}...")
        whole = int.from_bytes(package(VN1)[40:44], "little")      # (the header's image length)
        expect(image_len == whole, f"the station wrote {image_len} bytes, the image has {whole}")
        lab.note("measurements.txt", f"update {VN} -> {VN1}: image {image_len} bytes; first page written {t_write / 1000:.1f} s after boot, "
                                     f"staged (downloaded, written, read back and hashed) at {t_staged / 1000:.1f} s = {(t_staged - t_write) / 1000:.1f} emulated s "
                                     f"({image_len / max(t_staged - t_write, 1):.0f} kB/s), selected at {t_selected / 1000:.1f} s (idle rule: a minute after boot), "
                                     f"confirmed {t_confirmed / 1000:.1f} s after the new firmware's boot")
        lab.note("measurements.txt", f"heap while downloading against before: internal {idle[0] - during[0]:+d} B less free, PSRAM {idle[2] - during[2]:+d} B less free; "
                                     f"staged: internal {idle[0] - after_download[0]:+d}, PSRAM {idle[2] - after_download[2]:+d}")
        lab.mem("after the update, online on 1.5.0")
        lab.finish()


# ------------------------------------------------------------------------------------------ (b)
@test
def test_b_power_cuts(port):
    """The power is cut (the emulator's power-on reset) at the moments that matter: in the
    middle of the download, right after the image is staged, right after it is selected for
    the next boot, and during the trial. The station always comes back and ends on the new
    firmware, confirmed."""
    with Lab("b_power_cuts", port) as lab:
        rig, fake, site = lab.rig, lab.fake, lab.site
        lab.sign_in_and_come_online()
        site.publish(VN1)
        boot = lab.restart("the first check of the new boot finds 1.5.0")
        seen = lab.progress(40, boot)
        boot = lab.restart(f"power cut in the middle of the download ({seen} %)")
        lab.wait(r"fwupdate: resuming 1\.5\.0 at \d+ of", boot, timeout=600)
        lab.staged(VN1, boot)
        boot = lab.restart("power cut right after the image was staged")
        # (the record says "staged": no second download; the image is hashed again, then selected)
        lab.wait(r"fwupdate: 1\.5\.0 selected for the next boot", boot, timeout=1200)
        boot = lab.restart("power cut right after the image was selected for the next boot")
        new = lab.trial(VN1, boot, attempt=1)
        boot = lab.restart("power cut during the trial, before the firmware confirmed itself")
        new = lab.trial(VN1, boot, attempt=2)
        lab.confirmed(VN1, new)
        lab.online(since=new)
        lab.expect_running(VN1, "ota_1")
        pk = site.packages()
        expect(len(pk) == 2 and pk[1][1] > 0, f"package requests: {pk}")
        # four cuts; five resets if the station's own restart (two seconds after "selected")
        # was quicker than the test's
        seen = rig.emu.get_state()["reboots"]
        expect(seen in (4, 5), f"{seen} resets")
        lab.reboots = seen
        lab.finish()


# ------------------------------------------------------------------------------------------ (c)
@test
def test_c_rollback(port):
    """A broken release (1.6.0 panics when it is started on trial): the station installs it,
    it crashes at each of its three trial boots, the fourth boot gives it up before anything
    else runs, the bootloader starts the old slot again, the old firmware tells the owner, and
    the periodic check does not fetch that image again."""
    with Lab("c_rollback", port) as lab:
        rig, fake, site = lab.rig, lab.fake, lab.site
        lab.sign_in_and_come_online()
        site.publish(VN2)
        boot = lab.restart("the first check of the new boot finds 1.6.0")
        lab.staged(VN2, boot)
        pos = lab.switched(VN2, boot)
        t0 = time.time()
        for attempt in (1, 2, 3):
            pos = lab.trial(VN2, pos, attempt=attempt)
            m = lab.wait(r"= PANIC =", pos, timeout=300)
            lab.wait(r"test build: crash on trial", pos, timeout=60)
            pos = m.end()
            lab.reboots += 1                                  # the panic handler restarts the station
        # ---- boot 4 of 1.6.0: undone by its own boot check, before the logger is even up
        b = lab.wait(r"boot: Loaded app from partition at offset 0x420000", pos, timeout=300)
        lab.reboots += 1                                      # ... and resets
        back = lab.wait(r"boot: Loaded app from partition at offset 0x20000", b.end(), timeout=300)
        lab.wait(r"boot: slot ota_0, firmware 1\.4\.0; update 1\.6\.0 did not start properly", back.end(), timeout=300)
        lab.wait(r"fwupdate: firmware 1\.6\.0 did not start properly; back on 1\.4\.0", back.end(), timeout=300)
        lab.note("measurements.txt", f"three crashing trial boots and the return to 1.4.0 took {time.time() - t0:.0f} s of wall time")
        no_log(lab, r"on trial, boot 4", pos, "a fourth trial boot")
        # ---- the owner is told, once
        rig.wait_text("did not start properly", timeout=300)
        rig.settle(5)
        shot = rig.shot("rollback_notice")
        for text in ("Update 1.6.0", "Still on 1.4.0"):
            expect(rig.find_text(text, shot), f"the notice does not say {text!r} ({shot})")
        rig.tap_text("OK")
        rig.wait_no_text("did not start properly", timeout=60)
        lab.online(since=back.end())
        out = fake.ok("fwupdate status")
        expect("version: 1.4.0\n" in out and "slot: ota_0\n" in out and "state: idle\n" in out
               and "last_failed: 1.6.0 did not start properly\n" in out, f"`fwupdate status` after the rollback: {out!r}")
        lab.about("about_after_rollback", VN, "ota_0")
        # ---- the next checks ask for the manifest and leave the package alone
        manifests = len(site.requests("manifest"))
        lab.poll("the check of this boot", lambda: len(site.requests("manifest")) > manifests or re.search(r"last_check: up to date", fake.ok("fwupdate status")), timeout=600, every=2.0)
        mark = lab.reset()
        lab.online(since=mark)
        lab.poll("the check of the next boot", lambda: re.search(r"last_check: up to date", fake.ok("fwupdate status")), timeout=600, every=2.0)
        no_log(lab, r"did not start properly\. Still on|update: firmware 1\.6\.0 did not start", mark, "the notice is given once")
        expect(not rig.sees("did not start properly"), "the notice came again after a restart")
        pk = site.packages()
        expect(len(pk) == 1, f"the image that failed was requested again: {pk}")
        out = fake.ok("fwupdate status")
        expect("last_failed: 1.6.0 did not start properly\n" in out, f"the failure is forgotten: {out!r}")
        lab.finish(panics=3)


# ------------------------------------------------------------------------------------------ (d)
@test
def test_d_bot_file(port):
    """The bot uploads a package and runs `fwupdate FILE` (Bot access: Ask, the default): the
    owner is asked on the device. Cancel: the command fails with "declined" and nothing is
    touched. Install: the package is written and verified, the command answers, and only then
    the station restarts into the new firmware."""
    with Lab("d_bot_file", port) as lab:
        rig, fake, site = lab.rig, lab.fake, lab.site
        lab.sign_in_and_come_online()
        data = package(VN1)
        t0 = lab.emu_s()
        r = fake.upload("/home/new.gbfw", data, wait=2400)
        expect(not r.get("error"), f"the upload failed: {r.get('error')}")
        lab.note("measurements.txt", f"upload of the package ({len(data)} bytes) to /home through the computer channel: {lab.emu_s() - t0:.0f} emulated s")

        # ---- Cancel
        mark = rig.mark()
        rid = exec_long(fake, "fwupdate /home/new.gbfw")
        lab.wait(r"update: asking the owner: install firmware 1\.5\.0 from the bot", mark, timeout=300)
        rig.wait_text("Install firmware", timeout=120)
        rig.settle(5)
        shot = rig.shot("install_question")
        for text in ("1.5.0", "from the bot?", "running 1.4.0", "Cancel"):
            expect(rig.find_text(text, shot), f"the question does not show {text!r} ({shot})")
        rig.tap_text("Cancel")
        r = fake.result(rid, wait=300)
        expect(r.get("exit_code") == 1 and "declined" in r.get("stderr", ""), f"after Cancel: exit {r.get('exit_code')}, {r.get('stderr')!r}")
        rig.wait_no_text("Install firmware", timeout=60)
        st = lab.status()
        expect((st.get("version"), st.get("slot"), st.get("state")) == (VN, "ota_0", "idle"), f"after Cancel: {st}")

        # ---- Install
        mark = rig.mark()
        t0 = lab.emu_s()
        rid = exec_long(fake, "fwupdate /home/new.gbfw")
        rig.wait_text("Install firmware", timeout=300)
        rig.settle(5)
        lab.tap_last("Install")
        lab.wait(r"update: the owner allowed the installation", mark, timeout=120)
        r = fake.result(rid, wait=2400)
        expect(r.get("exit_code") == 0 and r.get("stdout", "").startswith("firmware 1.5.0 staged; the station restarts when idle"),
               f"after Install: exit {r.get('exit_code')}, {r.get('stdout')!r}, {r.get('stderr')!r}")
        lab.note("measurements.txt", f"`fwupdate /home/new.gbfw` (question, write, read back and hash): answered {lab.emu_s() - t0:.0f} emulated s after it was sent")
        restart = lab.switched(VN1, mark)
        log = rig.log_plain(mark)
        done = [m.start() for m in re.finditer(r"cloud: request \S+ finished", log)]
        expect(done and done[0] < log.index("update: restarting into 1.5.0"), "the station restarted before the bot's command was answered")
        no_log(lab, r"asking the owner: restart", mark, "a second question after the owner's Install")
        new = lab.trial(VN1, restart)
        lab.confirmed(VN1, new)
        lab.online(since=new)
        lab.expect_running(VN1, "ota_1")
        fake.ok("rm /home/new.gbfw")
        expect(site.packages() == [], f"the update source was asked for a package: {site.packages()}")
        lab.finish()


# ------------------------------------------------------------------------------------------ (e)
@test
def test_e_candidates(port):
    """"Release candidates" on: the next boot's check reads the candidates' manifest and takes
    1.5.0-rc.1 by itself. Switched off on the candidate: the stable channel has only the older
    1.4.0 and nothing is offered; once 1.5.0 is out, the check takes it over the candidate."""
    with Lab("e_candidates", port) as lab:
        rig, fake, site = lab.rig, lab.fake, lab.site
        lab.sign_in_and_come_online()
        lab.expect_running(VN, "ota_0")
        site.publish(VRC, "rc")
        lab.candidates("candidates_on", True)
        # ---- the first check of the new boot: the candidate
        boot = lab.restart("the first check of the new boot reads the candidates' manifest")
        lab.staged(VRC, boot)
        restart = lab.switched(VRC, boot)
        new = lab.trial(VRC, restart)
        lab.confirmed(VRC, new)
        lab.online(since=new)
        st = lab.expect_running(VRC, "ota_1")
        expect(st.get("channel") == "candidates", f"after the update: {st}")
        lab.about("about_candidate", VRC, "ota_1", also=("Release candidates",))
        expect([p for p, *_ in site.packages()] and all("/releases/download/rc/" in p for p, *_ in site.packages()),
               f"the candidate comes from the rolling release: {site.packages()}")
        # ---- switched off: the stable channel only has 1.4.0, which is older
        lab.candidates("candidates_off", False)
        asked = len(site.requests("manifest"))
        out = lab.console("fwupdate check", timeout=300)
        expect("console: fwupdate: exit 0" in out, f"fwupdate check: {out}")
        st = lab.status()
        expect(st.get("last_check") == "up to date" and st.get("state") == "idle", f"switched off on {VRC}: {st}")
        later = site.requests("manifest")[asked:]
        expect(later and all("/releases/latest/download/" in p for p, *_ in later), f"the manifests asked after the switch: {later}")
        # ---- the release: in both channels, as the promote publishes it
        site.publish(VN1)
        site.publish(VN1, "rc")
        boot = lab.restart("the first check of the new boot finds 1.5.0 over the candidate")
        lab.staged(VN1, boot, slot="ota_0")
        restart = lab.switched(VN1, boot)
        new = lab.trial(VN1, restart, slot="ota_0")
        lab.confirmed(VN1, new)
        lab.online(since=new)
        st = lab.expect_running(VN1, "ota_0")
        expect(st.get("channel") == "stable", f"after the release: {st}")
        lab.finish()


def main():
    s3.main(tests=TESTS, prefix="upd_", stage="update", port_base=PORT_BASE, script=os.path.abspath(__file__))


if __name__ == "__main__":
    main()
