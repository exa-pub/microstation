//! Text layout: Cyrillic wrapping, ellipsis, emoji folding, markdown subset.

use uikit::canvas::Canvas;
use uikit::font::{BODY, SMALL};
use uikit::text::{measure, measure_para, wrap, Para};

fn lines(text: &str, width: i32) -> Vec<String> {
    wrap(&Para::plain(text, &BODY), width)
}

#[test]
fn wraps_russian_at_spaces_and_fits_width() {
    let text = "Съешь ещё этих мягких французских булок, да выпей чаю";
    let out = lines(text, 150);
    assert!(out.len() >= 3, "{out:?}");
    for l in &out {
        assert!(measure(&BODY, l) <= 150, "{l:?} too wide");
        assert!(!l.starts_with(' ') && !l.ends_with(' '), "{l:?}");
    }
    // Nothing lost, nothing split inside a word.
    assert_eq!(out.join(" "), text);
}

#[test]
fn never_splits_utf8_or_words_unless_forced() {
    let out = lines("Превысокомногорассмотрительствующий человек", 120);
    assert!(out.len() >= 3);
    for l in &out {
        assert!(measure(&BODY, l) <= 120);
    }
    // A forced break keeps every character.
    assert_eq!(
        out.concat().replace(' ', ""),
        "Превысокомногорассмотрительствующийчеловек"
    );
}

#[test]
fn one_letter_words_do_not_dangle() {
    // "в", "с", "и", "к" stay with the following word.
    for width in 60..200 {
        for l in lines(
            "Поехали в Москву с друзьями и к вечеру вернулись в деревню",
            width,
        ) {
            for bad in [" в", " с", " и", " к"] {
                assert!(
                    !l.ends_with(bad),
                    "width {width}: {l:?} ends with a dangling preposition"
                );
            }
        }
    }
}

#[test]
fn dashes_and_closing_punctuation_do_not_start_a_line() {
    // (From the width at which "word + dash" fits on a line at all.)
    for width in 110..220 {
        for l in lines("Москва — столица , а Нева — река . Да !", width)
        {
            let first = l.chars().next().unwrap();
            assert!(!"—,.!".contains(first), "width {width}: {l:?}");
        }
    }
}

#[test]
fn no_break_space_holds() {
    for width in 40..120 {
        for l in lines("цена 100\u{a0}₽ за штуку", width) {
            assert!(!l.ends_with("100"), "width {width}: {l:?}");
        }
    }
}

#[test]
fn breaks_after_hyphen_and_slash() {
    // Narrower than "когда-нибудь": the word breaks after its hyphen.
    let out = lines("как-нибудь когда-нибудь где-нибудь", 80);
    assert!(out.iter().any(|l| l.ends_with('-')), "{out:?}");
    assert!(out.iter().all(|l| measure(&BODY, l) <= 80), "{out:?}");
    let out = lines("https://example.com/очень/длинный/путь/к/файлу", 130);
    assert!(
        out.len() > 1 && out.iter().all(|l| measure(&BODY, l) <= 130),
        "{out:?}"
    );
}

#[test]
fn newlines_and_empty_lines() {
    // The empty line produces no visual line but keeps its height.
    assert_eq!(lines("раз\nдва\n\nтри", 300), ["раз", "два", "три"]);
    assert_eq!(
        measure_para(&Para::plain("раз\nдва\n\nтри", &BODY), 300).h,
        4 * BODY.line_height()
    );
    assert_eq!(measure_para(&Para::plain("", &BODY), 300).h, 0);
}

#[test]
fn max_lines_adds_ellipsis_within_width() {
    let text =
        "Очень длинное сообщение, которое никак не помещается в две строки на маленьком экране";
    let out = wrap(&Para::plain(text, &SMALL).lines(2), 140);
    assert_eq!(out.len(), 2);
    assert!(out[1].ends_with('…'), "{out:?}");
    assert!(measure(&SMALL, &out[1]) <= 140);
    let m = measure_para(&Para::plain(text, &SMALL).lines(2), 140);
    assert!(m.truncated && m.lines == 2 && m.h == 2 * SMALL.line_height());
    // Text that fits is left alone.
    let out = wrap(&Para::plain("коротко", &SMALL).lines(2), 140);
    assert_eq!(out, ["коротко"]);
    // A hard line break beyond the limit also shows the ellipsis.
    assert_eq!(
        wrap(&Para::plain("раз\nдва", &SMALL).lines(1), 140),
        ["раз…"]
    );
}

#[test]
fn emoji_sequences_collapse_to_one_placeholder() {
    let w1 = measure(&BODY, "👍");
    assert!(w1 > 0);
    // Skin tone, ZWJ family, flag, variation selector: one placeholder each.
    for s in ["👍🏽", "👨‍👩‍👧‍👦", "🇷🇺", "❤️"] {
        assert_eq!(measure(&BODY, s), w1, "{s}");
    }
    assert_eq!(measure(&BODY, "👍👍"), 2 * w1);
    // Combining marks and zero-width characters take no room.
    assert_eq!(measure(&BODY, "за\u{301}мок"), measure(&BODY, "замок"));
    assert_eq!(measure(&BODY, "a\u{200b}b\u{feff}"), measure(&BODY, "ab"));
    // Unsupported scripts get the box, not nothing.
    assert!(measure(&BODY, "漢字") > 0);
}

#[test]
fn markdown_inline_markers_are_hidden() {
    let md = |s: &str| wrap(&Para::markdown(s), 1000);
    assert_eq!(
        md("**жирный** и *курсив* и `код`"),
        ["жирный и курсив и код"]
    );
    assert_eq!(
        md("__жирный__ и _курсив_ и ~~зачёркнуто~~"),
        ["жирный и курсив и зачёркнуто"]
    );
    assert_eq!(
        md("ссылка [сюда](https://example.com/a_b) и всё"),
        ["ссылка сюда и всё"]
    );
    assert_eq!(md("***оба***"), ["оба"]);
    // Things that only look like markers stay.
    assert_eq!(
        md("snake_case_name и 5*3*2 и a * b"),
        ["snake_case_name и 5*3*2 и a * b"]
    );
    assert_eq!(md("незакрытая **звезда"), ["незакрытая **звезда"]);
    assert_eq!(
        md("экранирование \\*вот так\\*"),
        ["экранирование *вот так*"]
    );
    assert_eq!(md("`a*b*c` внутри кода"), ["a*b*c внутри кода"]);
}

#[test]
fn markdown_blocks() {
    let md = |s: &str| wrap(&Para::markdown(s), 1000);
    assert_eq!(md("# Заголовок\nтекст"), ["Заголовок", "текст"]);
    assert_eq!(md("- раз\n* два\n  - три"), ["• раз", "• два", "• три"]);
    assert_eq!(md("1. первый\n2) второй"), ["1. первый", "2) второй"]);
    assert_eq!(md("> цитата"), ["цитата"]);
    assert_eq!(md("до\n---\nпосле"), ["до", "---", "после"]);
    assert_eq!(
        md("```rust\nlet a = *b;\n```\nконец"),
        ["let a = *b;", "конец"]
    );
    // Bold text is wider than regular text.
    let bold = measure_para(&Para::markdown("**ширина строки**"), 1000).w;
    let regular = measure_para(&Para::markdown("ширина строки"), 1000).w;
    assert!(bold > regular);
    // Paragraph gap between blocks separated by an empty line.
    let tight = measure_para(&Para::markdown("а\nб"), 1000).h;
    let loose = measure_para(&Para::markdown("а\n\nб"), 1000).h;
    assert!(loose > tight);
}

#[test]
fn list_items_wrap_with_hanging_indent() {
    let p = Para::markdown("- очень длинный пункт списка, который переносится на несколько строк");
    let out = wrap(&p, 160);
    assert!(out.len() >= 3);
    assert!(out[0].starts_with("• "));
    assert!(!out[1].starts_with('•'));
    assert!(measure_para(&p, 160).w <= 160);
}

#[test]
fn measure_is_stable_for_streaming_prefixes() {
    // A reply that grows character by character must never panic or shrink
    // in height, whatever markdown is half-typed at the end.
    let full = "Ответ: **важно** — `код`, [ссылка](http://x) 👍\n- пункт *один*\n```\nfn main() {}\n```\n> итог";
    let mut last = 0;
    let mut cut = 0;
    for (i, _) in full.char_indices().chain([(full.len(), ' ')]) {
        let m = measure_para(&Para::markdown(&full[..i]), 180);
        assert!(m.h + 24 >= last, "height dropped a lot at byte {i}");
        last = m.h;
        cut += 1;
    }
    assert!(cut > 50);
}

/// Every fill and pixel run a drawing makes, in order.
#[derive(Default, PartialEq, Debug)]
struct Ops(Vec<(i32, i32, i32, i32, Vec<u16>)>);

impl uikit::canvas::Surface for Ops {
    fn fill(&mut self, r: uikit::Rect, c: uikit::Color) {
        self.0.push((r.x, r.y, r.w, r.h, vec![c.0]));
    }
    fn run(&mut self, x: i32, y: i32, px: &[uikit::Color]) {
        self.0
            .push((x, y, -1, -1, px.iter().map(|c| c.0).collect()));
    }
}

#[test]
fn a_long_paragraph_drawn_from_its_marks_draws_what_the_whole_layout_draws() {
    use uikit::text::{draw_para, draw_para_marked, measure_marks, Colors, MARK_EVERY};
    // Everything that carries over a line break: spans open across lines, a link, emoji,
    // lists, quotes, headings, rules and code blocks (whose lines are marks too).
    let part = "Обычный текст и **жирный отрывок, который тянется через несколько строк \
подряд**, потом *курсив* и ~~зачёркнутое~~, `код в строке`, [ссылка на \
страницу](https://example.com/x) и 👍🏽 эмодзи.\n\n# Заголовок\n\n> Цитата, которая тоже \
переносится на следующую строку.\n\n- пункт один, довольно длинный, чтобы перенестись\n  - \
вложенный пункт\n1. нумерованный\n\n---\n\n```\nlet x = 1; // a code line long enough to be \
cut at the width\nfn main() {}\n```\n\n";
    let text = part.repeat(12);
    let colors = Colors::on(&uikit::DARK, uikit::Color(0xFFFF), uikit::Color(0x0841));
    for p in [Para::markdown(&text), Para::plain(&text, &BODY)] {
        for width in [120, 236] {
            let (m, marks) = measure_marks(&p, width);
            // (one on every MARK_EVERY-th line drawn, the first excepted)
            let drawn = uikit::text::line_boxes(&p, width).len() as u32;
            assert_eq!(marks.len() as u32, (drawn - 1) / MARK_EVERY);
            // Views of a few heights at every scroll position, and partly outside.
            for h in [40, 151, 212] {
                for top in (-60..m.h + 20).step_by(13) {
                    let clip = uikit::Rect::new(0, 28, 320, h);
                    let y = 28 - top;
                    let mut whole = Ops::default();
                    draw_para(
                        &mut Canvas::new(&mut whole, clip, &uikit::DARK),
                        10,
                        y,
                        width,
                        &p,
                        &colors,
                    );
                    let mut marked = Ops::default();
                    draw_para_marked(
                        &mut Canvas::new(&mut marked, clip, &uikit::DARK),
                        10,
                        y,
                        width,
                        &p,
                        &colors,
                        &marks,
                    );
                    assert!(
                        whole == marked,
                        "md {} width {width}, view {h} px at {top}",
                        p.md
                    );
                }
            }
        }
    }
    // A short paragraph has no marks (and allocates none).
    assert!(measure_marks(&Para::markdown("Hello, **world**."), 200)
        .1
        .is_empty());
}
