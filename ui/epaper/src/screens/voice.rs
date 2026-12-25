//! The call (§4.9) and push-to-talk (§4.8). Both are eager screens: a key acts at its
//! key-down, so the hints name single presses.

use alloc::format;
use alloc::string::String;

use uikit::canvas::Canvas;
use uikit::font::{BODY, BOLD, SMALL};
use uikit::icons::{self, Icon};
use uikit::text::{self, Align, Para};
use uimodel::{CallEnd, CallPhase, Key, Rect, TalkFail, TalkModel as Talk};

use crate::kit::{self, Hint, Right, INK, M, PAPER};
use crate::{Glass, Paper};

/// Lines of the bot's words a call shows.
const CAPTION_LINES: usize = 4;

/// The call screen by phase.
pub fn call(c: &mut Canvas<'_>, p: &Paper) {
    let g = p.glass;
    let d = &p.data;
    let Some(call) = &d.call else { return };
    let mins = format!("{} min", call.minutes);
    let right = match call.model.phase {
        CallPhase::Connecting | CallPhase::Ended(_) => Right::Time,
        _ => Right::Text(&mins),
    };
    kit::status_bar(g, c, d, &call.name, right);
    let (ic, title, sub) = match call.model.phase {
        CallPhase::Connecting => {
            kit::state(g, c, g.content(), Some(Icon::Call), "Calling…", "");
            kit::hint_bar(g, c, d, Hint::Double("Cancel"), Hint::None);
            return;
        }
        CallPhase::Ended(why) => {
            let reason = match why {
                CallEnd::Normal => "",
                CallEnd::ByBot => "The bot hung up.",
                CallEnd::Refused => "The bot could not take the call.",
                CallEnd::Lost => "The connection was lost.",
                CallEnd::Limit => "The call reached its time limit.",
            };
            let t = if call.minutes > 0 {
                format!("Call ended · {} min", call.minutes)
            } else {
                String::from("Call ended")
            };
            kit::state(g, c, g.content(), Some(Icon::Call), &t, reason);
            kit::hint_bar(g, c, d, Hint::Single("Back"), Hint::Single("Back"));
            return;
        }
        CallPhase::Listening if call.interrupted => {
            (Icon::Mic, "Listening", "Interrupted. Your turn")
        }
        CallPhase::Listening => (Icon::Mic, "Listening", "Your turn: just talk"),
        CallPhase::Thinking => (Icon::Hourglass, "Thinking…", "Press to drop the answer"),
        CallPhase::Speaking => (Icon::Speaker, "Speaking", "Talk or press to interrupt"),
    };
    header(g, c, ic, title, sub);
    if let Some(cap) = &call.caption {
        let mut s = cap.text.clone();
        if call.interrupted {
            s.push('…');
        }
        caption(g, c, &s);
    }
    let lower = match call.model.phase {
        CallPhase::Thinking | CallPhase::Speaking => Hint::Single("Interrupt"),
        _ => Hint::None,
    };
    kit::hint_bar(g, c, d, Hint::Double("Hang up"), lower);
}

/// The big state glyph with a state word and a short line beside it.
fn header(g: Glass, c: &mut Canvas<'_>, ic: Icon, title: &str, sub: &str) {
    if g.bar() {
        // one row: a small glyph, the state word, the line on the right
        icons::icon(c, M, g.content().y + 3, 24, ic, INK, PAPER);
        let x = M + 30;
        let tw = uikit::text::measure(&BOLD, title);
        kit::line(c, Rect::new(x, g.content().y + 2, tw + 1, 22), title, &BOLD, Align::Left);
        let sx = x + tw + 12;
        kit::line(c, Rect::new(sx, g.content().y + 4, g.w - M - sx, 20), sub, &SMALL, Align::Right);
        return;
    }
    icons::icon(c, M, g.content().y + 6, 48, ic, INK, PAPER);
    let x = M + 56;
    kit::line(
        c,
        Rect::new(x, g.content().y + 8, g.w - x - M, 22),
        title,
        &BOLD,
        Align::Left,
    );
    kit::para(
        c,
        Rect::new(x, g.content().y + 30, g.w - x - M, 32),
        sub,
        &SMALL,
        2,
        Align::Left,
    );
}

/// The last lines of the bot's words, set off by a bar on the left.
fn caption(g: Glass, c: &mut Canvas<'_>, s: &str) {
    let x = M + 10;
    let w = g.w - x - M;
    // (under a bar's one-row header the lines that fit; more on a taller glass)
    let n = if g.bar() {
        ((g.hint().y - 4 - g.content().y - 30) / BODY.line_height()) as usize
    } else {
        CAPTION_LINES + ((g.h - 200).max(0) / BODY.line_height()) as usize
    };
    let lines = text::wrap(&Para::plain(s, &BODY), w);
    let shown = &lines[lines.len().saturating_sub(n)..];
    let lh = BODY.line_height();
    let top = g.hint().y - 4 - n as i32 * lh;
    c.fill(Rect::new(M, top + 2, 3, shown.len() as i32 * lh - 4), INK);
    for (i, l) in shown.iter().enumerate() {
        text::draw_str(c, &BODY, x, top + i as i32 * lh, l, INK, PAPER);
    }
}

/// Push-to-talk, over Home.
pub fn talk(c: &mut Canvas<'_>, p: &Paper) {
    let g = p.glass;
    let d = &p.data;
    let Some(t) = &d.talk else { return };
    kit::status_bar(g, c, d, "Grok", Right::Time);
    match t {
        Talk::Recording => {
            let text = format!("Speak, then let go of {}", p.keys.of(Key::A));
            kit::state(g, c, g.content(), Some(Icon::Mic), "Listening…", &text);
            kit::hint_bar(g, c, d, Hint::Plain("Let go: send"), Hint::Single("Cancel"));
        }
        Talk::Recognising => {
            kit::state(g, c, g.content(), Some(Icon::Hearing), "Recognising…", "");
            kit::hint_bar(g, c, d, Hint::None, Hint::Single("Cancel"));
        }
        Talk::Thinking { heard } => {
            let h = you(g, c, heard, 3, false);
            let y = g.content().y + h + 12;
            c.fill(Rect::new(M, y - 6, g.w - 2 * M, 1), INK);
            icons::icon(c, M, y + 2, 24, Icon::Hourglass, INK, PAPER);
            kit::line(
                c,
                Rect::new(M + 30, y + 4, g.w - 2 * M - 30, 20),
                "Grok is thinking…",
                &BOLD,
                Align::Left,
            );
            kit::hint_bar(g, c, d, Hint::Hold("Talk"), Hint::Single("Close"));
        }
        Talk::Answering { heard, reply } | Talk::Answered { heard, reply } => {
            let speaking = matches!(t, Talk::Answering { .. });
            let h = you(g, c, heard, 1, speaking);
            let y = g.content().y + h + 8;
            c.fill(Rect::new(M, y - 4, g.w - 2 * M, 1), INK);
            let w = g.w - 2 * M;
            let room = ((g.hint().y - 2 - y) / BODY.line_height()) as u16;
            let m = text::measure_para(&Para::markdown(reply).lines(room), w);
            if m.truncated {
                let r = Rect::new(M, y, w, (room as i32 - 1) * BODY.line_height());
                let old = c.push_clip(r);
                let p = Para::markdown(reply).lines(room - 1);
                text::draw_para(c, M, y, w, &p, &text::Colors::on(c.th, INK, PAPER));
                c.set_clip(old);
                let ly = r.bottom() + 2;
                kit::line(
                    c,
                    Rect::new(M, ly, w, 16),
                    "More in Messages ›",
                    &SMALL,
                    Align::Right,
                );
            } else {
                let p = Para::markdown(reply);
                text::draw_para(c, M, y, w, &p, &text::Colors::on(c.th, INK, PAPER));
            }
            let lower = if speaking {
                Hint::Single("Stop")
            } else {
                Hint::Single("Close")
            };
            kit::hint_bar(g, c, d, Hint::Hold("Talk"), lower);
        }
        Talk::Failed(why) => {
            let (ic, s) = match why {
                TalkFail::NoSpeech => (Icon::MicOff, "Didn't catch that"),
                TalkFail::Offline => (Icon::CloudOff, "No connection"),
            };
            kit::state(g, c, g.content(), Some(ic), s, "");
            kit::hint_bar(g, c, d, Hint::Hold("Talk"), Hint::Single("Close"));
        }
    }
}

/// "You: …" at the top of the content, `lines` at most, with the speaker glyph while the
/// answer is spoken. Returns its height.
fn you(g: Glass, c: &mut Canvas<'_>, heard: &str, lines: u16, speaker: bool) -> i32 {
    let s = format!("**You:** {heard}");
    let x = if speaker { M + 22 } else { M };
    let w = g.w - x - M;
    if speaker {
        icons::icon(c, M, g.content().y + 4, 16, Icon::Speaker, INK, PAPER);
    }
    let mut p = Para::markdown(&s).lines(lines);
    if lines == 1 {
        p.fonts = text::Fonts::SMALL;
    }
    let m = text::draw_para(
        c,
        x,
        g.content().y + 4,
        w,
        &p,
        &text::Colors::on(c.th, INK, PAPER),
    );
    m.h + 4
}
