//! The station's configuration in this image: build-time settings (`STATION_*`, build.rs)
//! and the sizes that follow the PSRAM.
use station::{CloudConfig, Config, Tuning};

use crate::{mem, net, platform};

pub fn config() -> Config {
    let sonic_url = env!("STATION_SONIC_URL");
    let api = env!("STATION_API_BASE");
    let version = env!("STATION_CLIENT_VERSION");
    Config {
        sonic_base_url: if sonic_url.is_empty() {
            Config::default().sonic_base_url
        } else {
            sonic_url
        },
        time_host: env!("STATION_TIME_HOST"),
        time_port: env!("STATION_TIME_PORT").parse().unwrap_or(80),
        time_path: env!("STATION_TIME_PATH"),
        // no clock source is believed when it says "before this image was built"
        build_unix: net::tlsclock::build_unix(),
        cloud: (api != "off").then(|| CloudConfig {
            api_base: api,
            website_base: env!("STATION_WEB_BASE"),
            client_version: (!version.is_empty()).then_some(version),
            // a megabyte of RAM disk when the PSRAM is all there (4 MiB mapped): PSRAM is
            // plentiful, flash erases are not. (With 2 MiB, which an image limited by
            // STATION_PSRAM_LIMIT has, the RAM disk is a quarter of that.)
            tmp_bytes: if mem::external_total() >= 3 * 1024 * 1024 {
                1024 * 1024
            } else {
                384 * 1024
            },
            // The big voice buffers follow the PSRAM as well: a dictation is recorded whole
            // (32 kB per second), spoken text is spooled (8 kB per second; a longer clip is
            // read as it plays).
            dictation_seconds: if mem::external_total() >= 3 * 1024 * 1024 {
                20
            } else {
                12
            },
            speech_spool_bytes: if mem::external_total() >= 3 * 1024 * 1024 {
                256 * 1024
            } else {
                96 * 1024
            },
            // A call reads its answer twenty seconds ahead of the speaker (rc6: ten; the
            // default is six): the service has an answer ready long before it is spoken and
            // sends it as fast as it is read, and what is still unread when the caller taps
            // to interrupt has to be read before anything new is heard — 64 kB of line for
            // every second of speech, at about 0.3 MB/s. A tap 15 s or more into a long
            // answer finds 640 kB more of it read than with ten seconds: about 2 s less
            // waiting. Each second ahead is 48 kB of PSRAM while the call lasts: 960 kB in
            // all, one block, in either half of the 4 MiB. The worst moment for PSRAM is a
            // call that the wake phrase started (its recording, the phrase's check with the
            // speech service and the call's set-up at once): measured with this depth, 2.07 MB
            // of the 4.19 in use, an ordinary call 1.73 MB (bring-up build, 2026-12-11). What
            // is left covers a full RAM disk (1 MB) and an app. A fixed depth: nothing else
            // is sized by what happens to be free.
            playout_seconds: 20,
            apps: true,
            // certificate dates are checked: no TLS before the station knows the time
            needs_clock: true,
            build_url: option_env!("STATION_BUILD_URL"),
            ..CloudConfig::default()
        }),
        update: platform::update::config(),
        tuning: Tuning {
            // (test images are built with STATION_DIM=off: their scripts wait for minutes
            // and then tap; `dim on` on the console switches it on for the test of it)
            dim: option_env!("STATION_DIM") != Some("off"),
            ..Tuning::default()
        },
    }
}
