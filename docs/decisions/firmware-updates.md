# Firmware updates: straight from GitHub Releases

Status: accepted, 2026-12.

## Decision

Stations fetch updates from the project's GitHub Releases, with no host of our own:

```
https://github.com/exa-pub/microstation/releases/latest/download/manifest-<board>.json
```

With "Release candidates" on, `download/rc` replaces `latest/download`
([channels](release-channels.md)).

`<board>` is the board's id (`BoardCaps.id`): `core2-v13` or `epaper-1in54-v2`. Each release has one manifest per board
(`firmware/release.sh`), listing that release alone by its versioned URL
(`.../releases/download/vX.Y.Z/<board>-X.Y.Z.gbfw`): a download begun before a newer release
still finds its file. The owner's choice: nothing to run beside the releases. While the
repository is private the URL answers 404 and stations find nothing.

## Redirects

A download takes two 302s: `latest/download` to `releases/download/<tag>/<name>` on
github.com, then to a signed URL on `release-assets.githubusercontent.com` (about 950 bytes,
valid for about an hour). The station's client (`crates/station/src/update/http.rs`):

- it follows 301, 302, 303, 307 and 308, at most five redirects in a row;
- it accepts URLs up to 4 KB (on the heap, so PSRAM) and response heads up to 16 KB
  (github.com sends about 5.7 KB of headers);
- it never follows a redirect from `https` to `http`;
- every hop is a new connection with full certificate checks for its own host.

The signed URL is never stored: a resumed download asks the versioned URL again for a fresh
signature. The asset host honours `Range`, so a resume starts at the last checkpoint.

## Trust

Packages are **not signed**: the owner's choice, open firmware anyone may build and install.
The station checks board, chip, size and the image's SHA-256 before it switches slots, and the
automatic path only moves forward. Against a substituted package the protection is TLS: the
manifest names the SHA-256 and comes over connections checked against the **root** CAs in
`firmware/certs`, every received record authenticated
([tls-tag-in-stream.md](tls-tag-in-stream.md)). Leaves are never pinned: they rotate every few months, roots last decades.

The chains today (December 2026):

- github.com: Sectigo E36 → Sectigo Root E46, cross-signed by **USERTrust ECC**;
- the asset host: Let's Encrypt YR2 → ISRG Root YR, cross-signed by **ISRG Root X1**.

Both are in the firmware, with roots a change of CA could bring (ISRG Root X2, GTS Root
R1–R4, DigiCert G2/G3, SSL.com ECC 2022) and Amazon Root CA 1 for the backend. Roots near their
end (the first in 2035) are replaced by an ordinary update.

## Versions

The tag `vX.Y.Z` (or `vX.Y.Z-rc.N`) is the firmware's version without the `v` (About,
application descriptor, package header). Channels, ordering and development builds:
[release-channels.md](release-channels.md).

## Rollback

A bad release is fixed forward with a new patch release. To stop it from spreading at once,
mark the previous release as the latest (`gh release edit vPREV --latest`) and, if `rc` holds
it, upload the previous manifests there (`gh release upload rc manifest-*.json --clobber`).
Stations then find the older manifest, and the automatic path does not go back. Stations that already took the bad
release go back by themselves if it does not prove healthy.
