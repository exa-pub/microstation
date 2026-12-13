#!/usr/bin/env python3
"""End-to-end tests of stage 4 on the real firmware image in m5emu, against `tools/fakegrok`
configured the way production behaved in the live runs of 2026-12 (a transcript watch that
takes seconds to answer, a voice answer that arrives all at once, a 22 kB voice prompt, shell
requests with a 30 s soft time-out that moves the command to the background).

Built on the stage-3 suite (`e2e_stage3.py`: its lab, its sound measurements, its runner).
Evidence: tests/evidence/s4_<test>/; what the last run printed: tests/evidence/s4_results.txt.
"""
import base64, json, os, re, sys, time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "harness"))
import e2e_stage3 as s3
from e2e_stage3 import (PSRAM_TOTAL, ask, beeps_report, hang_up, make_wav, playback, read_wav, start_call, wav_find, wav_info, wavtool, write_wav)
from e2e_cloud import expect
from station import Failure

PORT_BASE = int(os.environ.get("STAGE4_PORT_BASE", "18140"))
TESTS = []


def test(fn):
    TESTS.append(fn)
    return fn


class Lab(s3.Lab):
    def __init__(self, name, port, image=None, settings=()):
        super().__init__(name, port, image=image, settings=settings, prefix="s4_")


def mem_watch(lab, label, seconds, every=5.0):
    """The console's `mem` every few emulated seconds for a while -> the lowest PSRAM free."""
    end = lab.emu_s() + seconds
    low = None
    while lab.emu_s() < end:
        h = lab.mem(label)
        low = h[2] if low is None else min(low, h[2])
        lab.rig.emu.sleep_emu(every)
    return low


# ------------------------------------------------------------------------------------------ (A)
@test
def test_a1_burst_answer(port):
    """A minute of the bot's voice sent at once (production does not pace a reply: 3.5 s came in
    0.27 s, in events of 41 kB) with a prompt of production's size: the call is set up (a 30 kB
    `session.update`), the minute is played whole and without a hole while the socket is held
    back, the station stays usable, the PSRAM in use is written down; then a long answer is cut
    by a tap and the next turn is answered once the rest of the old answer has been read."""
    long_ms = 60_000
    settings = ("voice_pace=1000", "voice_delta_ms=640", "voice_instructions_bytes=22000")
    with Lab("a1_burst_answer", port, settings=settings) as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        lab.boot_signed_in()
        lab.open_chat()
        idle = lab.mem("chat open, before the call")
        question = make_wav(os.path.join(lab.dir, "ask.wav"), 16000, "silence:800", "voice:900:3", "silence:600")
        question2 = make_wav(os.path.join(lab.dir, "ask2.wav"), 16000, "silence:500", "voice:1100:5", "silence:600")

        fake.ctl("voice-script", json.dumps({"user_transcript": "Tell me everything", "reply_transcript": "A very long answer.", "reply_ms": long_ms}), check=True)
        rig.speaker_capture()
        start_call(lab)
        call = fake.get("voice/calls")[0]
        prompt = len(call.get("session", {}).get("instructions", "").encode())
        expect(prompt >= 22000, f"the session.update carried a prompt of {prompt} bytes, not production's 22 kB")
        lab.note("measurements.txt", f"session.update went out with a prompt of {prompt} bytes")
        lab.mem("in the call, listening")

        mark, plays = ask(lab, question)
        t0 = lab.emu_s()
        rig.wait_text("Bot is speaking", timeout=60)
        # all of it has left the server while the station has played a few seconds
        sent = lab.poll("the whole answer to leave the server", lambda: fake.get("voice/calls")[0]["audio_out_ms"] >= 6000 or None, timeout=120)
        lab.note("measurements.txt", f"{lab.emu_s() - t0:.1f} emulated s into the answer the server had sent {fake.get('voice/calls')[0]['audio_out_ms']} ms of it")
        # the computer channel is served while the voice socket is held back
        t1 = lab.emu_s()
        code, out, err = fake.exec("echo hi", approve=True)
        expect((code, out) == (0, "hi\n"), f"`echo hi` during the long answer: exit {code}, {out!r}, {err!r}")
        lab.note("measurements.txt", f"during the long answer: `echo hi` served in {lab.emu_s() - t1:.2f} emulated s")
        low = mem_watch(lab, "long answer playing", 40.0, every=8.0)
        # played out: the user's turn
        lab.wait(r"audio: recording at 16000 Hz", mark, timeout=600)
        took = lab.emu_s() - t0
        rig.wait_text("Listening", timeout=60)
        after = lab.mem("after the long answer")
        whole = playback(lab, "played_minute", long_ms, whole=False)
        lab.note("measurements.txt", f"the answer of {long_ms} ms: question played {plays} time(s); played in {took:.1f} emulated s; sound {whole['sound_ms']:.0f} ms, "
                                     f"{whole['bursts']} bursts (expected {long_ms // 250}), breaks in the pattern: {len(whole['odd'])}")
        lab.note("measurements.txt", f"PSRAM: free before the call {idle[2]}, lowest while the minute played {low}, lowest ever {after[3]} "
                                     f"-> in use at most {PSRAM_TOTAL - after[3]} B of {PSRAM_TOTAL}")
        expect(fake.get("voice/calls")[0]["audio_out_ms"] >= long_ms, "the server did not send the whole answer")
        expect(abs(whole["sound_ms"] - (long_ms - 90)) <= 60, f"the speaker played {whole['sound_ms']:.0f} ms of sound for an answer of {long_ms} ms")
        expect(whole["bursts"] == long_ms // 250, f"{whole['bursts']} bursts played, the answer has {long_ms // 250}")
        expect(not whole["odd"], f"the playback has holes: {whole['odd'][:5]}")
        expect(whole["first_second"] >= 0.9, f"the first second does not match the bot's beeps ({whole['first_second']:.3f})")

        # --- a 30 s answer, cut by a tap two seconds in; then a third turn
        fake.ctl("voice-script", json.dumps({"user_transcript": "And again", "reply_transcript": "Another long answer.", "reply_ms": 30000}), check=True)
        fake.ctl("voice-script", json.dumps({"user_transcript": "Thanks.", "reply_transcript": "You are welcome.", "reply_ms": 1500}), check=True)
        rig.speaker_capture()
        mark, _ = ask(lab, question2)
        rig.wait_text("Bot is speaking", timeout=60)
        rig.emu.sleep_emu(2.0)
        imark = rig.mark()
        t_tap = lab.emu_s()
        rig.emu.tap(160, 90)
        back = lab.wait_emu(r"audio: recording at 16000 Hz", imark, 15.0)
        waited = lab.emu_s() - t_tap
        expect(back, f"the microphone was not back within {waited:.1f} emulated s of the tap")
        rig.wait_text("Listening", timeout=60)
        cut = playback(lab, "played_cut", 30000, whole=False)
        expect(cut["sound_ms"] < 6000, f"the tap did not cut the 30 s answer: {cut['sound_ms']:.0f} ms were played")
        # the rest of the old answer (some 26 s of audio, 1.7 MB of JSON) is still in the socket:
        # the next question is answered when it has been read and thrown away
        mark, plays3 = ask(lab, question, tries=4)
        answered = lab.emu_s() - t_tap
        lab.wait(r"audio: recording at 16000 Hz", mark, timeout=120)
        third = playback(lab, "played_third", 1500)
        lab.note("measurements.txt", f"tap {cut['sound_ms']:.0f} ms into a 30 s answer that had arrived whole: microphone back {waited:.2f} emulated s after the tap; "
                                     f"the next question (played {plays3} time(s)) was being answered {answered:.1f} emulated s after the tap")
        expect(third["first_second"] >= 0.9 and third["sound_ms"] < 2000,
               f"after the cut the speaker did not play the third answer alone: {third['sound_ms']:.0f} ms, correlation {third['first_second']:.3f}")
        hang_up(lab)
        call = fake.get("voice/calls")[0]
        expect(call.get("closed_by") == "client" and call.get("close_code") == 1000, f"the call was closed by {call.get('closed_by')} with {call.get('close_code')}")
        lab.mem("after the call")
        lab.finish()


@test
def test_a2_long_command(port):
    """A shell request as production sends it — soft time-out 30 s with "move to the background",
    hard time-out 24 h — for a command that takes 40 s: answered at 30 s as a background job (not
    aborted), the shell serves the next request at once, the job ends by itself and its output is
    in /tmp/terminals."""
    with Lab("a2_long_command", port) as lab:
        rig, fake = lab.rig, lab.fake
        lab.boot_signed_in()
        spec = {"kind": "shell", "command": "echo begun; sleep 40; echo late > /home/late.txt; echo finished",
                "timeout_ms": 30000, "timeout_behavior": "background", "hard_timeout_ms": 86400000}
        t0 = lab.emu_s()
        r = fake.request(spec, wait=600)
        took = lab.emu_s() - t0
        with open(os.path.join(lab.dir, "request.json"), "w") as f: json.dump(r, f, indent=1)
        result = r.get("result") or {}
        bg = result.get("backgrounded")
        expect(bg and r.get("exit") is None, f"the 40 s command was not moved to the background: result {result}, exit {r.get('exit')}")
        expect(28.0 <= took <= 36.0, f"the request was answered after {took:.1f} emulated s, not at the 30 s soft time-out")
        expect(r.get("stdout") == "begun\n", f"what it had printed by then: {r.get('stdout')!r}")
        job = int(bg.get("shellId"))
        lab.note("measurements.txt", f"`sleep 40` with a 30 s soft time-out: answered `backgrounded` (job {job}, reason {bg.get('reason')}) after {took:.1f} emulated s")
        # the shell is free while the job sleeps
        t1 = lab.emu_s()
        code, out, err = fake.exec("jobs", approve=True)
        expect(code == 0 and "sleep 40" in out and "Running" in out, f"`jobs` while the job runs: exit {code}, {out!r}, {err!r}")
        code, out, err = fake.exec("ls /home", approve=True)
        expect(code == 0 and "late.txt" not in out, f"the job's file is there before the job can have written it: {out!r}")
        lab.note("measurements.txt", f"the next request was served in {lab.emu_s() - t1:.2f} emulated s while the job ran")
        # ... and the job finishes
        def done():
            code, out, _ = fake.exec("cat /home/late.txt", approve=True)
            return (code, out) == (0, "late\n") or None
        lab.poll("the background job to finish", done, timeout=300, every=2.0)
        code, out, err = fake.exec(f"cat /tmp/terminals/{job}.txt", approve=True)
        expect(code == 0 and "finished" in out and "status: succeeded" in out, f"the job's log: exit {code}, {out!r}, {err!r}")
        lab.mem("after the long command")
        lab.finish()


@test
def test_a3_slow_watch(port):
    """The transcript watch answers only after 30 s (production took 3 to 16 s at a busy hour,
    and sends nothing at all until then): the unread marks are there at once (status listing),
    a chat opens at once, the echo of a dictated message and the bot's whole reply are on the
    glass long before the watch is up (the newest rows are polled after a send), nothing shows
    twice when the watch connects, and from then on messages arrive live."""
    delay_s = 30
    with Lab("a3_slow_watch", port, settings=(f"transcript_watch_delay_ms={delay_s * 1000}", "reply_previews=false")) as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        t_boot = time.time()
        lab.boot_signed_in()
        # unread marks without the watch: the home screen's count and the dot in the list
        rig.wait_text("New messages: 3", timeout=60)
        lab.note("measurements.txt", f"the unread count was on the home screen {time.time() - t_boot:.1f} s (wall) after the station booted; the watch answers after {delay_s} s")
        expect(time.time() - t_boot < delay_s + 60, "the unread count came too late to tell")
        lab.open_bots()
        rig.wait_text("Research", timeout=60)
        rig.settle(5)
        shot = rig.shot("bots")
        expect(s3.has_unread_dot(rig, "Research", shot), f"no unread mark on Research ({shot})")
        # the chat: its rows come from a listing, not from the watch
        t_open = time.time()
        mark = rig.mark()
        rig.tap_text("Research")
        lab.wait(r"ui: route Chat", mark, timeout=60)
        rig.wait_text("Found 4 sources", timeout=20)
        rig.wait_text("Dictate", timeout=30)
        opened = time.time() - t_open
        lab.note("measurements.txt", f"chat open with its rows {opened:.1f} s (wall) after the tap")
        expect(opened < 15, f"the chat took {opened:.1f} s to open: it waited for the watch")

        # a dictated message (the unary speech-to-text call) and the bot's reply in two rows
        said = make_wav(os.path.join(lab.dir, "said.wav"), 16000, "silence:300", "voice:1300:7", "silence:300")
        fake.ctl("stt-script", "Water the plants", check=True)
        mark = rig.mark()
        rig.tap_text("Dictate")
        lab.wait(r"audio: recording at 16000 Hz", mark, timeout=60)
        rig.wait_text("Speak", timeout=30)
        rig.play(said)
        rig.wait_text("Water the plants", timeout=120)
        rig.wait_text("Send", timeout=30)
        rig.settle(5)
        fake.post("chats/script", {"agent_id": "bot_research", "text": "Noted. Friday at nine.", "delay_ms": 1500})
        lists_before = len(fake.log("ListGrokBotTranscriptEntries"))
        t_send = time.time()
        rig.tap_text("Send")
        rig.wait_no_text("Redo", timeout=30)
        rig.wait_text("Noted. Friday at nine.", timeout=60)
        replied = time.time() - t_send
        since_open = time.time() - t_open
        polls = len(fake.log("ListGrokBotTranscriptEntries")) - lists_before
        rig.settle(5)
        shot = rig.shot("reply_before_the_watch")
        lab.note("measurements.txt", f"the reply was on the glass {replied:.1f} s (wall) after Send, {since_open:.1f} s after the chat was opened "
                                     f"(its watch answers after {delay_s} s); {polls} listing(s) of the newest rows in between")
        if since_open < delay_s - 2:
            expect(polls >= 1, "the reply arrived before the watch was up, but no listing was made: where did it come from?")
        else:
            lab.note("measurements.txt", "(the dictation took so long on this host that the watch was up before the reply: the polling was not exercised here)")
        expect(len(rig.find_text("Water the plants", shot)) == 1, f"the sent message is not on the glass exactly once ({shot})")
        expect(s3.row_y(rig, "Water the plants", shot) < s3.row_y(rig, "Noted. Friday at nine.", shot), f"the reply is not below the message ({shot})")
        # the watch connects: nothing is shown twice, and the next message arrives live
        left = delay_s + 6 - (time.time() - t_open)
        if left > 0: time.sleep(left)
        rig.settle(5)
        shot = rig.shot("after_the_watch_connected")
        for text in ("Water the plants", "Noted. Friday at nine."):
            expect(len(rig.find_text(text, shot)) == 1, f"{text!r} is on the glass {len(rig.find_text(text, shot))} times after the watch connected ({shot})")
        lists_before = len(fake.log("ListGrokBotTranscriptEntries"))
        t_say = time.time()
        fake.ctl("say", "bot_research", "One more thing.", check=True)
        rig.wait_text("One more thing.", timeout=30)
        lab.note("measurements.txt", f"with the watch up a new message was on the glass after {time.time() - t_say:.1f} s (wall), "
                                     f"{len(fake.log('ListGrokBotTranscriptEntries')) - lists_before} listing(s) meanwhile")
        lab.mem("after the slow watch")
        lab.finish()


# ------------------------------------------------------------------------------------------ (C)
def wake_on(lab, message=False):
    """"Hey Grok" on with the action asked for (on, as Message, out of the box): Settings ->
    "Hey Grok" -> Turn on if it is off, a tap on its action row if that is the other one;
    back home."""
    rig = lab.rig
    state = lambda: dict(re.findall(r"(\w+): (\S+)", lab.fake.ok("cat /proc/wake")))
    was = state()
    lab.open_settings()
    rig.scroll_to_text("Hey Grok")
    rig.settle(5)
    if was.get("enabled") != "true":
        rig.tap_text("Hey Grok")
        rig.wait_text("Turn on", timeout=60)
        mark = rig.mark()
        rig.tap_text("Turn on")
        lab.wait(r"wake: listening \((\w+)\)", mark, timeout=60)
        rig.settle(5)
    expect(state().get("listening_mode") != "off", f"not listening for the phrase: {state()}")
    if (was.get("action") == "message") != message:
        rig.scroll_to_text("Hey Grok action")
        rig.settle(5)
        rig.tap_text("Hey Grok action")
        rig.wait_text("Message" if message else "Call", timeout=30)
        rig.settle(5)
        rig.shot("settings_action_message" if message else "settings_action_call")
    want = "message" if message else "call"
    expect(state().get("action") == want, f"the action is not `{want}`: {state()}")
    lab.back_home()
    rig.emu.sleep_emu(2.0)


def need_wake_clips():
    if not os.path.isdir(os.path.join(s3.WW_EVALSET, "positive")):
        raise s3.Skip(f"no wake-word evaluation set in {s3.WW_EVALSET}")
    if not os.path.exists(s3.WAKEWORD_CLI):
        raise s3.Skip(f"{s3.WAKEWORD_CLI} is missing (tests/run.sh stage4 builds it from crates/wakeword)")


@test
def test_c1_wake_message(port):
    """"Hey Grok" as a message: the phrase and a sentence are recognised as one recording, what
    follows the phrase goes to the main bot as a chat message, the chat comes up and the reply
    is handed to the speech output; the phrase and nothing -> a short notice; another sentence
    -> withdrawn without a word."""
    need_wake_clips()
    with Lab("c1_wake_message", port) as lab:
        rig, fake = lab.rig, lab.fake
        phrases = s3.wake_clips("positive", True, 3)
        lab.seed_chats()
        lab.boot_signed_in()
        rig.wait_text("New messages: 3", timeout=120)
        wake_on(lab, message=True)
        sentence = make_wav(os.path.join(lab.dir, "sentence.wav"), 16000, "voice:1800:17", "silence:300")
        phrase_pcm, _ = read_wav(phrases[0][0])
        sentence_pcm, _ = read_wav(sentence)
        said = s3.write_wav(os.path.join(lab.dir, "phrase_and_sentence.wav"), phrase_pcm + sentence_pcm, 16000)

        # --- the phrase and a sentence
        fake.ctl("stt-script", "Hey Grok, water the plants on Friday.", check=True)
        rig.speaker_capture()
        mark = rig.mark()
        rig.play(said)
        lab.wait(r"wake: heard the phrase", mark, timeout=60)
        lab.wait(r"wake: a message for", mark, timeout=30)
        rig.wait_text("Listening", timeout=30)
        rig.shot("listening_card")
        m = lab.wait(r"wake: asking the speech service \(the phrase and (\d+) ms behind it", mark, timeout=120)
        lab.wait(r"wake: a message of \d+ bytes for the bot", mark, timeout=120)
        lab.wait(r"ui: route Chat", mark, timeout=60)
        rig.wait_text("water the plants on Friday.", timeout=60)
        sent = lab.poll("the message to reach the server", lambda: [x for x in fake.get("chats/sent?wait_ms=5000", timeout=30)
                                                                   if "water the plants" in json.dumps(x)], timeout=120)
        expect(len(sent) == 1 and "hey grok" not in json.dumps(sent[0]).lower(), f"the message on the server: {sent}")
        heard = os.path.join(lab.dir, "recognised.wav")
        rec = s3.last_recording(lab, "transcribe_audio", heard)
        corr, at = s3.wav_find(heard, sentence)
        expect(len(fake.log("TranscribeAudio")) == 1, "more than one recognition request for one message")
        # (The connection for the upload is opened while the user speaks: its TLS handshake
        # puts the emulator behind real time, and the emulated microphone then loses samples —
        # as in the wake word's call, stage 3 d1: whole stretches of the sentence's first
        # second are missing in the emulator, the rest is there at the right level. That the
        # recording is whole is the host test's business; here the audio is measured, not
        # judged.)
        lab.note("measurements.txt", f"the sentence in the recording the speech service got: correlation {corr:.3f} at {at} ms "
                                     f"(not judged in the emulator: its microphone drops samples while the upload's connection is opened)")
        # the bot's reply is spoken (fakegrok's speech is silent MPEG frames: the speaker runs)
        lab.wait(r"speech: the reply of bot \d+ is to be spoken", mark, timeout=120)
        lab.wait(r"speech: Reply: \d+ characters = \d+ ms", mark, timeout=120)
        rig.settle(5)
        rig.shot("message_in_the_chat")
        pcm, rate = rig.speaker_capture()
        chime = [v for v in pcm if abs(v) >= 300] if pcm else []
        lab.note("measurements.txt", f"message: phrase + sentence -> one recognition request of {rec.get('duration_ms')} ms ({m.group(1).decode()} ms behind the phrase; the sentence "
                                     f"is found {at} ms in with correlation {corr:.3f}) -> 'water the plants on Friday.' sent to the main bot -> chat on the glass -> reply spoken "
                                     f"(silent test speech); sound played meanwhile: {len(chime)} samples")
        expect(not fake.get("voice/calls"), "a call was made in message mode")
        lab.back_home()

        # --- the phrase and nothing: the recording goes to the speech service all the same (the
        # station's voice detector may have missed somebody who is far away); the service
        # hears the phrase and nothing else: a short notice
        rig.emu.sleep_emu(6.0)
        fake.ctl("stt-script", "Hey Grok.", check=True)
        mark, clip, n = s3.say_phrase(lab, phrases)
        lab.wait(r"wake: the phrase and nothing else", mark, timeout=120)
        rig.wait_text("Didn't catch that", timeout=30)
        rig.shot("didnt_catch_that")
        expect(len(fake.log("TranscribeAudio")) == 2, f"{len(fake.log('TranscribeAudio'))} recognition requests after the message and the phrase alone")
        expect(len([x for x in fake.get("chats/sent") if "water the plants" in json.dumps(x)]) == 1, "the phrase alone sent something to the bot")

        # --- the recogniser hears another sentence: withdrawn without a word
        rig.emu.sleep_emu(6.0)
        fake.ctl("stt-script", "And then they all went home.", check=True)
        mark = rig.mark()
        rig.play(said)
        lab.wait(r"wake: heard the phrase", mark, timeout=60)
        lab.wait(r"wake: not the phrase", mark, timeout=120)
        rig.wait_no_text("Listening", timeout=60)
        rig.emu.sleep_emu(3.0)
        expect(len([x for x in fake.get("chats/sent") if "went home" in json.dumps(x)]) == 0, "the other sentence was sent to the bot")
        expect("ui: route Chat" not in rig.log_plain(mark), "the chat came up for a recording that did not begin with the phrase")
        proc = fake.ok("cat /proc/wake")
        lab.note("measurements.txt", "/proc/wake: " + " | ".join(proc.strip().splitlines()))
        lab.mem("after three wake messages")
        lab.finish()


@test
def test_c2_call_by_the_bot_and_greeting(port):
    """The shell's `call`: the card, the call (a silent caller is greeted after the grace period,
    as by the app), a second `call` refused, `call end`; then "Hey Grok" and silence: nothing
    is handed over and the bot greets."""
    with Lab("c2_bot_call", port, settings=("voice_first_grace_ms=3000",)) as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        lab.boot_signed_in()
        rig.wait_text("New messages: 3", timeout=120)
        code, out, err = fake.exec("call end", approve=True)
        expect(code == 1 and "no call" in err, f"`call end` without a call: exit {code}, {out!r}, {err!r}")
        code, out, err = fake.exec("call Nobody", approve=True)
        expect(code == 1 and "no bot named" in err, f"`call Nobody`: exit {code}, {out!r}, {err!r}")
        fake.ctl("voice-script", json.dumps({"reply_transcript": "Hello, it is me.", "reply_ms": 1500}), check=True)
        rig.speaker_capture()
        mark = rig.mark()
        t0 = lab.emu_s()
        code, out, err = fake.exec("call", approve=True)
        expect(code == 0 and "calling" in out, f"`call`: exit {code}, {out!r}, {err!r}")
        lab.note("measurements.txt", f"`call` answered in {lab.emu_s() - t0:.2f} emulated s: {out.strip()!r}")
        rig.wait_text("Calling", timeout=30)
        rig.shot("bot_calls")
        lab.wait(r"wake: the call is live", mark, timeout=120)
        lab.wait(r"ui: route Call", mark, timeout=60)
        rig.wait_text("Hang up", timeout=60)
        code, out, err = fake.exec("call", approve=True)
        expect(code == 1 and "in a call" in err, f"a second `call`: exit {code}, {out!r}, {err!r}")
        # nobody says anything: the bot greets after the grace period (3 s, as production's)
        lab.wait(r"audio: playing at \d+ Hz", mark, timeout=120)
        greeted = lab.emu_s() - t0
        lab.wait(r"audio: recording at 16000 Hz", rig.mark(), timeout=120)      # played out: the caller's turn
        greeting = playback(lab, "greeting", 1500)
        call = fake.get("voice/calls")[0]
        creates = json.dumps(call.get("client_events")).count('"response.create"')
        expect(creates == 1 and call.get("turns") == 0, f"the greeting: {creates} response.create, {call.get('turns')} caller turn(s)")
        expect(greeting["first_second"] >= 0.9, f"the greeting was not played ({greeting['first_second']:.3f})")
        code, out, err = fake.exec("call end", approve=True)
        expect(code == 0, f"`call end`: exit {code}, {out!r}, {err!r}")
        lab.wait(r"chat: call ended", mark, timeout=120)
        lab.note("measurements.txt", f"bot-initiated call: card -> live -> greeted {greeted:.1f} emulated s after `call` (grace 3 s) -> `call end`")
        if os.path.isdir(os.path.join(s3.WW_EVALSET, "positive")) and os.path.exists(s3.WAKEWORD_CLI):
            # "Hey Grok" and then silence
            rig.emu.sleep_emu(3.0)
            lab.back_home() if not rig.sees("Chats") else None
            wake_on(lab)
            phrases = s3.wake_clips("positive", True, 3)
            fake.ctl("stt-script", "Hey Grok", check=True)
            fake.ctl("voice-script", json.dumps({"reply_transcript": "Yes?", "reply_ms": 1000}), check=True)
            rig.speaker_capture()
            mark, clip, n = s3.say_phrase(lab, phrases)
            m = lab.wait(r"wake: the line is up: (\d+) ms of buffered speech", mark, timeout=120)
            expect(int(m.group(1)) == 0, f"{m.group(1).decode()} ms of 'speech' were handed over although nothing was said")
            lab.wait(r"wake: the call is live", mark, timeout=60)
            lab.wait(r"audio: playing at \d+ Hz", mark, timeout=120)
            lab.wait(r"audio: recording at 16000 Hz", rig.mark(), timeout=120)
            call = fake.get("voice/calls")[1]
            creates = json.dumps(call.get("client_events")).count('"response.create"')
            expect(creates == 1 and call.get("turns") == 0, f"after the phrase and silence: {creates} response.create, {call.get('turns')} caller turn(s)")
            hang_up_mark = rig.mark()
            rig.tap_text("Hang up")
            lab.wait(r"chat: call ended", hang_up_mark, timeout=120)
            lab.note("measurements.txt", "'Hey Grok' and silence: nothing handed over, the bot greeted")
        lab.mem("after the calls")
MP3_CLIP = os.path.join(s3.ROOT, "crates/audiokit/tests/data/speech_24k_mono_64k.mp3")
FOX = "The quick brown fox jumps over the lazy dog today."       # 50 characters: fakegrok says 3 s


def words(n):
    """A text of exactly `n` characters."""
    text = ("seven words " * (n // 12 + 1))[:n]
    return text[:-1] + "s" if text.endswith(" ") else text


def clip_wav(clip, path):
    """`clip-wav`: what the station's own decoder makes of an encoded clip, on the host."""
    wavtool(f'clip-wav "{clip}" "{path}"')
    return path


def say_in_background(lab, text, timeout_ms=300000):
    """`say TEXT` as a request that is not waited for -> (request id, log mark before it). The
    request gets the time it needs (a bot's request becomes a background job after 30 s)."""
    mark = lab.rig.mark()
    return lab.fake.enqueue({"kind": "shell", "command": f"say {text}", "timeout_ms": timeout_ms}), mark


SAID_RX = r"speech: Say: (\d+) characters = (\d+) ms of (\w+) \((\d+) B at (\d+) Hz\) played in (\d+) ms; (\d+) B of buffers"
UNSAID_RX = r"speech: Say of (\d+) characters not spoken to its end after (\d+) ms: ([^\r\n\x1b]+)"


@test
def test_c3_say(port):
    """The station speaks. `say` while idle: the service's clip comes out of the emulated
    speaker — PCM (fakegrok's beeps: rate, length, every burst) and real MP3 speech (production's
    format: MPEG-2 Layer III, 24 kHz mono, 64 kbit/s; the capture against the same decoder's
    output on the host), with the heaps and the instructions per emulated second while it
    speaks; a clip larger than the spool's cap (PSRAM at its worst); `say` during a call is
    refused and the call goes on; a cancelled `say` stops and leaves the speaker to `tone`."""
    with Lab("c3_say", port, settings=("tts_format=wav",)) as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        lab.boot_signed_in()
        rig.wait_text("New messages: 3", timeout=120)
        rig.settle(5)
        idle = lab.mem("idle: signed in, home screen")
        cpu_idle = lab.cpu("idle: signed in, home screen", 8.0)

        # --- (1) PCM from the service: three seconds of beeps, and `say` returns when they
        # have been played
        rig.speaker_capture()
        mark = rig.mark()
        t0 = lab.emu_s()
        code, out, err = fake.exec(f"say {FOX}")
        took = lab.emu_s() - t0
        expect((code, out, err) == (0, "", ""), f"`say` of 50 characters: exit {code}, {out!r}, {err!r}")
        m = lab.wait(SAID_RX, mark, timeout=60)
        expect((m.group(1), m.group(2), m.group(3), m.group(5)) == (b"50", b"3000", b"Wav", b"24000"), f"the station's account of it: {m.group(0)!r}")
        wav = playback(lab, "said_beeps", 3000)
        lab.note("measurements.txt", f"`say` of 50 characters (3 s of PCM beeps): returned after {took:.2f} emulated s; the station: {m.group(0).decode()}")
        expect(wav["rate"] == 24000, f"the speaker ran at {wav['rate']} Hz, the clip is 24 kHz")
        expect(abs(wav["sound_ms"] - 2910) <= 60, f"the speaker played {wav['sound_ms']:.0f} ms of sound for 3 s of beeps")
        expect(wav["bursts"] == 12 and not wav["odd"], f"{wav['bursts']} bursts, breaks in the pattern: {wav['odd'][:5]}")
        expect(wav["first_second"] >= 0.9 and wav["corr"] >= 0.9, f"what was played is not the service's clip (correlation {wav['first_second']:.3f} / {wav['corr']:.3f})")
        expect(took >= 2.9, f"`say` returned after {took:.2f} emulated s: before the 3 s had been played")
        asked = fake.get("tts/requests")
        expect(len(asked) == 1 and asked[0]["text"] == FOX, f"the service was asked: {asked}")

        # --- (2) MP3 as production sends it, real speech (the fixture of crates/audiokit, four
        # times in a row: 11.9 s), decoded on the station while it plays
        with open(MP3_CLIP, "rb") as f: clip = f.read() * 4
        clip_path = os.path.join(lab.dir, "speech.mp3")
        with open(clip_path, "wb") as f: f.write(clip)
        ref = clip_wav(clip_path, os.path.join(lab.dir, "speech_reference.wav"))
        ref_info = wav_info(ref)
        fake.post("tts/clip", {"audio_b64": base64.b64encode(clip).decode(), "mime_type": "audio/mpeg"})
        rig.speaker_capture()
        t0 = lab.emu_s()
        rid, mark = say_in_background(lab, "Please read this aloud.")
        lab.wait(r"audio: playing at 24000 Hz", mark, timeout=120)
        first_sound = lab.emu_s() - t0
        rig.emu.sleep_emu(0.5)
        cpu_mp3 = lab.cpu("speaking: MP3 speech decoded as it plays", 6.0)
        mp3_mem = lab.mem("speaking: MP3 speech")
        r = fake.result(rid, wait=600)
        expect(r.get("exit_code") == 0, f"`say` of the MP3 clip: exit {r.get('exit_code')}, {r.get('stderr')!r}, {r.get('error')!r}")
        m = lab.wait(SAID_RX, mark, timeout=60)
        pcm, rate = rig.speaker_capture()
        expect(pcm and rate == 24000, f"the speaker carried {len(pcm)} samples at {rate} Hz")
        said = write_wav(os.path.join(lab.dir, "said_speech.wav"), pcm, rate)
        info = wav_info(said)
        corr, at = wav_find(said, ref)
        first, _ = wav_find(said, ref, 2000)
        lab.note("measurements.txt", f"`say` with {len(clip)} B of MP3 speech: the speaker opened {first_sound:.2f} emulated s after the request; the station: {m.group(0).decode()}")
        lab.note("measurements.txt", f"SPEAKER said_speech: {info['ms']:.0f} ms captured at {rate} Hz, sound {info['sound_ms']:.0f} ms, rms {info['rms']:.0f}, peak {info['peak']:.0f}; the same clip through the same decoder on "
                                     f"the host: {ref_info['ms']:.0f} ms, sound {ref_info['sound_ms']:.0f} ms, rms {ref_info['rms']:.0f}; correlation of the capture with it: first 2 s {first:.3f}, all of it {corr:.3f} (at {at} ms)")
        expect((m.group(3), int(m.group(4)), m.group(5)) == (b"Mp3", len(clip), b"24000"), f"the station's account of it: {m.group(0)!r}")
        expect(abs(info["sound_ms"] - ref_info["sound_ms"]) <= 150, f"the speaker played {info['sound_ms']:.0f} ms of sound, the clip has {ref_info['sound_ms']:.0f} ms")
        expect(first >= 0.95 and corr >= 0.95, f"what the speaker played is not the clip as the decoder makes it on the host (correlation {first:.3f} / {corr:.3f})")
        lab.note("measurements.txt", f"MEM while speaking MP3 against idle: internal {idle[0] - mp3_mem[0]:+d} B, PSRAM {idle[2] - mp3_mem[2]:+d} B in use "
                                     f"(buffers of the request: {int(m.group(7))} B; the rest is the decoder's state and the request's connection)")
        lab.note("measurements.txt", f"CPU speaking MP3: {(cpu_mp3 - cpu_idle) / 1e6:+.3f} M instructions per emulated s against idle")

        # --- (3) a clip larger than the spool: 36 s of (silent) MP3, 288 kB — the spool is at
        # its cap of 256 kB and the rest stays in the socket; this is the most a `say` holds
        fake.ctl("config", "tts_format=mp3", check=True)
        rid, mark = say_in_background(lab, words(600))
        lab.wait(r"audio: playing at 24000 Hz", mark, timeout=120)
        rig.emu.sleep_emu(4.0)
        big_mem = lab.mem("speaking: 36 s clip, spool at its cap")
        cpu_silent = lab.cpu("speaking: silent MP3 frames, spool at its cap", 5.0)
        fake.ctl("cancel", rid, check=True)
        r = fake.result(rid, wait=300)
        expect((r.get("exit") or {}).get("aborted") is True, f"the cancelled `say`: {r.get('exit')}, exit {r.get('exit_code')}")
        m = lab.wait(UNSAID_RX, mark, timeout=60)
        expect(m.group(3).strip() == b"cancelled", f"the station's account of the cancelled request: {m.group(0)!r}")
        rig.emu.sleep_emu(1.0)
        after_big = lab.mem("after the cancelled 36 s clip")
        lab.note("measurements.txt", f"MEM with the spool at its cap against idle: internal {idle[0] - big_mem[0]:+d} B, PSRAM {idle[2] - big_mem[2]:+d} B in use; "
                                     f"afterwards internal {idle[0] - after_big[0]:+d} B, PSRAM {idle[2] - after_big[2]:+d} B (freed)")
        # (444 kB since rc4: a connection's send buffer is 32 kB instead of 8 since rc3, and with the
        # wider receive window the spool really is at its cap after these four seconds: 445644 B.
        # 460 kB since rc5: the receive buffer is 32 kB instead of 16: 462028 B)
        expect(idle[2] - big_mem[2] <= 460 * 1024, f"a `say` held {idle[2] - big_mem[2]} B of PSRAM: more than the spool's cap, a second of playout, the decoder and the connection")
        expect(abs(idle[2] - after_big[2]) <= 16 * 1024, f"PSRAM not given back after the request: {idle[2]} free before, {after_big[2]} after")

        # --- (4) during a call: refused with a plain word, the service is not asked, the call
        # goes on
        fake.ctl("config", "tts_format=wav", check=True)
        lab.open_chat()
        asked = len(fake.get("tts/requests"))
        start_call(lab)
        rig.speaker_capture()
        code, out, err = fake.exec("say hello")
        expect((code, out, err) == (1, "", "say: the station is in a call\n"), f"`say` during a call: exit {code}, {out!r}, {err!r}")
        pcm, _ = rig.speaker_capture()
        expect(not any(abs(v) >= 300 for v in pcm), "the speaker played something for the refused `say`")
        expect(len(fake.get("tts/requests")) == asked, "the speech service was asked for the refused `say`")
        expect(rig.find_text("Listening") or rig.find_text("Hang up"), "the call's screen is gone after the refused `say`")
        hang_up(lab)
        call = fake.get("voice/calls")[0]
        expect(call.get("closed_by") == "client" and call.get("close_code") == 1000, f"the call was closed by {call.get('closed_by')} with {call.get('close_code')}")

        # --- (5) a `say` of 12 s is cancelled half-way: the speaker stops, `tone` has it
        # right away, nothing of the speech comes later
        rid, mark = say_in_background(lab, words(200))
        lab.wait(r"audio: playing at 24000 Hz", mark, timeout=120)
        rig.emu.sleep_emu(0.5)
        cpu_wav = lab.cpu("speaking: PCM from the service (no decoder)", 4.0)
        rig.speaker_capture()
        t0 = lab.emu_s()
        fake.ctl("cancel", rid, check=True)
        r = fake.result(rid, wait=300)
        answered = lab.emu_s() - t0
        expect((r.get("exit") or {}).get("aborted") is True and r.get("cancel_requested"), f"the cancelled `say`: {r.get('exit')}, exit {r.get('exit_code')}")
        m = lab.wait(UNSAID_RX, mark, timeout=60)
        spoken_ms = int(m.group(2))
        rig.emu.sleep_emu(1.5)
        pcm, rate = rig.speaker_capture()
        rest_ms = len(pcm) * 1000 / rate if rate else 0.0
        lab.note("measurements.txt", f"`say` of 12 s cancelled {spoken_ms} ms after it was asked for: the request was answered {answered:.2f} emulated s after the cancel was queued at the backend; "
                                     f"the speaker carried {rest_ms:.0f} ms more from the moment the cancel was queued (then nothing for 1.5 s)")
        expect(spoken_ms < 11000, f"the `say` was not cut: {m.group(0)!r}")
        expect(rest_ms <= answered * 1000 + 300, f"the speaker went on for {rest_ms:.0f} ms after the cancel (answered after {answered:.2f} s)")
        code, out, err = fake.exec("tone 880 300")
        expect(code == 0, f"`tone` right after the cancelled `say`: exit {code}, {err!r}")
        # (the command returns when its last samples are queued: let them leave the speaker)
        rig.emu.sleep_emu(0.3)
        pcm, rate = rig.speaker_capture()
        expect(rate == 16000 and 0.2 * rate <= len(pcm) <= 0.6 * rate, f"after the cancel the speaker carried {len(pcm)} samples at {rate} Hz for a tone of 300 ms")
        rig.emu.sleep_emu(2.0)
        pcm, _ = rig.speaker_capture()
        expect(not pcm, f"{len(pcm)} samples left the speaker after the cancelled `say` and the tone")
        lab.note("measurements.txt", f"CPU speaking PCM: {(cpu_wav - cpu_idle) / 1e6:+.3f} M instructions per emulated s against idle; "
                                     f"MP3 speech {(cpu_mp3 - cpu_idle) / 1e6:+.3f} M; silent MP3 frames {(cpu_silent - cpu_idle) / 1e6:+.3f} M")

        # --- the numbers at the end: heaps, and the stacks' high-water marks after all of it
        mark = rig.mark()
        end = lab.mem("after speaking (chat open)")
        stack = s3.stack_after(lab, mark, timeout=900)
        lab.note("measurements.txt", f"STACK after speaking: main {stack[0]} of {stack[1]} B, core 1 {stack[2]} of {stack[3]} B (high-water marks)")
        lab.note("measurements.txt", f"MEM lowest ever: internal {end[1]} B, PSRAM {end[3]} B free -> at most {PSRAM_TOTAL - end[3]} B of PSRAM in use")
        expect(stack[0] <= stack[1] - 8192, f"the main stack came within 8 kB of its end: {stack[0]} of {stack[1]} B")
        lab.finish()


def main():
    s3.main(tests=TESTS, prefix="s4_", stage="stage-4", port_base=PORT_BASE, script=os.path.abspath(__file__))


if __name__ == "__main__":
    main()
