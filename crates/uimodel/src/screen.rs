//! The screen descriptor: what a frontend and the apps (`appsvc::Board`) know of a board's
//! screen and input.

use uikit::Rect;

/// Colour capability of the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorClass {
    /// Colour LCD: the dark theme with anti-aliased text.
    Rgb565,
    /// 1-bit (e-paper): only pure black and white pixels (still delivered
    /// as RGB565 `0x0000` / `0xFFFF`); drawn with the `uikit::PAPER` theme.
    Mono,
}

/// Refresh capability of the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshClass {
    /// LCD: animations at 20+ fps.
    Fast,
    /// E-paper: a partial update takes tenths of a second, a full one
    /// seconds; no animations.
    Slow,
}

/// Hardware keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keys {
    /// No keys.
    None,
    /// Three keys A/B/C in a row below the screen (M5Stack Core2). Hint
    /// labels are drawn above them; each screen maps them to its main actions.
    Abc,
    /// Two keys: BOOT reported as [`crate::Key::A`], PWR as
    /// [`crate::Key::B`] (the Waveshare e-paper board).
    Two,
    /// One key (BOOT), reported as [`crate::Key::A`].
    One,
    /// Three keys beside the screen, without labels on the glass: the navigation key (BOOT)
    /// is [`crate::Key::A`], the others [`crate::Key::B`] and [`crate::Key::C`].
    Three,
    /// A rotary knob that can be pushed: a step anticlockwise arrives as a click (press and
    /// release) of [`crate::Key::A`], a step clockwise of [`crate::Key::C`], the push as
    /// [`crate::Key::B`].
    Knob,
}

/// The keys as printed on the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyNames {
    /// The names of [`crate::Key::A`], [`crate::Key::B`] and [`crate::Key::C`] ("" for none).
    pub names: [&'static str; 3],
    /// The key whose hold switches the board off (drops its battery latch).
    pub off: Option<crate::Key>,
}

impl KeyNames {
    /// No names.
    pub const NONE: KeyNames = KeyNames {
        names: ["", "", ""],
        off: None,
    };

    /// The Waveshare e-paper's: BOOT, and PWR, held to switch off.
    pub const BOOT_PWR: KeyNames = KeyNames {
        names: ["BOOT", "PWR", ""],
        off: Some(crate::Key::B),
    };

    /// The name of `key`.
    pub const fn of(&self, key: crate::Key) -> &'static str {
        self.names[key as usize]
    }
}

/// What a frontend needs to know about the board.
///
/// A board without a screen describes its status light as one: a row of one pixel per LED
/// (`height` 1; a plain LED is one [`ColorClass::Mono`] pixel), 0 × 0 without a light
/// ([`ScreenDesc::headless`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenDesc {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Corner radius of the visible glass in pixels (0 = square corners;
    /// half the shorter side = round display). Content keeps clear of it.
    pub corner_radius: u16,
    /// Colour class (selects the theme).
    pub color: ColorClass,
    /// Refresh class (selects the animation policy).
    pub refresh: RefreshClass,
    /// A touch panel exists.
    pub touch: bool,
    /// Hardware keys.
    pub keys: Keys,
    /// Their names.
    pub key_names: KeyNames,
    /// Microphone and speaker can run at the same time. Half-duplex boards
    /// get a turn-based call screen with tap-to-interrupt.
    pub full_duplex: bool,
}

impl ScreenDesc {
    /// M5Stack Core2: 320x240 colour touch LCD, keys A/B/C, half-duplex audio.
    pub const CORE2_V13: ScreenDesc = ScreenDesc {
        width: 320,
        height: 240,
        corner_radius: 0,
        color: ColorClass::Rgb565,
        refresh: RefreshClass::Fast,
        touch: true,
        keys: Keys::Abc,
        key_names: KeyNames {
            names: ["A", "B", "C"],
            off: None,
        },
        full_duplex: false,
    };

    /// Waveshare ESP32-S3-ePaper-1.54: 200x200 black/white e-paper, two
    /// buttons (BOOT = A, PWR = B), no touch, full-duplex audio.
    pub const EPAPER_1IN54_V2: ScreenDesc = ScreenDesc {
        width: 200,
        height: 200,
        corner_radius: 0,
        color: ColorClass::Mono,
        refresh: RefreshClass::Slow,
        touch: false,
        keys: Keys::Two,
        key_names: KeyNames::BOOT_PWR,
        full_duplex: true,
    };

    /// A colour touch-only, full-duplex board of the given size.
    pub const fn touch_only(width: u16, height: u16) -> Self {
        ScreenDesc {
            width,
            height,
            corner_radius: 0,
            color: ColorClass::Rgb565,
            refresh: RefreshClass::Fast,
            touch: true,
            keys: Keys::None,
            key_names: KeyNames::NONE,
            full_duplex: true,
        }
    }

    /// The glass is round: content keeps inside the inscribed circle.
    pub const fn round(&self) -> bool {
        let short = if self.width < self.height {
            self.width
        } else {
            self.height
        };
        self.corner_radius > 0 && self.corner_radius * 2 >= short
    }

    /// No screen: the status light described as one (a row of LEDs), or nothing.
    pub const fn headless(&self) -> bool {
        self.height <= 1
    }

    /// The whole screen.
    pub const fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width as i32, self.height as i32)
    }
}
