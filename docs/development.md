# Development: test, flash, release

Toolchain and commands: [CONTRIBUTING.md](../CONTRIBUTING.md).

## Test tiers

1. **Host tests**, `python3 tests/host.py`: before every commit. `all` adds the slow suites.
2. **hostsim**, `tools/hostsim`: the whole station on the host, both boards, scripted, in
   virtual time or against `tools/fakegrok`. Use it before the emulator.
3. **Emulator**, `tests/run.sh [cloud|stage3|stage4|update]`: the real Core2 image in
   [m5emu](https://github.com/exa-pub/m5emu). About an hour; **once per release cut**. A
   single test only for a problem that exists on the device and not on the host. m5emu does
   not model cache misses or watchdogs: compare instruction counts, not times.
   m5emu must have the fixes this firmware relies on: coprocessor enable after reset, TIMG
   alarms and level interrupts, I2S descriptor write-back and TX idle, 16-bit mono receive
   order, and the WiFi MAC's receive descriptor list (`M5EMU` names the binary).
4. **Boards**: radio timing, flash stalls, audio through air, the e-paper panel.

A failing snapshot test writes the new picture and names it; the crate's tests say how to
accept it. A screen change comes with its new pictures.

## Flashing

**Flash the application slot only.** `kv`, `nvs` and `storage` hold the user's networks,
sign-in and files; a full image or `erase-flash` wipes them.

- **`firmware/flash.sh BOARD [PORT]`** builds the board's [image](decisions/shared-images.md) and
  writes it with the board's id; `flash-ws.sh NAME|MAC` finds the port of a Waveshare on the bench.
- **It erases `otadata`, as any cable flash must.** A board that updated itself may boot `ota_1` and keep running
  the old image after a cable flash ([why](decisions/ota-rollback.md)). Check the boot line:
  `boot: slot ota_0, firmware X.Y.Z`.

## Consoles

- **Waveshare: only `tools/hw/ws.py run|send|reset|quit`.** Other monitors toggle the modem
  lines, reset the chip and can leave it in a download-mode loop.
- Core2: `tools/hw/ser.py`, or `espflash monitor` (resets the board).
- Production images log `MEM`, `STACK` and `RADIO` heartbeats.

## Builds that never ship

`bringup` (bench console, trace), `console-probe` (emulator probes) and `prof` (sampling
profiler: emulator only; it crashes real boards within hours). A `bringup` image is on a
development partition table with one slot (`partitions-*-dev.csv`). Build-time settings are `STATION_*` environment variables,
read in `firmware/build.rs` and the crates (`git grep STATION_`).

## Crash reports

A panic prints a message and addresses; only the ELF of exactly that build decodes them
(`xtensa-esp32-elf-addr2line -pfiaCe station-fw ADDR…`). Each release has the symbols of its
images in `debug-symbols-X.Y.Z.zip`: function names, no line numbers.

## Release cut

CI (`.github/workflows/ci.yml`) publishes every push to `main` that passes as a release
candidate `vX.Y.Z-rc.N` ([channels](decisions/release-channels.md)). Publishing jobs run in the
GitHub environment `release`; its secrets `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID`
deploy the WiFi setup page, nothing else needs one.

Before promoting a candidate:

1. `python3 tests/host.py all` and `firmware/check.sh` on its commit;
2. the emulator suites, once;
3. on each board, running the candidate: first boot (WiFi by sound, sign-in), a chat, a call,
   an update from the previous release.

To promote: Actions → CI → Run workflow on `main`, with the candidate's tag (empty = the newest),
or `gh workflow run ci.yml -f rc=vX.Y.Z-rc.N`. It tests and rebuilds that commit as `vX.Y.Z`,
publishes it as the latest release and deploys the WiFi page. It refuses a version not above the
latest release, a candidate built with other toolchain pins or from before the shared images, and
a release without some image or board. The same on another branch builds that branch and publishes nothing.

To run every board in the emulator now: Actions → Boards → Run workflow, on any branch
([what runs when](decisions/ci-boards.md)).
