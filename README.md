<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/media/logo-dark.svg">
    <img src="docs/media/logo-light.svg" alt="" width="24" height="24">
  </picture>
  MicroStation
</h1>

A pocket client for your Grok bots on small ESP32 boards. Two are released: the M5Stack Core2
and the Waveshare ESP32-S3-ePaper-1.54; [many more](#supported-boards) run in the emulator.
Call a bot by voice, read and answer your chats, dictate a message, or just say "Hey Grok". The
firmware is written from scratch in `no_std` Rust.

![Five devices play the same story at once, from home to the chats, a chat, a voice message and a call: the Core2 and the e-paper board, below them a round screen, a small stick with keys and an OLED module](docs/media/demo.png)

Above, the Core2 and the e-paper board; below, the same UI on a round, a small and an OLED
screen: boards tested in the emulator only, without released firmware yet. The bots and chats
are invented ([how this is made](tools/reel/README.md)).

> MicroStation is an independent project, not affiliated with or endorsed by xAI, M5Stack,
> Waveshare or Espressif. "Grok" is a trademark of its owner.

## How to install

Open **[flash.microstation.ai](https://flash.microstation.ai)** in Chrome or Edge on a computer,
plug the board in by USB, choose **Connect**, then **Install**. The station then walks you
through WiFi and the sign-in on its screen.

To install by hand, see the guide for your board under [Supported boards](#supported-boards).

## Supported boards

**Released: 2 boards,** tested on hardware, installed from the web page, updated over the air.

| Board | Screen and input | Audio |
| --- | --- | --- |
| [M5Stack Core2 v1.3](docs/install/core2-v13.md) | 320×240 colour touch screen, three touch keys | microphone and speaker, one at a time |
| [Waveshare ESP32-S3-ePaper-1.54 V2](docs/install/epaper-1in54-v2.md) | 200×200 e-paper, two buttons | full duplex, with echo cancellation |

**In the emulator only:** these build and pass an automated test in the emulator; nobody has run
them on the real board yet. There are no release files: to try one,
[build and flash it yourself](docs/install/other-boards.md). Screen, keys and calls of each:
[docs/boards.md](docs/boards.md).

<!-- boards: written by tools/boarddesc (cargo run --example list) -->

**138 boards, by kind of screen:**

<details>
<summary>Touch screen: <b>53</b></summary>

- **CHD:** ESP32-S3-BOX (2.8"), ESP32-S3-BOX (3.5")
- **Espressif:** ESP32-P4X-Function-EV-Board, ESP32-S3-BOX, ESP32-S3-BOX-3, ESP32-S3-BOX-3 (TT21100), ESP32-S3-Korvo-2 V3, ESP32-S3-LCD-EV-Board, ESP32-S3-LCD-EV-Board v1.4, ESP32-S3-LCD-EV-Board-2
- **LCDWIKI:** ES3C28P 2.8" ESP32-S3 Display, ES3C35P 3.5" ESP32-S3 Display, ES3C40P 4.0" ESP32-S3 Display
- **LILYGO:** T-CameraPlus-S3 V1.1, T-CameraPlus-S3 V1.2, T-Deck
- **M5Stack:** Core2 v1.0, Core2 v1.1, CoreP4X, CoreS3, CoreS3 SE, StackChan, Tab5
- **Spotpear:** ESP32-S3 1.54" MUMA, ESP32-S3 3.5" LCD TV
- **Waveshare:** ESP32-P4-Nano 10.1", ESP32-P4-WIFI6-Touch-LCD-10.1, ESP32-P4-WIFI6-Touch-LCD-4.3, ESP32-P4-WIFI6-Touch-LCD-5, ESP32-P4-WIFI6-Touch-LCD-7, ESP32-P4-WIFI6-Touch-LCD-7B, ESP32-P4-WIFI6-Touch-LCD-8, ESP32-S3-CAM with the 1.83" LCD, ESP32-S3-CAM with the 2" LCD, ESP32-S3-CAM with the 2.8" LCD, ESP32-S3-CAM with the 3.5" LCD, ESP32-S3-Touch-AMOLED-1.8, ESP32-S3-Touch-AMOLED-1.8 (V2), ESP32-S3-Touch-AMOLED-2.06, ESP32-S3-Touch-AMOLED-2.16, ESP32-S3-Touch-LCD-1.54, ESP32-S3-Touch-LCD-1.83, ESP32-S3-Touch-LCD-3.49 V1, ESP32-S3-Touch-LCD-3.49 V2, ESP32-S3-Touch-LCD-3.5, ESP32-S3-Touch-LCD-3.5B, ESP32-S3-Touch-LCD-4.3C, ESP32-S3-Touch-LCD-4B, ESP32-S3-Touch-LCD-7C
- Assistant Core 2.0" Touch, LCKFB SZPI ESP32-S3, Nologo Xingzhi Metal 1.54", RYMCU BigSmart

</details>
<details>
<summary>Round screen: <b>24</b></summary>

- **CyberAI:** Cyber VoCat v2.0, Cyber VoCat v2.1
- **Espressif:** ESP-VoCat V1.0, ESP-VoCat V1.2
- **Guition:** JC3636K718C, Taiji Pi S3, Taiji Pi S3 PDM
- **Movecall:** CuiCan, Moji
- **Spotpear:** Ball v1, ESP32-S3 1.28" Box
- **Waveshare:** ESP32-P4-WIFI6-Touch-LCD-3.4C, ESP32-P4-WIFI6-Touch-LCD-4C, ESP32-S3-Touch-AMOLED-1.32, ESP32-S3-Touch-AMOLED-1.43C, ESP32-S3-Touch-AMOLED-1.75, ESP32-S3-Touch-AMOLED-1.75C, ESP32-S3-Touch-LCD-1.46, ESP32-S3-Touch-LCD-1.85, ESP32-S3-Touch-LCD-1.85B, ESP32-S3-Touch-LCD-1.85C
- ElectronBot, M5Stack StopWatch, Seeed Studio SenseCAP Watcher

</details>
<details>
<summary>Small colour screen with keys: <b>49</b></summary>

- **Alientek:** ATK-DNESP32S3, ATK-DNESP32S3-BOX, ATK-DNESP32S3-BOX0, ATK-DNESP32S3-BOX2, ATK-DNESP32S3-BOX3, DNESP32S3M
- **Espressif:** ESP-SparkBot, ESP32-S3-BOX-Lite
- **Freenove:** Media Kit 1.14", Media Kit 3.5"
- **Kevin:** SP V4 Dev, YuYing 3.13" LCD
- **Labplus:** Ledong V2, mPython V3
- **M5Stack:** AtomS3R + Echo Base, AtomS3R + Echo Pyramid, Chain Captain, StickS3
- **MagiClick:** 2.4, 2.5, 2.5 (2.5A1)
- **Nologo:** Xingzhi ABS 2.0, Xingzhi Cube 0.85 TFT, Xingzhi Cube 1.54 TFT
- **Waveshare:** ESP32-S3-LCD-0.85, ESP32-S3-LCD-1.54
- **Xiaozhi AI-IoT Vietnam:** Xiaozhi Vietnam DTD, Xiaozhi Vietnam NVT
- **Zhengchen:** 1.54" TFT, AI Camera
- AiCoderS3, Assistant Core 1.83", Bread Compact ESP32-S3 CAM, Bread Compact ESP32-S3 LCD, CHD ESP32-S3-EYE, DFRobot UNIHIKER K10, Du ChatX, Genjutech S3 1.54TFT, Jiuchuan ESP32-S3, LC-S3-WIFI-1.54TFT, LCEDA EDA-TV-Pro, Minsi K08 Dual, Nulllab AI-VOX V3, Otto Robot, Otto Robot (CAM), RaspiAudio Muse Radio, Xiaozhi Vietnam LCD 2.4, XOrigin AiPi-Lite, Yunliao S3

</details>
<details>
<summary>OLED with keys: <b>8</b></summary>

- **Kevin:** Box 1, Box 2
- Bread Compact ESP32-S3 OLED 128x64, HU-087 OLED 128x64, LCEDA EDA-Robot-Pro, MiniSpeaker 0.96 OLED, qebabe Xiaoche OLED, Xingzhi Cube 0.96 OLED

</details>
<details>
<summary>E-paper and reflective screen: <b>4</b></summary>

- **Waveshare:** ESP32-S3-ePaper-3.97, ESP32-S3-RLCD-4.2
- Maza AI ESP32-S3, Zectrix Note 4

</details>

<!-- /boards -->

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
