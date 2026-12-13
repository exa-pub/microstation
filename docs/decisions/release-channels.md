# Release channels: candidates and stable

## Decision

- **Every merge to `main` is a release candidate** `vX.Y.Z-rc.N`: a GitHub pre-release.
  A **promote** run rebuilds a chosen candidate as `vX.Y.Z`, the stable release
  ([how](../development.md#release-cut)).
- **A setting, not a build flag.** "Release candidates" on the About page, stored in
  `kv`, off by default:
  - off: the station reads `releases/latest/download/manifest-<board>.json`. GitHub's "latest"
    is never a pre-release;
  - on: it reads `releases/download/rc/manifest-<board>.json`, the rolling pre-release `rc`. It
    holds the manifests of the newest build, candidate or stable, and is never "latest".
  - The choice applies from the next check.
- **Semver order:** development builds < `rc.1` < `rc.2` < the release
  (`0.2.0-dev < 0.2.0-rc.1 < 0.2.0`).
- **Never downgrade.** The automatic check takes only a higher version. Switched off on
  `0.2.0-rc.3`, a station waits for `0.2.0`.
- **Development builds** (`-g<sha>` from pull requests, `-dev` from local builds) never check
  by themselves. A candidate is a real version: it updates and is updated.
- **A promote changes only the version.** Same commit, toolchain pins and build time (the
  commit's). The WiFi setup page deploys only on promote: its protocol is versioned (`?v=2`),
  so candidates work with the deployed page.

## Why

- A channel baked into the image could only be left by flashing over a cable.
- One rolling release gives candidate stations one fixed address, as `latest` does for stable
  ones; each manifest still names its package by the versioned URL of its own release.
- A promote that rebuilds the tested commit keeps "stable" meaning "the candidate people ran".

## Encoding

The pre-release rank is one byte beside each version's old field: in the package header
(bytes 44–45), the update record (69–70) and the trial record (15). Their old contents (0, 0,
`0xFF`) read as a release. So `v0.1.0` and later images read each other's records, and `v0.1.0`
installs stable releases. A version has at most 254 candidates.
