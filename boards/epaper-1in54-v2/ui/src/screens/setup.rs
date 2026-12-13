//! Boot, the buttons card, Wi-Fi setup, sign-in and the skill offer (§4.1–4.4).

use alloc::format;

use uikit::canvas::Canvas;
use uikit::font::{BODY, BOLD, CODE, LABEL, SMALL, TITLE};
use uikit::icons::{self, Icon};
use uikit::qr::Qr;
use uikit::text::Align;
use uimodel::{Rect, SignInFail, SignInModel, SkillState, SonicPhase, WifiFail, WifiModel};

use crate::kit::{self, Hint, Right, CONTENT, INK, M, PAPER, ROW1, W};
use crate::Paper;

/// The options of the Wi-Fi failure cards (none elsewhere).
pub(crate) fn wifi_options(w: Option<&WifiModel>) -> &'static [&'static str] {
    match w {
        Some(WifiModel::Failed { .. } | WifiModel::Retrying { .. }) => &["Other network", "Retry"],
        Some(WifiModel::Rejected { .. }) => &["Other network", "Try again", "New password"],
        _ => &[],
    }
}

/// The options of the skill offer during setup.
pub(crate) fn skill_offer_options(state: &SkillState) -> &'static [&'static str] {
    match state {
        SkillState::NotInstalled => &["Yes", "Not now"],
        SkillState::Failed(_) => &["Skip", "Retry"],
        _ => &[],
    }
}

/// Starting: logo, name, one static line.
pub fn boot(c: &mut Canvas<'_>, p: &Paper) {
    let x = (W - icons::LOGO_PX) / 2;
    icons::logo(c, x, 34);
    kit::line(
        c,
        Rect::new(0, 114, W, 30),
        "MicroStation",
        &TITLE,
        Align::Center,
    );
    let s = if p.data.boot.is_empty() {
        "Starting…"
    } else {
        p.data.boot.as_str()
    };
    kit::line(
        c,
        Rect::new(M, 150, W - 2 * M, 20),
        s,
        &SMALL,
        Align::Center,
    );
}

/// The buttons card: what each key does, drawn as the two keys at their places.
pub fn buttons(c: &mut Canvas<'_>, p: &Paper) {
    kit::status_bar(c, &p.data, "Buttons", Right::Time);
    let key = |c: &mut Canvas<'_>, y: i32, up: bool, name: &str, lines: &[&str]| {
        // The key: a framed cap with its arrow and its silk-screen name.
        let k = Rect::new(M, y, 46, 50);
        c.round_frame(k, 6, 2, INK, PAPER);
        kit::arrow(c, k.cx(), y + 10, 13, up);
        kit::line(
            c,
            Rect::new(k.x, y + 26, k.w, 18),
            name,
            &SMALL,
            Align::Center,
        );
        let x = k.right() + 8;
        for (i, l) in lines.iter().enumerate() {
            let font = if i == 0 { &BOLD } else { &SMALL };
            let h = if i == 0 { 20 } else { 16 };
            let ly = y + if i == 0 { 0 } else { 20 + (i as i32 - 1) * 16 };
            kit::line(c, Rect::new(x, ly, W - x - 2, h), l, font, Align::Left);
        }
    };
    key(
        c,
        26,
        true,
        "BOOT",
        &["Up", "2×  Back", "Hold  Home · Talk"],
    );
    key(
        c,
        86,
        false,
        "PWR",
        &["Down", "2×  Select", "Hold  power (battery)"],
    );
    kit::line(
        c,
        Rect::new(M, 146, W - 2 * M, 30),
        "Press ▼ twice to go on",
        &BODY,
        Align::Center,
    );
    // The ▼ glyph is not in the fonts: draw it over the placeholder.
    let tw = uikit::text::measure(&BODY, "Press ▼ twice to go on");
    let x = (W - tw) / 2 + uikit::text::measure(&BODY, "Press ");
    c.fill(
        Rect::new(x, 150, uikit::text::measure(&BODY, "▼"), 22),
        PAPER,
    );
    kit::arrow(c, x + 5, 157, 11, false);
    kit::hint_bar(c, &p.data, Hint::None, Hint::Double("Continue"));
}

/// Wi-Fi setup: by `Data::wifi`, or the password-by-sound page.
pub fn wifi(c: &mut Canvas<'_>, p: &Paper, focus: usize, sonic: bool) {
    let d = &p.data;
    if sonic {
        return sonic_page(c, p);
    }
    match d.wifi.as_ref().unwrap_or(&WifiModel::Scanning) {
        WifiModel::Scanning => {
            kit::status_bar(c, d, "Wi‑Fi", Right::Time);
            kit::state(c, CONTENT, Some(Icon::Wifi), "Looking for networks…", "");
            kit::hint_bar(c, d, Hint::Double("Back"), Hint::None);
        }
        WifiModel::Networks(nets) => {
            let n = nets.len() + 1;
            let (page, pages, first) = kit::paging(n, focus, 6);
            kit::status_bar(c, d, "Wi‑Fi", Right::Page(page, pages));
            for i in first..(first + 6).min(n) {
                let r = kit::row_rect(i - first, ROW1);
                let focused = i == focus;
                if focused {
                    kit::focus(c, r);
                }
                let inner = kit::row_inner(r);
                let font = if focused { &BOLD } else { &BODY };
                let Some(net) = nets.get(i) else {
                    icons::icon(c, inner.x, r.y + 5, 16, Icon::Refresh, INK, PAPER);
                    kit::line(
                        c,
                        Rect::new(inner.x + 24, r.y, 120, r.h),
                        "Scan again",
                        font,
                        Align::Left,
                    );
                    continue;
                };
                icons::signal_bars(c, inner.x, r.y + 6, net.bars.min(4), INK, PAPER);
                let mut right = inner.right();
                if net.connected {
                    right -= 16;
                    icons::icon(c, right, r.y + 5, 16, Icon::Check, INK, PAPER);
                } else if net.saved {
                    let w = uikit::text::measure(&SMALL, "Saved");
                    right -= w;
                    kit::line(
                        c,
                        Rect::new(right, r.y, w, r.h),
                        "Saved",
                        &SMALL,
                        Align::Left,
                    );
                } else if net.secured {
                    right -= 16;
                    icons::icon(c, right, r.y + 5, 16, Icon::Lock, INK, PAPER);
                }
                let x = inner.x + 24;
                kit::line(
                    c,
                    Rect::new(x, r.y, right - x - 4, r.h),
                    &net.ssid,
                    font,
                    Align::Left,
                );
            }
            let sel = match nets.get(focus) {
                None => "Scan",
                Some(n) if n.connected || n.saved || !n.secured => "Connect",
                Some(_) => "Password",
            };
            kit::hint_bar(c, d, Hint::Double("Back"), Hint::Double(sel));
        }
        WifiModel::Connecting { ssid } => {
            kit::status_bar(c, d, "Wi‑Fi", Right::Time);
            kit::state(c, CONTENT, Some(Icon::Wifi), "Connecting to", ssid);
            kit::hint_bar(c, d, Hint::Double("Cancel"), Hint::None);
        }
        WifiModel::Connected { ssid } => {
            kit::status_bar(c, d, "Wi‑Fi", Right::Time);
            kit::state(c, CONTENT, Some(Icon::CheckCircle), "Connected", ssid);
            kit::hint_bar(c, d, Hint::None, Hint::None);
        }
        WifiModel::Failed { ssid, reason } | WifiModel::Retrying { ssid, reason } => {
            kit::status_bar(c, d, "Wi‑Fi", Right::Time);
            let why = match reason {
                WifiFail::WrongPassword => "Wrong password",
                WifiFail::NotFound => "Network not found",
                WifiFail::Timeout => "No answer from the router",
                WifiFail::NoAddress => "No address from the router",
                WifiFail::Other => "Something went wrong",
            };
            let t = format!("{why}: {ssid}");
            kit::dialog(
                c,
                "Could not connect",
                &t,
                &SMALL,
                wifi_options(d.wifi.as_ref()),
                focus,
            );
            kit::hint_bar(c, d, Hint::Double("Other"), Hint::Double("Choose"));
        }
        WifiModel::Rejected { ssid } => {
            kit::status_bar(c, d, "Wi‑Fi", Right::Time);
            let t = format!("{ssid} refused the saved password.");
            kit::dialog(
                c,
                "Password rejected",
                &t,
                &SMALL,
                wifi_options(d.wifi.as_ref()),
                focus,
            );
            kit::hint_bar(c, d, Hint::Double("Other"), Hint::Double("Choose"));
        }
    }
}

/// Height of the password page's QR box.
pub(crate) const SONIC_QR_PX: i32 = 140;

/// Password by sound: the QR of the password page, the receiver's phase under it.
fn sonic_page(c: &mut Canvas<'_>, p: &Paper) {
    let d = &p.data;
    kit::status_bar(c, d, "Scan with phone", Right::Icons);
    let qr_box = Rect::new(0, CONTENT.y + 1, W, SONIC_QR_PX);
    if let Some(qr) = &d.sonic_qr {
        qr.draw(c, qr_box);
    }
    let (ic, s): (Icon, alloc::string::String) = match d.sonic.unwrap_or(SonicPhase::Waiting) {
        SonicPhase::Waiting => (Icon::Hearing, "Listening…".into()),
        SonicPhase::Hearing => (Icon::Hearing, "Hearing it…".into()),
        SonicPhase::Receiving(pct) => (Icon::Download, format!("Receiving… {}0 %", pct / 10)),
        SonicPhase::Failed => (Icon::Warning, "Not clear: hold it closer".into()),
        SonicPhase::Done => (Icon::Check, "Received".into()),
    };
    let tw = uikit::text::measure(&BOLD, &s);
    let x = (W - tw - 22) / 2;
    icons::icon(c, x, 161, 16, ic, INK, PAPER);
    kit::line(
        c,
        Rect::new(x + 22, 159, tw + 1, 20),
        &s,
        &BOLD,
        Align::Left,
    );
    kit::hint_bar(c, d, Hint::Double("Cancel"), Hint::None);
}

/// Sign-in: the QR page (the whole glass but a caption, for 3 px modules) or the code page.
pub fn signin(c: &mut Canvas<'_>, p: &Paper, code_page: bool) {
    let d = &p.data;
    match d.signin.as_ref() {
        Some(SignInModel::Code {
            url,
            code,
            expires_in_s,
            ..
        }) => {
            if !code_page {
                let qr_box = Rect::new(0, 0, W, 184);
                if let Some(qr) = Qr::encode(url, qr_box.h) {
                    qr.draw(c, qr_box);
                }
                // The code under the QR (the phone's page shows it to check against); the
                // longest caption that fits the glass's width
                // ("›": a press opens a page, as on Home and in Settings)
                let captions = [
                    format!("Code {code} · press for more"),
                    format!("Code {code} · more ›"),
                    format!("Code {code} ›"),
                    format!("Code {code}"),
                ];
                let caption = captions
                    .iter()
                    .filter(|_| !code.is_empty())
                    .find(|s| uikit::text::measure(&LABEL, s) <= W - 4)
                    .map_or("Sign in · press for the code", |s| s.as_str());
                kit::line(c, Rect::new(0, 182, W, 18), caption, &LABEL, Align::Center);
                return;
            }
            kit::status_bar(c, d, "Sign in", Right::Time);
            kit::line(c, Rect::new(0, 24, W, 18), "Code", &SMALL, Align::Center);
            kit::line(c, Rect::new(0, 40, W, 42), code, &CODE, Align::Center);
            kit::para(
                c,
                Rect::new(M, 86, W - 2 * M, 48),
                "Open the link on your phone and check the code",
                &SMALL,
                3,
                Align::Center,
            );
            if *expires_in_s > 0 {
                let s = format!("Expires in {} min", expires_in_s.div_ceil(60));
                let tw = uikit::text::measure(&SMALL, &s);
                let x = (W - tw - 20) / 2;
                icons::icon(c, x, 146, 16, Icon::Hourglass, INK, PAPER);
                kit::line(
                    c,
                    Rect::new(x + 20, 144, tw + 1, 20),
                    &s,
                    &SMALL,
                    Align::Left,
                );
            }
            kit::hint_bar(c, d, Hint::Double("Wi‑Fi"), Hint::Double("New code"));
        }
        Some(SignInModel::Failed(why)) => {
            kit::status_bar(c, d, "Sign in", Right::Time);
            let (q, t) = match why {
                SignInFail::Expired => ("Code expired", "Get a new one and try again."),
                SignInFail::Network => ("No connection", "Check the Wi‑Fi and try again."),
                SignInFail::Denied => ("Sign-in refused", "The account did not allow it."),
                SignInFail::Other => ("Sign-in failed", "Try again with a new code."),
            };
            kit::dialog(c, q, t, &SMALL, &["New code"], 0);
            kit::hint_bar(c, d, Hint::Double("Wi‑Fi"), Hint::Double("New code"));
        }
        Some(SignInModel::Done { account }) => {
            kit::status_bar(c, d, "Sign in", Right::Time);
            kit::state(c, CONTENT, Some(Icon::CheckCircle), "Signed in", account);
            kit::hint_bar(c, d, Hint::None, Hint::None);
        }
        Some(SignInModel::Preparing) | None => {
            kit::status_bar(c, d, "Sign in", Right::Time);
            kit::state(c, CONTENT, Some(Icon::Sync), "Getting a code…", "");
            kit::hint_bar(c, d, Hint::Double("Wi‑Fi"), Hint::None);
        }
    }
}

/// The skill offer during setup.
pub fn skill(c: &mut Canvas<'_>, p: &Paper, focus: usize) {
    let d = &p.data;
    kit::status_bar(c, d, "Bot skill", Right::Time);
    match d.skill {
        SkillState::Installing | SkillState::Removing => {
            kit::state(c, CONTENT, Some(Icon::Sync), "Adding the skill…", "");
            kit::hint_bar(c, d, Hint::None, Hint::None);
        }
        SkillState::Installed { .. } => {
            kit::state(
                c,
                CONTENT,
                Some(Icon::CheckCircle),
                "Skill added",
                "Your bots know what this station can do.",
            );
            kit::hint_bar(c, d, Hint::None, Hint::None);
        }
        SkillState::Failed(_) => {
            kit::dialog(
                c,
                "Could not add the skill",
                "The server is not responding.",
                &SMALL,
                skill_offer_options(&d.skill),
                focus,
            );
            kit::hint_bar(c, d, Hint::Double("Skip"), Hint::Double("Choose"));
        }
        SkillState::NotInstalled => {
            kit::dialog(
                c,
                "Add a skill for this station?",
                "It tells your bots what this device can do and what its limits are.",
                &SMALL,
                skill_offer_options(&d.skill),
                focus,
            );
            kit::hint_bar(c, d, Hint::Double("Not now"), Hint::Double("Choose"));
        }
    }
}
