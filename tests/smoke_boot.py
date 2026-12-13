#!/usr/bin/env python3
"""Smoke test of a production-configuration image in m5emu: it boots, shows the WiFi set-up
with the emulator's access point, and the password-by-sound receiver starts with a QR code
that points at the image's password page. (The production backend is not reachable from the
emulator, and must not be: nothing beyond the WiFi set-up is tried.)

    python3 tests/smoke_boot.py IMAGE [PORT] [EXPECTED_QR_BASE]

Evidence: tests/evidence/smoke_boot/ (screenshots, uart0.log, result.txt)."""
import os, re, sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "harness"))
from station import AP_SSID, Rig


def main():
    image = sys.argv[1]
    port = int(sys.argv[2]) if len(sys.argv) > 2 else 18159
    base = sys.argv[3] if len(sys.argv) > 3 else None
    with Rig("smoke_boot", port, image=image) as rig:
        out = []
        m = rig.wait_log(r"boot: PSRAM mapped: (\d+) KiB", timeout=120)
        out.append(f"boot line: PSRAM mapped {m.group(1).decode()} KiB")
        rig.wait_log(r"station: phase WifiSetup", timeout=120)
        rig.wait_log(r'wifi:\s+"M5EMU" -?\d+ dBm', timeout=120)
        hits = rig.wait_text(AP_SSID)
        rig.settle()
        rig.shot("wifi_list")
        out.append("WiFi set-up screen with the access point in the list: yes")
        rig.emu.tap(hits[0][0] + hits[0][2] // 2, hits[0][1] + hits[0][3] // 2)
        rig.wait_log(r"sonic: session 1 listening", timeout=60)
        rig.wait_text("Listening")
        rig.settle()
        url = rig.read_qr(rig.shot("sonic_qr"))
        out.append(f"password-by-sound receiver started; the QR code says {url.split('#')[0]}#<key><ssid> ({len(url)} characters)")
        if base: assert url.startswith(base + "#"), f"the QR code does not point at {base}: {url.split('#')[0]}"
        assert re.search(r"#[A-Za-z0-9_-]{43}" + AP_SSID + "$", url), "the QR code does not end with a key and the network's name"
        mem = rig.mem()
        out.append(f"heaps while listening: internal free {mem[0]} B (min {mem[1]}), PSRAM free {mem[2]} B (min {mem[3]})")
        text = rig.log_plain()
        assert "PANIC" not in text, "a panic in the log"
        with open(os.path.join(rig.dir, "result.txt"), "w") as f: f.write("\n".join(out) + "\n")
        print("\n".join(out))


if __name__ == "__main__":
    main()
