# ili9342c

Drives an ILI9342C TFT controller over SPI with CS and DC pins: commands, the IPS panel set-up
list, display on, and pixel writes into a window in one chip select.

**Not here:** pins, bus set-up and DMA chunking, the panel's reset and supply, the framebuffer.

**Layer:** drivers (`drivers/display`), over `embedded-hal`; used by the firmware's board runtime.
