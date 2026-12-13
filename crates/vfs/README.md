# vfs

The station's file systems behind one mount table: littlefs on flash, RAM, the ROM overlay,
device nodes (`/dev`, `/proc`) and the SD card.

**Not here:** the shell and the bot's file requests (`shell`); flash and SD drivers (behind
`BlockDevice` and `SectorDevice`).

**Layer:** engine, no dependency on other crates here. Used by `shell`, `appsvc`, `station` and
`tools/hostsim`. `vendor/` holds littlefs-rust-core with the fixes in its `.patch`.
