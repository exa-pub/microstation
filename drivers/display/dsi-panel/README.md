# dsi-panel

MIPI-DSI video-mode panels: the controller's set-up as DCS packets (each esp_lcd driver's
prefix, then the glass's vendor table), the lanes and the DPI stream's timing per glass.
EK79007, ILI9881C, JD9365, ST7701, HX8394, ST7102; sources pinned in `init` and `timing`.

**Not here:** the DSI host and its DMA, the framebuffer, the backlight, the panel's reset
(`firmware/src/assemble/display_dsi.rs`, [decisions/dsi-panels.md](../../../docs/decisions/dsi-panels.md)).

**Layer:** drivers (`drivers/display`), no HAL; the firmware implements `Link` on esp-hal's DBI.

**Descriptor:** the panel's part on a bus `kind = "dsi"`; `[station.screen]` `table`
(`init`), `timing` (`timing`; both defaulted for the EK79007 and the ST7102) and `lane_mbps`.
