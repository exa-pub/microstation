//! Release channels: which manifest a station reads (`docs/decisions/release-channels.md`).

use core::fmt;

/// Which releases a station follows: the setting "Release candidates".
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Channel {
    /// The latest release (GitHub's "latest" is never a pre-release).
    #[default]
    Stable,
    /// The rolling pre-release [`RC_RELEASE`]: the newest build, candidate or release.
    Candidates,
}

/// The tag of the rolling pre-release that holds the candidates' manifests.
pub const RC_RELEASE: &str = "rc";

impl Channel {
    /// The setting as a switch: on = [`Channel::Candidates`].
    pub const fn from_candidates(on: bool) -> Channel {
        if on {
            Channel::Candidates
        } else {
            Channel::Stable
        }
    }

    /// Where the channel's manifests are below a repository's releases URL.
    pub const fn path(self) -> &'static str {
        match self {
            Channel::Stable => "latest/download",
            Channel::Candidates => "download/rc",
        }
    }

    /// The manifest of `image` (or of a board with its own) under `releases` (`https://github.com/OWNER/REPO/releases`).
    pub fn manifest_url(
        self,
        releases: &str,
        image: &str,
        out: &mut impl fmt::Write,
    ) -> fmt::Result {
        let releases = releases.strip_suffix('/').unwrap_or(releases);
        write!(out, "{releases}/{}/manifest-{image}.json", self.path())
    }

    /// For `fwupdate status`.
    pub const fn label(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Candidates => "candidates",
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::String;

    #[test]
    fn manifest_urls_by_channel() {
        let url = |c: Channel, releases: &str| {
            let mut s = String::new();
            c.manifest_url(releases, "core2-v13", &mut s).unwrap();
            s
        };
        const GH: &str = "https://github.com/exa-pub/microstation/releases";
        assert_eq!(
            url(Channel::Stable, GH),
            "https://github.com/exa-pub/microstation/releases/latest/download/manifest-core2-v13.json"
        );
        assert_eq!(
            url(Channel::Candidates, GH),
            "https://github.com/exa-pub/microstation/releases/download/rc/manifest-core2-v13.json"
        );
        assert_eq!(
            url(Channel::Candidates, "http://10.0.2.2:8080/releases/"),
            "http://10.0.2.2:8080/releases/download/rc/manifest-core2-v13.json"
        );
        assert!(Channel::Candidates.path().ends_with(RC_RELEASE));
        assert_eq!(Channel::default(), Channel::Stable);
        assert_eq!(Channel::from_candidates(true), Channel::Candidates);
    }
}
