# ui-headless

The UI profile for a board without a screen (Korvo, the Echo-like boxes, the S3 audio
boards): the same product driven by voice and a key, its state shown on a status light.
The light is the board's "screen": one pixel per LED in a row (`ScreenDesc::headless`).

| State | Colour light | Plain LED |
| --- | --- | --- |
| starting | white, turning | on |
| setup needed (Wi‑Fi, sign-in) | amber, breathing | slow blink |
| password by sound | amber, filling with the progress | fast blink |
| connecting | blue, turning | fast blink |
| listening | blue, with the voice | on |
| thinking | white, turning fast | fast blink |
| speaking | green, with the voice | on, short dips |
| error | red, three flashes | three flashes |
| offline | red, breathing | three flashes, repeated |
| updating | white, filling | fast blink |
| idle | off | off |

The talk key (BOOT, or the board's first key): held, push-to-talk to the main bot; a press
calls it (what "Hey Grok" does), hangs up, interrupts the bot or stops its speech; where it
can do nothing (setup, offline) the light flashes the error. Questions
that need a screen get their safe answer: a bot's permission is denied, a bot's firmware is
not installed, a restart for an update waits, the skill offer is skipped.

**Not here:** Wi‑Fi setup and sign-in without a screen (they need a channel to the phone),
the LEDs' driver and brightness (the board runtime), I/O and timers (`station`).

**Layer:** UI profiles. The firmware picks it for a board without a screen.
