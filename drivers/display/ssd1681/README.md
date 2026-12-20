# ssd1681

A 200×200 black/white e-paper panel with an SSD1681 controller: the controller's sequences
and waveforms, RGB565 to 1-bit conversion, the partial/full refresh policy, and `Panel`,
which brings the dirty part of a frame to the glass.

**Not here:** pins, the panel supply, the SPI bus set-up, the crash screen.

**Layer:** drivers (`drivers/display`), over `embedded-hal`; used by the firmware's board runtime.

Golden pictures: `BLESS=1 cargo test` regenerates them. `cargo run --example contact_sheet`
shows the e-paper UI's snapshots after the conversion.
