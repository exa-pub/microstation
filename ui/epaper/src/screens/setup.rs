//! Boot, the buttons card, Wi-Fi setup, sign-in and the skill offer (§4.1–4.4).

use alloc::format;
use alloc::string::String;

use uikit::canvas::Canvas;
use uikit::font::{BODY, BOLD, CODE, LABEL, SMALL, TITLE};
use uikit::icons::{self, Icon};
use uikit::qr::Qr;
use uikit::text::Align;
use uimodel::{Key, Rect, SignInFail, SignInModel, SkillState, SonicPhase, WifiFail, WifiModel};

use crate::kit::{self, Hint, Right, INK, M, PAPER, ROW1};
use crate::{Glass, Paper};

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
    let g = p.glass;
    let s = if p.data.boot.is_empty() {
        "Starting…"
    } else {
        p.data.boot.as_str()
    };
    if g.bar() {
        // the logo beside the name
        let x = M + 16;
        icons::logo(c, x, (g.h - icons::LOGO_PX) / 2);
        let tx = x + icons::LOGO_PX + 16;
        let r = Rect::new(tx, g.h / 2 - 30, g.w - tx - M, 30);
        kit::line(c, r, "MicroStation", &TITLE, Align::Left);
        kit::line(c, Rect::new(tx, g.h / 2 + 4, r.w, 20), s, &SMALL, Align::Left);
        return;
    }
    let x = (g.w - icons::LOGO_PX) / 2;
    icons::logo(c, x, g.dy() + 34);
    kit::line(
        c,
        Rect::new(0, g.dy() + 114, g.w, 30),
        "MicroStation",
        &TITLE,
        Align::Center,
    );
    kit::line(
        c,
        Rect::new(M, g.dy() + 150, g.w - 2 * M, 20),
        s,
        &SMALL,
        Align::Center,
    );
}

/// The buttons card: what each key does, drawn as the two keys at their places.
pub fn buttons(c: &mut Canvas<'_>, p: &Paper) {
    let g = p.glass;
    kit::status_bar(g, c, &p.data, "Buttons", Right::Time);
    // (the card centred; on a bar the keys side by side)
    let (dx, dy) = if g.bar() { (0, -4) } else { (g.dx(), g.dy()) };
    let col = if g.bar() { g.w / 2 } else { g.w };
    let key = |c: &mut Canvas<'_>, x: i32, y: i32, up: bool, name: &str, lines: &[&str]| {
        // The key: a framed cap with its arrow and its silk-screen name.
        let k = Rect::new(x + M, y, 46, 50);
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
            kit::line(c, Rect::new(x, ly, k.x - M + col - x - 2, h), l, font, Align::Left);
        }
    };
    // (held: the first key talks, the board's off key switches it off)
    let lines = |nav: [&'static str; 2], k: Key| {
        let hold = if k == Key::A {
            "Hold  Home · Talk"
        } else if p.keys.off == Some(k) {
            "Hold  power (battery)"
        } else {
            return alloc::vec![nav[0], nav[1]];
        };
        alloc::vec![nav[0], nav[1], hold]
    };
    let lower = if p.upper == Key::A { Key::B } else { Key::A };
    key(c, dx, dy + 26, true, p.keys.of(p.upper), &lines(["Up", "2×  Back"], p.upper));
    let (x2, y2) = if g.bar() { (col, dy + 26) } else { (dx, dy + 86) };
    key(c, x2, y2, false, p.keys.of(lower), &lines(["Down", "2×  Select"], lower));
    let y = if g.bar() { 80 - 146 } else { dy };
    kit::line(
        c,
        Rect::new(M, y + 146, g.w - 2 * M, 30),
        "Press ▼ twice to go on",
        &BODY,
        Align::Center,
    );
    // The ▼ glyph is not in the fonts: draw it over the placeholder.
    let tw = uikit::text::measure(&BODY, "Press ▼ twice to go on");
    let x = (g.w - tw) / 2 + uikit::text::measure(&BODY, "Press ");
    c.fill(
        Rect::new(x, y + 150, uikit::text::measure(&BODY, "▼"), 22),
        PAPER,
    );
    kit::arrow(c, x + 5, y + 157, 11, false);
    kit::hint_bar(g, c, &p.data, Hint::None, Hint::Double("Continue"));
}

/// Wi-Fi setup: by `Data::wifi`, or the password-by-sound page.
pub fn wifi(c: &mut Canvas<'_>, p: &Paper, focus: usize, sonic: bool) {
    let g = p.glass;
    let d = &p.data;
    if sonic {
        return sonic_page(c, p);
    }
    match d.wifi.as_ref().unwrap_or(&WifiModel::Scanning) {
        WifiModel::Scanning => {
            kit::status_bar(g, c, d, "Wi‑Fi", Right::Time);
            kit::state(g, c, g.content(), Some(Icon::Wifi), "Looking for networks…", "");
            kit::hint_bar(g, c, d, Hint::Double("Back"), Hint::None);
        }
        WifiModel::Networks(nets) => {
            let n = nets.len() + 1;
            let (page, pages, first) = kit::paging(n, focus, g.rows1());
            kit::status_bar(g, c, d, "Wi‑Fi", Right::Page(page, pages));
            for i in first..(first + g.rows1()).min(n) {
                let r = kit::row_rect(g, i - first, ROW1);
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
            kit::hint_bar(g, c, d, Hint::Double("Back"), Hint::Double(sel));
        }
        WifiModel::Connecting { ssid } => {
            kit::status_bar(g, c, d, "Wi‑Fi", Right::Time);
            kit::state(g, c, g.content(), Some(Icon::Wifi), "Connecting to", ssid);
            kit::hint_bar(g, c, d, Hint::Double("Cancel"), Hint::None);
        }
        WifiModel::Connected { ssid } => {
            kit::status_bar(g, c, d, "Wi‑Fi", Right::Time);
            kit::state(g, c, g.content(), Some(Icon::CheckCircle), "Connected", ssid);
            kit::hint_bar(g, c, d, Hint::None, Hint::None);
        }
        WifiModel::Failed { ssid, reason } | WifiModel::Retrying { ssid, reason } => {
            kit::status_bar(g, c, d, "Wi‑Fi", Right::Time);
            let why = match reason {
                WifiFail::WrongPassword => "Wrong password",
                WifiFail::NotFound => "Network not found",
                WifiFail::Timeout => "No answer from the router",
                WifiFail::NoAddress => "No address from the router",
                WifiFail::Other => "Something went wrong",
            };
            let t = format!("{why}: {ssid}");
            kit::dialog(
                g,
                c,
                "Could not connect",
                &t,
                &SMALL,
                wifi_options(d.wifi.as_ref()),
                focus,
            );
            kit::hint_bar(g, c, d, Hint::Double("Other"), Hint::Double("Choose"));
        }
        WifiModel::Rejected { ssid } => {
            kit::status_bar(g, c, d, "Wi‑Fi", Right::Time);
            let t = format!("{ssid} refused the saved password.");
            kit::dialog(
                g,
                c,
                "Password rejected",
                &t,
                &SMALL,
                wifi_options(d.wifi.as_ref()),
                focus,
            );
            kit::hint_bar(g, c, d, Hint::Double("Other"), Hint::Double("Choose"));
        }
    }
}

/// Height of the password page's QR box: beside the receiver's phase on a bar.
pub(crate) const fn sonic_qr_px(g: Glass) -> i32 {
    if g.bar() {
        g.content().h - 2
    } else {
        140
    }
}

/// Password by sound: the QR of the password page, the receiver's phase under it.
fn sonic_page(c: &mut Canvas<'_>, p: &Paper) {
    let g = p.glass;
    let d = &p.data;
    kit::status_bar(g, c, d, "Scan with phone", Right::Icons);
    // (on a bar the phase beside the code)
    let px = sonic_qr_px(g);
    let (qr_box, dy, x0) = if g.bar() {
        (Rect::new(M, g.content().y + 1, px, px), g.content().cy() - 169, M + px)
    } else {
        (Rect::new(0, g.dy() + g.content().y + 1, g.w, px), g.dy(), 0)
    };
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
    let tw = uikit::text::measure(&BOLD, &s).min(g.w - x0 - 22 - M);
    let x = x0 + (g.w - x0 - tw - 22) / 2;
    icons::icon(c, x, dy + 161, 16, ic, INK, PAPER);
    kit::line(
        c,
        Rect::new(x + 22, dy + 159, tw + 1, 20),
        &s,
        &BOLD,
        Align::Left,
    );
    kit::hint_bar(g, c, d, Hint::Double("Cancel"), Hint::None);
}

/// Sign-in: the QR page (the whole glass but a caption, for 3 px modules) or the code page.
pub fn signin(c: &mut Canvas<'_>, p: &Paper, code_page: bool) {
    let g = p.glass;
    let d = &p.data;
    match d.signin.as_ref() {
        Some(SignInModel::Code {
            url,
            code,
            expires_in_s,
            ..
        }) => {
            if !code_page {
                // (on a bar the whole height, the caption beside it)
                let qr_box = if g.bar() {
                    Rect::new(0, 0, g.h, g.h)
                } else {
                    Rect::new(0, 0, g.w, g.h - 16)
                };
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
                if g.bar() {
                    let r = Rect::new(g.h, 0, g.w - g.h - M, g.h);
                    let (t, more) = if code.is_empty() {
                        (String::from("Sign in"), "Press for the code")
                    } else {
                        (format!("Code {code}"), "Press for more ›")
                    };
                    let lh = LABEL.line_height();
                    kit::line(c, Rect::new(r.x, r.cy() - lh, r.w, lh), &t, &LABEL, Align::Left);
                    kit::line(c, Rect::new(r.x, r.cy(), r.w, lh), more, &SMALL, Align::Left);
                    return;
                }
                let caption = captions
                    .iter()
                    .filter(|_| !code.is_empty())
                    .find(|s| uikit::text::measure(&LABEL, s) <= g.w - 4)
                    .map_or("Sign in · press for the code", |s| s.as_str());
                kit::line(c, Rect::new(0, g.h - 18, g.w, 18), caption, &LABEL, Align::Center);
                return;
            }
            kit::status_bar(g, c, d, "Sign in", Right::Time);
            // (on a bar the text and the expiry beside the code)
            let (cw, tx, ty, dy) = if g.bar() {
                (g.w / 2, g.w / 2, 28 - 86, 2)
            } else {
                (g.w, 0, g.dy(), g.dy())
            };
            let tw_all = g.w - tx;
            kit::line(c, Rect::new(0, dy + 24, cw, 18), "Code", &SMALL, Align::Center);
            kit::line(c, Rect::new(0, dy + 40, cw, 42), code, &CODE, Align::Center);
            kit::para(
                c,
                Rect::new(tx + M, ty + 86, tw_all - 2 * M, 48),
                "Open the link on your phone and check the code",
                &SMALL,
                3,
                Align::Center,
            );
            if *expires_in_s > 0 {
                let ey = if g.bar() { 82 - 146 } else { g.dy() };
                let s = format!("Expires in {} min", expires_in_s.div_ceil(60));
                let tw = uikit::text::measure(&SMALL, &s);
                let x = tx + (tw_all - tw - 20) / 2;
                icons::icon(c, x, ey + 146, 16, Icon::Hourglass, INK, PAPER);
                kit::line(
                    c,
                    Rect::new(x + 20, ey + 144, tw + 1, 20),
                    &s,
                    &SMALL,
                    Align::Left,
                );
            }
            kit::hint_bar(g, c, d, Hint::Double("Wi‑Fi"), Hint::Double("New code"));
        }
        Some(SignInModel::Failed(why)) => {
            kit::status_bar(g, c, d, "Sign in", Right::Time);
            let (q, t) = match why {
                SignInFail::Expired => ("Code expired", "Get a new one and try again."),
                SignInFail::Network => ("No connection", "Check the Wi‑Fi and try again."),
                SignInFail::Denied => ("Sign-in refused", "The account did not allow it."),
                SignInFail::Other => ("Sign-in failed", "Try again with a new code."),
            };
            kit::dialog(g, c, q, t, &SMALL, &["New code"], 0);
            kit::hint_bar(g, c, d, Hint::Double("Wi‑Fi"), Hint::Double("New code"));
        }
        Some(SignInModel::Done { account }) => {
            kit::status_bar(g, c, d, "Sign in", Right::Time);
            kit::state(g, c, g.content(), Some(Icon::CheckCircle), "Signed in", account);
            kit::hint_bar(g, c, d, Hint::None, Hint::None);
        }
        Some(SignInModel::Preparing) | None => {
            kit::status_bar(g, c, d, "Sign in", Right::Time);
            kit::state(g, c, g.content(), Some(Icon::Sync), "Getting a code…", "");
            kit::hint_bar(g, c, d, Hint::Double("Wi‑Fi"), Hint::None);
        }
    }
}

/// The skill offer during setup.
pub fn skill(c: &mut Canvas<'_>, p: &Paper, focus: usize) {
    let g = p.glass;
    let d = &p.data;
    kit::status_bar(g, c, d, "Bot skill", Right::Time);
    match d.skill {
        SkillState::Installing | SkillState::Removing => {
            kit::state(g, c, g.content(), Some(Icon::Sync), "Adding the skill…", "");
            kit::hint_bar(g, c, d, Hint::None, Hint::None);
        }
        SkillState::Installed { .. } => {
            kit::state(
                g,
                c,
                g.content(),
                Some(Icon::CheckCircle),
                "Skill added",
                "Your bots know what this station can do.",
            );
            kit::hint_bar(g, c, d, Hint::None, Hint::None);
        }
        SkillState::Failed(_) => {
            kit::dialog(
                g,
                c,
                "Could not add the skill",
                "The server is not responding.",
                &SMALL,
                skill_offer_options(&d.skill),
                focus,
            );
            kit::hint_bar(g, c, d, Hint::Double("Skip"), Hint::Double("Choose"));
        }
        SkillState::NotInstalled => {
            kit::dialog(
                g,
                c,
                "Add a skill for this station?",
                "It tells your bots what this device can do and what its limits are.",
                &SMALL,
                skill_offer_options(&d.skill),
                focus,
            );
            kit::hint_bar(g, c, d, Hint::Double("Not now"), Hint::Double("Choose"));
        }
    }
}
