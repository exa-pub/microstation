//! When the backlight is turned down.
//!
//! Measured on a Core2 (idle on Home, signed in): 690–730 mW, of which the backlight at 80 %
//! is about 200; at 30 % it is 145–180 mW less, off 170–205 mW less. So the screen is dimmed
//! when nobody looks at it: after [`DIM_AFTER`] without a touch, a key or anything new on the
//! screen to [`DIM_PERCENT`], and after [`REST_AFTER`] on the home screen further — off when
//! that is the plain clock, [`REST_PERCENT`] when a home app draws there.
//!
//! The UI task decides ([`level`]; it knows the screen, the input and what arrives), puts the
//! level into [`crate::Shared::screen_level`] and the app task sets the backlight
//! ([`Level::backlight`] of the user's brightness). Anything that counts as activity restores
//! the full level at once; the touch or key that wakes a dimmed screen does nothing else.

use embassy_time::Duration;
use uimodel::Route;

/// Without activity for this long: dimmed.
pub const DIM_AFTER: Duration = Duration::from_secs(30);
/// Without activity for this long on the home screen: off, or low under a home app.
pub const REST_AFTER: Duration = Duration::from_secs(300);
/// The backlight of a dimmed screen, in percent (the user's brightness if that is lower).
pub const DIM_PERCENT: u8 = 30;
/// The backlight of a resting screen that a home app draws on.
pub const REST_PERCENT: u8 = 10;

/// How far the backlight is turned down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    /// The user's brightness.
    Full = 0,
    Dim = 1,
    Low = 2,
    Off = 3,
}

impl Level {
    /// From [`crate::Shared::screen_level`].
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Level::Dim,
            2 => Level::Low,
            3 => Level::Off,
            _ => Level::Full,
        }
    }

    /// The backlight for this level when the user's brightness is `user` percent.
    pub fn backlight(self, user: u8) -> u8 {
        match self {
            Level::Full => user,
            Level::Dim => user.min(DIM_PERCENT),
            Level::Low => user.min(REST_PERCENT),
            Level::Off => 0,
        }
    }
}

/// What is on the screen and what the station is doing, as far as dimming cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scene {
    pub route: Route,
    /// A home app draws the home screen.
    pub home_app: bool,
    /// The microphone is in use for the user: the sound receiver, a dictation, a call, the
    /// seconds after the wake word.
    pub listening: bool,
}

impl Scene {
    /// Never dimmed: the set-up screens (somebody is reading a QR code or a code), a call, a
    /// foreground app (it draws; only the app knows whether it is being watched), and while
    /// the station listens to the user.
    pub fn holds(&self) -> bool {
        self.listening
            || matches!(
                self.route,
                Route::Boot | Route::Wifi | Route::SignIn | Route::Skill | Route::Call | Route::App
            )
    }
}

/// The level after `idle` without activity.
pub fn level(idle: Duration, scene: &Scene) -> Level {
    if scene.holds() || idle < DIM_AFTER {
        Level::Full
    } else if scene.route == Route::Home && idle >= REST_AFTER {
        if scene.home_app {
            Level::Low
        } else {
            Level::Off
        }
    } else {
        Level::Dim
    }
}

/// How long after the last activity the level changes next by time alone; `None`: it does
/// not (the scene holds, or the last step is reached).
pub fn next_step(idle: Duration, scene: &Scene) -> Option<Duration> {
    if scene.holds() {
        None
    } else if idle < DIM_AFTER {
        Some(DIM_AFTER)
    } else if scene.route == Route::Home && idle < REST_AFTER {
        Some(REST_AFTER)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(route: Route) -> Scene {
        Scene {
            route,
            home_app: false,
            listening: false,
        }
    }
    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn home_dims_after_half_a_minute_and_goes_dark_after_five() {
        let home = scene(Route::Home);
        assert_eq!(level(S(0), &home), Level::Full);
        assert_eq!(level(S(29), &home), Level::Full);
        assert_eq!(level(S(30), &home), Level::Dim);
        assert_eq!(level(S(299), &home), Level::Dim);
        assert_eq!(level(S(300), &home), Level::Off);
        assert_eq!(level(S(100_000), &home), Level::Off);
        // the steps the UI task sets its timer for
        assert_eq!(next_step(S(0), &home), Some(DIM_AFTER));
        assert_eq!(next_step(S(30), &home), Some(REST_AFTER));
        assert_eq!(next_step(S(300), &home), None);
    }

    #[test]
    fn a_home_app_keeps_a_little_light() {
        let home = Scene {
            home_app: true,
            ..scene(Route::Home)
        };
        assert_eq!(level(S(60), &home), Level::Dim);
        assert_eq!(level(S(600), &home), Level::Low);
    }

    #[test]
    fn other_screens_dim_but_do_not_go_dark() {
        for route in [Route::Chat, Route::Bots, Route::Sessions, Route::Settings] {
            let s = scene(route);
            assert_eq!(level(S(29), &s), Level::Full, "{route:?}");
            assert_eq!(level(S(31), &s), Level::Dim, "{route:?}");
            assert_eq!(level(S(3600), &s), Level::Dim, "{route:?}");
            assert_eq!(next_step(S(31), &s), None, "{route:?}");
        }
    }

    #[test]
    fn set_up_a_call_a_foreground_app_and_listening_are_never_dimmed() {
        for route in [
            Route::Boot,
            Route::Wifi,
            Route::SignIn,
            Route::Skill,
            Route::Call,
            Route::App,
        ] {
            let s = scene(route);
            assert!(s.holds(), "{route:?}");
            assert_eq!(level(S(3600), &s), Level::Full, "{route:?}");
            assert_eq!(next_step(S(0), &s), None, "{route:?}");
        }
        // a dictation in a chat, the sound receiver, the seconds after "Hey Grok"
        let listening = Scene {
            listening: true,
            ..scene(Route::Chat)
        };
        assert_eq!(level(S(3600), &listening), Level::Full);
        let listening_home = Scene {
            listening: true,
            ..scene(Route::Home)
        };
        assert_eq!(level(S(3600), &listening_home), Level::Full);
    }

    #[test]
    fn the_backlight_never_goes_above_the_users_brightness() {
        assert_eq!(Level::Full.backlight(80), 80);
        assert_eq!(Level::Dim.backlight(80), 30);
        assert_eq!(Level::Dim.backlight(20), 20);
        assert_eq!(Level::Low.backlight(80), 10);
        assert_eq!(Level::Low.backlight(5), 5);
        assert_eq!(Level::Off.backlight(80), 0);
        for v in 0..=4 {
            assert_eq!(Level::from_u8(v) as u8, if v == 4 { 0 } else { v });
        }
    }
}
