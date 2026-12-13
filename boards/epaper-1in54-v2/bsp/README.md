# epaper-1in54-v2-bsp

Drivers for the Waveshare ESP32-S3-ePaper-1.54's parts (panel, codec, buttons, power, RTC,
sensor) on `embedded-hal`, testable on the host.

**Not here:** esp-hal set-up, tasks and the `station::platform` implementation
(`firmware/src/board/epaper_1in54_v2`).

**Layer:** chip and board. Used only by `firmware` with `board-epaper-1in54-v2`.

Golden pictures: `BLESS=1 cargo test` regenerates them.
