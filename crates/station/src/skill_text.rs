//! The skill that teaches a Grok bot how to use this station as its remote "computer": name,
//! description, the computer label the description quotes, and the body.
//!
//! The body is the template `assets/skill.md` with the device facts filled in from
//! [`BoardCaps`]; nothing about a board is written in the template itself. Its last line is
//! [`version_marker`], which is how `grokclient::skills::Skills::ensure_skill` recognises an
//! up-to-date copy on a bot. The command list inside the template is generated from the shell's
//! own `help` (`UPDATE_SKILL=1 cargo test --test skill_text` rewrites it), and
//! the same test fails when the rendered text changes without a new [`SKILL_VERSION`].

use alloc::format;
use alloc::string::String;

use crate::platform::{BoardCaps, ColorClass, KeyClass, RefreshClass};

/// Version of the skill text. Bump it whenever what a bot would be sent changes (the template,
/// the phrases in this file, a board preset): stations then replace the copy on their bots.
pub const SKILL_VERSION: u32 = 10;

/// The body template.
const TEMPLATE: &str = include_str!("../assets/skill.md");

/// The lines around the generated command list; they are not part of the rendered body.
const COMMANDS_BEGIN: &str = "<!-- commands:begin -->";
const COMMANDS_END: &str = "<!-- commands:end -->";

/// The longest label the service accepts (code points).
const LABEL_MAX: usize = 100;
/// The longest skill description that is safe to send (code points).
const DESCRIPTION_MAX: usize = 300;

/// The last line of the body: an HTML comment (invisible in rendered Markdown) that names the
/// version. The closing `-->` keeps `v1` from matching inside `v10`.
pub fn version_marker() -> String {
    format!("<!-- microstation-skill v{SKILL_VERSION} -->")
}

/// The first four hex digits of the machine id, lower-case; other characters are skipped and a
/// short id is padded with `0`.
fn short_id(machine_id: &str) -> String {
    let mut id: String = machine_id
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(4)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    while id.len() < 4 {
        id.push('0');
    }
    id
}

/// The skill's name: `microstation-<4 hex of the machine id>`. Per device, so two stations of one
/// account do not replace each other's skill, and already in the form of the service's name key.
pub fn skill_name(machine_id: &str) -> String {
    format!("microstation-{}", short_id(machine_id))
}

/// The label the station registers its computer with, e.g.
/// `MicroStation ab12 (M5Stack Core2 v1.3, not Linux: run 'help')`. It is the only text of ours a
/// bot sees in its machine list, so it carries the hint. At most 100 characters and free of
/// double quotes, so [`skill_description`] can quote it.
pub fn computer_label(caps: &BoardCaps, machine_id: &str) -> String {
    const TAIL: &str = ", not Linux: run 'help')";
    let head = format!("MicroStation {} (", short_id(machine_id));
    // Head and tail are ASCII, so their lengths are character counts.
    let room = LABEL_MAX - head.len() - TAIL.len();
    let board: String = caps
        .name
        .chars()
        .filter(|c| *c != '"' && !c.is_control())
        .take(room)
        .collect();
    format!("{head}{}{TAIL}", board.trim_end())
}

/// The skill's description: what makes a bot load the body, so it names the computer's label
/// and says when to read the skill. One line, at most 300 characters. No `"` and no `\\`: the
/// service stores a description exactly as it stands between the outer quotes of the front
/// matter (an escaped quote comes back with its backslash), so the label is quoted with “ ”.
pub fn skill_description(caps: &BoardCaps, label: &str) -> String {
    let mut text = format!(
        "Read before using the computer “{label}”, a MicroStation ({}).",
        caps.chip
    );
    // The first sentence is the trigger; the others are dropped if a long label leaves no room.
    for sentence in [
        " Not Linux: emulated shell, fixed command set, little memory, a screen and sound.",
        " Lists commands, files, apps and limits.",
    ] {
        if text.chars().count() + sentence.len() > DESCRIPTION_MAX {
            break;
        }
        text.push_str(sentence);
    }
    if text.chars().count() > DESCRIPTION_MAX {
        text = text.chars().take(DESCRIPTION_MAX).collect();
    }
    text
}

/// The skill's body for this board: the template with every `{{placeholder}}` filled in, ending
/// with [`version_marker`] (no newline after it).
pub fn skill_body(caps: &BoardCaps, label: &str) -> String {
    let facts = Facts {
        label,
        board: caps.name,
        chip: caps.chip,
        screen: screen_text(caps),
        input: input_text(caps),
        audio: audio_text(caps),
        ram: ram_text(caps),
        storage: storage_text(caps),
        sdk: appsvc::SDK_URL,
        marker: version_marker(),
    };
    let mut out = String::with_capacity(TEMPLATE.len() + 512);
    for line in TEMPLATE.lines() {
        if matches!(line.trim(), COMMANDS_BEGIN | COMMANDS_END) {
            continue;
        }
        facts.fill(&mut out, line);
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out
}

/// The values of the template's placeholders.
struct Facts<'a> {
    label: &'a str,
    board: &'a str,
    chip: &'a str,
    screen: String,
    input: String,
    audio: &'static str,
    ram: String,
    storage: String,
    /// Where the app SDK is published.
    sdk: &'static str,
    marker: String,
}

impl Facts<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        Some(match key {
            "label" => self.label,
            "board" => self.board,
            "chip" => self.chip,
            "screen" => &self.screen,
            "input" => &self.input,
            "audio" => self.audio,
            "ram" => &self.ram,
            "storage" => &self.storage,
            "sdk" => self.sdk,
            "marker" => &self.marker,
            _ => return None,
        })
    }

    /// Append `text` with its placeholders replaced. One pass: a value is never expanded again,
    /// and an unknown placeholder stays as it is (the test looks for left-over `{{`).
    fn fill(&self, out: &mut String, mut text: &str) {
        while let Some(start) = text.find("{{") {
            out.push_str(&text[..start]);
            let rest = &text[start + 2..];
            let known = rest
                .find("}}")
                .and_then(|end| self.get(&rest[..end]).map(|value| (value, end)));
            match known {
                Some((value, end)) => {
                    out.push_str(value);
                    text = &rest[end + 2..];
                }
                None => {
                    out.push_str("{{");
                    text = rest;
                }
            }
        }
        out.push_str(text);
    }
}

/// E.g. `320x240 colour touch screen`.
fn screen_text(caps: &BoardCaps) -> String {
    let screen = &caps.screen;
    let color = match screen.color {
        ColorClass::Rgb565 => "colour",
        ColorClass::Mono => "black-and-white",
    };
    let touch = if caps.input.touch { " touch" } else { "" };
    let size = format!("{}x{}", screen.width, screen.height);
    match screen.refresh {
        RefreshClass::Fast => format!("{size} {color}{touch} screen"),
        RefreshClass::Slow => format!(
            "{size} {color}{touch} e-paper, slow to refresh: wait 2 s after an action before you look"
        ),
    }
}

/// What `tap`, `swipe` and `key` can reach.
fn input_text(caps: &BoardCaps) -> String {
    let keys = match caps.input.keys {
        KeyClass::None => "no keys",
        KeyClass::Abc => "three keys A, B, C below the screen",
        KeyClass::Two if caps.screen.color == ColorClass::Mono => {
            "two keys: A up, B down; twice quickly: A back, B select; hold A: home"
        }
        KeyClass::Two => "two keys: A next, B select; A twice quickly: back; hold A: home",
        KeyClass::One => "one key A: press for next, twice quickly to select; hold: home",
        KeyClass::Three => "three keys: A next, B select, C back; hold A: home",
        KeyClass::Knob => "a knob: turn for next or previous, push to select, twice to go back; hold: home",
    };
    if caps.input.touch {
        format!(
            "touch (x 0-{}, y 0-{}, origin top left); {keys}",
            caps.screen.width.saturating_sub(1),
            caps.screen.height.saturating_sub(1)
        )
    } else {
        format!("no touch; {keys}")
    }
}

fn audio_text(caps: &BoardCaps) -> &'static str {
    let audio = &caps.audio;
    match (audio.mic, audio.speaker, audio.full_duplex) {
        (true, true, true) => "microphone and speaker; it can record while it plays",
        (true, true, false) => {
            "microphone and speaker, half-duplex: it cannot record and play at the same time"
        }
        (true, false, _) => "microphone, no speaker",
        (false, true, _) => "speaker, no microphone",
        (false, false, _) => "none",
    }
}

fn ram_text(caps: &BoardCaps) -> String {
    if caps.psram_bytes == 0 {
        String::from("only the chip's internal memory, no PSRAM")
    } else {
        format!(
            "{} of PSRAM, shared with the firmware and apps",
            size_text(caps.psram_bytes)
        )
    }
}

fn storage_text(caps: &BoardCaps) -> String {
    let flash = size_text(caps.flash_bytes);
    if caps.sd {
        format!("{flash} of flash (firmware included) and a card slot")
    } else {
        format!("{flash} of flash (firmware included), no card slot")
    }
}

/// A size rounded to whole megabytes, or to kilobytes below one megabyte.
fn size_text(bytes: u32) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    let bytes = u64::from(bytes);
    if bytes >= MB {
        format!("{} MB", (bytes + MB / 2) / MB)
    } else {
        format!("{} KB", (bytes + KB / 2) / KB)
    }
}
