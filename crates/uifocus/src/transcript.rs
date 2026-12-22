//! The chat as a column of bubbles: each row measured once for the profile's column (a window
//! of long replies is hundreds of kilobytes of text), the column's height, and the pages a
//! key turns. A place in it is an [`Anchor`] (a row and pixels into it), so a page stays where
//! it is when older rows arrive above it or newer ones below.

use alloc::vec::Vec;

use uikit::font::{Font, SMALL};
use uikit::text::{self, Align, Fonts, Mark, Para};
use uimodel::{ChatRow, RowKind};

use crate::{Anchor, Chat};

/// How the profile sets a chat.
#[derive(Clone, Copy)]
pub struct Style {
    /// Width of the column.
    pub col: i32,
    /// Height of the part of the screen the transcript shows.
    pub view_h: i32,
    /// The widest bubble.
    pub bubble: i32,
    /// Space between a bubble's edge and its text.
    pub pad_x: i32,
    pub pad_y: i32,
    /// Space between two rows.
    pub gap: i32,
    /// Height of a file or call card.
    pub card_h: i32,
    /// The faces of the messages.
    pub fonts: Fonts,
    /// Every line one text line high, nothing between the blocks of a message: with `gap` and
    /// `pad_y` 0 the column scrolls by whole lines.
    pub tight: bool,
}

impl Style {
    /// Notices and cards: the small face.
    pub fn note_font(&self) -> &'static Font {
        &SMALL
    }

    fn text_w(&self) -> i32 {
        self.bubble - 2 * self.pad_x
    }
}

impl core::fmt::Debug for Style {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Style")
            .field("col", &self.col)
            .field("view_h", &self.view_h)
            .finish()
    }
}

impl Default for Style {
    fn default() -> Self {
        Self {
            col: 200,
            view_h: 120,
            bubble: 170,
            pad_x: 8,
            pad_y: 5,
            gap: 6,
            card_h: 28,
            fonts: Fonts::BODY,
            tight: false,
        }
    }
}

/// One row as laid out.
#[derive(Debug, Clone)]
pub struct Block {
    /// Row handle (`u32::MAX`: the reply being written).
    pub id: u32,
    pub kind: RowKind,
    /// Top in the column.
    pub y: i32,
    /// Height (with the padding of a bubble).
    pub h: i32,
    /// Width of the bubble (or the card).
    pub w: i32,
    /// Where to take up a long text's layout ([`text::draw_para_marked`]).
    pub marks: Vec<Mark>,
    key: u64,
}

/// The handle of the reply being written.
pub const PREVIEW: u32 = u32::MAX;

/// The column of a chat.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    /// The profile's measures.
    pub style: Style,
    /// The rows shown, oldest first.
    pub blocks: Vec<Block>,
    /// Height of the whole column.
    pub total: i32,
}

/// FNV-1a of a row's kind and text: a row laid out before is known by it.
fn key(kind: RowKind, text: &str) -> u64 {
    [kind as u8]
        .iter()
        .chain(text.as_bytes())
        .fold(0xcbf2_9ce4_8422_2325, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// The paragraph a row's text is drawn as.
pub fn para<'a>(s: &Style, kind: RowKind, text: &'a str) -> Para<'a> {
    let mut p = match kind {
        RowKind::Notice => Para::plain(text, s.note_font()).align(Align::Center),
        RowKind::User => Para {
            md: false,
            ..Para::markdown(text)
        }
        .fonts(s.fonts),
        _ => Para::markdown(text).fonts(s.fonts),
    };
    p.tight = s.tight;
    p
}

trait WithFonts {
    fn fonts(self, f: Fonts) -> Self;
}

impl WithFonts for Para<'_> {
    fn fonts(mut self, f: Fonts) -> Self {
        self.fonts = f;
        self
    }
}

/// Where a page turned to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paged {
    /// A page above the newest end.
    At(Anchor),
    /// The newest end.
    Live,
    /// Nothing further that way.
    End,
}

impl Transcript {
    /// The rows of `chat` as they are now (`tools`: tool rows are shown too).
    pub fn sync(&mut self, chat: &Chat, tools: bool) {
        let s = self.style;
        let mut known = core::mem::take(&mut self.blocks);
        let mut y = 0;
        let preview = chat.preview.as_ref().map(|t| ChatRow {
            id: PREVIEW,
            kind: RowKind::Bot,
            text: t.clone(),
            pending: true,
        });
        for row in chat.rows.iter().chain(preview.as_ref()) {
            if row.kind == RowKind::Tool && !tools {
                continue;
            }
            let k = key(row.kind, &row.text);
            let mut b = match known.iter().position(|b| b.id == row.id && b.key == k) {
                Some(i) => known.swap_remove(i),
                None => self.measure(row, k),
            };
            if y > 0 {
                y += s.gap;
            }
            b.y = y;
            y += b.h;
            self.blocks.push(b);
        }
        self.total = y;
        let _ = s;
    }

    fn measure(&self, row: &ChatRow, k: u64) -> Block {
        let s = &self.style;
        let (w, h, marks) = match row.kind {
            RowKind::File | RowKind::UserFile | RowKind::Call => (s.bubble, s.card_h, Vec::new()),
            RowKind::Notice => {
                let m = text::measure_para(&para(s, row.kind, &row.text), s.col);
                (s.col, m.h, Vec::new())
            }
            _ => {
                let (m, marks) = text::measure_marks(&para(s, row.kind, &row.text), s.text_w());
                (m.w + 2 * s.pad_x, m.h + 2 * s.pad_y, marks)
            }
        };
        Block {
            id: row.id,
            kind: row.kind,
            y: 0,
            h,
            w,
            marks,
            key: k,
        }
    }

    /// Where the view's top is in the column.
    pub fn top(&self, view: Option<Anchor>) -> i32 {
        let live = self.live_top();
        match view.and_then(|a| self.y_of(a)) {
            Some(y) => y.clamp(0, live),
            None => live,
        }
    }

    /// The top of the newest page.
    pub fn live_top(&self) -> i32 {
        (self.total - self.style.view_h).max(0)
    }

    fn y_of(&self, a: Anchor) -> Option<i32> {
        self.blocks
            .iter()
            .find(|b| b.id == a.row)
            .map(|b| b.y + a.dy)
    }

    /// The anchor of a place in the column.
    pub fn anchor_at(&self, y: i32) -> Option<Anchor> {
        let b = self.blocks.iter().rev().find(|b| b.y <= y)?;
        Some(Anchor {
            row: b.id,
            dy: y - b.y,
        })
    }

    /// One page older (`older`) or newer than `view`.
    pub fn page(&self, view: Option<Anchor>, older: bool) -> Paged {
        let s = &self.style;
        let line = s.fonts.regular.line_height();
        let step = (s.view_h - line).max(if s.tight { line } else { s.view_h / 2 });
        let live = self.live_top();
        let cur = self.top(view);
        if older {
            if cur <= 0 {
                return Paged::End;
            }
            match self.anchor_at((cur - step).max(0)) {
                Some(a) => Paged::At(a),
                None => Paged::End,
            }
        } else {
            if view.is_none() || cur >= live {
                return Paged::End;
            }
            let next = cur + step;
            if next >= live {
                return Paged::Live;
            }
            match self.anchor_at(next) {
                Some(a) => Paged::At(a),
                None => Paged::Live,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    fn chat(n: u32) -> Chat {
        let rows = (1..=n)
            .map(|i| ChatRow {
                id: i,
                kind: if i % 2 == 0 {
                    RowKind::Bot
                } else {
                    RowKind::User
                },
                text: String::from("A message long enough to wrap over two or three lines"),
                pending: false,
            })
            .collect();
        Chat {
            rows,
            ..Chat::default()
        }
    }

    #[test]
    fn pages_go_up_and_come_back_to_the_live_end() {
        let mut t = Transcript::default();
        t.sync(&chat(12), false);
        assert!(t.total > 3 * t.style.view_h);
        let mut view = None;
        let mut pages = 0;
        while let Paged::At(a) = t.page(view, true) {
            assert!(t.top(Some(a)) < t.top(view));
            view = Some(a);
            pages += 1;
        }
        assert_eq!(t.top(view), 0);
        assert!(pages >= 3);
        for _ in 0..pages - 1 {
            match t.page(view, false) {
                Paged::At(a) => view = Some(a),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(t.page(view, false), Paged::Live);
    }

    #[test]
    fn an_anchor_survives_older_rows() {
        let mut t = Transcript::default();
        let mut c = chat(12);
        t.sync(&c, false);
        let Paged::At(a) = t.page(None, true) else {
            panic!()
        };
        let row = a.row;
        c.rows.drain(..4);
        t.sync(&c, false);
        assert_eq!(t.anchor_at(t.top(Some(a))).unwrap().row, row);
    }
}
