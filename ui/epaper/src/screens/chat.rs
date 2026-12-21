//! A chat, read in pages (§4.7): "You:" / bot paragraphs, one-line cards for files and
//! calls, the bot's activity above the hint bar. Pages are cut between lines, counted from
//! the newest end, so a page keeps its content when older rows arrive; a seam (where a load
//! joined rows to the window, `Chat::seams`) always starts a page, and the pages above it are
//! counted from it, so that a load does not move the pages next to it.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use uikit::canvas::Canvas;
use uikit::font::{BODY, SMALL};
use uikit::icons::{self, Icon};
use uikit::text::{self, Align, Colors, Para};
use uimodel::{BotActivity, ChatRow, Listing, Rect, RowKind};

use crate::kit::{self, Hint, Right, INK, M, PAPER};
use crate::{Glass, Paper};

/// Space between two messages.
const GAP: i32 = 8;
/// Height of a file or call card.
const CARD_H: i32 = 24;

/// One transcript row as laid out.
struct Block<'a> {
    row: &'a ChatRow,
    /// Its index in the window.
    idx: usize,
    /// Top in the whole transcript.
    y: i32,
    h: i32,
}

/// The lines of the rows as last laid out, so that turning a page or a change to one row
/// does not lay out the whole window again (a window of long replies is hundreds of
/// kilobytes of text; laying it out takes about 60 ns a byte on a PC, tens of times that on
/// the board, and the chat is laid out several times per key).
#[derive(Debug, Clone, Default)]
pub(crate) struct Laid {
    /// The bot's name the rows were laid out with ("**Name:** " starts its replies).
    name: String,
    rows: Vec<LaidRow>,
}

#[derive(Debug, Clone)]
struct LaidRow {
    id: u32,
    /// Of the kind and the text ([`key`]).
    key: u64,
    h: i32,
    lines: Vec<text::LineBox>,
}

/// FNV-1a of a row's kind and text: a row laid out before is known by it (hashing costs a
/// fraction of laying out).
fn key(row: &ChatRow) -> u64 {
    let kind = [row.kind as u8];
    kind.iter()
        .chain(row.text.as_bytes())
        .fold(0xcbf2_9ce4_8422_2325, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// What a text row shows: "**You:** …", "**Name:** …" or the notice.
fn row_text(row: &ChatRow, bot_name: &str) -> String {
    match row.kind {
        RowKind::User => format!("**You:** {}", row.text),
        RowKind::Bot => format!("**{bot_name}:** {}", row.text),
        _ => row.text.clone(),
    }
}

/// A slice of the transcript that a page may start at: one line, a list or code block that
/// fits a page, or a card.
#[derive(Clone, Copy)]
struct Atom {
    /// Top in the whole transcript.
    y: i32,
    /// Height up to the next atom's top.
    h: i32,
    /// The empty part at the bottom of `h` (the gap below a paragraph or a message).
    tail: i32,
    /// Its block (index into `Layout::blocks`).
    block: usize,
}

fn para_of(kind: RowKind, text: &str) -> Para<'_> {
    match kind {
        RowKind::Notice => Para::plain(text, &SMALL).align(Align::Center),
        _ => Para::markdown(text),
    }
}

/// The whole window laid out, and where its pages start.
struct Layout<'a> {
    /// The bot's name, for its replies.
    name: &'a str,
    blocks: Vec<Block<'a>>,
    atoms: Vec<Atom>,
    /// The text area.
    area: Rect,
    activity: Option<(Icon, &'static str)>,
    /// Page starts (indices into `atoms`), newest page first.
    starts: Vec<usize>,
}

fn layout<G: Glass>(p: &Paper<G>) -> Option<Layout<'_>> {
    let d = &p.data;
    let chat = &d.chat;
    if chat.rows.is_empty() {
        return None;
    }
    let width = G::W - 2 * M;
    let bot_name = match &d.bots {
        Some(Listing::Items(b)) => b.iter().find(|b| b.id == chat.bot).map(|b| b.name.as_str()),
        _ => None,
    }
    .unwrap_or(chat.title.as_str());
    // The text area: above the activity line when the bot is busy.
    let activity = match &chat.activity {
        Some(BotActivity::Thinking) => Some((Icon::Hourglass, "Thinking…")),
        Some(BotActivity::Tool(_)) => Some((Icon::Edit, "Jotting it down")),
        Some(BotActivity::Typing) => Some((Icon::More, "Typing…")),
        _ => None,
    };
    let bottom = G::HINT.y - 2 - if activity.is_some() { 20 } else { 0 };
    let area = Rect::new(M, G::CONTENT.y + 3, width, bottom - G::CONTENT.y - 3);
    // Lay out the whole window: blocks, and the atoms pages are cut between. A row whose
    // lines are known from the last time is not laid out again.
    let mut laid = p.laid.borrow_mut();
    if laid.name != bot_name {
        laid.name = bot_name.into();
        laid.rows.clear();
    }
    let mut known = core::mem::take(&mut laid.rows);
    let mut blocks = Vec::new();
    let mut atoms: Vec<Atom> = Vec::new();
    let mut y = 0;
    for (idx, row) in chat.rows.iter().enumerate() {
        if row.kind == RowKind::Tool {
            continue;
        }
        let mut b = Block { row, idx, y, h: 0 };
        // (top, bottom of the content) of each atom, relative to the block
        let mut parts: Vec<(i32, i32)> = Vec::new();
        match row.kind {
            RowKind::File | RowKind::UserFile | RowKind::Call => {
                b.h = CARD_H;
                parts.push((0, CARD_H));
            }
            _ => {
                let k = key(row);
                let this = match known.iter().position(|l| l.id == row.id && l.key == k) {
                    Some(i) => known.swap_remove(i),
                    None => {
                        let text = row_text(row, bot_name);
                        let para = para_of(row.kind, &text);
                        LaidRow {
                            id: row.id,
                            key: k,
                            h: text::measure_para(&para, width).h,
                            lines: text::line_boxes(&para, width),
                        }
                    }
                };
                b.h = this.h;
                let lines = &this.lines;
                let mut i = 0;
                while i < lines.len() {
                    // A list or a code block stays whole where it fits a page; a taller
                    // one is cut between its lines like a paragraph.
                    let mut j = i + 1;
                    if let Some(g) = lines[i].group {
                        while j < lines.len() && lines[j].group == Some(g) {
                            j += 1;
                        }
                    }
                    let (top, end) = (lines[i].y, lines[j - 1].y + lines[j - 1].h);
                    if end - top <= area.h {
                        parts.push((top, end));
                    } else {
                        parts.extend(lines[i..j].iter().map(|l| (l.y, l.y + l.h)));
                    }
                    i = j;
                }
                laid.rows.push(this);
            }
        }
        for (k, &(top, end)) in parts.iter().enumerate() {
            let next = parts.get(k + 1).map_or(b.h + GAP, |n| n.0);
            atoms.push(Atom {
                y: y + top,
                h: next - top,
                tail: next - end,
                block: blocks.len(),
            });
        }
        y += b.h + GAP;
        blocks.push(b);
    }
    if atoms.is_empty() {
        return None;
    }
    // The seams: the first atom of the row (or of the first shown row after it).
    let mut cuts: Vec<usize> = chat
        .seams
        .iter()
        .filter_map(|id| chat.rows.iter().position(|r| r.id == *id))
        .filter_map(|k| atoms.iter().position(|a| blocks[a.block].idx >= k))
        .filter(|&i| i > 0)
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    // Page starts, newest page first: fill each page from its bottom, from the newest end
    // down to the newest seam, from there to the next, and so on.
    let mut starts = Vec::new();
    let mut end = atoms.len();
    for lo in cuts.into_iter().rev().chain([0]) {
        while end > lo {
            let mut i = end;
            let mut used = -atoms[end - 1].tail;
            while i > lo && used + atoms[i - 1].h <= area.h {
                used += atoms[i - 1].h;
                i -= 1;
            }
            if i == end {
                i -= 1;
            }
            starts.push(i);
            end = i;
        }
    }
    Some(Layout {
        name: bot_name,
        blocks,
        atoms,
        area,
        activity,
        starts,
    })
}

/// How many pages the chat has now (1 while it loads).
pub(crate) fn pages<G: Glass>(p: &Paper<G>) -> usize {
    layout(p).map_or(1, |l| l.starts.len())
}

/// What `page` starts with: the row and how far into it, to find it again after the chat
/// changed.
pub(crate) fn anchor<G: Glass>(p: &Paper<G>, page: usize) -> Option<(u32, i32)> {
    let l = layout(p)?;
    let a = l.atoms[l.starts[page.min(l.starts.len() - 1)]];
    let b = &l.blocks[a.block];
    Some((b.row.id, a.y - b.y))
}

/// The page that shows what [`anchor`] gave (the nearest line at or above it), if the row
/// is still there.
pub(crate) fn page_of<G: Glass>(p: &Paper<G>, (id, off): (u32, i32)) -> Option<usize> {
    let l = layout(p)?;
    let i = l
        .atoms
        .iter()
        .rposition(|a| l.blocks[a.block].row.id == id && a.y - l.blocks[a.block].y <= off)?;
    l.starts.iter().position(|&s| s <= i)
}

/// The chat being read; `page` 0 is the newest.
pub fn chat<G: Glass>(c: &mut Canvas<'_>, p: &Paper<G>, page: usize) {
    let d = &p.data;
    let chat = &d.chat;
    let width = G::W - 2 * M;
    let Some(Layout {
        name,
        blocks,
        atoms,
        area,
        activity,
        starts,
    }) = layout(p)
    else {
        kit::status_bar::<G>(c, d, &chat.title, Right::Time);
        if chat.failed.is_some() {
            kit::dialog::<G>(
                c,
                "Could not load the chat",
                "No connection.",
                &SMALL,
                &["Retry"],
                0,
            );
            kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::Double("Retry"));
        } else {
            kit::state::<G>(c, G::CONTENT, Some(Icon::Sync), "Loading…", "");
            kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::None);
        }
        return;
    };
    let pages = starts.len();
    let page = page.min(pages - 1);
    let first = starts[page];
    let last = if page == 0 {
        atoms.len()
    } else {
        starts[page - 1]
    };
    let top = atoms[first].y;
    let bottom_doc = atoms[last - 1].y + atoms[last - 1].h - atoms[last - 1].tail;
    let title = if chat.unseen {
        format!("{} ↓new", chat.title)
    } else {
        chat.title.clone()
    };
    kit::status_bar::<G>(c, d, &title, Right::Page(pages - 1 - page, pages));
    let clip = Rect::new(0, area.y, G::W, (bottom_doc - top).min(area.h));
    let old = c.push_clip(clip);
    for b in &blocks {
        if b.y + b.h <= top || b.y >= bottom_doc {
            continue;
        }
        let by = area.y + b.y - top;
        match b.row.kind {
            RowKind::File | RowKind::UserFile | RowKind::Call => card(c, area.x, by, width, b),
            _ => {
                let text = row_text(b.row, name);
                text::draw_para(
                    c,
                    area.x,
                    by,
                    width,
                    &para_of(b.row.kind, &text),
                    &Colors::on(c.th, INK, PAPER),
                );
            }
        }
    }
    c.set_clip(old);
    if let Some((ic, s)) = activity {
        let y = G::HINT.y - 21;
        icons::icon(c, M, y + 1, 16, ic, INK, PAPER);
        kit::line(c, Rect::new(M + 22, y, 140, 18), s, &SMALL, Align::Left);
    }
    kit::hint_bar::<G>(c, d, Hint::Double("Back"), Hint::Double("Call"));
}

/// A file or a call as a one-line framed card.
fn card(c: &mut Canvas<'_>, x: i32, y: i32, w: i32, b: &Block<'_>) {
    let mut parts = b.row.text.splitn(2, '\n');
    let name = parts.next().unwrap_or("");
    let kind = parts.next().unwrap_or("");
    let ic = if b.row.kind == RowKind::Call {
        Icon::Call
    } else {
        Icon::File
    };
    let label = if b.row.kind == RowKind::UserFile {
        format!("You: {name}")
    } else {
        name.into()
    };
    let kw = if kind.is_empty() {
        0
    } else {
        text::measure(&SMALL, kind) + 8
    };
    let tw = text::measure(&BODY, &label).min(w - 40 - kw);
    let r = Rect::new(x, y, 32 + tw + kw + 8, CARD_H - 2);
    c.round_frame(r, 6, 1, INK, PAPER);
    icons::icon(c, x + 8, y + 3, 16, ic, INK, PAPER);
    kit::line(c, Rect::new(x + 30, y, tw, r.h), &label, &BODY, Align::Left);
    if kw > 0 {
        kit::line(
            c,
            Rect::new(x + 30 + tw + 6, y, kw, r.h),
            kind,
            &SMALL,
            Align::Left,
        );
    }
}
