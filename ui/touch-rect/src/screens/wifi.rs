//! WiFi setup: network list, password by sound, connecting, failure.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use uikit::canvas::Canvas;
use uikit::font::{BOLD, SMALL};
use uikit::geom::{Dirty, Rect};
use uikit::icons::{icon, Icon};
use uikit::qr::Qr;
use uikit::text::{draw_para, label, Align, Colors, Para};
use uikit::util::Buf;
use uimodel::MAX_LIST_ITEMS;
use uimodel::{Action, SonicModel, SonicPhase, WifiFail, WifiModel, WifiNet};

use crate::layout::M;
use crate::widgets::{
    button, button_row, button_row_fit, placard, placard_spinner, progress, spinner, spinner_rect,
    Chrome, Env, Inp, Lead, List, ListEv, Meter, Nav, Out, Placard, Row, Tone, Zones, SPIN_MS,
    Z_BACK, Z_ROW,
};

use super::{Dialog, Screen, Z_DIALOG};

const Z_RETRY: u16 = 1;
const Z_OTHER: u16 = 2;
const Z_RESCAN: u16 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    List,
    Sonic,
    Connecting,
    Connected,
    Failed,
    /// A saved network that does not connect: the station keeps trying.
    Retrying,
    /// The stored password was refused repeatedly.
    Rejected,
}

pub(crate) struct Wifi {
    mode: Mode,
    nets: Vec<WifiNet>,
    scanning: bool,
    scanned: bool,
    list: List,
    /// Network being set up.
    ssid: String,
    qr: Option<Qr>,
    phase: SonicPhase,
    meter: Meter,
    reason: WifiFail,
    /// Options for a saved network (index into `nets`).
    saved: Option<(usize, Dialog)>,
}

impl Default for Wifi {
    fn default() -> Self {
        Self {
            mode: Mode::List,
            nets: Vec::new(),
            scanning: false,
            scanned: false,
            list: List::default(),
            ssid: String::new(),
            qr: None,
            phase: SonicPhase::Waiting,
            meter: Meter::default(),
            reason: WifiFail::Other,
            saved: None,
        }
    }
}

/// Geometry of the password-by-sound page.
struct SonicParts {
    card: Rect,
    /// Text column / block.
    info: Rect,
    wide: bool,
}

impl Wifi {
    /// Called when the screen becomes visible.
    pub fn enter(&mut self) -> Option<Action> {
        self.mode = Mode::List;
        self.saved = None;
        self.scanning = true;
        Some(Action::WifiScan)
    }

    pub fn update(&mut self, m: WifiModel, env: &Env, d: &mut Dirty) {
        d.add(env.lay.full);
        match m {
            WifiModel::Scanning => self.scanning = true,
            WifiModel::Networks(mut nets) => {
                nets.truncate(MAX_LIST_ITEMS);
                self.nets = nets;
                self.scanning = false;
                self.scanned = true;
                self.saved = None;
                if self.mode == Mode::Connected {
                    self.mode = Mode::List;
                }
            }
            WifiModel::Connecting { ssid } => {
                self.ssid = ssid;
                self.mode = Mode::Connecting;
            }
            WifiModel::Connected { ssid } => {
                self.ssid = ssid;
                self.mode = Mode::Connected;
            }
            WifiModel::Failed { ssid, reason } => {
                self.ssid = ssid;
                self.reason = reason;
                self.mode = Mode::Failed;
            }
            WifiModel::Retrying { ssid, reason } => {
                self.ssid = ssid;
                // (one refusal is no verdict on a stored password: not called "wrong" here)
                self.reason = match reason {
                    WifiFail::WrongPassword => WifiFail::Other,
                    r => r,
                };
                self.mode = Mode::Retrying;
            }
            WifiModel::Rejected { ssid } => {
                self.ssid = ssid;
                self.mode = Mode::Rejected;
            }
        }
    }

    pub fn sonic(&mut self, m: SonicModel, env: &Env, d: &mut Dirty) {
        if self.mode != Mode::Sonic {
            return;
        }
        match m {
            SonicModel::Invite { url, qr } => {
                let side = self.sonic_box(env);
                self.qr = qr.or_else(|| Qr::encode(&url, side));
                self.phase = SonicPhase::Waiting;
                self.meter.clear();
                d.add(env.lay.body());
            }
            SonicModel::Phase(p) => {
                if p != self.phase {
                    self.phase = p;
                    d.add(self.sonic_parts(env).info);
                }
            }
        }
    }

    pub fn level(&mut self, mic: u8, env: &Env, d: &mut Dirty) {
        if self.mode == Mode::Sonic && self.qr.is_some() {
            self.meter.push(mic);
            if !matches!(self.phase, SonicPhase::Receiving(_)) {
                d.add(self.meter_rect(env));
            }
        }
    }

    fn start(&mut self, i: usize) -> Out {
        let Some(net) = self.nets.get(i) else {
            return Out::NONE;
        };
        self.ssid = net.ssid.clone();
        if net.secured && !net.saved {
            self.begin_sonic()
        } else {
            self.mode = Mode::Connecting;
            Out::act(Action::WifiConnect {
                ssid: self.ssid.clone(),
            })
        }
    }

    fn begin_sonic(&mut self) -> Out {
        self.mode = Mode::Sonic;
        self.qr = None;
        self.phase = SonicPhase::Waiting;
        self.meter.clear();
        Out::act(Action::WifiPasswordBySound {
            ssid: self.ssid.clone(),
        })
    }

    fn area(&self, env: &Env) -> Rect {
        env.lay.body()
    }

    /// Side of the square available to the QR code.
    fn sonic_box(&self, env: &Env) -> i32 {
        sonic_box(&env.lay)
    }

    fn sonic_parts(&self, env: &Env) -> SonicParts {
        let a = env.lay.body();
        let side = match &self.qr {
            Some(q) => q.fit(self.sonic_box(env)).side,
            None => self.sonic_box(env).min(160),
        };
        if env.lay.wide(a) {
            let card = Rect::new(a.x + M, a.y + (a.h - side) / 2, side, side);
            let x = card.right() + 10;
            SonicParts {
                card,
                info: Rect::new(x, card.y, a.right() - M - x, side),
                wide: true,
            }
        } else {
            let rest = a.h - side;
            let top = a.y + if rest > 60 { M.min(rest - 52) } else { 0 };
            let card = Rect::new(a.cx() - side / 2, top, side, side);
            SonicParts {
                card,
                info: Rect::new(
                    a.x + M,
                    card.bottom() + 2,
                    a.w - 2 * M,
                    a.bottom() - card.bottom() - 2,
                ),
                wide: false,
            }
        }
    }

    /// Where the level meter / progress bar sits.
    fn meter_rect(&self, env: &Env) -> Rect {
        let p = self.sonic_parts(env);
        if p.wide {
            Rect::new(p.info.x, p.info.bottom() - 76, p.info.w, 28)
        } else {
            Rect::new(p.info.x, p.info.y + 2, 52, 24.min(p.info.h - 4))
        }
    }

    fn fail_text(&self, env: &Env) -> &'static str {
        match self.reason {
            WifiFail::WrongPassword => env.t.wifi_fail_password,
            WifiFail::NotFound => env.t.wifi_fail_not_found,
            WifiFail::Timeout => env.t.wifi_fail_timeout,
            WifiFail::NoAddress => env.t.wifi_fail_no_ip,
            WifiFail::Other => env.t.wifi_fail_other,
        }
    }

    fn draw_sonic(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        let t = env.t;
        c.fill(env.lay.body(), th.bg);
        let p = self.sonic_parts(env);
        match &self.qr {
            Some(q) => q.draw(c, p.card),
            None => {
                c.round_frame(p.card, 6, 1, th.text_faint, th.bg);
                spinner(c, p.card.cx(), p.card.cy(), env, th.bg);
            }
        }
        let (state, tint) = match (&self.qr, self.phase) {
            (None, _) => (t.sonic_preparing, th.text_dim),
            (_, SonicPhase::Waiting) => (t.sonic_waiting, th.text_dim),
            (_, SonicPhase::Hearing) => (t.sonic_hearing, th.accent),
            (_, SonicPhase::Receiving(_)) => (t.sonic_receiving, th.accent),
            (_, SonicPhase::Failed) => (t.sonic_failed, th.danger),
            (_, SonicPhase::Done) => (t.sonic_done, th.ok),
        };
        let mut line: Buf<64> = Buf::new();
        let _ = match self.phase {
            SonicPhase::Receiving(pct) if self.qr.is_some() => {
                write!(line, "{state} {}\u{a0}%", pct.min(100))
            }
            _ => write!(line, "{state}"),
        };
        let mr = self.meter_rect(env);
        if self.qr.is_some() {
            match self.phase {
                SonicPhase::Receiving(pct) => {
                    c.fill(mr, th.bg);
                    progress(
                        c,
                        Rect::new(mr.x, mr.cy() - 3, mr.w, 6),
                        Some(pct),
                        env,
                        th.bg,
                    );
                }
                SonicPhase::Done => {
                    c.fill(mr, th.bg);
                    icon(c, mr.x, mr.cy() - 12, 24, Icon::CheckCircle, th.ok, th.bg);
                }
                _ => self.meter.draw(
                    c,
                    mr,
                    if self.phase == SonicPhase::Hearing {
                        th.accent
                    } else {
                        th.text_dim
                    },
                    th.bg,
                ),
            }
        }
        if p.wide {
            draw_para(
                c,
                p.info.x,
                mr.bottom() + 8,
                p.info.w,
                &Para::plain(line.as_str(), &BOLD).lines(2),
                &Colors::on(th, tint, th.bg),
            );
            let room = (mr.y - 8 - p.info.y) / SMALL.line_height();
            if room >= 2 {
                draw_para(
                    c,
                    p.info.x,
                    p.info.y,
                    p.info.w,
                    &Para::plain(t.sonic_howto, &SMALL).lines(room as u16),
                    &Colors::on(th, th.text_dim, th.bg),
                );
            }
        } else {
            let tx = mr.right() + 8;
            label(
                c,
                Rect::new(tx, mr.y, p.info.right() - tx, mr.h),
                line.as_str(),
                &BOLD,
                tint,
                th.bg,
                Align::Left,
            );
            let room = (p.info.bottom() - mr.bottom() - 4) / SMALL.line_height();
            if room >= 2 {
                draw_para(
                    c,
                    p.info.x,
                    mr.bottom() + 4,
                    p.info.w,
                    &Para::plain(t.sonic_howto, &SMALL).lines(room.min(4) as u16),
                    &Colors::on(th, th.text_dim, th.bg),
                );
            }
        }
    }

    /// The labels of the two buttons under a failed connection.
    fn state_labels(&self, env: &Env) -> [&'static str; 2] {
        let t = env.t;
        match self.mode {
            Mode::Retrying => [t.wifi_retry_now, t.wifi_other],
            Mode::Rejected => [t.wifi_try_again, t.wifi_enter_password],
            _ => [t.retry, t.wifi_other],
        }
    }

    /// The `n` buttons under the state placard, and the room above them.
    fn state_rects(&self, a: Rect, env: &Env, n: usize) -> (Rect, [Rect; 3]) {
        if n == 2 {
            button_row_fit(a, &self.state_labels(env), &env.lay)
        } else {
            button_row(a, n, &env.lay)
        }
    }

    fn state_placard<'a>(&'a self, env: &Env) -> (Placard<'a>, usize) {
        let th = env.th;
        match self.mode {
            Mode::Connecting => (
                Placard {
                    icon: None,
                    spinner: true,
                    title: &self.ssid,
                    text: env.t.wifi_connecting,
                },
                0,
            ),
            Mode::Connected => (
                Placard {
                    icon: Some((Icon::CheckCircle, th.ok)),
                    spinner: false,
                    title: &self.ssid,
                    text: env.t.wifi_connected,
                },
                0,
            ),
            Mode::Retrying => (
                Placard {
                    icon: Some((Icon::WifiOff, th.text_faint)),
                    spinner: false,
                    title: env.t.wifi_retrying,
                    text: self.fail_text(env),
                },
                2,
            ),
            Mode::Rejected => (
                Placard {
                    icon: Some((Icon::Error, th.danger)),
                    spinner: false,
                    title: env.t.wifi_failed,
                    text: env.t.wifi_rejected,
                },
                2,
            ),
            _ => (
                Placard {
                    icon: Some((Icon::Error, th.danger)),
                    spinner: false,
                    title: env.t.wifi_failed,
                    text: self.fail_text(env),
                },
                2,
            ),
        }
    }
}

impl Screen for Wifi {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        let t = env.t;
        if let Some((_, dlg)) = &self.saved {
            return Chrome {
                keys: dlg.keys(),
                back: true,
                ..Chrome::titled(t.wifi)
            };
        }
        match self.mode {
            Mode::List => Chrome {
                keys: [("", Z_BACK), ("", Z_RESCAN), ("", 0)],
                ..Chrome::titled(t.wifi)
            },
            Mode::Sonic => Chrome {
                back: true,
                keys: [("", Z_BACK), ("", 0), ("", 0)],
                ..Chrome::titled(&self.ssid)
            },
            Mode::Connecting => Chrome {
                back: true,
                keys: [("", Z_BACK), ("", 0), ("", 0)],
                ..Chrome::titled(t.wifi)
            },
            Mode::Connected => Chrome::titled(t.wifi),
            Mode::Failed | Mode::Retrying | Mode::Rejected => Chrome {
                back: true,
                keys: [("", Z_RETRY), ("", 0), ("", Z_OTHER)],
                ..Chrome::titled(&self.ssid)
            },
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        let a = self.area(env);
        if let Some((_, dlg)) = &self.saved {
            dlg.zones(a, env, z);
            return;
        }
        match self.mode {
            Mode::List => {
                if self.nets.is_empty() {
                    if self.scanned && !self.scanning {
                        let (_, r) = button_row(a, 1, &env.lay);
                        z.add(Z_RESCAN, r[0]);
                    }
                } else {
                    self.list.zones(a, self.nets.len(), env.lay.row_h(), z);
                }
            }
            Mode::Failed | Mode::Retrying | Mode::Rejected => {
                let (_, r) = self.state_rects(a, env, 2);
                z.add(Z_RETRY, r[0]);
                z.add(Z_OTHER, r[1]);
            }
            _ => {}
        }
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        d.add(env.lay.full);
        if let Some((i, _)) = self.saved.take() {
            let ssid = self.nets.get(i).map(|n| n.ssid.clone()).unwrap_or_default();
            return match id - Z_DIALOG {
                0 => Out::act(Action::WifiForget { ssid }),
                2 => {
                    self.ssid = ssid.clone();
                    self.mode = Mode::Connecting;
                    Out::act(Action::WifiConnect { ssid })
                }
                _ => Out::HANDLED,
            };
        }
        match id {
            Z_RESCAN => {
                self.scanning = true;
                Out::act(Action::WifiScan)
            }
            Z_RETRY => {
                // (a stored password is tried again; only a new network asks for one)
                if self.mode == Mode::Failed && self.reason == WifiFail::WrongPassword {
                    self.begin_sonic()
                } else {
                    self.mode = Mode::Connecting;
                    Out::act(Action::WifiConnect {
                        ssid: self.ssid.clone(),
                    })
                }
            }
            Z_OTHER if self.mode == Mode::Rejected => self.begin_sonic(),
            Z_OTHER => {
                self.mode = Mode::List;
                self.scanning = true;
                Out::act(Action::WifiScan)
            }
            id if id >= Z_ROW => {
                let i = (id - Z_ROW) as usize;
                match self.nets.get(i) {
                    Some(net) if net.saved => {
                        self.saved = Some((
                            i,
                            Dialog {
                                icon: Some(Icon::Wifi),
                                title: net.ssid.clone(),
                                text: String::from(env.t.wifi_saved_q),
                                buttons: [
                                    Some((env.t.wifi_forget, Tone::Secondary)),
                                    Some((env.t.cancel, Tone::Secondary)),
                                    Some((env.t.yes, Tone::Primary)),
                                ],
                            },
                        ));
                        Out::HANDLED
                    }
                    Some(_) => self.start(i),
                    None => Out::NONE,
                }
            }
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        match *inp {
            Inp::Back => {
                d.add(env.lay.full);
                if self.saved.take().is_some() {
                    return Out::HANDLED;
                }
                match self.mode {
                    Mode::Sonic | Mode::Connecting => {
                        self.mode = Mode::List;
                        Out::act(Action::WifiCancel)
                    }
                    Mode::Failed | Mode::Retrying | Mode::Rejected => {
                        self.mode = Mode::List;
                        Out::HANDLED
                    }
                    _ => Out::nav(Nav::Back),
                }
            }
            Inp::Tick => {
                let a = self.area(env);
                match self.mode {
                    Mode::List if self.saved.is_none() => {
                        if self.nets.is_empty() {
                            if self.scanning && env.stepped(SPIN_MS) {
                                let p = Placard {
                                    icon: None,
                                    spinner: true,
                                    title: env.t.wifi_scanning,
                                    text: "",
                                };
                                d.add(placard_spinner(a, &p));
                            }
                        } else {
                            if self.scanning && env.stepped(40) {
                                d.add(Rect::new(a.x, a.y, a.w, 3));
                            }
                            self.list
                                .input(inp, a, self.nets.len(), env.lay.row_h(), true, env, d);
                        }
                    }
                    Mode::Sonic if self.qr.is_none() && env.stepped(SPIN_MS) => {
                        let p = self.sonic_parts(env);
                        d.add(spinner_rect(p.card.cx(), p.card.cy()));
                    }
                    Mode::Connecting if env.stepped(SPIN_MS) => {
                        let (p, n) = self.state_placard(env);
                        let (content, _) = self.state_rects(a, env, n);
                        d.add(placard_spinner(content, &p));
                    }
                    _ => {}
                }
                Out::NONE
            }
            Inp::Touch { .. }
                if self.mode == Mode::List && self.saved.is_none() && !self.nets.is_empty() =>
            {
                let a = self.area(env);
                match self
                    .list
                    .input(inp, a, self.nets.len(), env.lay.row_h(), true, env, d)
                {
                    ListEv::Tap(i, _) => self.activate(Z_ROW + i as u16, env, d),
                    ListEv::Refresh => self.activate(Z_RESCAN, env, d),
                    ListEv::None => Out::HANDLED,
                }
            }
            _ => Out::NONE,
        }
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        let t = env.t;
        let a = self.area(env);
        if let Some((_, dlg)) = &self.saved {
            dlg.draw(c, a, env);
            return;
        }
        match self.mode {
            Mode::Sonic => self.draw_sonic(c, env),
            Mode::List => {
                c.fill(a, th.bg);
                if self.nets.is_empty() {
                    if self.scanning || !self.scanned {
                        placard(
                            c,
                            a,
                            &Placard {
                                icon: None,
                                spinner: true,
                                title: t.wifi_scanning,
                                text: "",
                            },
                            env,
                        );
                    } else {
                        let (content, r) = button_row(a, 1, &env.lay);
                        placard(
                            c,
                            content,
                            &Placard {
                                icon: Some((Icon::WifiOff, th.text_faint)),
                                spinner: false,
                                title: t.wifi_none,
                                text: t.wifi_none_hint,
                            },
                            env,
                        );
                        button(
                            c,
                            r[0],
                            t.refresh,
                            Some(Icon::Refresh),
                            Tone::Secondary,
                            env.held(Z_RESCAN),
                            th.bg,
                        );
                    }
                    return;
                }
                self.list.draw(
                    c,
                    a,
                    self.nets.len(),
                    env.lay.row_h(),
                    env,
                    |c, i, r, held| {
                        let n = &self.nets[i];
                        let mut rw = Row::new(&n.ssid);
                        rw.lead = Lead::Bars(n.bars);
                        if n.connected {
                            rw.sub = t.wifi_connected;
                            rw.sub_tint = Some(c.th.accent);
                            rw.trail = Some((Icon::Check, c.th.accent));
                        } else if n.saved {
                            rw.sub = t.wifi_saved;
                            rw.trail = n.secured.then_some((Icon::Lock, c.th.text_faint));
                        } else if n.secured {
                            rw.trail = Some((Icon::Lock, c.th.text_faint));
                        } else {
                            rw.sub = t.wifi_open;
                        }
                        crate::widgets::row(c, r, &rw, held);
                    },
                );
                if self.scanning {
                    progress(c, Rect::new(a.x, a.y, a.w, 3), None, env, th.bg);
                }
            }
            _ => {
                c.fill(a, th.bg);
                let (p, n) = self.state_placard(env);
                let (content, r) = self.state_rects(a, env, n);
                placard(c, content, &p, env);
                if n == 2 {
                    let [first, second] = self.state_labels(env);
                    button(
                        c,
                        r[0],
                        first,
                        None,
                        Tone::Primary,
                        env.held(Z_RETRY),
                        th.bg,
                    );
                    button(
                        c,
                        r[1],
                        second,
                        None,
                        Tone::Secondary,
                        env.held(Z_OTHER),
                        th.bg,
                    );
                }
            }
        }
    }

    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        match self.mode {
            Mode::List if self.scanning => Some(40),
            Mode::List if self.list.animating() => Some(25),
            Mode::Sonic if self.qr.is_none() => Some(SPIN_MS),
            Mode::Connecting => Some(SPIN_MS),
            _ => None,
        }
    }
}

/// Side of the square the sound receiver's screen has for its QR code.
fn sonic_box(lay: &crate::layout::Lay) -> i32 {
    let a = lay.body();
    if lay.wide(a) {
        (a.h - M).min(a.w - 108)
    } else {
        // The lines that explain the code get their room where the code keeps 4 px modules
        // (a version 6 code, 41 modules, with the narrow quiet zone: 180 px).
        let full = (a.w - 2 * M).min(a.h - 30);
        let roomy = (a.w - 2 * M).min(a.h - lay.qr_text_room());
        if roomy >= full.min(180) {
            roomy
        } else {
            full
        }
    }
}

/// The QR code of the password page as the sound receiver's screen will show it on a screen
/// like `d`: for [`SonicModel::Invite`], encoded where it does not hold up the UI's task.
pub fn sonic_qr(url: &str, d: &uimodel::ScreenDesc) -> Option<Qr> {
    Qr::encode(url, sonic_box(&crate::layout::Lay::new(d)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Lay;
    use alloc::format;
    use alloc::string::String;
    use uimodel::ScreenDesc;

    #[test]
    fn sonic_qr_has_4px_modules_on_the_core2_up_to_a_32_byte_ssid() {
        // the page's address with the protocol version, the key, an SSID of up to 32 ASCII bytes
        let base = "https://wifi.microstation.ai/?v=2#gmxsFUqCud3pCLEWVH-LxkTkQvvK6NbNDbDz2ZPSHUc";
        let side = sonic_box(&Lay::new(&ScreenDesc::CORE2_V13));
        for ssid in [String::new(), "ExampleNet-2".into(), "A".repeat(32)] {
            let url = format!("{base}{ssid}");
            let qr = sonic_qr(&url, &ScreenDesc::CORE2_V13).expect("a code");
            assert!(qr.fit(side).scale >= 4, "{url}: {:?}", qr.fit(side));
        }
    }
}
