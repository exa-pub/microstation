<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/media/logo-dark.svg">
    <img src="docs/media/logo-light.svg" alt="" width="24" height="24">
  </picture>
  MicroStation
</h1>

A pocket client for your Grok bots on small ESP32 boards with a screen, a microphone and a
speaker: the M5Stack Core2, the Waveshare e-paper board and [many more](docs/catalog.md).
Call a bot by voice, read and answer your chats, dictate a message, or just say "Hey Grok". The
firmware is written from scratch in `no_std` Rust.

![Five devices play the same story at once, from home to the chats, a chat, a voice message and a call: the Core2 and the e-paper board, below them a round screen, a small stick with keys and an OLED module](docs/media/demo.png)

One station, five UIs: touch, e-paper, round, compact and OLED. The bots and chats are invented
([how this is made](tools/reel/README.md)).

> MicroStation is an independent project, not affiliated with or endorsed by xAI, M5Stack,
> Waveshare or Espressif. "Grok" is a trademark of its owner.

## How to install

Open **[flash.microstation.ai](https://flash.microstation.ai)** in Chrome or Edge on a computer,
plug the board in by USB, choose **Connect**, then **Install**. The station then walks you
through WiFi and the sign-in on its screen.

To install by hand, see the guide for your board under [Supported boards](#supported-boards).

## Supported boards

**[The catalog](docs/catalog.md)** lists all <!-- count: written by tools/boarddesc (cargo run --example list) -->140<!-- /count --> boards
in one table: screen, controls, UI, calls, chips, and whether the board was tested on hardware or
in the emulator.

Guides for the boards tested on hardware: [M5Stack Core2 v1.3](docs/install/core2-v13.md),
[Waveshare ESP32-S3-ePaper-1.54 V2](docs/install/epaper-1in54-v2.md). For the others:
[Install on another board](docs/install/other-boards.md).

## Features

- **Voice calls** with your bots in real time. Interrupt the bot with a tap, or on the e-paper
  board just by talking. The bot can use its tools during the call.
- **Chats:** browse your bots, read their chats, send messages.
- **Dictation:** speak a message, check the text, send it.
- **Spoken replies:** the bot's answers read aloud.
- **"Hey Grok":** a wake word detected on the device; then speak a message or start a call.
- **Push-to-talk** on the e-paper board: hold a button, speak, hear the answer.
- **WiFi setup by sound:** a web page plays your WiFi password, encrypted, as a short chime.
- **Sign-in with a code** confirmed on your phone; no password on the device.
- **Apps:** small WebAssembly apps the bot can write for you, with a Rust and C SDK (`sdk/`).
- **Updates over the air,** with A/B slots and rollback; release candidates on request.

## Limitations

- You need a Grok account with bots.
- On the Core2 the microphone and the speaker share a pin, so calls take turns: you cannot
  talk over the bot, but you can tap to interrupt it.
- The e-paper board redraws slowly, and its screens are simpler.
- The wake word is trained for English "Hey Grok" and misses more with accents and in noise.
  Some of its training data is for non-commercial use only
  ([notice](docs/decisions/wake-word-training-data.md)).
- TLS records are checked as they stream in: audio or text of a forged record may play
  briefly before the connection fails ([how](docs/decisions/tls-tag-in-stream.md)).
- Update packages are not signed: this is open firmware, anyone may install their own build.
- WiFi: 2.4 GHz only, WPA/WPA2/WPA3-Personal; no enterprise or hidden networks.

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md); how it is built: [docs/](docs/README.md).

## Licence

MIT: see [LICENSE](LICENSE). Third-party code, fonts and data are credited in
[THIRD_PARTY.md](THIRD_PARTY.md).
