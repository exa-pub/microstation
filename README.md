# MicroStation

A pocket client for your Grok bots on two small ESP32 boards: the M5Stack Core2 and the
Waveshare ESP32-S3-ePaper-1.54. Call a bot by voice, read and answer your chats, dictate a
message, or just say "Hey Grok". The firmware is written from scratch in `no_std` Rust.

![Both boards: home, the chats, a voice message, a call](docs/media/demo.gif)

| M5Stack Core2 v1.3 | Waveshare ESP32-S3-ePaper-1.54 V2 |
| --- | --- |
| ![The chats on the Core2](docs/media/core2-v13-chats.png) | ![Home on the e-paper board](docs/media/epaper-1in54-v2-home.png) |
| ![A call on the Core2](docs/media/core2-v13-call.png) | ![Push-to-talk on the e-paper board](docs/media/epaper-1in54-v2-talk.png) |

The bots and chats are invented ([how these are made](tools/reel/README.md)).

> MicroStation is an independent project, not affiliated with or endorsed by xAI, M5Stack,
> Waveshare or Espressif. "Grok" is a trademark of its owner.

## Supported boards

| Board | Screen and input | Audio |
| --- | --- | --- |
| [M5Stack Core2 v1.3](docs/install/core2-v13.md) | 320×240 colour touch screen, three touch keys | microphone and speaker, one at a time |
| [Waveshare ESP32-S3-ePaper-1.54 V2](docs/install/epaper-1in54-v2.md) | 200×200 e-paper, two buttons | full duplex, with echo cancellation |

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
- **Updates over the air,** with A/B slots and rollback.

## Limitations

- You need a Grok account with bots.
- On the Core2 the microphone and the speaker share a pin, so calls take turns: you cannot
  talk over the bot, but you can tap to interrupt it.
- The e-paper board redraws slowly, and its screens are simpler.
- The wake word is trained for English "Hey Grok" and misses more with accents and in noise.
  Some of its training data is for non-commercial use only
  ([notice](docs/decisions/wake-word-training-data.md)).
- Incoming TLS records are decrypted as they stream in; their authentication tag is not
  checked ([why](docs/decisions/tls-tag-not-checked.md)).
- Update packages are not signed: this is open firmware, anyone may install their own build.
- WiFi: 2.4 GHz only, WPA/WPA2/WPA3-Personal; no enterprise or hidden networks.

## Install

Download the image for your board from the
[latest release](https://github.com/exa-pub/microstation/releases) and flash it:

- [M5Stack Core2 v1.3](docs/install/core2-v13.md)
- [Waveshare ESP32-S3-ePaper-1.54 V2](docs/install/epaper-1in54-v2.md)

On first start, pick your WiFi, scan the QR code with your phone, type the password on the
page and hold the phone near the station. Then sign in with the code on the screen.

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md); how it is built: [docs/](docs/README.md).

## Licence

MIT: see [LICENSE](LICENSE). Third-party code, fonts and data are credited in
[THIRD_PARTY.md](THIRD_PARTY.md).
