# Release channels: candidates and stable

## Decision

- **Every merge to `main` is a release candidate** `vX.Y.Z-rc.N`: a GitHub pre-release.
  A **promote** run rebuilds a chosen candidate as `vX.Y.Z`, the stable release
  ([how](../development.md#release-cut)).
- **A setting, not a build flag.** "Release candidates" on the About page, stored in
  `kv`, off by default:
  - off: the station reads the [manifest](firmware-updates.md) in `releases/latest/download/`.
    GitHub's "latest" is never a pre-release;
  - on: in `releases/download/rc/`, the rolling pre-release `rc`. It holds the manifest of the
    newest build, candidate or stable, and is never "latest".
  - The choice applies from the next check.
- **Every version has the files of every image** and is a draft until all of them are up. One
  script publishes both kinds (`tools/ci/publish.py`), so each candidate tries the path of a
  stable release.
- **A manifest in `rc` only moves up.**
- **`rc` also holds `releases.json`**, the installer's list of releases with their images and
  boards, taken from their manifests. GitHub's own list is megabytes and is limited to 60 requests an hour per address.
- **Semver order:** development builds < `rc.1` < `rc.2` < the release
  (`0.2.0-dev < 0.2.0-rc.1 < 0.2.0`).
- **Never downgrade.** The automatic check takes only a higher version. Switched off on
  `0.2.0-rc.3`, a station waits for `0.2.0`.
- **Development builds** (`-g<sha>` from pull requests, `-dev` from local builds) never check
  by themselves. A candidate is a real version: it updates and is updated.
- **A promote changes only the version.** Same commit, toolchain pins and build time (the
  commit's). The WiFi setup page deploys only on promote: its protocol is versioned (`?v=2`),
  so candidates work with the deployed page.

## A version's files

About 45 MB:

- `manifest.json`, one for all: every board's package;
- of each image: the update package; for the installer, the bootloader with the partition table for
  each flash size (the application is the package's);
- for the Core2 v1.3 and the ePaper-1.54 V2, whose stations before v0.6.0 read their
  board's own manifest: that one, the package under the board's name, and a merged image to install by hand;
- the symbols in one archive, `checksums.txt`.

## Why

- A channel baked into the image could only be left by flashing over a cable.
- One rolling release gives candidate stations one fixed address, as `latest` does for stable
  ones; the manifest still names its packages by the versioned URL of its own release.
- A promote that rebuilds the tested commit keeps "stable" meaning "the candidate people ran".

## Encoding

The pre-release rank is one byte beside each version's old field: in the package header
(bytes 44–45), the update record (69–70) and the trial record (15). Their old contents (0, 0,
`0xFF`) read as a release. So `v0.1.0` and later images read each other's records, and `v0.1.0`
installs stable releases. A version has at most 254 candidates.
