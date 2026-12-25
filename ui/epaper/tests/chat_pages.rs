//! Reading a long chat page by page with the two keys (§4.7): every line of every message is
//! on exactly one page, and going down ends at the newest page with the very last line.

mod scenes;

use scenes::{long_chat_rows, status, Texts, LONG_LAST, LONG_MIDDLE};
use uikit::canvas::Canvas;
use uikit::font::SMALL;
use uikit::text::{draw_para, Align, Colors, Para};
use uikit::*;
use uimodel::*;
use ui_epaper::gesture::{BOOT, PWR};
use ui_epaper::kit::{INK, M, PAPER};
use ui_epaper::Glass;

const CONTENT: uimodel::Rect = Glass::SQUARE.content();
const HINT: uimodel::Rect = Glass::SQUARE.hint();
const W: i32 = Glass::SQUARE.w;
use ui_epaper::{Paper, Screen};

const TITLE: &str = "Грок";
/// Rows the station loads at a time (`convo::Config::page_rows`).
const PAGE_ROWS: usize = 12;

struct Sim {
    p: Paper,
    now: u32,
    /// What the frontend asked for.
    acts: Vec<Action>,
    /// The whole chat on the station's side, when it answers for more rows.
    history: Option<Vec<ChatRow>>,
}

impl Sim {
    fn open(rows: Vec<ChatRow>) -> Self {
        Self::open_with(rows, false, None)
    }

    /// A chat of `history` rows opened as the station opens one: its newest page (12 rows);
    /// the station answers `ChatLoadOlder` and `ChatLoadNewer` from the rest.
    fn open_history(history: Vec<ChatRow>) -> Self {
        let first = history.len().saturating_sub(PAGE_ROWS);
        Self::open_with(history[first..].to_vec(), first > 0, Some(history))
    }

    fn open_with(rows: Vec<ChatRow>, more_older: bool, history: Option<Vec<ChatRow>>) -> Self {
        let mut s = Sim {
            p: Paper::new(),
            now: 10_000,
            acts: Vec::new(),
            history,
        };
        s.p.apply(Model::Status(status()));
        s.model(Model::Chat(ChatUpdate::Open {
            bot: 1,
            session: 10,
            title: TITLE.into(),
            rows,
            more_older,
        }));
        s.p.screen = Screen::Chat { page: 0 };
        s
    }

    fn took(&mut self, a: Option<Action>) {
        self.acts.extend(a);
    }

    fn model(&mut self, m: Model) {
        let a = self.p.handle_at(self.now, Event::Model(m));
        self.took(a);
        self.settle();
    }

    fn settle(&mut self) {
        while self.p.tick_interval_ms() == Some(0) {
            let a = self.p.tick(self.now);
            self.took(a);
        }
    }

    fn wait(&mut self, ms: u32) {
        let end = self.now + ms;
        while let Some(d) = self.p.tick_interval_ms() {
            if self.now + d.max(1) > end {
                break;
            }
            self.now += d.max(1);
            let a = self.p.tick(self.now);
            self.took(a);
        }
        self.now = end;
        let a = self.p.tick(self.now);
        self.took(a);
        self.settle();
    }

    /// A single press, then the double window runs out; the station answers what it was
    /// asked.
    fn press(&mut self, key: Key) {
        self.press_only(key);
        self.serve();
    }

    /// A single press; what it asks for stays unanswered (in `acts`).
    fn press_only(&mut self, key: Key) {
        let a = self.p.handle_at(self.now, Event::Key { key, down: true });
        self.took(a);
        self.wait(80);
        let a = self.p.handle_at(self.now, Event::Key { key, down: false });
        self.took(a);
        self.wait(460);
    }

    /// The station's answers to the loads asked for, as `convo` gives them: up to a page of
    /// rows before or after the given one.
    fn serve(&mut self) {
        let Some(h) = self.history.clone() else {
            return;
        };
        for a in core::mem::take(&mut self.acts) {
            let at = |id: u32| h.iter().position(|r| r.id == id).unwrap();
            match a {
                Action::ChatLoadOlder { before } => {
                    let end = at(before);
                    let start = end.saturating_sub(PAGE_ROWS);
                    self.model(Model::Chat(ChatUpdate::Older {
                        rows: h[start..end].to_vec(),
                        more_older: start > 0,
                    }));
                }
                Action::ChatLoadNewer { after } => {
                    let start = at(after) + 1;
                    let end = (start + PAGE_ROWS).min(h.len());
                    self.model(Model::Chat(ChatUpdate::Newer {
                        rows: h[start..end].to_vec(),
                        more_newer: end < h.len(),
                    }));
                }
                _ => {}
            }
        }
    }

    fn page(&self) -> usize {
        match self.p.screen {
            Screen::Chat { page } => page,
            ref s => panic!("not in the chat: {s:?}"),
        }
    }

    /// The transcript lines on the glass, top to bottom (a clip may take at most the 2 px of
    /// padding above the capitals).
    fn lines(&self) -> Vec<String> {
        let mut t = Texts::default();
        self.p.draw(&mut t);
        let bottom = HINT.y
            - 2
            - if self.p.data.chat.activity.is_some() {
                20
            } else {
                0
            };
        let mut runs: Vec<_> =
            t.0.into_iter()
                .filter(|r| r.rect.y >= CONTENT.y && r.rect.y < bottom)
                .collect();
        for r in &runs {
            assert!(
                r.rect.bottom() <= bottom + 2,
                "{:?} runs into the activity or hint line at {:?}",
                r.text,
                r.rect
            );
            let lh = uikit::font::ALL
                .iter()
                .find(|(n, _)| *n == r.face)
                .unwrap()
                .1
                .line_height();
            assert!(
                !r.clipped || lh - r.rect.h <= 2,
                "{:?} is cut by the page at {:?}",
                r.text,
                r.rect
            );
        }
        runs.sort_by_key(|r| (r.rect.y, r.rect.x));
        runs.into_iter().map(|r| r.text).collect()
    }
}

/// The lines of the whole transcript as the chat lays them out, oldest first.
fn all_lines(rows: &[ChatRow]) -> Vec<String> {
    let mut out = Vec::new();
    for row in rows {
        let text = match row.kind {
            RowKind::User => format!("**You:** {}", row.text),
            RowKind::Bot => format!("**{TITLE}:** {}", row.text),
            RowKind::Notice => row.text.clone(),
            _ => panic!("only text rows here"),
        };
        let para = match row.kind {
            RowKind::Notice => Para::plain(&text, &SMALL).align(Align::Center),
            _ => Para::markdown(&text),
        };
        let mut t = Texts::default();
        let mut c = Canvas::new(&mut t, Rect::new(0, 0, W, 100_000), &uikit::PAPER);
        draw_para(
            &mut c,
            M,
            0,
            W - 2 * M,
            &para,
            &Colors::on(&uikit::PAPER, INK, PAPER),
        );
        let mut runs = t.0;
        runs.sort_by_key(|r| (r.rect.y, r.rect.x));
        out.extend(runs.into_iter().map(|r| r.text));
    }
    out
}

/// Read from the newest page up to the oldest and back down, collecting each page.
fn read_up_and_down(s: &mut Sim) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    assert_eq!(s.page(), 0);
    let mut up = vec![s.lines()];
    for _ in 0..200 {
        let before = s.page();
        s.press(BOOT);
        if s.page() == before {
            break;
        }
        up.push(s.lines());
    }
    let mut down = vec![s.lines()];
    for _ in 0..200 {
        let before = s.page();
        s.press(PWR);
        if s.page() == before {
            break;
        }
        down.push(s.lines());
    }
    (up, down)
}

fn check_pages(rows: &[ChatRow], s: &mut Sim) {
    let want = all_lines(rows);
    let (up, down) = read_up_and_down(s);
    // Down retraces up exactly and ends at the newest page.
    let mut back: Vec<_> = down.clone();
    back.reverse();
    assert_eq!(up, back, "going down shows other pages than going up");
    assert_eq!(s.page(), 0, "going down ends at the newest page");
    // Every line is on exactly one page, in order, none twice, none lost.
    let got: Vec<String> = down.iter().flatten().cloned().collect();
    if got != want {
        let missing: Vec<_> = want.iter().filter(|l| !got.contains(l)).collect();
        panic!(
            "the pages do not show the transcript line by line\nmissing: {missing:#?}\npages: {down:#?}"
        );
    }
    assert!(down.iter().all(|p| !p.is_empty()), "an empty page");
}

#[test]
fn every_line_of_a_long_chat_is_on_a_page() {
    let rows = long_chat_rows();
    let mut s = Sim::open(rows.clone());
    check_pages(&rows, &mut s);
    assert!(chat_pages(&s) > 10, "a long chat has many pages");
    let newest = s.lines();
    assert_eq!(
        newest.last(),
        all_lines(&rows).last(),
        "the newest page ends with the last line"
    );
}

#[test]
fn the_long_message_in_the_middle_is_read_whole() {
    let mut rows = long_chat_rows();
    rows.truncate(3);
    let mut s = Sim::open(rows.clone());
    check_pages(&rows, &mut s);
    assert!(chat_pages(&s) > 5, "the long message spans pages");
}

/// The page count in the status bar ("3/14").
fn chat_pages(s: &Sim) -> usize {
    let mut t = Texts::default();
    s.p.draw(&mut t);
    t.0.iter()
        .find_map(|r| r.text.split_once('/').and_then(|(_, n)| n.parse().ok()))
        .expect("a page count")
}

#[test]
fn every_line_is_on_a_page_while_the_bot_is_typing() {
    let rows = long_chat_rows();
    let mut s = Sim::open(rows.clone());
    s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Typing)));
    check_pages(&rows, &mut s);
}

#[test]
fn a_reply_that_grows_while_older_pages_are_read() {
    let mut rows = long_chat_rows();
    let full = rows.pop().unwrap();
    let mut growing = full.clone();
    growing.text = LONG_LAST[..LONG_LAST.find("\n\n").unwrap()].into();
    rows.push(growing);
    let mut s = Sim::open(rows.clone());
    s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Typing)));
    for _ in 0..3 {
        s.press(BOOT);
    }
    let reading = s.lines();
    // The reply grows (the station upserts the row as it streams), then is done. The pages
    // are cut from the newest end, so they move, but what was read stays on the glass.
    s.model(Model::Chat(ChatUpdate::Upsert(full.clone())));
    let now = s.lines();
    assert!(
        now.contains(&reading[0]),
        "the page being read went away: {reading:?} -> {now:?}"
    );
    s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Idle)));
    rows.pop();
    rows.push(full);
    // Down from here reaches the very last line.
    for _ in 0..50 {
        if s.page() == 0 {
            break;
        }
        s.press(PWR);
    }
    assert_eq!(s.page(), 0);
    assert_eq!(s.lines().last(), all_lines(&rows).last());
    check_pages(&rows, &mut s);
}

#[test]
fn a_list_that_fits_a_page_is_not_cut() {
    let r = |id, kind, text: &str| ChatRow {
        id,
        kind,
        text: text.into(),
        pending: false,
    };
    let items = ["один пункт;", "второй пункт;", "третий пункт."];
    // The paragraphs above push the list across a page boundary, whatever the page size.
    for n in 1..12 {
        let words = "слово ".repeat(n * 3);
        let rows = vec![
            r(1, RowKind::User, words.trim()),
            r(
                2,
                RowKind::Bot,
                &format!("Список:\n\n- {}\n- {}\n- {}", items[0], items[1], items[2]),
            ),
        ];
        let mut s = Sim::open(rows.clone());
        check_pages(&rows, &mut s);
        let (_, down) = read_up_and_down(&mut s);
        let page = down
            .iter()
            .find(|p| p.iter().any(|l| l == items[0]))
            .unwrap();
        for item in items {
            assert!(
                page.iter().any(|l| l == item),
                "{item:?} is not with the list: {page:?}"
            );
        }
    }
}

/// A chat of `n` rows: questions, short and medium answers, and every fourth answer longer
/// than a page (one of them as long as a long code answer: 10 kB, over the old 6000-byte cut).
fn history(n: u32) -> Vec<ChatRow> {
    (0..n)
        .map(|i| {
            let (kind, text) = match i % 8 {
                _ if i == n / 2 => (
                    RowKind::Bot,
                    format!("Ответ {i}, очень длинный.\n\n{}", LONG_MIDDLE.repeat(8)),
                ),
                1 | 5 => (RowKind::Bot, format!("Ответ {i}. {LONG_MIDDLE}")),
                3 => (
                    RowKind::Bot,
                    format!("Ответ {i}: {}", "коротко и ясно. ".repeat(12)),
                ),
                7 => (RowKind::Bot, format!("Ответ {i}.")),
                6 => (RowKind::Notice, format!("Сегодня 9:{i:02}")),
                _ => (RowKind::User, format!("Вопрос {i}: а что дальше?")),
            };
            ChatRow {
                id: 2 * i + 2,
                kind,
                text,
                pending: false,
            }
        })
        .collect()
}

/// Press `key` until nothing changes any more (the station answers loads at once), and
/// collect every page shown, the first included.
fn read_to_the_end(s: &mut Sim, key: Key) -> Vec<Vec<String>> {
    let mut pages = vec![s.lines()];
    for _ in 0..1000 {
        let before = (s.page(), s.lines());
        s.press(key);
        if (s.page(), s.lines()) == before {
            return pages;
        }
        pages.push(s.lines());
    }
    panic!("no end in 1000 presses");
}

fn assert_lines(what: &str, got: &[String], want: &[String]) {
    if got != want {
        let at = got.iter().zip(want).position(|(g, w)| g != w);
        let at = at.unwrap_or(got.len().min(want.len()));
        let lo = at.saturating_sub(3);
        panic!(
            "{what}: the pages do not show the transcript line by line ({} lines, {} wanted); \
             from line {at}:\ngot:  {:#?}\nwant: {:#?}",
            got.len(),
            want.len(),
            &got[lo..(at + 4).min(got.len())],
            &want[lo..(at + 4).min(want.len())]
        );
    }
}

#[test]
fn a_long_history_is_read_up_to_its_start_and_down_to_its_end() {
    let rows = history(100);
    assert!(rows.iter().any(|r| r.text.len() > 10_000));
    let want = all_lines(&rows);
    let mut s = Sim::open_history(rows.clone());
    assert_eq!(s.p.data.chat.rows.len(), PAGE_ROWS);
    // Up, page by page: the station's pages of 12 rows come as the top of the window is
    // reached; the window keeps 32 rows, so the newest ones make room.
    let mut up = read_to_the_end(&mut s, BOOT);
    assert_eq!(s.p.data.chat.rows[0].id, rows[0].id, "up to the first row");
    assert!(s.p.data.chat.more_newer, "the newest rows made room");
    up.reverse();
    assert_lines("up", &up.concat(), &want);
    // And down again: the newest rows come back as the bottom of the window is reached.
    let down = read_to_the_end(&mut s, PWR);
    assert_eq!(s.page(), 0);
    assert!(!s.p.data.chat.more_newer, "back at the live end");
    assert_lines("down", &down.concat(), &want);
    assert_eq!(
        s.lines().last(),
        want.last(),
        "the newest page ends with the last line"
    );
    assert!(down.iter().all(|p| !p.is_empty()), "an empty page");
}

#[test]
fn a_load_that_comes_late_leaves_the_page_being_read() {
    let rows = history(60);
    let mut s = Sim::open_history(rows);
    // Up to the top of the window; one more press asks for older rows ...
    while s.page() + 1 < chat_pages(&s) {
        s.press(BOOT);
    }
    s.press_only(BOOT);
    assert!(matches!(s.acts[..], [Action::ChatLoadOlder { .. }]));
    // ... a second one does not ask again
    s.press_only(BOOT);
    assert_eq!(s.acts.len(), 1);
    // ... and the user turns back down before they come: his page stays.
    s.press_only(PWR);
    let reading = s.lines();
    s.serve();
    assert_eq!(s.lines(), reading);
    // Down to the bottom of the window, which asks for the newer rows that made room (none
    // here: the window was not full), and the live end.
    let down = read_to_the_end(&mut s, PWR);
    assert_eq!(down.last(), Some(&s.lines()));
    assert_eq!(s.page(), 0);
}
