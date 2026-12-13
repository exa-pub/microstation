//! Reading a long chat on the colour UI: dragged and flung by touch (Core2) or paged with
//! the keys (keys-only boards), to the top and back to the bottom. Every line of every
//! message comes into view, and the bottom shows the last line with the scroll range equal
//! to the content height minus the viewport.

#[path = "../devkit/mod.rs"]
mod devkit;

use devkit::scenes::*;
use uikit::canvas::{Canvas, Surface, TextRun};
use uikit::font::{BODY, SMALL};
use uikit::text::{draw_para, Align, Colors, Para};
use uikit::*;
use uimodel::*;

// The chat's geometry (`screens/chat.rs`).
const M: i32 = 8;
const PAD_X: i32 = 12;
const PAD_Y: i32 = 7;
const EDGE: i32 = 6;
const Z_DICTATE: u16 = 1;

const LONG_MIDDLE: &str = "Станция — это **настольный терминал** для ботов: она слушает, \
говорит, показывает переписку и запускает маленькие приложения. Внутри два ядра, одно занято \
звуком, другое экраном и сетью.\n\nЧто она умеет:\n\n- слушать и распознавать речь, даже \
когда бот сам говорит;\n- звонить боту голосом и показывать субтитры;\n- запускать команды, \
например `ls -la /apps`, и показывать их вывод;\n- хранить последние тридцать два сообщения \
каждого чата.\n\nПример сборки:\n\n```\n$ cargo build --release\n   Compiling ui v0.1.0\n   \
Compiling station v0.1.0\n    Finished release in 42.1s\n$ espflash flash station.elf\n\
Connecting...\nChip: esp32s3\nFlash: 8MB\nWriting 1.2MB...\nDone.\n```\n\nПодробнее в \
https://example.com/microstation/docs/epaper-ux.md#47-messages-and-chat-reading-pages-cut-between-lines \
и в файле Превысокомногорассмотрительствующий_длинный_идентификатор_без_пробелов_вообще.txt.";

const LONG_LAST: &str = "Обновление идёт само: станция раз в сутки спрашивает сервер, \
есть ли новая версия, и если есть, скачивает её во второй раздел, проверяет подпись и \
перезапускается. Если новая версия не запустилась, станция сама возвращается к старой.\n\n\
Шаги вручную:\n\n1. Откройте «Настройки», затем «Обновления».\n2. Нажмите «Проверить \
сейчас» и дождитесь конца загрузки, это может занять минуту.\n3. Нажмите «Перезапустить».\n\n\
The update is signed; an unsigned image is refused and the old one keeps running. \
Last line: the end of the very last message.";

fn row(id: u32, kind: RowKind, text: &str) -> ChatRow {
    ChatRow {
        id,
        kind,
        text: text.into(),
        pending: false,
    }
}

fn long_rows() -> Vec<ChatRow> {
    vec![
        row(1, RowKind::Notice, "Today 9:15 AM"),
        row(
            2,
            RowKind::User,
            "Расскажи подробно, как устроена станция, с примерами",
        ),
        row(3, RowKind::Bot, LONG_MIDDLE),
        row(4, RowKind::User, "А как обновить прошивку?"),
        row(5, RowKind::Bot, LONG_LAST),
    ]
}

#[derive(Default)]
struct Texts(Vec<TextRun>);

impl Surface for Texts {
    fn fill(&mut self, _r: Rect, _c: Color) {}
    fn run(&mut self, _x: i32, _y: i32, _px: &[Color]) {}
    fn wants_text(&self) -> bool {
        true
    }
    fn text(&mut self, run: TextRun) {
        self.0.push(run);
    }
}

/// The lines of one paragraph as drawn at `width`, top to bottom.
fn para_lines(p: &Para<'_>, width: i32) -> Vec<String> {
    let mut t = Texts::default();
    let mut c = Canvas::new(&mut t, Rect::new(0, 0, 1000, 100_000), &uikit::DARK);
    draw_para(
        &mut c,
        0,
        0,
        width,
        p,
        &Colors::on(&uikit::DARK, Color(0), Color(1)),
    );
    let mut runs = t.0;
    runs.sort_by_key(|r| (r.rect.y, r.rect.x));
    runs.into_iter().map(|r| r.text).collect()
}

/// Every line of the transcript, oldest first (text rows only).
fn all_lines(s: &Sim, rows: &[ChatRow]) -> Vec<String> {
    let w = s.desc().width as i32;
    let tw = w - 2 * M - 2 * PAD_X - (w / 8).min(40);
    rows.iter()
        .flat_map(|r| match r.kind {
            RowKind::User => para_lines(&Para::plain(&r.text, &BODY), tw),
            RowKind::Bot => para_lines(&Para::markdown(&r.text), tw),
            RowKind::Notice => para_lines(
                &Para::plain(&r.text, &SMALL).lines(2).align(Align::Center),
                tw + 2 * PAD_X,
            ),
            _ => panic!("text rows only"),
        })
        .collect()
}

/// The transcript's viewport: under the status bar, above the action bar.
fn view(s: &mut Sim) -> (i32, i32) {
    let top = if s.desc().height < 220 { 22 } else { 28 };
    let dictate =
        s.ui.targets()
            .into_iter()
            .find(|t| t.0 == Z_DICTATE)
            .unwrap()
            .1;
    (top, dictate.y - 4)
}

/// The transcript lines fully in view, top to bottom.
fn visible(s: &mut Sim) -> Vec<TextRun> {
    let (top, bottom) = view(s);
    let mut v: Vec<_> =
        s.ui.text_runs()
            .into_iter()
            .filter(|r| !r.clipped && r.rect.y >= top && r.rect.bottom() <= bottom)
            .collect();
    v.sort_by_key(|r| (r.rect.y, r.rect.x));
    v
}

fn open(s: &mut Sim, rows: Vec<ChatRow>) {
    s.go(Route::Home);
    s.go(Route::Bots);
    s.model(Model::Bots(Listing::Items(bots())));
    s.select(0);
    s.model(Model::Chat(ChatUpdate::Open {
        bot: 1,
        session: 0,
        title: "Грок".into(),
        rows,
        more_older: false,
    }));
}

#[derive(Clone, Copy, Debug)]
enum How {
    /// Slow drags of 60 px, the finger resting before it lifts.
    Drag,
    /// Quick swipes that fling.
    Swipe,
}

/// One step towards the top (`up`) or the bottom.
fn step(s: &mut Sim, how: How, up: bool) {
    let x = s.desc().width as i32 / 3;
    let (top, bottom) = view(s);
    let (a, b) = (top + 30, bottom - 30);
    match how {
        How::Drag => {
            let (from, to) = if up { (a, a + 60) } else { (b, b - 60) };
            s.drag((x, from), (x, to), 6, 300, false);
            s.tick(300);
            s.touch(TouchPhase::Up, x, to);
        }
        How::Swipe => {
            let (from, to) = if up { (a, b) } else { (b, a) };
            s.drag((x, from), (x, to), 3, 60, true);
            s.tick(1500);
        }
    }
}

/// Go to the top, then to the bottom, collecting what was in view on the way down.
fn read(s: &mut Sim, how: How) -> Vec<String> {
    let mut last = Vec::new();
    for _ in 0..300 {
        step(s, how, true);
        let now: Vec<String> = visible(s).into_iter().map(|r| r.text).collect();
        if now == last {
            break;
        }
        last = now;
    }
    let mut seen: Vec<String> = last.clone();
    for _ in 0..300 {
        step(s, how, false);
        let now: Vec<String> = visible(s).into_iter().map(|r| r.text).collect();
        if now == last {
            break;
        }
        seen.extend(now.iter().cloned());
        last = now;
    }
    seen
}

fn check(s: &mut Sim, rows: &[ChatRow], how: How) {
    let want = all_lines(s, rows);
    let seen = read(s, how);
    // (a fling passes lines too fast to see; it only has to reach both ends)
    let missing: Vec<_> = match how {
        How::Swipe => [&want[0]]
            .into_iter()
            .filter(|l| !seen.contains(l))
            .collect(),
        _ => want.iter().filter(|l| !seen.contains(l)).collect(),
    };
    assert!(missing.is_empty(), "{how:?}: never in view: {missing:#?}");
    // At the bottom the last line is in view, the bubble's padding and the edge under it:
    // the scroll range is the content height minus the viewport, to the pixel.
    let (_, bottom) = view(s);
    let v = visible(s);
    let end = v.last().expect("nothing in view");
    assert_eq!(
        Some(&end.text),
        want.last(),
        "{how:?}: the bottom is not the end"
    );
    assert_eq!(
        bottom - end.rect.bottom(),
        PAD_Y + EDGE,
        "{how:?}: the end is not at the bottom of the view"
    );
}

#[test]
fn a_long_chat_reads_to_the_end_by_drag_and_swipe_on_the_core2() {
    for how in [How::Drag, How::Swipe] {
        for last in [true, false] {
            let mut rows = long_rows();
            if !last {
                rows.truncate(3);
            }
            let mut s = Sim::new(ScreenDesc::CORE2_V13, Lang::En);
            open(&mut s, rows.clone());
            check(&mut s, &rows, how);
        }
    }
}

#[test]
fn a_reply_that_streams_while_scrolled_up_reads_to_its_end() {
    let rows = long_rows();
    let mut s = Sim::new(ScreenDesc::CORE2_V13, Lang::En);
    open(&mut s, rows[..4].to_vec());
    s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Typing)));
    for _ in 0..4 {
        step(&mut s, How::Drag, true);
    }
    let reading: Vec<String> = visible(&mut s).into_iter().map(|r| r.text).collect();
    // The reply streams in, chunk by chunk, while older messages are read.
    let mut cut = 0;
    while cut < LONG_LAST.len() {
        cut = (cut + 60).min(LONG_LAST.len());
        while !LONG_LAST.is_char_boundary(cut) {
            cut += 1;
        }
        s.model(Model::Chat(ChatUpdate::Preview(Some(
            LONG_LAST[..cut].into(),
        ))));
        let now: Vec<String> = visible(&mut s).into_iter().map(|r| r.text).collect();
        assert_eq!(now, reading, "the text being read moved");
    }
    // Scroll down while it is still the preview: its last line comes into view.
    let want = all_lines(&s, &rows);
    for _ in 0..100 {
        step(&mut s, How::Drag, false);
    }
    let v = visible(&mut s);
    assert!(
        v.iter().any(|r| Some(&r.text) == want.last()),
        "the streamed reply's last line is not in view: {:?}",
        v.iter().map(|r| &r.text).collect::<Vec<_>>()
    );
    // The typing line is gone with the preview; the row lands, the chat stays at the end.
    s.model(Model::Chat(ChatUpdate::Upsert(rows[4].clone())));
    s.model(Model::Chat(ChatUpdate::Preview(None)));
    s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Idle)));
    check(&mut s, &rows, How::Drag);
}

#[test]
fn the_typing_line_under_a_long_reply_is_reached() {
    let rows = long_rows();
    let mut s = Sim::new(ScreenDesc::CORE2_V13, Lang::En);
    open(&mut s, rows.clone());
    s.model(Model::Chat(ChatUpdate::Activity(BotActivity::Typing)));
    let _ = read(&mut s, How::Drag);
    let (_, bottom) = view(&mut s);
    let v = visible(&mut s);
    let end = v.last().unwrap();
    assert!(end.text.starts_with("Typing"), "{:?}", end.text);
    let want = all_lines(&s, &rows);
    assert!(v.iter().any(|r| Some(&r.text) == want.last()));
    // The status line is 22 px with the label centred in it, and the edge below.
    assert!(bottom - end.rect.bottom() >= EDGE && bottom - end.rect.bottom() <= EDGE + 6);
}

#[test]
fn a_reply_of_ten_kilobytes_is_read_whole() {
    // (a long code answer: over the 2000 bytes the station kept of a row, and the 6000 the
    // UI kept, until 2026-12-12)
    let mut rows = long_rows();
    let long = format!("{}\n\nLast line of the long one.", LONG_MIDDLE.repeat(8));
    assert!(long.len() > 10_000 && long.len() <= MAX_ROW_BYTES);
    rows[2].text = long.clone();
    rows.truncate(3);
    let mut s = Sim::new(ScreenDesc::CORE2_V13, Lang::En);
    open(&mut s, rows.clone());
    check(&mut s, &rows, How::Drag);
}

#[test]
fn a_long_reply_whose_text_changes_draws_as_if_it_had_come_so() {
    // (the bubble's layout is kept between frames: a new text must not draw with the old one's)
    let old = format!("{}\n\nLast line of the old one.", LONG_MIDDLE.repeat(6));
    let new = format!("{}\n\nLast line of the new one.", LONG_LAST.repeat(7));
    let mut rows = long_rows();
    rows.truncate(3);
    let mut changed = rows.clone();
    rows[2].text = old;
    changed[2].text = new;
    let mut a = Sim::new(ScreenDesc::CORE2_V13, Lang::En);
    open(&mut a, rows);
    // drawn once, then the text changes in place
    a.ui.invalidate_all();
    a.ui.render(&mut a.fb).unwrap();
    a.model(Model::Chat(ChatUpdate::Upsert(changed[2].clone())));
    let mut b = Sim::new(ScreenDesc::CORE2_V13, Lang::En);
    open(&mut b, changed.clone());
    for i in 0..40 {
        for s in [&mut a, &mut b] {
            s.ui.invalidate_all();
            s.ui.render(&mut s.fb).unwrap();
        }
        assert!(a.fb.px == b.fb.px, "step {i}: the screens differ");
        step(&mut a, How::Drag, true);
        step(&mut b, How::Drag, true);
    }
    let seen = read(&mut a, How::Drag);
    let want = all_lines(&a, &changed);
    let missing: Vec<_> = want.iter().filter(|l| !seen.contains(l)).collect();
    assert!(missing.is_empty(), "never in view: {missing:#?}");
}
