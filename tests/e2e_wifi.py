#!/usr/bin/env python3
"""End-to-end tests of the WiFi slice: the real firmware image in m5emu.

Run through tests/run.sh (it builds the image and the host tools first). Each test starts its
own emulator, drives it like a person would (taps found by reading the screen, a password
played into the microphone) and leaves screenshots, logs and sounds in tests/evidence/<test>/.
"""
import concurrent.futures, os, re, subprocess, sys, time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "harness"))
from station import (AP_PASSWORD, AP_SSID, EVIDENCE, FAKE_UNIX, HOST_ADDR, ROGUE_PORT, TIME_PORT, TLS_PORT, Failure,
                     PORT_BASE, Rig, TimeServer, TlsServer, heap_lines, noise, tone_level)

TESTS = []


def test(fn):
    TESTS.append(fn)
    return fn


def cpu(rig, seconds):
    """Instructions the emulator executed per emulated second over a window of `seconds` (both
    cores together: the emulator's counter is one number; a core that waits for an interrupt
    executes nothing)."""
    a = rig.emu.get_state()
    end = time.time() + max(120, seconds * 30)
    while True:
        time.sleep(0.05)
        b = rig.emu.get_state()
        if b["time"] - a["time"] >= seconds: break
        if time.time() > end: raise Failure(f"[{rig.name}] emulated time does not advance")
    return (b["insns"] - a["insns"]) / (b["time"] - a["time"])


def say_measured(rig, url, password, extra=()):
    """`rig.say`, and the instructions per emulated second while the sound played (until the
    station had the password) -> (plays, rate)."""
    a = rig.emu.get_state()
    plays = rig.say(url, password, extra=extra)
    b = rig.emu.get_state()
    return plays, (b["insns"] - a["insns"]) / (b["time"] - a["time"])


def write_cpu(rig, lines):
    """cpu.txt: the measured windows and the receiver's own `sonic: load` lines."""
    loads = re.findall(r"sonic: load ([\d.]+% of one core \(\d+ samples, worst chunk \d+ us\))", rig.log_plain())
    with open(os.path.join(rig.dir, "cpu.txt"), "w") as f:
        for label, rate in lines:
            f.write(f"{label:44} {rate / 1e6:8.3f} M instructions per emulated s\n")
        for l in loads:
            f.write(f"sonic: load {l}\n")


def setup_by_sound(rig, password=AP_PASSWORD):
    """Boot to the list, open the network, send the password by sound, come online."""
    url = rig.open_sonic()
    rig.say(url, password)
    return url


# ------------------------------------------------------------------------------------------ (a)
@test
def test_a_setup_by_sound(port):
    """Boot -> list shows M5EMU -> tap -> QR -> password by sound -> connected, IP, clock, home."""
    with Rig("a_setup_by_sound", port) as rig:
        rig.wait_log(r"station: phase WifiSetup", timeout=120)
        rig.wait_log(r'wifi:\s+"M5EMU" -?\d+ dBm ch 6 Psk', timeout=120)
        hits = rig.wait_text(AP_SSID)                      # the list really shows it
        rig.settle()
        rig.shot("list")
        stages = [("network list", rig.mem())]
        cpu_list = cpu(rig, 5.0)
        rig.emu.tap(hits[0][0] + hits[0][2] // 2, hits[0][1] + hits[0][3] // 2)
        rig.wait_log(r"sonic: session 1 listening", timeout=60)
        rig.wait_text("Listening")
        rig.settle()
        qr_shot = rig.shot("sonic_qr")
        url = rig.read_qr(qr_shot)                         # decoded from the pixels of the screenshot
        # the protocol version tells the page that this station decodes both sounds
        assert re.fullmatch(r"https://\S+/\?v=2#[A-Za-z0-9_-]{43}M5EMU", url), url
        with open(os.path.join(rig.dir, "qr_url.txt"), "w") as f: f.write(url + "\n")
        stages.append(("listening for the password", rig.mem()))
        rig.speaker_capture()
        assert rig.emu.get_state()["board"]["outputs"]["speaker"] == 0.0, "amplifier off while listening"
        cpu_listening = cpu(rig, 10.0)                     # both receivers searching
        plays, cpu_receiving = say_measured(rig, url, AP_PASSWORD)   # the WAV a phone would play: the chime
        rig.wait_log(r"sonic: password received \(10 bytes\), the chime sound", timeout=120)
        write_cpu(rig, [("the network list", cpu_list), ("listening (both receivers)", cpu_listening),
                        (f"receiving the chime ({plays} play(s))", cpu_receiving)])
        rig.shot("password_received")
        with open(os.path.join(rig.dir, "qr_url.txt"), "a") as f: f.write(f"password sound played {plays} time(s)\n")
        m = rig.wait_log(r'wifi: connected ssid="M5EMU" ip=(\d+\.\d+\.\d+\.\d+) ', timeout=120)
        assert m.group(1) == b"10.0.2.15", m.group(1)
        rig.wait_log(r"wifi: network saved", timeout=30)
        rig.wait_text("Connected", timeout=30)
        rig.shot("connected")
        rig.wait_log(r"time: set 2031-01-16 08:3\d", timeout=60)   # from the test time server
        rig.wait_log(r"station: phase Online", timeout=60)
        rig.wait_log(r"ui: route Home", timeout=60)
        rig.wait_text("8:3", timeout=30)                   # the home clock shows the fetched time
        rig.settle()
        rig.shot("home")
        stages.append(("online, home screen", rig.mem()))
        with open(os.path.join(rig.dir, "heap.txt"), "w") as f:
            boot = heap_lines(rig.emu.log_text())
            for name, h in [(b[0], b[1:]) for b in boot if b[0] in ("boot", "2 cores", "radio", "tasks")] + stages:
                f.write(f"{name:28} internal free {h[0]:6} (min {h[1]:6})  psram free {h[2]:7} (min {h[3]:7})\n")
        st = rig.check_health()
        assert st["wifi"]["ssid"] == "M5EMU"
        # the microphone is off again and nothing was left listening
        rig.expect_no_log(r"sonic: session 2|audio: chime")
        # the confirmation chime went out of the speaker (I2S1) after the microphone stopped
        pcm, rate = rig.speaker_capture()
        loud = [v for v in pcm if abs(v) > 200]
        assert rate == 16000 and 0.15 * rate < len(loud) < 0.4 * rate, (rate, len(pcm), len(loud))
        first, second = pcm[:pcm.index(loud[0]) + 1440], pcm[-4096:]
        lo, hi = tone_level(pcm, rate, 880), tone_level(pcm, rate, 1318.5)
        assert lo > 100 and hi > 100, (lo, hi)
        with open(os.path.join(rig.dir, "chime.txt"), "w") as f:
            f.write(f"{len(pcm)} samples at {rate} Hz, {len(loud)} above the noise floor, peak {max(map(abs, pcm))}; "
                    f"880 Hz level {lo:.0f}, 1318.5 Hz level {hi:.0f}\n")


@test
def test_a2_setup_by_the_classic_sound(port):
    """The page's fallback button: the classic sound into the same session -> connected."""
    with Rig("a2_setup_by_classic_sound", port) as rig:
        url = rig.open_sonic()
        cpu_listening = cpu(rig, 10.0)
        plays, cpu_receiving = say_measured(rig, url, AP_PASSWORD, extra=("--classic",))
        rig.wait_log(r"sonic: password received \(10 bytes\), the classic sound", timeout=120)
        write_cpu(rig, [("listening (both receivers)", cpu_listening),
                        (f"receiving the classic sound ({plays} play(s))", cpu_receiving)])
        ssid, ip = rig.wait_online()
        assert (ssid, ip) == ("M5EMU", "10.0.2.15")
        rig.settle()
        rig.shot("home")
        rig.check_health()


# ------------------------------------------------------------------------------------------ (b)
@test
def test_b_wrong_password_then_retry(port):
    """A wrong password is rejected by the access point -> failure screen -> retry -> connected."""
    with Rig("b_wrong_password", port) as rig:
        url1 = setup_by_sound(rig, "definitely-wrong")
        rig.wait_log(r'wifi: connecting to "M5EMU"', timeout=60)
        rig.wait_log(r'wifi: could not connect to "M5EMU": authentication failed', timeout=240)
        rig.wait_text("Wrong password", timeout=30)
        rig.settle()
        rig.shot("wrong_password")
        rig.expect_no_log(r"wifi: network saved")
        rig.tap_text("Retry")
        rig.wait_log(r"sonic: session 2 listening", timeout=60)
        rig.wait_text("Listening")
        rig.settle()
        url2 = rig.read_qr(rig.shot("retry_qr"))
        assert url2 != url1, "the retry must use a new session key"
        rig.say(url2, AP_PASSWORD, label="password_retry")
        ssid, ip = rig.wait_online()
        assert (ssid, ip) == ("M5EMU", "10.0.2.15")
        rig.settle()
        rig.shot("home")
        rig.check_health()


# ------------------------------------------------------------------------------------------ (c)
@test
def test_c_reboot_reconnects(port):
    """Saved network: after a reset, and after a power cycle on the saved flash, no setup."""
    flash = os.path.join(EVIDENCE, "c_reboot", "flash.bin")
    with Rig("c_reboot", port) as rig:
        setup_by_sound(rig)
        rig.wait_online()
        rig.shot("first_boot_home")
        # 1. the reset button: same emulator, flash contents kept
        mark = len(rig.emu.log_text())
        rig.emu.reset()
        rig.wait_log(r"station: settings loaded: .* saved networks 1", timeout=120)
        rig.wait_log(r'wifi: connecting to "M5EMU" \(Auto\)', timeout=120)
        ssid, ip = rig.wait_online()
        assert (ssid, ip) == ("M5EMU", "10.0.2.15")
        rig.expect_no_log(r"phase WifiSetup|sonic: session", since=mark)
        rig.settle()
        rig.shot("after_reset_home")
        rig.check_health(reboots=1)
        # 2. keep the flash for a real power cycle (and for the soak test)
        with open(flash, "wb") as f: f.write(rig.emu.download("flash"))
    with Rig("c_reboot_power_cycle", port, flash=flash) as rig:
        rig.wait_log(r"station: settings loaded: .* saved networks 1", timeout=120)
        ssid, ip = rig.wait_online()
        assert (ssid, ip) == ("M5EMU", "10.0.2.15")
        rig.expect_no_log(r"phase WifiSetup|sonic: session")
        rig.settle()
        rig.shot("after_power_cycle_home")
        rig.check_health()


# ------------------------------------------------------------------------------------------ (d)
@test
def test_d_noise_keeps_listening(port):
    """Noise, a tone and a frame meant for another device change nothing; then it works."""
    with Rig("d_noise", port) as rig:
        url = rig.open_sonic()
        rig.shot("listening")
        # 4 s of loud white noise, 2 s of a 3 kHz tone
        rig.play_pcm(noise(4.0, amp=6000))
        import math
        rig.play_pcm([int(8000 * math.sin(2 * math.pi * 3000 * i / 16000)) for i in range(32000)])
        rig.expect_no_log(r"sonic: password received|wifi: connecting")
        # a well-formed frame encrypted for some other session key: it demodulates, it must not decrypt
        other = re.sub(r"#[A-Za-z0-9_-]{43}", "#" + "A" * 42 + "E", url)
        wav = rig.password_wav(other, AP_PASSWORD, label="other_key")
        for _ in range(3):       # until it got through the emulated microphone in one piece
            mark = len(rig.emu.log_text())
            rig.play(wav)
            rig.wait_log(r"sonic: frame not accepted", timeout=120)
            if re.search(r"not authentic [1-9]", rig.emu.log_text()[mark:]): break
        else:
            raise Failure("the foreign frame never arrived intact")
        rig.wait_text("Receive", timeout=20)
        rig.shot("receive_error")
        rig.expect_no_log(r"sonic: password received|wifi: connecting")
        assert rig.read_qr() == url, "the session (and its QR) must still be the same"
        # still listening: the real thing goes through
        rig.say(url, AP_PASSWORD)
        rig.wait_online()
        rig.shot("home")
        rig.check_health()


# ------------------------------------------------------------------------------------------ (e)
@test
def test_e_settings_about(port):
    """Settings and About show sane values; brightness is applied; reboot from the menu works."""
    with Rig("e_settings", port) as rig:
        setup_by_sound(rig)
        rig.wait_online()
        rig.settle()
        rig.key("C")                                       # Home: key C = Settings
        m = rig.wait_log(r"station: about: version (\S+) internal free (\d+) B \(min (\d+)\), psram free (\d+) B \(min (\d+)\)", timeout=60)
        version, int_free, int_min, ps_free, ps_min = m.group(1).decode(), *(int(m.group(i)) for i in range(2, 6))
        assert 40_000 < int_min <= int_free < 200_000, (int_free, int_min)
        # (a test image can be built to take less than the emulator's 4 MiB: STATION_PSRAM_LIMIT)
        psram = int(os.environ.get("STATION_PSRAM_LIMIT") or 4 * 1024 * 1024)
        assert psram - 1_200_000 < ps_min <= ps_free < psram, (ps_free, ps_min)
        rig.wait_text("Brightness")
        rig.settle()
        rig.shot("settings")
        before = rig.emu.get_state()["board"]["backlight"]
        rig.tap_row("Brightness", 293)                     # the "+" of the brightness stepper
        rig.wait_log(r"station: settings saved", timeout=60)
        after = rig.emu.get_state()["board"]["backlight"]
        assert after > before + 0.02, (before, after)
        rig.scroll_to_text("About")
        rig.tap_text("About")
        # (a station that can update itself starts About with the version and "Check now";
        # the figures follow below)
        rig.wait_text(version)
        rig.settle()
        assert rig.find_text(version, rig.shot("about_version")), "the About page shows the version"
        rig.scroll_to_text("Free RAM")
        rig.settle()
        about = rig.shot("about")
        assert rig.find_text("10.0.2.15", about), "the About page shows the address"
        assert rig.find_text(f"{int_free // 1024} KB", about) or rig.find_text(f"{int_free // 1024 - 1} KB", about) \
            or rig.find_text(f"{int_free // 1024 + 1} KB", about), "the About page shows the free internal RAM"
        rig.check_health()
        # reboot from the menu: back to Settings, the Reboot row, confirm
        rig.key("A")
        rig.wait_no_text("Free RAM")
        rig.scroll_to_text("Reboot")
        rig.tap_text("Reboot")
        rig.settle()
        rig.shot("reboot_confirm")
        hits = rig.find_text("Reboot")
        rig.emu.tap(hits[-1][0] + hits[-1][2] // 2, hits[-1][1] + hits[-1][3] // 2)   # the dialog's button
        rig.wait_log(r"station: reboot requested", timeout=60)
        rig.wait_log(r"station: settings loaded: volume \d+ brightness 90 saved networks 1", timeout=120)
        rig.wait_online()
        rig.check_health(reboots=1)


# ------------------------------------------------------------------------------------------ (f)
@test
def test_f_tls_connector(port):
    """The Net connector: plain TCP, verified TLS with the test CA, refusal of an unknown CA."""
    good, rogue = TlsServer(TLS_PORT, "server"), TlsServer(ROGUE_PORT, "rogue_server")
    try:
        with Rig("f_tls", port) as rig:
            setup_by_sound(rig)
            rig.wait_online()
            rig.emu.serial(f"tcp {HOST_ADDR} {TIME_PORT}")
            rig.wait_log(rf'console: tcp {HOST_ADDR}:{TIME_PORT} ok in \d+ ms: "HTTP/1.1 204', timeout=120)
            rig.emu.serial(f"tls {HOST_ADDR} {TLS_PORT}")
            m = rig.wait_log(rf'console: tls {HOST_ADDR}:{TLS_PORT} ok in (\d+) ms: "HTTP/1.1 200[^"]*" \(open connection: internal (-?\d+) B, psram (-?\d+) B\); frames alive then (\d+); read to its end: internal (-?\d+) B, frames alive (\d+)', timeout=240)
            ms, internal, psram, frames, own, frames_after = (int(m.group(i)) for i in range(1, 7))
            # What a TLS session costs in internal RAM is measured without the radio's frames
            # (owner's decision, 2026-12-11): received frames wait in the radio's buffers until
            # their reader takes them (our TCP keeps no receive buffer), and right after the
            # handshake the server's unread tickets are such frames. They belong to the radio's
            # frame budget (RADIO_RX_QUEUE = 22 frames alive, firmware/src/main.rs), which is
            # bounded separately below; the session's own bound stays 8 kB. So the session is
            # measured once the answer has been read to its end and no frame is alive, the
            # connection still open.
            assert frames <= 22, f"{frames} frames alive after the handshake: more than the radio's budget of 22"
            assert frames_after == 0, f"{frames_after} frames still alive after the answer was read: the session's figure would include them"
            assert own < 8192, f"a TLS session may not cost {own} B of internal RAM (frames alive excluded)"
            with open(os.path.join(rig.dir, "tls.txt"), "w") as f:
                f.write(f"TLS connect + handshake {ms} ms (emulated); open session: internal {own} B without frames alive "
                        f"({internal} B with the {frames} frames alive after the handshake), PSRAM {psram} B\n")
            rig.emu.serial(f"tls {HOST_ADDR} {ROGUE_PORT}")
            rig.wait_log(rf"console: tls {HOST_ADDR}:{ROGUE_PORT} failed after \d+ ms: certificate not trusted", timeout=240)
            # nothing leaked: three connections later the heaps are where they were
            rig.emu.serial("mem")
            rig.wait_log(r"MEM console", timeout=60)
            rig.check_health()
    finally:
        good.close(); rogue.close()


# ------------------------------------------------------------------------------------------ (g)
@test
def test_g_panic_shows_crash_screen_and_reboots(port):
    """A panic prints a backtrace, paints a readable crash screen and restarts the station."""
    with Rig("g_panic", port) as rig:
        rig.wait_log(r"wifi: scan done", timeout=120)
        rig.emu.serial("panic")
        rig.wait_log(r"= PANIC =", timeout=60)
        rig.wait_log(r"requested on the console", timeout=30)
        rig.wait_log(r"Backtrace:\s+0x4[0-9a-f]{7}", timeout=30)
        rig.wait_log(r"rebooting in \d+ ms", timeout=60)
        rig.wait_text("Station crashed", timeout=30)
        rig.wait_text("Restarting…", timeout=30)           # painted band by band: wait for the last
        rig.shot("crash_screen")
        # ... and comes back by itself
        rig.wait_log(r"station: M5Stack Core2", timeout=240)
        rig.wait_log(r"wifi: scan done", timeout=120)
        rig.wait_text(AP_SSID)
        rig.shot("after_reboot")
        rig.check_health(reboots=1, panics=1)


# ------------------------------------------------------------------------------------------ (h)
@test
def test_h_access_point_vanishes_and_returns(port):
    """The access point goes away while online: the station notices, keeps looking, rejoins."""
    with Rig("h_ap_vanishes", port) as rig:
        setup_by_sound(rig)
        rig.wait_online()
        rig.settle()
        rig.shot("online")
        mark = len(rig.emu.log_text())
        # another network takes the place of ours (the emulator can replace its AP, not remove it)
        rig.emu.command(t="wifi", ssid="Elsewhere", psk="elsewhere-pass", channel=6, internet=True)
        rig.wait_log(r'wifi: link to "M5EMU" lost', timeout=240)
        rig.wait_log(r'wifi: could not connect to "M5EMU"', timeout=240)     # the immediate retry
        rig.wait_log(r'wifi:\s+"Elsewhere"', timeout=240)                    # background scans go on
        rig.settle()
        rig.shot("offline")
        rig.expect_no_log(r"phase WifiSetup", since=mark)
        # ours is back: joined again without anyone touching the station
        rig.emu.command(t="wifi", ssid=AP_SSID, psk=AP_PASSWORD, channel=6, internet=True)
        rig.wait_log(r'wifi: connecting to "M5EMU" \(Auto\)', timeout=240)
        rig.wait_log(r'wifi: connected ssid="M5EMU" ip=10\.0\.2\.15', timeout=240)
        rig.settle()
        rig.shot("online_again")
        rig.expect_no_log(r"phase WifiSetup|sonic: session", since=mark)
        rig.check_health()


# ------------------------------------------------------------------------------------------ soak
@test
def test_soak_idle_connected(port):
    """Ten minutes (emulated) idle and connected: no panic, no reset, no heap drift."""
    minutes = float(os.environ.get("SOAK_MINUTES", "10"))
    with Rig("soak", port) as rig:
        setup_by_sound(rig)
        rig.wait_online()
        online = len(rig.emu.log_text())
        t0 = rig.emu.emu_time()
        # idle: the emulator runs in real time here (the network is up); wait on its clock
        end = time.time() + minutes * 60 * 6 + 300
        while rig.emu.emu_time() < t0 + minutes * 60:
            if time.time() > end: raise Failure("the emulator is too slow for the soak test")
            time.sleep(2)
        rig.settle()
        rig.shot("after_soak")
        st = rig.check_health()
        heaps = [h for h in heap_lines(rig.emu.log_text()) if h[0] == "idle"]
        assert len(heaps) >= minutes * 2 - 2, f"only {len(heaps)} heartbeats"
        # compare the steady state: early in the time online (the heartbeat comes every 5 s in
        # the first half minute after boot, then every 30 s) against the end
        steady = [h for h in heap_lines(rig.emu.log_text()[online:]) if h[0] == "idle"]
        assert len(steady) >= 3, f"only {len(steady)} heartbeats after coming online"
        early, late = steady[max(1, len(steady) // 5)], steady[-1]
        with open(os.path.join(rig.dir, "heap.txt"), "w") as f:
            for h in heaps: f.write("internal free %d min %d  psram free %d min %d\n" % h[1:])
            f.write(f"emulated {st['time']:.0f} s; early {early[1:]}, late {late[1:]}\n")
        assert abs(late[1] - early[1]) <= 1024, f"internal heap drifted: {early[1]} -> {late[1]}"
        assert abs(late[3] - early[3]) <= 4096, f"PSRAM heap drifted: {early[3]} -> {late[3]}"
        assert late[2] >= early[2] - 1024, f"internal low-water mark keeps falling: {early[2]} -> {late[2]}"
        assert st["wifi"]["ssid"] == "M5EMU"


def main():
    # `--one NAME PORT`: run a single test in this process (how the parallel runner starts them)
    if len(sys.argv) == 4 and sys.argv[1] == "--one":
        fn = next(t for t in TESTS if t.__name__ == sys.argv[2])
        try:
            fn(int(sys.argv[3]))
        except Failure as e:
            print(f"FAILURE: {e}", flush=True)
            sys.exit(1)
        sys.exit(0)

    words = sys.argv[1:]
    chosen = [t for t in TESTS if not words or any(w in t.__name__ for w in words)]
    jobs = int(os.environ.get("JOBS", "3"))
    server = TimeServer()
    results = {}

    # One process per test: the microphone stream of one test must not wait for the Python
    # interpreter lock while another test crunches a screenshot.
    def run(i, t):
        t0 = time.time()
        p = subprocess.run([sys.executable, os.path.abspath(__file__), "--one", t.__name__, str(PORT_BASE + i)],
                           capture_output=True, text=True)
        out = (p.stdout + p.stderr).strip()
        return (None if p.returncode == 0 else out or f"exit status {p.returncode}"), out, time.time() - t0

    with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
        futs = {pool.submit(run, i, t): t for i, t in enumerate(chosen)}
        for fut in concurrent.futures.as_completed(futs):
            t = futs[fut]
            err, out, secs = fut.result()
            results[t.__name__] = err
            if err is None:
                print(f"PASS {t.__name__} ({secs:.0f} s)", flush=True)
                if out: print("     " + out.replace("\n", "\n     "), flush=True)
            else:
                print(f"FAIL {t.__name__} ({secs:.0f} s)\n     " + err.replace("\n", "\n     "), flush=True)
    server.close()
    failed = [n for n, e in results.items() if e is not None]
    print(f"\n{len(results) - len(failed)} passed, {len(failed)} failed; time server answered {server.hits} request(s); evidence in {EVIDENCE}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
