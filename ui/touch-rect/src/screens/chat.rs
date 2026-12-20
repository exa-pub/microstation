//! Chat view: transcript bubbles, streaming reply, dictation sheet.

use alloc::string::String;
use alloc::vec::Vec;

use uikit::avatar::{self, Face, Portrait};
use uikit::canvas::Canvas;
use uikit::color::Color;
use uikit::font::{BODY, LABEL, MEDIUM, SMALL, TITLE};
use uikit::geom::{Dirty, Rect};
use uikit::icons::{icon, Icon};
use uikit::text::{
    draw_para, draw_para_marked, label, measure, measure_marks, measure_para, Align, Colors, Mark,
    Para,
};
use uikit::util::{clock, truncate};
use uimodel::{
    Action, BotActivity, ChatRow, ChatUpdate, DictationFail, DictationModel, Key, LoadFail, Route,
    RowKind, TouchPhase, MAX_CHAT_ROWS, MAX_ROW_BYTES,
};

use crate::layout::{columns, M};
use crate::widgets::{
    button, placard, placard_spinner, spinner, spinner_rect, Chrome, Env, Inp, Meter, Nav, Out,
    Placard, Scroll, ScrollEv, Tone, Zones, SPIN_MS, Z_BACK,
};

use super::{load_fail_text, Screen};

const Z_DICTATE: u16 = 1;
const Z_CALL: u16 = 2;
const Z_CANCEL: u16 = 5;
const Z_REDO: u16 = 6;
const Z_SEND: u16 = 7;
const Z_STOP: u16 = 8;
const Z_THREADS: u16 = 9;

/// Holding the dictate button longer than this makes it push-to-talk
/// (release stops); a shorter tap latches recording until "Done".
const HOLD_MS: u32 = 350;

// Bubble geometry after the app: padding 7 × 12, radius 18 with a 6 px
// corner where a speaker's bubbles meet and at the speaker's bottom
// corner; 4 px between bubbles of one speaker, more between speakers.
const PAD_X: i32 = 12;
const PAD_Y: i32 = 7;
const RADIUS: i32 = 18;
const RADIUS_SMALL: i32 = 6;
const GAP_SAME: i32 = 4;
const GAP_OTHER: i32 = 10;
const EDGE: i32 = 6;
const Z_NEWMSG: u16 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Dict {
    Idle,
    /// Recording since `t0`; `hold` while the finger/key that started it is
    /// still down.
    Recording {
        t0: u32,
        hold: bool,
    },
    Recognising,
    Result(String),
    Failed(DictationFail),
}

pub(crate) struct Chat {
    pub bot: u32,
    pub session: u32,
    title: String,
    /// The bot this chat is with.
    pub who: Portrait,
    rows: Vec<ChatRow>,
    /// Each row as laid out (one per row, in the same order).
    laid: Vec<Laid>,
    /// Text width the rows were laid out for.
    sized_for: i32,
    more_older: bool,
    more_newer: bool,
    /// Draw tool rows (debug switch; the app never shows them).
    pub show_tools: bool,
    /// Rows that arrived while the view was scrolled up.
    unseen: u16,
    /// The bot has more sessions than this one: offer the threads list.
    pub threads: bool,
    /// The station has answered (rows or a failure) since the chat was begun.
    pub opened: bool,
    asked_older: bool,
    asked_newer: bool,
    loading: bool,
    fail: Option<LoadFail>,
    preview: Option<String>,
    preview_laid: Laid,
    activity: BotActivity,
    scroll: Scroll,
    dict: Dict,
    meter: Meter,
}

impl Default for Chat {
    fn default() -> Self {
        Self {
            bot: 0,
            session: 0,
            title: String::new(),
            who: Portrait::default(),
            rows: Vec::new(),
            laid: Vec::new(),
            sized_for: 0,
            more_older: false,
            more_newer: false,
            show_tools: false,
            unseen: 0,
            threads: false,
            opened: false,
            asked_older: false,
            asked_newer: false,
            loading: true,
            fail: None,
            preview: None,
            preview_laid: Laid::default(),
            activity: BotActivity::Idle,
            scroll: Scroll::default(),
            dict: Dict::Idle,
            meter: Meter::default(),
        }
    }
}

/// A row as laid out: the size of its content (the text of a bubble, the whole box
/// otherwise) and, for a long text, the [`Mark`]s that let a frame lay out only its lines in
/// view. Known by the row's id and a hash of its kind and text, so that a row sent again
/// unchanged is not laid out again.
#[derive(Default)]
struct Laid {
    id: u32,
    key: u64,
    size: (i32, i32),
    marks: Vec<Mark>,
}

/// FNV-1a of a row's kind and text (a fraction of what laying it out costs).
fn row_key(r: &ChatRow) -> u64 {
    [r.kind as u8]
        .iter()
        .chain(r.text.as_bytes())
        .fold(0xcbf2_9ce4_8422_2325, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// One drawable item of the transcript.
#[derive(Clone, Copy)]
enum Item<'a> {
    Row(&'a ChatRow, &'a Laid),
    Preview(&'a str, &'a Laid),
    /// The live status line under the last message.
    Status(&'a BotActivity),
}

/// Whose item it is (bubbles of one speaker stack tightly).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Bot,
    User,
    Mid,
}

/// An item placed in the transcript: top (from the content's top), height,
/// and whether it stacks on an item of the same speaker.
#[derive(Clone, Copy)]
struct Placed<'a> {
    it: Item<'a>,
    y: i32,
    h: i32,
    stacked: bool,
    /// The next item is of the same speaker.
    followed: bool,
}

impl Chat {
    /// Prepare for a chat that is being opened (title known, rows pending).
    pub fn begin(&mut self, bot: u32, session: u32, title: String) {
        *self = Self {
            bot,
            session,
            title,
            ..Self::default()
        };
    }

    fn text_w(env: &Env) -> i32 {
        let w = env.lay.body().w;
        w - 2 * M - 2 * PAD_X - (w / 8).min(40)
    }

    /// A row laid out at text width `w`: bubbles (text size and marks), the whole box
    /// otherwise.
    fn lay_row(r: &ChatRow, w: i32) -> Laid {
        let text = |p: &Para<'_>| {
            let (m, marks) = measure_marks(p, w);
            ((m.w, m.h), marks)
        };
        let (size, marks) = match r.kind {
            RowKind::User => text(&Para::plain(&r.text, &BODY)),
            RowKind::Bot => text(&Para::markdown(&r.text)),
            _ => (Self::size_box(r, w), Vec::new()),
        };
        Laid {
            id: r.id,
            key: row_key(r),
            size,
            marks,
        }
    }

    /// `r` as laid out in `known` (taken from there) if it is there unchanged, or laid out.
    fn lay_known(known: &mut Vec<Laid>, r: &ChatRow, w: i32) -> Laid {
        let key = row_key(r);
        match known.iter().position(|l| l.id == r.id && l.key == key) {
            Some(i) => known.swap_remove(i),
            None => Self::lay_row(r, w),
        }
    }

    /// The preview bubble laid out at text width `w`.
    fn lay_preview(p: &str, w: i32) -> Laid {
        let (m, marks) = measure_marks(&Para::markdown(p), w);
        Laid {
            size: (m.w, m.h),
            marks,
            ..Laid::default()
        }
    }

    /// Size of a row that is not a bubble: its whole box.
    fn size_box(r: &ChatRow, w: i32) -> (i32, i32) {
        match r.kind {
            RowKind::User | RowKind::Bot => (0, 0),
            RowKind::Tool => (w, 20),
            RowKind::Notice => {
                let m = measure_para(
                    &Para::plain(&r.text, &SMALL).lines(2).align(Align::Center),
                    w + 2 * PAD_X,
                );
                (w + 2 * PAD_X, m.h + 4)
            }
            RowKind::File | RowKind::UserFile => {
                let (name, note) = file_parts(&r.text);
                let note_w = if note.is_empty() {
                    0
                } else {
                    measure(&SMALL, note) + 10
                };
                let want = 12 + 24 + 8 + measure(&MEDIUM, name) + note_w + 14;
                (want.min(w + 2 * PAD_X), 40)
            }
            RowKind::Call => ((measure(&SMALL, &r.text) + 44).min(w + 2 * PAD_X), 26),
        }
    }

    fn resize_all(&mut self, env: &Env) {
        let w = Self::text_w(env);
        self.sized_for = w;
        self.laid = self.rows.iter().map(|r| Self::lay_row(r, w)).collect();
        if let Some(p) = &self.preview {
            self.preview_laid = Self::lay_preview(p, w);
        }
    }

    fn clamp_row(mut r: ChatRow) -> ChatRow {
        truncate(&mut r.text, MAX_ROW_BYTES);
        r
    }

    fn items(&self) -> impl Iterator<Item = Item<'_>> {
        let show_tools = self.show_tools;
        let rows = self
            .rows
            .iter()
            .zip(self.laid.iter())
            // Tool calls are not part of the transcript unless asked for.
            .filter(move |(r, _)| show_tools || r.kind != RowKind::Tool)
            .map(|(r, l)| Item::Row(r, l));
        let tail = if self.more_newer {
            None
        } else if let Some(p) = &self.preview {
            Some(Item::Preview(p, &self.preview_laid))
        } else if self.activity != BotActivity::Idle {
            Some(Item::Status(&self.activity))
        } else {
            None
        };
        rows.chain(tail)
    }

    fn side(it: &Item<'_>) -> Side {
        match it {
            Item::Row(r, _) => match r.kind {
                RowKind::User | RowKind::UserFile => Side::User,
                RowKind::Bot | RowKind::File => Side::Bot,
                _ => Side::Mid,
            },
            Item::Preview(..) => Side::Bot,
            Item::Status(_) => Side::Mid,
        }
    }

    fn item_h(it: &Item<'_>) -> i32 {
        match it {
            Item::Row(r, l) => match r.kind {
                RowKind::User | RowKind::Bot => l.size.1 + 2 * PAD_Y,
                _ => l.size.1,
            },
            Item::Preview(_, l) => l.size.1 + 2 * PAD_Y,
            Item::Status(_) => 22,
        }
    }

    /// The items with their positions.
    fn flow(&self) -> impl Iterator<Item = Placed<'_>> {
        // Each item with the side of the one after it.
        let next = self
            .items()
            .skip(1)
            .map(|n| Some(Self::side(&n)))
            .chain(core::iter::repeat(None));
        self.items()
            .zip(next)
            .scan((EDGE, None::<Side>), |st, (it, next)| {
                let side = Self::side(&it);
                let followed = side != Side::Mid && next == Some(side);
                let stacked = side != Side::Mid && st.1 == Some(side);
                let gap = match st.1 {
                    None => 0,
                    Some(_) if stacked => GAP_SAME,
                    Some(_) => GAP_OTHER,
                };
                let (y, h) = (st.0 + gap, Self::item_h(&it));
                *st = (y + h, Some(side));
                Some(Placed {
                    it,
                    y,
                    h,
                    stacked,
                    followed,
                })
            })
    }

    fn content_h(&self) -> i32 {
        self.flow().last().map_or(2 * EDGE, |p| p.y + p.h + EDGE)
    }

    /// Screen rectangle of the last item (full width), for repainting just it.
    fn last_item_rect(&self, env: &Env) -> Rect {
        let (view, _) = self.parts(env);
        let slack = (view.h - self.content_h()).max(0);
        match self.flow().last() {
            Some(p) => Rect::new(view.x, view.y + slack + p.y - self.scroll.off, view.w, p.h)
                .intersect(&view),
            None => Rect::EMPTY,
        }
    }

    /// Where the "new messages" pill sits.
    fn pill_rect(&self, env: &Env) -> Rect {
        let (view, _) = self.parts(env);
        let w = (view.w - 2 * M).min(170);
        // Finger-sized where there is room for it.
        let h = if env.lay.button_h() >= 44 { 36 } else { 28 };
        Rect::new(view.cx() - w / 2, view.bottom() - h - 4, w, h)
    }

    /// Scrolling back to the end clears the "new messages" count.
    fn seen_check(&mut self, env: &Env, d: &mut Dirty) {
        if self.unseen > 0 && self.scroll.at_end() {
            self.unseen = 0;
            d.add(self.pill_rect(env));
        }
    }

    /// Transcript viewport and the bottom area (action bar or dictation sheet).
    fn parts(&self, env: &Env) -> (Rect, Rect) {
        let b = env.lay.body();
        let bh = env.lay.button_h();
        let h = match &self.dict {
            Dict::Idle => bh + 8,
            Dict::Result(text) => {
                let lines = measure_para(&Para::plain(text, &BODY).lines(4), b.w - 2 * M - 8)
                    .lines
                    .max(1) as i32;
                (lines * BODY.line_height() + bh + 26).max(bh + 74)
            }
            _ => bh + 74,
        }
        .min(b.h - 20);
        (
            Rect::new(b.x, b.y, b.w, b.h - h),
            Rect::new(b.x, b.bottom() - h, b.w, h),
        )
    }

    fn sync_extent(&mut self, env: &Env) {
        let (view, _) = self.parts(env);
        self.scroll.set_extent(self.content_h(), view.h);
    }

    /// Re-layout after a content change, keeping the view pinned to the end
    /// if it was there.
    fn relayout(&mut self, env: &Env, d: &mut Dirty, pin: bool) {
        self.sync_extent(env);
        if pin {
            self.scroll.jump_to_end();
        }
        d.add(self.parts(env).0);
    }

    pub fn update(&mut self, u: ChatUpdate, env: &Env, d: &mut Dirty) {
        if self.sized_for != Self::text_w(env) {
            self.resize_all(env);
        }
        let w = self.sized_for;
        self.sync_extent(env);
        let pinned = self.scroll.at_end();
        match u {
            ChatUpdate::Open {
                bot,
                session,
                title,
                rows,
                more_older,
            } => {
                let dict = core::mem::replace(&mut self.dict, Dict::Idle);
                // (the rows shown so far, if this is the same chat again: those that come
                // unchanged are not laid out again)
                let mut known = core::mem::take(&mut self.laid);
                self.begin(bot, session, title);
                self.dict = dict;
                self.loading = false;
                self.opened = true;
                self.more_older = more_older;
                let skip = rows.len().saturating_sub(MAX_CHAT_ROWS);
                self.rows = rows.into_iter().skip(skip).map(Self::clamp_row).collect();
                self.sized_for = w;
                self.laid = self
                    .rows
                    .iter()
                    .map(|r| Self::lay_known(&mut known, r, w))
                    .collect();
                self.sync_extent(env);
                self.scroll.jump_to_end();
                d.add(env.lay.full);
            }
            ChatUpdate::Older { rows, more_older } => {
                self.asked_older = false;
                self.more_older = more_older;
                let before = self.content_h();
                // (only the new rows are measured: a window of long replies is a lot of text)
                let mut all: Vec<ChatRow> = rows.into_iter().map(Self::clamp_row).collect();
                let mut laid: Vec<Laid> = all.iter().map(|r| Self::lay_row(r, w)).collect();
                all.append(&mut self.rows);
                laid.append(&mut self.laid);
                if all.len() > MAX_CHAT_ROWS {
                    all.truncate(MAX_CHAT_ROWS);
                    laid.truncate(MAX_CHAT_ROWS);
                    self.more_newer = true;
                }
                self.rows = all;
                self.laid = laid;
                // Keep what the user was looking at in place.
                let grown = self.content_h() - before;
                self.sync_extent(env);
                self.scroll.off = (self.scroll.off + grown.max(0)).min(self.scroll.max);
                d.add(self.parts(env).0);
            }
            ChatUpdate::Newer { rows, more_newer } => {
                self.asked_newer = false;
                self.more_newer = more_newer;
                for r in rows.into_iter().map(Self::clamp_row) {
                    self.laid.push(Self::lay_row(&r, w));
                    self.rows.push(r);
                }
                let mut removed = 0;
                if self.rows.len() > MAX_CHAT_ROWS {
                    let cut = self.rows.len() - MAX_CHAT_ROWS;
                    // Height of what goes: the content with and without it.
                    let with = self.content_h();
                    self.rows.drain(..cut);
                    self.laid.drain(..cut);
                    removed = (with - self.content_h()).max(0);
                    self.more_older = true;
                }
                self.sync_extent(env);
                // Rows dropped at the top shift the content up.
                self.scroll.off = (self.scroll.off - removed).max(0);
                d.add(self.parts(env).0);
            }
            ChatUpdate::Upsert(row) => {
                self.loading = false;
                let row = Self::clamp_row(row);
                if let Some(i) = self.rows.iter().position(|r| r.id == row.id) {
                    if self.laid[i].key != row_key(&row) {
                        self.laid[i] = Self::lay_row(&row, w);
                    }
                    self.rows[i] = row;
                } else if !self.more_newer {
                    if !pinned
                        && !matches!(row.kind, RowKind::User | RowKind::UserFile)
                        && (self.show_tools || row.kind != RowKind::Tool)
                    {
                        self.unseen = self.unseen.saturating_add(1);
                    }
                    self.laid.push(Self::lay_row(&row, w));
                    self.rows.push(row);
                    if self.rows.len() > MAX_CHAT_ROWS {
                        self.rows.remove(0);
                        self.laid.remove(0);
                        self.more_older = true;
                    }
                } else {
                    return;
                }
                self.relayout(env, d, pinned);
            }
            ChatUpdate::Remove(id) => {
                if let Some(i) = self.rows.iter().position(|r| r.id == id) {
                    self.rows.remove(i);
                    self.laid.remove(i);
                    self.relayout(env, d, pinned);
                }
            }
            ChatUpdate::Preview(p) => {
                self.preview = p.map(|mut s| {
                    truncate(&mut s, MAX_ROW_BYTES);
                    s
                });
                let before = (self.content_h(), self.scroll.off, self.preview_laid.size.1);
                self.preview_laid = match &self.preview {
                    Some(p) => Self::lay_preview(p, w),
                    None => Laid::default(),
                };
                let mut scratch = Dirty::new(env.lay.full);
                self.relayout(env, &mut scratch, pinned);
                if self.preview.is_some()
                    && before == (self.content_h(), self.scroll.off, self.preview_laid.size.1)
                {
                    // The streaming bubble grew within its last line: only
                    // the bubble needs repainting.
                    d.add(self.last_item_rect(env));
                } else {
                    d.add(self.parts(env).0);
                }
            }
            ChatUpdate::Activity(a) => {
                if a != self.activity {
                    self.activity = a;
                    self.relayout(env, d, pinned);
                }
            }
            ChatUpdate::Failed(f) => {
                self.opened = true;
                self.loading = false;
                self.fail = Some(f);
                d.add(env.lay.body());
            }
        }
    }

    /// Lay out again after a display option changed.
    pub fn refresh(&mut self, env: &Env, d: &mut Dirty) {
        let pinned = self.scroll.at_end();
        self.relayout(env, d, pinned);
    }

    pub fn dictation(&mut self, m: DictationModel, env: &Env, d: &mut Dirty) {
        let pinned = self.scroll.at_end();
        let new = match m {
            DictationModel::Idle => Dict::Idle,
            DictationModel::Recording => match self.dict {
                Dict::Recording { .. } => return,
                _ => Dict::Recording {
                    t0: env.now,
                    hold: false,
                },
            },
            DictationModel::Recognising => Dict::Recognising,
            DictationModel::Result(mut s) => {
                truncate(&mut s, 1000);
                Dict::Result(s)
            }
            DictationModel::Failed(f) => Dict::Failed(f),
        };
        self.set_dict(new, env, d, pinned);
    }

    fn set_dict(&mut self, new: Dict, env: &Env, d: &mut Dirty, pinned: bool) {
        if new == self.dict {
            return;
        }
        if matches!(new, Dict::Recording { .. }) {
            self.meter.clear();
        }
        self.dict = new;
        self.sync_extent(env);
        if pinned {
            self.scroll.jump_to_end();
        }
        // The header's threads button comes and goes with the sheet.
        d.add(env.lay.full);
    }

    pub fn level(&mut self, mic: u8, env: &Env, d: &mut Dirty) {
        if matches!(self.dict, Dict::Recording { .. }) {
            self.meter.push(mic);
            d.add(self.sheet(env).meter);
        }
    }

    fn start_recording(&mut self, hold: bool, env: &Env, d: &mut Dirty) -> Out {
        let pinned = self.scroll.at_end();
        self.set_dict(Dict::Recording { t0: env.now, hold }, env, d, pinned);
        Out::act(Action::DictateStart)
    }

    fn stop_recording(&mut self, env: &Env, d: &mut Dirty) -> Out {
        let pinned = self.scroll.at_end();
        self.set_dict(Dict::Recognising, env, d, pinned);
        Out::act(Action::DictateStop)
    }

    /// The press that started recording was released.
    fn release(&mut self, env: &Env, d: &mut Dirty) -> Out {
        if let Dict::Recording { t0, hold: true } = self.dict {
            if env.now.wrapping_sub(t0) >= HOLD_MS {
                return self.stop_recording(env, d);
            }
            self.dict = Dict::Recording { t0, hold: false };
            d.add(self.parts(env).1);
        }
        Out::HANDLED
    }

    /// Ask for more rows when the view comes close to either end.
    fn paging(&mut self) -> Option<Action> {
        if self.rows.is_empty() {
            return None;
        }
        if self.more_older && !self.asked_older && self.scroll.off < 60 {
            self.asked_older = true;
            return Some(Action::ChatLoadOlder {
                before: self.rows[0].id,
            });
        }
        if self.more_newer && !self.asked_newer && self.scroll.off > self.scroll.max - 60 {
            self.asked_newer = true;
            return Some(Action::ChatLoadNewer {
                after: self.rows[self.rows.len() - 1].id,
            });
        }
        None
    }

    /// Buttons of the action bar: dictate and call.
    fn bar_buttons(&self, env: &Env) -> [Rect; 2] {
        let (_, bar) = self.parts(env);
        let r = Rect::new(bar.x + M, bar.y + 4, bar.w - 2 * M, bar.h - 8);
        let wd = (r.w - M) * 5 / 8;
        [
            Rect::new(r.x, r.y, wd, r.h),
            Rect::new(r.x + wd + M, r.y, r.w - wd - M, r.h),
        ]
    }

    fn sheet(&self, env: &Env) -> Sheet {
        let (_, s) = self.parts(env);
        let bh = env.lay.button_h();
        let buttons = Rect::new(s.x + M, s.bottom() - bh - M + 2, s.w - 2 * M, bh);
        let top = Rect::new(s.x + M + 4, s.y + 8, s.w - 2 * M - 8, buttons.y - s.y - 14);
        let timer_w = measure(&TITLE, "0:00") + 6;
        Sheet {
            area: s,
            buttons,
            text: top,
            meter: Rect::new(top.x, top.y, top.w - timer_w - 8, 30.min(top.h)),
            timer: Rect::new(top.right() - timer_w, top.y, timer_w, 30.min(top.h)),
        }
    }

    fn sheet_buttons(&self) -> &'static [u16] {
        match self.dict {
            Dict::Idle => &[],
            Dict::Recording { .. } => &[Z_CANCEL, Z_STOP],
            Dict::Recognising => &[Z_CANCEL],
            Dict::Result(_) => &[Z_CANCEL, Z_REDO, Z_SEND],
            Dict::Failed(_) => &[Z_CANCEL, Z_REDO],
        }
    }

    fn sheet_button_rect(&self, env: &Env, i: usize) -> Rect {
        let ids = self.sheet_buttons();
        let n = ids.len() as i32;
        let b = self.sheet(env).buttons;
        if n == 1 {
            // A lone cancel button keeps the left column.
            Rect::new(b.x, b.y, (b.w - M) / 2, b.h)
        } else {
            columns(b, n, M, i as i32)
        }
    }

    /// Colour that stands for the bot (its avatar's fill).
    fn bot_color(&self, th: &'static uikit::color::Theme) -> Color {
        match self.who.face(th) {
            Face::Shape(_, col) => col,
            _ => th.text_dim,
        }
    }

    fn draw_item(&self, c: &mut Canvas<'_>, p: &Placed<'_>, view: Rect, y: i32, env: &Env) {
        let th = c.th;
        let h = p.h;
        match p.it {
            Item::Row(r, laid) => match r.kind {
                RowKind::User => {
                    let w = laid.size.0;
                    let bw = w + 2 * PAD_X;
                    let b = Rect::new(view.right() - M - bw, y, bw, h);
                    let fill = th.accent_dim;
                    // Radius 18; the corners where the user's bubbles meet
                    // are the small ones.
                    let top = if p.stacked { RADIUS_SMALL } else { RADIUS };
                    let bottom = if p.followed { RADIUS_SMALL } else { RADIUS };
                    c.round_rect4(b, [RADIUS, top, bottom, RADIUS], fill, th.bg);
                    let fg = if r.pending { th.text_dim } else { th.text };
                    draw_para_marked(
                        c,
                        b.x + PAD_X,
                        y + PAD_Y,
                        w,
                        &Para::plain(&r.text, &BODY),
                        &Colors::on(th, fg, fill),
                        &laid.marks,
                    );
                }
                RowKind::Bot => self.bot_bubble(c, &r.text, laid, view, y, p.stacked),
                RowKind::Tool => self.tool_line(c, &r.text, view, y),
                RowKind::Notice => {
                    // Notices and time separators: centred, small, secondary.
                    let para = Para::plain(&r.text, &SMALL).lines(2).align(Align::Center);
                    draw_para(
                        c,
                        view.x + M,
                        y + 2,
                        view.w - 2 * M,
                        &para,
                        &Colors::on(th, th.text_dim, th.bg),
                    );
                }
                RowKind::File | RowKind::UserFile => {
                    let w = laid.size.0;
                    let x = if r.kind == RowKind::UserFile {
                        view.right() - M - w
                    } else {
                        view.x + M
                    };
                    let card = Rect::new(x, y, w, h);
                    let fill = th.surface;
                    c.round_rect(card, 14, fill, th.bg);
                    icon(
                        c,
                        card.x + 12,
                        card.cy() - 12,
                        24,
                        Icon::File,
                        th.text_dim,
                        fill,
                    );
                    let (name, note) = file_parts(&r.text);
                    let note_w = if note.is_empty() {
                        0
                    } else {
                        measure(&SMALL, note).min(card.w / 3)
                    };
                    let name_r = Rect::new(
                        card.x + 44,
                        card.y,
                        card.w - 44 - 14 - if note_w > 0 { note_w + 10 } else { 0 },
                        card.h,
                    );
                    label(c, name_r, name, &MEDIUM, th.text, fill, Align::Left);
                    if note_w > 0 {
                        label(
                            c,
                            Rect::new(card.right() - 14 - note_w, card.y, note_w, card.h),
                            note,
                            &SMALL,
                            th.text_dim,
                            fill,
                            Align::Right,
                        );
                    }
                }
                RowKind::Call => {
                    // The row a voice chat leaves behind: a small centred pill.
                    let w = laid.size.0;
                    let pill = Rect::new(view.cx() - w / 2, y, w, h);
                    let fill = th.surface;
                    c.round_rect(pill, h / 2, fill, th.bg);
                    icon(
                        c,
                        pill.x + 12,
                        pill.cy() - 8,
                        16,
                        Icon::Call,
                        th.text_dim,
                        fill,
                    );
                    label(
                        c,
                        Rect::new(pill.x + 34, pill.y, pill.w - 44, pill.h),
                        &r.text,
                        &SMALL,
                        th.text_dim,
                        fill,
                        Align::Left,
                    );
                }
            },
            Item::Preview(text, laid) => self.bot_bubble(c, text, laid, view, y, p.stacked),
            Item::Status(activity) => {
                // The app's live status line: a glyph in the bot's colour
                // and a few grey words.
                let t = env.t;
                let col = self.bot_color(th);
                let (gx, cy) = (view.x + M + 4, y + h / 2);
                let text = match activity {
                    BotActivity::Tool(_) => {
                        icon(c, gx, cy - 8, 16, Icon::Edit, col, th.bg);
                        t.chat_status_tool
                    }
                    BotActivity::Typing => {
                        avatar::draw(c, gx, cy - 8, 16, &self.who.face(th), th.bg);
                        t.chat_status_typing
                    }
                    _ => {
                        let phase = (env.now / 300 % 3) as i32;
                        for i in 0..3 {
                            let dot = if i == phase { col } else { th.bg.mix(col, 14) };
                            c.disc(gx + i * 6, cy - 2, 4, dot, th.bg);
                        }
                        t.chat_status_running
                    }
                };
                label(
                    c,
                    Rect::new(gx + 24, y, view.w - 2 * M - 30, h),
                    text,
                    &SMALL,
                    th.text_dim,
                    th.bg,
                    Align::Left,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bot_bubble(
        &self,
        c: &mut Canvas<'_>,
        text: &str,
        laid: &Laid,
        view: Rect,
        y: i32,
        stacked: bool,
    ) {
        let th = c.th;
        let (w, h) = laid.size;
        let b = Rect::new(view.x + M, y, w + 2 * PAD_X, h + 2 * PAD_Y);
        let top = if stacked { RADIUS_SMALL } else { RADIUS };
        c.round_rect4(b, [top, RADIUS, RADIUS, RADIUS_SMALL], th.surface, th.bg);
        draw_para_marked(
            c,
            b.x + PAD_X,
            y + PAD_Y,
            w,
            &Para::markdown(text),
            &Colors::on(th, th.text, th.surface),
            &laid.marks,
        );
    }

    /// A tool-call row (only with the debug switch on).
    fn tool_line(&self, c: &mut Canvas<'_>, text: &str, view: Rect, y: i32) {
        let th = c.th;
        icon(
            c,
            view.x + M + 2,
            y + 2,
            16,
            Icon::Terminal,
            th.text_faint,
            th.bg,
        );
        label(
            c,
            Rect::new(view.x + M + 24, y, view.w - 2 * M - 28, 20),
            text,
            &SMALL,
            th.text_faint,
            th.bg,
            Align::Left,
        );
    }

    /// The "N new messages" pill shown while new rows wait below.
    fn draw_pill(&self, c: &mut Canvas<'_>, env: &Env) {
        use core::fmt::Write;
        if self.unseen == 0 || self.dict != Dict::Idle {
            return;
        }
        let th = c.th;
        let r = self.pill_rect(env);
        let held = env.held(Z_NEWMSG);
        let fill = if held { th.accent_press } else { th.accent };
        c.round_rect(r, r.h / 2, fill, th.bg);
        icon(
            c,
            r.x + 10,
            r.cy() - 8,
            16,
            Icon::ArrowDown,
            th.on_accent,
            fill,
        );
        let mut text: uikit::util::Buf<40> = uikit::util::Buf::new();
        let word = if self.unseen == 1 {
            env.t.chat_new_one
        } else {
            env.t.chat_new_many
        };
        let _ = write!(text, "{} {}", self.unseen, word);
        label(
            c,
            Rect::new(r.x + 30, r.y, r.w - 40, r.h),
            text.as_str(),
            &LABEL,
            th.on_accent,
            fill,
            Align::Left,
        );
    }

    fn draw_sheet(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        let t = env.t;
        let s = self.sheet(env);
        if !c.visible(s.area) {
            return;
        }
        let fill = th.surface;
        c.fill(s.area, fill);
        match &self.dict {
            Dict::Idle => {}
            Dict::Recording { t0, hold } => {
                self.meter.draw(c, s.meter, th.danger, fill);
                let secs = env.timer_secs(env.now.wrapping_sub(*t0));
                label(
                    c,
                    s.timer,
                    clock(secs).as_str(),
                    &TITLE,
                    th.text,
                    fill,
                    Align::Right,
                );
                let hint = if *hold { t.dict_release } else { t.dict_speak };
                if s.text.h >= 30 + 18 {
                    label(
                        c,
                        Rect::new(s.text.x, s.meter.bottom() + 4, s.text.w, 16),
                        hint,
                        &SMALL,
                        th.text_dim,
                        fill,
                        Align::Left,
                    );
                }
            }
            Dict::Recognising => {
                spinner(c, s.text.x + 13, s.text.cy(), env, fill);
                label(
                    c,
                    Rect::new(s.text.x + 36, s.text.y, s.text.w - 36, s.text.h),
                    t.dict_recognising,
                    &BODY,
                    th.text_dim,
                    fill,
                    Align::Left,
                );
            }
            Dict::Result(text) => {
                draw_para(
                    c,
                    s.text.x,
                    s.text.y,
                    s.text.w,
                    &Para::plain(text, &BODY).lines(4),
                    &Colors::on(th, th.text, fill),
                );
            }
            Dict::Failed(f) => {
                let msg = match f {
                    DictationFail::NoSpeech => t.dict_fail_nospeech,
                    DictationFail::Network => t.dict_fail_network,
                    DictationFail::Other => t.dict_fail_other,
                };
                icon(c, s.text.x, s.text.y + 2, 24, Icon::Error, th.danger, fill);
                draw_para(
                    c,
                    s.text.x + 32,
                    s.text.y + 4,
                    s.text.w - 32,
                    &Para::plain(msg, &BODY).lines(2),
                    &Colors::on(th, th.text, fill),
                );
            }
        }
        for (i, id) in self.sheet_buttons().iter().enumerate() {
            let r = self.sheet_button_rect(env, i);
            let (text, ic, tone) = match *id {
                Z_CANCEL => (t.cancel, Icon::Close, Tone::Secondary),
                Z_REDO => (t.dict_redo, Icon::Redo, Tone::Secondary),
                Z_SEND => (t.dict_send, Icon::Send, Tone::Primary),
                _ => (t.dict_stop, Icon::Check, Tone::Primary),
            };
            // Three wide buttons read better as plain words.
            let ic = if self.sheet_buttons().len() >= 3 && r.w >= 92 {
                None
            } else {
                Some(ic)
            };
            button(c, r, text, ic, tone, env.held(*id), fill);
        }
    }
}

struct Sheet {
    area: Rect,
    buttons: Rect,
    text: Rect,
    meter: Rect,
    timer: Rect,
}

impl Screen for Chat {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        let keys = match self.dict {
            Dict::Idle => [("", Z_BACK), ("", Z_DICTATE), ("", Z_CALL)],
            Dict::Recording { .. } => [("", Z_CANCEL), ("", Z_STOP), ("", Z_STOP)],
            Dict::Recognising => [("", Z_CANCEL), ("", 0), ("", 0)],
            Dict::Result(_) => [("", Z_CANCEL), ("", Z_REDO), ("", Z_SEND)],
            Dict::Failed(_) => [("", Z_CANCEL), ("", 0), ("", Z_REDO)],
        };
        Chrome {
            back: true,
            keys,
            avatar: Some(self.who.face(env.th)),
            tool: (self.threads && self.dict == Dict::Idle).then_some((Icon::Chat, Z_THREADS)),
            ..Chrome::titled(&self.title)
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        if self.dict == Dict::Idle {
            let b = self.bar_buttons(env);
            // Dictate takes raw touches: press-and-hold is push-to-talk.
            z.add_raw(Z_DICTATE, b[0]);
            z.add(Z_CALL, b[1]);
            if self.unseen > 0 {
                z.add(Z_NEWMSG, self.pill_rect(env));
            }
        } else {
            for (i, id) in self.sheet_buttons().iter().enumerate() {
                z.add(*id, self.sheet_button_rect(env, i));
            }
        }
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        let pinned = self.scroll.at_end();
        match id {
            Z_DICTATE if self.dict == Dict::Idle => self.start_recording(false, env, d),
            Z_THREADS => Out::nav(Nav::Push(Route::Sessions)),
            Z_NEWMSG => {
                self.sync_extent(env);
                self.scroll.jump_to_end();
                self.unseen = 0;
                d.add(self.parts(env).0);
                Out::HANDLED
            }
            Z_CALL => Out::both(
                Action::CallStart {
                    bot: self.bot,
                    session: self.session,
                },
                Nav::Push(Route::Call),
            ),
            Z_STOP if matches!(self.dict, Dict::Recording { .. }) => self.stop_recording(env, d),
            Z_CANCEL => {
                let was_active = matches!(self.dict, Dict::Recording { .. } | Dict::Recognising);
                self.set_dict(Dict::Idle, env, d, pinned);
                if was_active {
                    Out::act(Action::DictateCancel)
                } else {
                    Out::HANDLED
                }
            }
            Z_REDO => self.start_recording(false, env, d),
            Z_SEND => match core::mem::replace(&mut self.dict, Dict::Idle) {
                Dict::Result(text) => {
                    self.sync_extent(env);
                    if pinned {
                        self.scroll.jump_to_end();
                    }
                    d.add(env.lay.full);
                    Out::act(Action::SendText(text))
                }
                other => {
                    self.dict = other;
                    Out::NONE
                }
            },
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        if self.sized_for != Self::text_w(env) {
            self.resize_all(env);
        }
        match *inp {
            Inp::Back => {
                if self.dict != Dict::Idle {
                    return self.activate(Z_CANCEL, env, d);
                }
                Out::both(Action::CloseChat, Nav::Back)
            }
            // Key B: tap latches, hold is push-to-talk.
            Inp::Key { key: Key::B, down } if env.lay.keys => match (&self.dict, down) {
                (Dict::Idle, true) => self.start_recording(true, env, d),
                (Dict::Recording { hold: true, .. }, false) => self.release(env, d),
                (Dict::Recording { hold: false, .. }, true) => self.stop_recording(env, d),
                (Dict::Result(_), true) => self.activate(Z_REDO, env, d),
                _ => Out::HANDLED,
            },
            Inp::Touch { phase, x, y } => {
                if let Dict::Recording { hold: true, .. } = self.dict {
                    // The finger that started push-to-talk.
                    return match phase {
                        TouchPhase::Up => self.release(env, d),
                        TouchPhase::Cancel => self.activate(Z_CANCEL, env, d),
                        _ => Out::HANDLED,
                    };
                }
                let (view, _) = self.parts(env);
                if self.dict == Dict::Idle
                    && phase == TouchPhase::Down
                    && self.bar_buttons(env)[0].contains(x, y)
                {
                    return self.start_recording(true, env, d);
                }
                if phase == TouchPhase::Down && !view.contains(x, y) {
                    return Out::NONE;
                }
                self.sync_extent(env);
                if let ScrollEv::Moved = self.scroll.touch(phase, x, y, env.now, false) {
                    d.add(view);
                }
                self.seen_check(env, d);
                match self.paging() {
                    Some(a) => Out::act(a),
                    None => Out::HANDLED,
                }
            }
            Inp::Tick => {
                let (view, _) = self.parts(env);
                if self.scroll.animating() && self.scroll.tick(env) {
                    d.add(view);
                }
                self.seen_check(env, d);
                if self.loading && self.rows.is_empty() && env.stepped(SPIN_MS) {
                    d.add(placard_spinner(
                        view,
                        &Placard {
                            icon: None,
                            spinner: true,
                            title: env.t.loading,
                            text: "",
                        },
                    ));
                }
                if !self.more_newer
                    && self.preview.is_none()
                    && self.activity == BotActivity::Thinking
                    && env.stepped(300)
                {
                    // The dots of the status line.
                    d.add(self.last_item_rect(env));
                }
                match self.dict {
                    Dict::Recording { t0, .. } => {
                        let el = env.now.wrapping_sub(t0);
                        let before = el.saturating_sub(env.now.wrapping_sub(env.prev));
                        if env.timer_secs(el) != env.timer_secs(before) {
                            d.add(self.sheet(env).timer);
                        }
                    }
                    Dict::Recognising if env.stepped(SPIN_MS) => {
                        let s = self.sheet(env);
                        d.add(spinner_rect(s.text.x + 13, s.text.cy()));
                    }
                    _ => {}
                }
                match self.paging() {
                    Some(a) => Out::act(a),
                    None => Out::NONE,
                }
            }
            _ => Out::NONE,
        }
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        let t = env.t;
        let (view, bottom) = self.parts(env);
        if c.visible(view) {
            c.fill(view, th.bg);
            if self.rows.is_empty() && self.preview.is_none() && self.activity == BotActivity::Idle
            {
                let p = if let Some(f) = self.fail {
                    Placard {
                        icon: Some((Icon::CloudOff, th.text_faint)),
                        spinner: false,
                        title: load_fail_text(env, f),
                        text: "",
                    }
                } else if self.loading {
                    Placard {
                        icon: None,
                        spinner: true,
                        title: t.loading,
                        text: "",
                    }
                } else {
                    Placard {
                        icon: Some((Icon::Dictate, th.text_faint)),
                        spinner: false,
                        title: "",
                        text: t.chat_empty,
                    }
                };
                placard(c, view, &p, env);
            } else {
                let old = c.push_clip(view);
                let clip = c.clip();
                // Short transcripts sit at the bottom, next to the actions.
                let slack = (view.h - self.content_h()).max(0);
                let top = view.y + slack - self.scroll.off;
                for p in self.flow() {
                    let y = top + p.y;
                    if y >= clip.bottom() {
                        break;
                    }
                    if y + p.h > clip.y {
                        self.draw_item(c, &p, view, y, env);
                    }
                }
                self.draw_pill(c, env);
                c.set_clip(old);
            }
        }
        if self.dict == Dict::Idle {
            if c.visible(bottom) {
                c.fill(bottom, th.bg);
                let b = self.bar_buttons(env);
                button(
                    c,
                    b[0],
                    t.chat_dictate,
                    Some(Icon::Dictate),
                    Tone::Primary,
                    env.held(Z_DICTATE),
                    th.bg,
                );
                button(
                    c,
                    b[1],
                    t.chat_call,
                    Some(Icon::Call),
                    Tone::Secondary,
                    env.held(Z_CALL),
                    th.bg,
                );
            }
        } else {
            self.draw_sheet(c, env);
        }
    }

    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        if self.scroll.animating() {
            Some(25)
        } else if matches!(self.dict, Dict::Recording { .. } | Dict::Recognising)
            || (self.loading && self.rows.is_empty())
        {
            Some(SPIN_MS)
        } else if self.activity == BotActivity::Thinking {
            Some(100)
        } else {
            None
        }
    }
}

/// A file row's text: the name, and an optional type/status note after a
/// line break.
fn file_parts(text: &str) -> (&str, &str) {
    match text.split_once('\n') {
        Some((name, note)) => (name.trim(), note.trim()),
        None => (text.trim(), ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Lay;
    use alloc::format;
    use uikit::strings::EN;
    use uimodel::ScreenDesc;

    fn env() -> Env {
        Env {
            now: 0,
            prev: 0,
            lay: Lay::new(&ScreenDesc::CORE2_V13),
            t: &EN,
            th: &uikit::DARK,
            duplex: false,
            pressed: None,
        }
    }

    fn row(id: u32, kind: RowKind, text: &str) -> ChatRow {
        ChatRow {
            id,
            kind,
            text: text.into(),
            pending: false,
        }
    }

    fn long(word: &str) -> String {
        format!("{}\n\n- one\n- two\n\n```\ncode\n```\n", word.repeat(400))
    }

    fn open(chat: &mut Chat, rows: Vec<ChatRow>, env: &Env) {
        let mut d = Dirty::new(env.lay.full);
        chat.update(
            ChatUpdate::Open {
                bot: 1,
                session: 0,
                title: "Grok".into(),
                rows,
                more_older: false,
            },
            env,
            &mut d,
        );
    }

    fn upsert(chat: &mut Chat, r: ChatRow, env: &Env) {
        let mut d = Dirty::new(env.lay.full);
        chat.update(ChatUpdate::Upsert(r), env, &mut d);
    }

    #[test]
    fn a_row_that_comes_again_unchanged_is_not_laid_out_again() {
        let env = env();
        let rows = alloc::vec![
            row(1, RowKind::User, "Tell me everything"),
            row(2, RowKind::Bot, &long("All of it, at length. ")),
        ];
        let mut chat = Chat::default();
        chat.begin(1, 0, "Grok".into());
        open(&mut chat, rows.clone(), &env);
        let marks = chat.laid[1].marks.as_ptr();
        assert!(chat.laid[1].marks.len() > 10, "a long reply has marks");
        assert!(chat.laid[0].marks.is_empty(), "a short one has none");
        // The same row again (now confirmed), and the same chat opened again: kept.
        upsert(
            &mut chat,
            ChatRow {
                pending: true,
                ..rows[1].clone()
            },
            &env,
        );
        assert_eq!(chat.laid[1].marks.as_ptr(), marks);
        open(&mut chat, rows.clone(), &env);
        assert_eq!(chat.laid[1].marks.as_ptr(), marks);
    }

    #[test]
    fn a_row_whose_text_changes_is_laid_out_again() {
        let env = env();
        let w = Chat::text_w(&env);
        let mut chat = Chat::default();
        chat.begin(1, 0, "Grok".into());
        open(
            &mut chat,
            alloc::vec![row(2, RowKind::Bot, &long("Short words. "))],
            &env,
        );
        let changed = row(2, RowKind::Bot, &long("Somewhat longer words here. "));
        upsert(&mut chat, changed.clone(), &env);
        let fresh = Chat::lay_row(&changed, w);
        assert_eq!(chat.laid.len(), 1);
        assert_eq!(chat.laid[0].key, fresh.key);
        assert_eq!(chat.laid[0].size, fresh.size);
        assert_eq!(chat.laid[0].marks, fresh.marks);
        // The same text of another kind is another layout.
        let user = row(2, RowKind::User, &changed.text);
        open(&mut chat, alloc::vec![user.clone()], &env);
        assert_eq!(chat.laid[0].marks, Chat::lay_row(&user, w).marks);
        assert_ne!(chat.laid[0].key, fresh.key);
    }
}
