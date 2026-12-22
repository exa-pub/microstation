<!-- Written by tools/boarddesc: cd tools/boarddesc && cargo run --example list -->
# Boards

**Released** boards are tested on hardware and have release files. All others work in the
emulator only: [what that means](../README.md#supported-boards),
[how to try one](install/other-boards.md).

- **Id:** what `firmware/build.sh` and `boards/` call the board.
- **Calls:** *full duplex*: you can talk over the bot; *in turns*: you interrupt it with a
  tap or a key.
- The ESP32-P4 boards need chip revision v3.

## Touch screen (54)

| Board | Id | Chip | Screen | Input | Calls |
| --- | --- | --- | --- | --- | --- |
| Assistant Core 2.0" Touch | `assistcore-2in0` | ESP32-S3 | 296×240 | touch | full duplex |
| CHD ESP32-S3-BOX (2.8") | `chd-box-2in8` | ESP32-S3 | 320×240 | touch | full duplex |
| CHD ESP32-S3-BOX (3.5") | `chd-box-3in5` | ESP32-S3 | 480×320 | touch | full duplex |
| ESP32-P4X-Function-EV-Board | `p4-func-ev-v16` | ESP32-P4 | 1024×600 | touch | full duplex |
| Espressif ESP32-S3-BOX | `esp32-s3-box` | ESP32-S3 | 320×240 | touch | full duplex |
| Espressif ESP32-S3-BOX-3 | `esp32-s3-box-3` | ESP32-S3 | 320×240 | touch | full duplex |
| Espressif ESP32-S3-BOX-3 (TT21100) | `s3-box-3-tt21100` | ESP32-S3 | 320×240 | touch | full duplex |
| Espressif ESP32-S3-Korvo-2 V3 | `korvo-2` | ESP32-S3 | 320×240 | touch | full duplex |
| Espressif ESP32-S3-LCD-EV-Board | `lcd-ev-board` | ESP32-S3 | 480×480 | touch | full duplex |
| Espressif ESP32-S3-LCD-EV-Board v1.4 | `lcd-ev-board-v14` | ESP32-S3 | 480×480 | touch | full duplex |
| Espressif ESP32-S3-LCD-EV-Board-2 | `lcd-ev-board-2` | ESP32-S3 | 800×480 | touch | full duplex |
| LCDWIKI ES3C28P 2.8" ESP32-S3 Display | `es3c28p` | ESP32-S3 | 320×240 | touch | full duplex |
| LCDWIKI ES3C35P 3.5" ESP32-S3 Display | `es3c35p` | ESP32-S3 | 320×480 | touch | full duplex |
| LCDWIKI ES3C40P 4.0" ESP32-S3 Display | `es3c40p` | ESP32-S3 | 320×480 | touch | full duplex |
| LCKFB SZPI ESP32-S3 | `szpi-s3` | ESP32-S3 | 320×240 | touch | full duplex |
| LILYGO T-CameraPlus-S3 V1.1 | `t-cameraplus-v11` | ESP32-S3 | 240×240 | touch, 2 keys | in turns |
| LILYGO T-CameraPlus-S3 V1.2 | `t-cameraplus-v12` | ESP32-S3 | 240×240 | touch, 2 keys | in turns |
| LILYGO T-Deck | `t-deck` | ESP32-S3 | 320×240 | touch, 2 keys | in turns |
| M5Stack Core2 v1.0 | `core2-v10` | ESP32 | 320×240 | touch, 3 touch keys | in turns |
| M5Stack Core2 v1.1 | `core2-v11` | ESP32 | 320×240 | touch, 3 touch keys | in turns |
| M5Stack Core2 v1.3 (**released**) | `core2-v13` | ESP32 | 320×240 | touch, 3 touch keys | in turns |
| M5Stack CoreP4X | `corep4x` | ESP32-P4 | 480×480 | touch | full duplex |
| M5Stack CoreS3 | `cores3` | ESP32-S3 | 320×240 | touch | full duplex |
| M5Stack CoreS3 SE | `cores3-se` | ESP32-S3 | 320×240 | touch | full duplex |
| M5Stack StackChan | `stackchan` | ESP32-S3 | 320×240 | touch | full duplex |
| M5Stack Tab5 | `tab5-p4x` | ESP32-P4 | 720×1280 | touch | full duplex |
| Nologo Xingzhi Metal 1.54" (the touch may not respond) | `xingzhi-metal` | ESP32-S3 | 240×240 | touch | full duplex |
| RYMCU BigSmart | `rymcu-bigsmart` | ESP32-S3 | 320×240 | touch | full duplex |
| Spotpear ESP32-S3 1.54" MUMA | `sp-muma-1in54` | ESP32-S3 | 240×240 | touch | full duplex |
| Spotpear ESP32-S3 3.5" LCD TV | `spotpear-tv` | ESP32-S3 | 480×320 | touch | full duplex |
| Waveshare ESP32-P4-Nano 10.1" | `p4-nano-10in1a` | ESP32-P4 | 800×1280 | touch | full duplex |
| Waveshare ESP32-P4-WIFI6-Touch-LCD-10.1 | `p4-lcd-10in1` | ESP32-P4 | 800×1280 | touch | full duplex |
| Waveshare ESP32-P4-WIFI6-Touch-LCD-4.3 | `p4-lcd-4in3` | ESP32-P4 | 480×800 | touch | full duplex |
| Waveshare ESP32-P4-WIFI6-Touch-LCD-5 | `p4-lcd-5` | ESP32-P4 | 720×1280 | touch | full duplex |
| Waveshare ESP32-P4-WIFI6-Touch-LCD-7 | `p4-lcd-7` | ESP32-P4 | 720×1280 | touch | full duplex |
| Waveshare ESP32-P4-WIFI6-Touch-LCD-7B | `p4-lcd-7b` | ESP32-P4 | 1024×600 | touch | full duplex |
| Waveshare ESP32-P4-WIFI6-Touch-LCD-8 | `p4-lcd-8` | ESP32-P4 | 800×1280 | touch | full duplex |
| Waveshare ESP32-S3-CAM with the 1.83" LCD (USB power only) | `cam-lcd-1in83` | ESP32-S3 | 240×284 | touch | full duplex |
| Waveshare ESP32-S3-CAM with the 2" LCD (USB power only) | `cam-lcd-2in0` | ESP32-S3 | 240×320 | touch | full duplex |
| Waveshare ESP32-S3-CAM with the 2.8" LCD (USB power only) | `cam-lcd-2in8` | ESP32-S3 | 240×320 | touch, 2 keys | full duplex |
| Waveshare ESP32-S3-CAM with the 3.5" LCD (USB power only) | `cam-lcd-3in5` | ESP32-S3 | 320×480 | touch | full duplex |
| Waveshare ESP32-S3-Touch-AMOLED-1.8 | `amoled-1in8` | ESP32-S3 | 368×448 | touch | full duplex |
| Waveshare ESP32-S3-Touch-AMOLED-1.8 (V2) | `amoled-1in8-v2` | ESP32-S3 | 368×448 | touch | full duplex |
| Waveshare ESP32-S3-Touch-AMOLED-2.06 | `amoled-2in06` | ESP32-S3 | 410×502 | touch | full duplex |
| Waveshare ESP32-S3-Touch-AMOLED-2.16 | `amoled-2in16` | ESP32-S3 | 480×480 | touch, 2 keys | full duplex |
| Waveshare ESP32-S3-Touch-LCD-1.54 | `touch-lcd-1in54` | ESP32-S3 | 240×240 | touch | full duplex |
| Waveshare ESP32-S3-Touch-LCD-1.83 | `touch-lcd-1in83` | ESP32-S3 | 240×284 | touch | full duplex |
| Waveshare ESP32-S3-Touch-LCD-3.49 V1 | `touch-lcd-3in49` | ESP32-S3 | 172×640 | touch, 2 keys | full duplex |
| Waveshare ESP32-S3-Touch-LCD-3.49 V2 | `touch-3in49-v2` | ESP32-S3 | 172×640 | touch, 2 keys | full duplex |
| Waveshare ESP32-S3-Touch-LCD-3.5 | `touch-lcd-3in5` | ESP32-S3 | 320×480 | touch | full duplex |
| Waveshare ESP32-S3-Touch-LCD-3.5B | `touch-lcd-3in5b` | ESP32-S3 | 320×480 | touch | full duplex |
| Waveshare ESP32-S3-Touch-LCD-4.3C | `touch-lcd-4in3c` | ESP32-S3 | 800×480 | touch | full duplex |
| Waveshare ESP32-S3-Touch-LCD-4B | `touch-lcd-4b` | ESP32-S3 | 480×480 | touch | full duplex |
| Waveshare ESP32-S3-Touch-LCD-7C | `touch-lcd-7c` | ESP32-S3 | 800×480 | touch | full duplex |

## Round screen (24)

| Board | Id | Chip | Screen | Input | Calls |
| --- | --- | --- | --- | --- | --- |
| CyberAI Cyber VoCat v2.0 | `cyber-vocat-v20` | ESP32-S3 | 360×360 | touch, 2 keys | full duplex |
| CyberAI Cyber VoCat v2.1 | `cyber-vocat-v21` | ESP32-S3 | 360×360 | touch, 2 keys | full duplex |
| ElectronBot | `electron-bot` | ESP32-S3 | 240×240 | 1 key | in turns |
| Espressif ESP-VoCat V1.0 | `esp-vocat-v10` | ESP32-S3 | 360×360 | touch | full duplex |
| Espressif ESP-VoCat V1.2 | `esp-vocat-v12` | ESP32-S3 | 360×360 | touch | full duplex |
| Guition JC3636K718C | `jc3636k718c` | ESP32-S3 | 360×360 | touch, 2 keys | in turns |
| M5Stack StopWatch | `stopwatch` | ESP32-S3 | 466×466 | touch, 2 keys | full duplex |
| Movecall CuiCan | `movecall-cuican` | ESP32-S3 | 240×240 | 1 key | full duplex |
| Movecall Moji | `movecall-moji` | ESP32-S3 | 240×240 | 1 key | full duplex |
| Seeed Studio SenseCAP Watcher | `sensecap-watcher` | ESP32-S3 | 412×412 | touch, knob | in turns |
| Spotpear Ball v1 | `spotpear-ball-v1` | ESP32-S3 | 240×240 | 1 key | in turns |
| Spotpear ESP32-S3 1.28" Box | `sp-box-1in28` | ESP32-S3 | 240×240 | touch | full duplex |
| Taiji Pi S3 | `taiji-pi-s3` | ESP32-S3 | 360×360 | touch | in turns |
| Taiji Pi S3 PDM | `taiji-pi-s3-pdm` | ESP32-S3 | 360×360 | touch | in turns |
| Waveshare ESP32-P4-WIFI6-Touch-LCD-3.4C | `p4-lcd-3in4c` | ESP32-P4 | 800×800 | touch | full duplex |
| Waveshare ESP32-P4-WIFI6-Touch-LCD-4C | `p4-lcd-4c` | ESP32-P4 | 720×720 | touch | full duplex |
| Waveshare ESP32-S3-Touch-AMOLED-1.32 | `amoled-1in32` | ESP32-S3 | 466×466 | touch, 2 keys | full duplex |
| Waveshare ESP32-S3-Touch-AMOLED-1.43C | `amoled-1in43c` | ESP32-S3 | 466×466 | touch | full duplex |
| Waveshare ESP32-S3-Touch-AMOLED-1.75 | `amoled-1in75` | ESP32-S3 | 466×466 | touch | full duplex |
| Waveshare ESP32-S3-Touch-AMOLED-1.75C | `amoled-1in75c` | ESP32-S3 | 466×466 | touch | full duplex |
| Waveshare ESP32-S3-Touch-LCD-1.46 | `touch-lcd-1in46` | ESP32-S3 | 412×412 | touch, 2 keys | in turns |
| Waveshare ESP32-S3-Touch-LCD-1.85 | `touch-lcd-1in85` | ESP32-S3 | 360×360 | touch, 2 keys | in turns |
| Waveshare ESP32-S3-Touch-LCD-1.85B | `touch-lcd-1in85b` | ESP32-S3 | 360×360 | touch | full duplex |
| Waveshare ESP32-S3-Touch-LCD-1.85C | `touch-lcd-1in85c` | ESP32-S3 | 360×360 | touch | full duplex |

## Small colour screen with keys (49)

| Board | Id | Chip | Screen | Input | Calls |
| --- | --- | --- | --- | --- | --- |
| AiCoderS3 | `aicoders3` | ESP32-S3 | 240×296 | 1 key | full duplex |
| Alientek ATK-DNESP32S3 | `atk-dnesp32s3` | ESP32-S3 | 320×240 | 3 keys | in turns |
| Alientek ATK-DNESP32S3-BOX | `atk-s3-box` | ESP32-S3 | 320×240 | 3 keys | full duplex |
| Alientek ATK-DNESP32S3-BOX0 | `atk-s3-box0` | ESP32-S3 | 240×240 | 3 keys | full duplex |
| Alientek ATK-DNESP32S3-BOX2 | `atk-s3-box2` | ESP32-S3 | 240×320 | 2 keys | in turns |
| Alientek ATK-DNESP32S3-BOX3 | `atk-s3-box3` | ESP32-S3 | 320×240 | 3 keys | full duplex |
| Alientek DNESP32S3M | `atk-dnesp32s3m` | ESP32-S3 | 160×80 | 3 keys | in turns |
| Assistant Core 1.83" | `assistcore-1in83` | ESP32-S3 | 284×240 | 3 keys | full duplex |
| Bread Compact ESP32-S3 CAM | `bread-s3cam` | ESP32-S3 | 240×320 | 1 key | in turns |
| Bread Compact ESP32-S3 LCD | `bread-s3-lcd` | ESP32-S3 | 240×320 | 1 key | in turns |
| CHD ESP32-S3-EYE | `chd-s3-eye` | ESP32-S3 | 240×240 | 1 key | full duplex |
| DFRobot UNIHIKER K10 | `unihiker-k10` | ESP32-S3 | 240×320 | 2 keys | in turns |
| Du ChatX | `du-chatx` | ESP32-S3 | 128×160 | 1 key | in turns |
| Espressif ESP-SparkBot | `esp-sparkbot` | ESP32-S3 | 240×240 | 1 key | full duplex |
| Espressif ESP32-S3-BOX-Lite | `box-lite` | ESP32-S3 | 320×240 | 3 keys | in turns |
| Freenove Media Kit 1.14" | `freenove-1in14` | ESP32-S3 | 240×135 | 1 key | in turns |
| Freenove Media Kit 3.5" | `freenove-3in5` | ESP32-S3 | 480×320 | 1 key | in turns |
| Genjutech S3 1.54TFT | `genjutech-1in54` | ESP32-S3 | 240×240 | 3 keys | full duplex |
| Jiuchuan ESP32-S3 (USB power only) | `jiuchuan-s3` | ESP32-S3 | 240×296 | 3 keys | full duplex |
| Kevin SP V4 Dev | `kevin-sp-v4` | ESP32-S3 | 240×280 | 1 key | full duplex |
| Kevin YuYing 3.13" LCD | `yuying-313lcd` | ESP32-S3 | 376×960 | 1 key | full duplex |
| Labplus Ledong V2 | `ledong-v2` | ESP32-S3 | 320×172 | 2 keys | in turns |
| Labplus mPython V3 | `mpython-v3` | ESP32-S3 | 320×172 | 2 keys | in turns |
| LC-S3-WIFI-1.54TFT | `lc-s3-1in54` | ESP32-S3 | 240×240 | 3 keys | full duplex |
| LCEDA EDA-TV-Pro | `eda-tv-pro` | ESP32-S3 | 240×240 | 3 keys | in turns |
| M5Stack AtomS3R + Echo Base | `atoms3r-echo` | ESP32-S3 | 128×128 | 1 key | full duplex |
| M5Stack AtomS3R + Echo Pyramid | `atoms3r-pyramid` | ESP32-S3 | 128×128 | 1 key | full duplex |
| M5Stack Chain Captain | `chain-captain` | ESP32-S3 | 240×240 | 3 keys | full duplex |
| M5Stack StickS3 | `sticks3` | ESP32-S3 | 135×240 | 3 keys | full duplex |
| MagiClick 2.4 | `magiclick-2p4` | ESP32-S3 | 128×128 | 3 keys | full duplex |
| MagiClick 2.5 | `magiclick-2p5` | ESP32-S3 | 128×128 | 3 keys | full duplex |
| MagiClick 2.5 (2.5A1) | `magiclick-2p5a1` | ESP32-S3 | 128×128 | 3 keys | full duplex |
| Minsi K08 Dual | `minsi-k08-dual` | ESP32-S3 | 240×240 | 3 keys | in turns |
| Nologo Xingzhi ABS 2.0 | `xingzhi-abs-2in0` | ESP32-S3 | 240×240 | 3 keys | full duplex |
| Nulllab AI-VOX V3 | `nulllab-vox-v3` | ESP32-S3 | 240×240 | 3 keys | full duplex |
| Otto Robot | `otto-robot` | ESP32-S3 | 240×240 | 1 key | in turns |
| Otto Robot (CAM) | `otto-robot-cam` | ESP32-S3 | 240×240 | 1 key | in turns |
| RaspiAudio Muse Radio | `muse-radio` | ESP32-S3 | 320×240 | knob | in turns |
| Waveshare ESP32-S3-LCD-0.85 | `lcd-0in85` | ESP32-S3 | 128×128 | 3 keys | full duplex |
| Waveshare ESP32-S3-LCD-1.54 | `lcd-1in54` | ESP32-S3 | 240×240 | 3 keys | full duplex |
| Xiaozhi Vietnam DTD | `xzvn-dtd` | ESP32-S3 | 240×320 | 3 keys | in turns |
| Xiaozhi Vietnam LCD 2.4 | `xzvn-2in4-ml307` | ESP32-S3 | 320×240 | 3 keys | full duplex |
| Xiaozhi Vietnam NVT | `xzvn-nvt` | ESP32-S3 | 240×280 | 3 keys | in turns |
| Xingzhi Cube 0.85 TFT (USB power only) | `xzcube-0in85` | ESP32-S3 | 128×128 | 1 key | in turns |
| Xingzhi Cube 1.54 TFT (USB power only) | `xzcube-1in54` | ESP32-S3 | 240×240 | 3 keys | in turns |
| XOrigin AiPi-Lite (USB power only) | `aipi-lite` | ESP32-S3 | 128×128 | 2 keys | full duplex |
| Yunliao S3 | `yunliao-s3` | ESP32-S3 | 320×240 | 1 key | full duplex |
| Zhengchen 1.54" TFT | `zhengchen-1in54` | ESP32-S3 | 240×240 | 3 keys | in turns |
| Zhengchen AI Camera | `zhengchen-cam` | ESP32-S3 | 320×240 | 3 keys | full duplex |

## OLED with keys (8)

| Board | Id | Chip | Screen | Input | Calls |
| --- | --- | --- | --- | --- | --- |
| Bread Compact ESP32-S3 OLED 128x64 | `bread-s3-oled64` | ESP32-S3 | 128×64 | 3 keys | in turns |
| HU-087 OLED 128x64 | `hu-087` | ESP32-S3 | 128×64 | 1 key | in turns |
| Kevin Box 1 | `kevin-box-1` | ESP32-S3 | 128×64 | 3 keys | full duplex |
| Kevin Box 2 | `kevin-box-2` | ESP32-S3 | 128×64 | 3 keys | full duplex |
| LCEDA EDA-Robot-Pro | `eda-robot-pro` | ESP32-S3 | 128×64 | 2 keys | in turns |
| MiniSpeaker 0.96 OLED | `minispk-0in96` | ESP32-S3 | 128×64 | 3 keys | in turns |
| qebabe Xiaoche OLED | `qebabe-xiaoche` | ESP32-S3 | 128×64 | 3 keys | in turns |
| Xingzhi Cube 0.96 OLED (USB power only) | `xzcube-0in96` | ESP32-S3 | 128×64 | 3 keys | in turns |

## E-paper and reflective screen (5)

| Board | Id | Chip | Screen | Input | Calls |
| --- | --- | --- | --- | --- | --- |
| Maza AI ESP32-S3 | `maza-ai-s3` | ESP32-S3 | 296×128 | 2 keys | full duplex |
| Waveshare ESP32-S3-ePaper-1.54 V2 (**released**) | `epaper-1in54-v2` | ESP32-S3 | 200×200 | 2 keys | full duplex |
| Waveshare ESP32-S3-ePaper-3.97 | `epaper-3in97` | ESP32-S3 | 800×480 | 2 keys | full duplex |
| Waveshare ESP32-S3-RLCD-4.2 | `rlcd-4in2` | ESP32-S3 | 400×300 | 2 keys | full duplex |
| Zectrix Note 4 | `zectrix-note4` | ESP32-S3 | 400×300 | 2 keys | full duplex |

## Not usable yet

These screens are too small for the QR codes of the WiFi setup and the sign-in:

- Bread Compact ESP32-S3 NT26 OLED 128x32, 128×32
- Bread Compact ESP32-S3 OLED 128x32, 128×32
- LILYGO T-Circle-S3 V1.0, 160×160
- LILYGO T-Circle-S3 V1.1, 160×160
- WK ESP32-S3 Dev OLED 128x32, 128×32
