#!/usr/bin/env python3
"""Where a voice call spends its instructions: runs a call on a firmware image built with the
sampling profiler (`--features prof`, see firmware/src/prof.rs) in m5emu against fakegrok and
captures profiles while the station listens and while the bot speaks.

    python3 tests/prof_call.py IMAGE [PORT]

The log with the samples is tests/evidence/s4_prof_call/uart0.log; make the tables with
`python3 firmware/prof.py firmware/target/esp32-touch-rect/xtensa-esp32-none-elf/release/station-fw LOG`
(the ELF must be the one the image was built from). Not part of a suite.
"""
import json, os, sys, time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "harness"))
import e2e_stage3 as s3
from e2e_stage3 import ask, hang_up, make_wav, start_call


def arm(lab):
    rig = lab.rig
    mark = rig.mark()
    rig.emu.serial("prof")
    lab.wait(r"prof: capturing", mark, timeout=60)
    return rig.emu.get_state()


def dump(lab, label, a, b):
    """Print the capture (the console task prints on the network core: the station stands
    still meanwhile) -> the span of the log that holds it."""
    rig = lab.rig
    mark = rig.mark()
    rig.emu.serial("prof dump")
    lab.wait(r"PROF end", mark, timeout=900)
    rate = (b["insns"] - a["insns"]) / (b["time"] - a["time"])
    lab.note("measurements.txt", f"PROFILE {label}: {rate / 1e6:.3f} M instructions per emulated s during the capture ({b['time'] - a['time']:.1f} s)")
    return mark, rig.mark()


def capture(lab, label, seconds):
    a = arm(lab)
    lab.rig.emu.sleep_emu(seconds)
    b = lab.rig.emu.get_state()
    return dump(lab, label, a, b)


def main():
    image = sys.argv[1]
    port = int(sys.argv[2]) if len(sys.argv) > 2 else 18158
    with s3.Lab("prof_call", port, image=image, prefix="s4_") as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        lab.boot_signed_in()
        rig.wait_text("New messages: 3", timeout=120)
        rig.settle(8)
        lab.cpu("idle (profiler running)")
        spans = {"idle": capture(lab, "idle", 10.0)}
        lab.open_chat()
        question = make_wav(os.path.join(lab.dir, "ask.wav"), 16000, "silence:800", "voice:900:3", "silence:600")
        fake.ctl("voice-script", json.dumps({"user_transcript": "Tell me more.", "reply_transcript": "A long answer.", "reply_ms": 24000}), check=True)
        start_call(lab)
        rig.settle(5)
        rig.emu.sleep_emu(1.0)
        lab.cpu("call: listening")
        spans["listening"] = capture(lab, "listening", 15.5)
        rig.emu.sleep_emu(3.0)
        mark, _ = ask(lab, question)
        rig.wait_text("Bot is speaking", timeout=60)
        a = arm(lab)
        rig.emu.sleep_emu(15.5)
        b = rig.emu.get_state()
        lab.wait(r"audio: recording at 16000 Hz", mark, timeout=600)
        spans["speaking"] = dump(lab, "speaking", a, b)
        hang_up(lab)
        # one log per phase, for prof.py
        raw = rig.emu.uart
        for phase, (a, b) in spans.items():
            with open(os.path.join(lab.dir, f"prof_{phase}.log"), "wb") as f: f.write(raw[a:b])
        print(f"profiles in {lab.dir}/prof_*.log")


if __name__ == "__main__":
    main()
