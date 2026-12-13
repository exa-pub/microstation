//! Shared helpers of the integration tests: an emulator per test and a simulated device.
#![allow(dead_code)]

use std::time::Duration;

use fakegrok::sim::{PollResult, SimDevice};
use fakegrok::{Fake, Options};
use serde_json::Value;

/// Generous timeout for things that should happen at once.
pub const T: Duration = Duration::from_secs(10);
/// How long to wait to be reasonably sure that something does not happen.
pub const QUIET: Duration = Duration::from_millis(300);

pub async fn start() -> Fake {
    Fake::start(Options::for_tests()).await.expect("emulator starts")
}

/// An emulator with configuration overrides.
pub async fn start_with(patch: Value) -> Fake {
    let mut opts = Options::for_tests();
    opts.config = opts.config.patched(&patch).expect("valid config patch");
    Fake::start(opts).await.expect("emulator starts")
}

/// A device that talks to the HTTPS listener and trusts the test CA.
pub fn device(fake: &Fake) -> SimDevice {
    let urls = fake.urls();
    SimDevice::new(&urls.api, &urls.website, Some(fake.ca_der())).expect("device")
}

/// A device on the plain-HTTP listener.
pub fn plain_device(fake: &Fake) -> SimDevice {
    let urls = fake.urls();
    SimDevice::new(&urls.api_plain, &urls.website_plain, None).expect("device")
}

/// Runs the DPoP login to completion.
pub async fn login(fake: &Fake, device: &mut SimDevice) {
    let pending = device.start_login().await.expect("login intent");
    assert!(pending.dpop, "the emulator takes login intents");
    assert!(fake.approve_code(&pending.short_code), "pending login is approved by its code");
    assert_eq!(device.poll_login(&pending).await.expect("poll"), PollResult::Done);
}

/// A logged-in device.
pub async fn logged_in(fake: &Fake) -> SimDevice {
    let mut d = device(fake);
    login(fake, &mut d).await;
    d
}

/// A logged-in, registered device holding a computer credential.
pub async fn computer(fake: &Fake) -> SimDevice {
    let mut d = logged_in(fake).await;
    d.register("MicroStation", "always").await.expect("register");
    d.issue_credential().await.expect("credential");
    d
}

/// The rules of the violations recorded so far.
pub fn rules(fake: &Fake) -> Vec<String> {
    fake.violations().into_iter().map(|v| v.rule).collect()
}

/// Fails the test if the client broke any protocol rule.
pub fn assert_clean(fake: &Fake) {
    let v = fake.violations();
    assert!(v.is_empty(), "unexpected protocol violations: {v:#?}");
}
