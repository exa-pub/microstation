# web/flash

The installer at `https://flash.microstation.ai/`: a static page that writes a release to a board
over Web Serial (Chrome, Edge), and a Cloudflare Worker that fetches the
releases and their assets from GitHub for it, on the same origin.

**Not here:** the release files (`firmware/release.sh`), updates over the air (`fwupdate`).

**Layer:** outside the image; it reads only the GitHub releases.

- The boards are generated (`public/js/board-data.js`, `tools/boarddesc`); which of them a release
  has, and in which image, comes from `releases.json` in the rolling release `rc`, written by the
  CI (`tools/ci/publish.py`).
- It writes the board's [image](../../docs/decisions/shared-images.md): the bootloader and the
  partition table for its flash size, its id, the application of the update package. All between
  them is erased first, so the id's sector and the slot choice too. Installing again for another
  board corrects a wrong choice.
- v0.5.0 and older, and the first candidates of v0.6.0, have a merged image per board
  (`*-full.bin`). They stay on offer for every board: the page only fetches another file for them,
  and until v0.6.0 they are the stable ones. It says that most boards get no updates from there.
- The Worker passes through `checksums.txt` and those files of the known boards and images, of
  version tags only; the page checks them against `checksums.txt` before writing.
- A chip does not say which board it is on. The page proposes a board only if one tested on
  hardware has that chip and flash size; else the person picks among those that fit. Chip, flash
  size and the ESP32-P4's revision must match before Install.
- Without Web Serial (Firefox, Safari) the window shows the releases with Connect disabled;
  phones and windows below 960 px get one column about MicroStation instead.
- "Keep WiFi and sign-in" writes the image alone: it ends before the `kv` partition. Where the
  installed partition table has `kv` elsewhere than the version's, only "Erase everything" is offered.
- `public/vendor/esptool-js-0.7.1/esptool.js` is the npm package's `bundle.js`, unchanged.
  The page drives the connection itself: time limits on every step, esptool's reset sequences
  with logging, and esptool's hard reset (esptool-js lacks the ESP32-S3's download-boot clear).

**Test:** `test/run.sh` runs the unit tests, then the page in headless Chrome against a fake board
(`test/fake-esp.mjs`) and a mocked GitHub. With `--shots DIR` it also saves screenshots.

**Deploy:** CI deploys it with every merge to `main`; `./deploy.sh` does the same by hand: the
page and the Worker as they are (no build step). It reads
`CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID`, or the file named by `CLOUDFLARE_ENV_FILE`.
