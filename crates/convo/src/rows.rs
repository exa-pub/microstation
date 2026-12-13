//! Transcript rows for the screen: what a row of the service becomes in the UI's vocabulary,
//! the id scheme, text limits and the time separators.

use alloc::format;
use alloc::string::String;

use grokclient::transcript::{Row, RowBody, RowKind};
use uimodel::{ChatRow, RowKind as UiKind};

use crate::config::Config;

/// Ids from here on are made up locally: messages that wait for their echo, a call row that
/// the service has not written (yet). They sort after every transcript row.
pub(crate) const LOCAL_BASE: u32 = 0xB000_0000;

/// UI id of the transcript row `seq`. Ids keep the transcript order; the odd id below a row
/// belongs to the time separator in front of it.
pub(crate) fn row_id(seq: u64) -> u32 {
    (seq.clamp(1, (LOCAL_BASE / 2 - 1) as u64) as u32) * 2
}

/// UI id of the time separator in front of the row `seq`.
pub(crate) fn sep_id(seq: u64) -> u32 {
    row_id(seq) - 1
}

/// The `seq` an id stands for (a row or its separator); `None` for local ids.
pub(crate) fn seq_of(id: u32) -> Option<u64> {
    (id < LOCAL_BASE).then(|| u64::from(id.div_ceil(2)))
}

/// Cuts `text` to at most `max` bytes at a character boundary; a cut text ends with "…".
pub(crate) fn clip(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    // Not in the middle of a word break or a half-written markdown marker if it is cheap to
    // avoid: trailing whitespace goes.
    while text.ends_with(char::is_whitespace) {
        text.pop();
    }
    text.push('…');
}

/// One line of at most `max` bytes: line breaks become spaces.
pub(crate) fn one_line(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max));
    let mut space = false;
    for c in text.trim().chars() {
        if c.is_whitespace() || c.is_control() {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(c);
        if out.len() > max {
            break;
        }
    }
    clip(&mut out, max);
    out
}

/// A reply as it is read out: the text as the screen shows it — markdown markers, list
/// bullets, heading marks, code fences and link targets removed, one line — and at most `max`
/// bytes of it. A longer text ends with the last sentence that fits, if that keeps at least
/// half of it, else with the last word that fits; nothing is appended.
pub(crate) fn speakable(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max + 64));
    for line in text.lines() {
        let mut line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            continue;
        }
        // Block marks: headings, quotes, bullets, numbered items.
        line = line.trim_start_matches(['#', '>']).trim_start();
        for bullet in ["- ", "* ", "+ ", "• "] {
            if let Some(rest) = line.strip_prefix(bullet) {
                line = rest.trim_start();
                break;
            }
        }
        if line.is_empty()
            || line
                .chars()
                .all(|c| matches!(c, '-' | '*' | '_' | '=' | ' '))
        {
            continue;
        }
        if !out.is_empty() {
            // A line that did not end a sentence is followed by a pause all the same.
            if !out.ends_with(['.', '!', '?', ':', ';', ',', '…', '。', '！', '？']) {
                out.push('.');
            }
            out.push(' ');
        }
        let mut chars = line.chars().peekable();
        let mut space = false;
        while let Some(c) = chars.next() {
            match c {
                // Emphasis and code marks. (An underscore inside a word stays.)
                '*' | '`' | '~' => continue,
                '_' if space
                    || out.is_empty()
                    || out.ends_with(|p: char| !p.is_alphanumeric())
                    || chars.peek().is_none_or(|n| !n.is_alphanumeric()) =>
                {
                    continue
                }
                // `[text](target)`, `![alt](target)`: the text.
                '!' if chars.peek() == Some(&'[') => continue,
                '[' => continue,
                ']' => {
                    if chars.peek() == Some(&'(') {
                        for skipped in chars.by_ref() {
                            if skipped == ')' {
                                break;
                            }
                        }
                    }
                    continue;
                }
                c if c.is_whitespace() || c.is_control() => {
                    space = true;
                    continue;
                }
                _ => {}
            }
            if space && !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
        if out.len() > max + 64 {
            break;
        }
    }
    let trimmed = out.trim_end().len();
    out.truncate(trimmed);
    if out.len() <= max {
        return out;
    }
    let mut end = max;
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    // The cut falls right behind a word or a sentence if what follows is a space.
    let clean = out[end..].starts_with(' ');
    let head = &out[..end];
    let sentence = head
        .char_indices()
        .filter(|(at, c)| {
            let after = at + c.len_utf8();
            match c {
                '。' | '！' | '？' => true,
                '.' | '!' | '?' | '…' => {
                    after == head.len() && clean || head[after..].starts_with(' ')
                }
                _ => false,
            }
        })
        .map(|(at, c)| at + c.len_utf8())
        .next_back();
    let cut = match sentence {
        Some(at) if at >= max / 2 => at,
        _ if clean => end,
        _ => head.rfind(' ').filter(|at| *at > 0).unwrap_or(end),
    };
    out.truncate(cut);
    let trimmed = out.trim_end().len();
    out.truncate(trimmed);
    out
}

/// The second line of a file card: the type, from the name's extension ("PDF").
fn file_note(name: &str) -> Option<String> {
    let ext = name.rsplit_once('.')?.1;
    (1..=5)
        .contains(&ext.len())
        .then(|| ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .filter(|ok| *ok)
        .map(|_| ext.to_ascii_uppercase())
}

fn file_text(name: &str) -> String {
    let mut text = one_line(name, 120);
    if let Some(note) = file_note(name) {
        text.push('\n');
        text.push_str(&note);
    }
    text
}

/// Text of a call row: "Voice chat", with its length when known.
pub(crate) fn call_text(duration_ms: u64) -> String {
    let secs = duration_ms.div_ceil(1000);
    match secs {
        0 => "Voice chat".into(),
        1..=59 => format!("Voice chat · {secs} s"),
        _ => format!("Voice chat · {} min", (secs + 30) / 60),
    }
}

fn permission_text(row: &Row) -> Option<String> {
    let what = one_line(&row.text, 120);
    Some(match row.status.as_str() {
        // The desktop drops an expired card.
        "expired" => return None,
        "allowed" | "always" => format!("Allowed: {what}"),
        "denied" | "never" | "refused" => format!("Not allowed: {what}"),
        _ => format!("Asks for permission: {what}"),
    })
}

/// What a transcript row becomes on screen; `None` for rows that are not shown (empty
/// streaming placeholders, events, kinds this device has no use for).
pub(crate) fn to_ui(row: &Row, cfg: &Config) -> Option<ChatRow> {
    let id = row_id(row.seq);
    let plain = |kind: UiKind, mut text: String| {
        clip(&mut text, cfg.row_bytes.min(uimodel::MAX_ROW_BYTES));
        Some(ChatRow {
            id,
            kind,
            text,
            pending: false,
        })
    };
    if row.body != RowBody::Inline {
        // A body the server kept back (too large) or stores elsewhere.
        return plain(
            match row.kind {
                RowKind::User => UiKind::User,
                _ => UiKind::Bot,
            },
            "[long message]".into(),
        );
    }
    match row.kind {
        // What a call passed on to the bot is stored with the user's role (production: a
        // message of the channel `voice:<call id>`). The farewell the client itself sends after
        // every hang-up is not shown; a task from the call is, as a note.
        RowKind::User if row.is_from_call() => {
            if row.text.trim() == grokvoice::harness::FAREWELL {
                None
            } else {
                plain(
                    UiKind::Notice,
                    format!("From the call: {}", one_line(&row.text, 180)),
                )
            }
        }
        RowKind::User => {
            let mut text = row.text.clone();
            if row.truncated {
                text.push('…');
            }
            plain(UiKind::User, text)
        }
        RowKind::Bot if row.is_file() => plain(UiKind::File, file_text(&row.text)),
        RowKind::Bot if row.is_permission_card() => plain(UiKind::Notice, permission_text(row)?),
        // Widgets, forms and the like: nothing this screen can show.
        RowKind::Bot if !row.detail.is_empty() => None,
        RowKind::Bot => {
            if row.is_empty_placeholder() {
                return None;
            }
            let mut text = row.text.clone();
            if row.truncated {
                text.push('…');
            }
            let mut out = plain(UiKind::Bot, text)?;
            out.pending = row.streaming;
            Some(out)
        }
        RowKind::Tool => cfg
            .tool_rows
            .then(|| plain(UiKind::Tool, one_line(&row.text, 160)))
            .flatten(),
        RowKind::Notice => plain(UiKind::Notice, one_line(&row.text, 200)),
        RowKind::VoiceCall => plain(UiKind::Call, call_text(row.duration_ms)),
        RowKind::Attachment => plain(UiKind::UserFile, file_text(&row.text)),
        RowKind::Event => None,
        RowKind::Other => {
            // A kind this client does not know: show its text if it has one.
            if row.text.starts_with('[') {
                None
            } else {
                plain(UiKind::Notice, one_line(&row.text, 200))
            }
        }
    }
}

// --- time separators -----------------------------------------------------------------------------

const DAY_MS: i64 = 86_400_000;

fn local_day(ts_ms: i64, offset_min: i32) -> i64 {
    (ts_ms + i64::from(offset_min) * 60_000).div_euclid(DAY_MS)
}

/// Whether a separator belongs between a row at `prev_ms` and the next one at `ts_ms`
/// (0 = unknown time: never after it, always before the first row with a time).
pub(crate) fn needs_separator(prev_ms: i64, ts_ms: i64, offset_min: i32, gap_ms: i64) -> bool {
    if ts_ms <= 0 {
        return false;
    }
    prev_ms <= 0
        || ts_ms - prev_ms > gap_ms
        || local_day(prev_ms, offset_min) != local_day(ts_ms, offset_min)
}

/// Year, month (1..=12) and day of a day number (days since 1970-01-01).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// The separator's text, as the desktop writes it: "Today 4:11 AM", "Yesterday 9:32 PM",
/// "Dec 6, 2025 5:46 AM". Without a clock the date is always spelled out.
pub(crate) fn separator_text(ts_ms: i64, now_ms: Option<u64>, offset_min: i32) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local = ts_ms + i64::from(offset_min) * 60_000;
    let day = local.div_euclid(DAY_MS);
    let minute_of_day = local.rem_euclid(DAY_MS) / 60_000;
    let (hour24, minute) = (minute_of_day / 60, minute_of_day % 60);
    let hour = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    let half = if hour24 < 12 { "AM" } else { "PM" };
    let today = now_ms.map(|now| local_day(now as i64, offset_min));
    match today.map(|t| t - day) {
        Some(0) => format!("Today {hour}:{minute:02} {half}"),
        Some(1) => format!("Yesterday {hour}:{minute:02} {half}"),
        _ => {
            let (year, month, dom) = civil(day);
            format!(
                "{} {dom}, {year} {hour}:{minute:02} {half}",
                MONTHS[(month - 1) as usize]
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn ids_keep_the_order_and_leave_room_for_separators() {
        assert_eq!((sep_id(1), row_id(1), sep_id(2), row_id(2)), (1, 2, 3, 4));
        assert_eq!(
            (seq_of(1), seq_of(2), seq_of(3)),
            (Some(1), Some(1), Some(2))
        );
        assert_eq!(seq_of(LOCAL_BASE + 3), None);
        assert!(row_id(u64::MAX) < LOCAL_BASE);
    }

    #[test]
    fn long_text_is_cut_with_an_ellipsis() {
        let mut text = "привет, мир".to_string();
        clip(&mut text, 100);
        assert_eq!(text, "привет, мир");
        clip(&mut text, 16);
        assert_eq!(text, "привет,…");
        assert!(text.len() <= 16);
        assert_eq!(one_line("  a\n\nb\tc  ", 20), "a b c");
        assert_eq!(one_line(&"word ".repeat(50), 12), "word word…");
    }

    #[test]
    fn replies_as_they_are_read_out() {
        // As shown: no markdown marks, one line.
        assert_eq!(
            speakable(
                "**Bold** and `code`, a [link](https://example.com/x) and snake_case.",
                600
            ),
            "Bold and code, a link and snake_case."
        );
        assert_eq!(
            speakable(
                "# Weather\n\n- sunny\n- five degrees\n\n```\nlet x = 1;\n```\nThat is _all_.",
                600
            ),
            "Weather. sunny. five degrees. let x = 1; That is all."
        );
        assert_eq!(speakable("  one\ttwo  \n", 600), "one two");
        assert_eq!(speakable("", 600), "");
        // Cut at the end of a sentence, without an ellipsis.
        let long =
            "First sentence here. Second sentence follows! A third one that will not fit in.";
        assert_eq!(
            speakable(long, 50),
            "First sentence here. Second sentence follows!"
        );
        assert_eq!(
            speakable(long, 45),
            "First sentence here. Second sentence follows!"
        );
        // (One byte less and the second sentence does not fit; the first alone would be
        // less than half.)
        assert_eq!(speakable(long, 44), "First sentence here. Second sentence");
        assert_eq!(speakable(long, 30), "First sentence here.");
        // No sentence end in the second half: the last whole word.
        assert_eq!(
            speakable(
                "Short. Then a very long run of words without any stop at all",
                40
            ),
            "Short. Then a very long run of words"
        );
        assert_eq!(
            speakable("word ".repeat(40).as_str(), 22),
            "word word word word"
        );
        assert_eq!(speakable("exactly ten", 11), "exactly ten");
        assert_eq!(speakable("exactly ten more", 11), "exactly ten");
        // Characters stay whole; a decimal point is not the end of a sentence.
        let cyr = speakable(
            "Сегодня солнечно, до плюс пяти. Завтра дождь и ветер до 7.5 м/с, возьмите зонт.",
            80,
        );
        assert_eq!(cyr, "Сегодня солнечно, до плюс пяти.");
        assert_eq!(
            speakable("It is 7.5 degrees outside right now", 9),
            "It is 7.5"
        );
        assert_eq!(speakable("It is 7.5 degrees outside right now", 8), "It is");
        assert!(speakable(&"ж".repeat(700), 601).len() <= 601);
    }

    #[test]
    fn rows_in_the_words_of_the_screen() {
        let cfg = Config::default();
        let row = |kind: RowKind, text: &str| Row {
            seq: 7,
            kind,
            text: text.into(),
            ..Row::default()
        };
        let user = to_ui(&row(RowKind::User, "hi"), &cfg).unwrap();
        assert_eq!(
            (user.id, user.kind, user.text.as_str()),
            (14, UiKind::User, "hi")
        );
        let mut streaming = row(RowKind::Bot, "");
        streaming.streaming = true;
        assert!(to_ui(&streaming, &cfg).is_none(), "an empty placeholder");
        streaming.text = "So far".into();
        assert!(to_ui(&streaming, &cfg).unwrap().pending);
        let mut cut = row(RowKind::Bot, "long");
        cut.truncated = true;
        assert_eq!(to_ui(&cut, &cfg).unwrap().text, "long…");
        let mut file = row(RowKind::Bot, "power-budget.xlsx");
        file.detail = "attachment".into();
        let file = to_ui(&file, &cfg).unwrap();
        assert_eq!(
            (file.kind, file.text.as_str()),
            (UiKind::File, "power-budget.xlsx\nXLSX")
        );
        let mine = to_ui(&row(RowKind::Attachment, "схема.pdf"), &cfg).unwrap();
        assert_eq!(
            (mine.kind, mine.text.as_str()),
            (UiKind::UserFile, "схема.pdf\nPDF")
        );
        assert_eq!(
            to_ui(&row(RowKind::Attachment, "README"), &cfg)
                .unwrap()
                .text,
            "README"
        );
        let mut card = row(RowKind::Bot, "run-command: ls /sd");
        card.detail = "local-tool-permission".into();
        card.status = "pending".into();
        assert_eq!(
            to_ui(&card, &cfg).unwrap().text,
            "Asks for permission: run-command: ls /sd"
        );
        card.status = "allowed".into();
        assert_eq!(to_ui(&card, &cfg).unwrap().kind, UiKind::Notice);
        card.status = "expired".into();
        assert!(to_ui(&card, &cfg).is_none());
        let mut widget = row(RowKind::Bot, "[widget]");
        widget.detail = "widget".into();
        assert!(to_ui(&widget, &cfg).is_none());
        let mut call = row(RowKind::VoiceCall, "[voice call]");
        call.duration_ms = 125_000;
        let call = to_ui(&call, &cfg).unwrap();
        assert_eq!(
            (call.kind, call.text.as_str()),
            (UiKind::Call, "Voice chat · 2 min")
        );
        assert_eq!(call_text(0), "Voice chat");
        assert_eq!(call_text(12_300), "Voice chat · 13 s");
        assert_eq!(
            to_ui(&row(RowKind::Tool, "Shell\nls"), &cfg).unwrap().kind,
            UiKind::Tool
        );
        let hidden = Config {
            tool_rows: false,
            ..Config::default()
        };
        assert!(to_ui(&row(RowKind::Tool, "Shell"), &hidden).is_none());
        assert!(to_ui(&row(RowKind::Event, "x"), &cfg).is_none());
        // Left by a call: the farewell is not shown, a task is a note.
        let mut farewell = row(RowKind::User, grokvoice::harness::FAREWELL);
        farewell.detail = "voice".into();
        assert!(to_ui(&farewell, &cfg).is_none());
        let mut task = row(RowKind::User, "Find the\nmanual");
        task.detail = "voice".into();
        let shown = to_ui(&task, &cfg).unwrap();
        assert_eq!(
            (shown.kind, shown.text.as_str()),
            (UiKind::Notice, "From the call: Find the manual")
        );
        assert!(to_ui(&row(RowKind::Other, "[feedback]"), &cfg).is_none());
        let mut omitted = row(RowKind::Bot, "[long message]");
        omitted.body = RowBody::Omitted;
        assert_eq!(to_ui(&omitted, &cfg).unwrap().text, "[long message]");
    }

    #[test]
    fn separators_as_the_app_writes_them() {
        // 2025-12-06 05:46:00 UTC.
        let t = 1_764_999_960_000i64;
        assert_eq!(separator_text(t, None, 0), "Dec 6, 2025 5:46 AM");
        assert_eq!(
            separator_text(t, Some(t as u64 + 3_600_000), 0),
            "Today 5:46 AM"
        );
        assert_eq!(
            separator_text(t, Some(t as u64 + 20 * 3_600_000), 0),
            "Yesterday 5:46 AM"
        );
        assert_eq!(
            separator_text(t, Some(t as u64 + 3 * 86_400_000), 0),
            "Dec 6, 2025 5:46 AM"
        );
        // UTC+3: 8:46 in the morning; UTC-6: the evening before.
        assert_eq!(separator_text(t, None, 180), "Dec 6, 2025 8:46 AM");
        assert_eq!(separator_text(t, None, -360), "Dec 5, 2025 11:46 PM");
        assert_eq!(separator_text(0, None, 0), "Jan 1, 1970 12:00 AM");
        assert_eq!(
            separator_text(951_825_600_000, None, 0),
            "Feb 29, 2000 12:00 PM"
        );

        let gap = 15 * 60_000;
        assert!(needs_separator(0, t, 0, gap), "the first row with a time");
        assert!(!needs_separator(t, 0, 0, gap), "a row without a time");
        assert!(!needs_separator(t, t + 60_000, 0, gap));
        assert!(needs_separator(t, t + gap + 1, 0, gap));
        // Two minutes apart, but midnight (local) lies between them.
        let before_midnight = 1_765_065_540_000i64; // 2025-12-06 23:59 UTC
        assert!(needs_separator(
            before_midnight,
            before_midnight + 120_000,
            0,
            gap
        ));
        assert!(!needs_separator(
            before_midnight,
            before_midnight + 120_000,
            60,
            gap
        ));
    }
}
