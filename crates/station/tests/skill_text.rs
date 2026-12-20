//! The skill text (`src/skill_text.rs`, `assets/skill.md`) against the things it describes:
//! its size and shape, the shell's real command set, the files of the standard tree, and a
//! guard that forces a new `SKILL_VERSION` whenever the text a bot would be sent changes.
//!
//! `UPDATE_SKILL=1 cargo test --test skill_text` rewrites the command list in
//! `assets/skill.md` from the shell's `help`.

use std::rc::Rc;

use shell::{
    EnvError, ExecOutcome, ExecRequest, Limits, NoEnv, OutputSink, README_MD, README_ROM_FILE,
    Session, SessionConfig,
};
use station::platform::BoardCaps;
use stationsim::{run, TimeMode};
use station::skill_text::{
    computer_label, skill_body, skill_description, skill_name, version_marker, SKILL_VERSION,
};
use vfs::devfs::mock::MockNodes;
use vfs::setup::{standard_tree, TreeConfig};
use vfs::{DevConfig, MemFs, NoClock, RomFile};

/// `SKILL_VERSION` and the checksum of the text rendered at that version (see
/// `version_changes_with_the_text`).
const SKILL_CHECKSUM: (u32, u64) = (10, 0x2ef8_4127_267b_ba66);

const MACHINE_ID: &str = "AB12cd34-5e6f-4a1b-8c2d-0123456789ab";
const BOARDS: [BoardCaps; 2] = [stationsim::boards::CORE2_V13, stationsim::boards::EPAPER_1IN54_V2];

const TEMPLATE_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/skill.md");
const COMMANDS_BEGIN: &str = "<!-- commands:begin -->";
const COMMANDS_END: &str = "<!-- commands:end -->";

/// Paths the skill names that the firmware adds to the standard tree: the app guide in its ROM
/// table, the card mount and the updater's `/proc` node.
const FIRMWARE_PATHS: [&str; 3] = ["/API.md", "/sd", "/proc/fwupdate"];
/// Where the skill's example files live.
const EXAMPLE_DIRS: [&str; 3] = ["/tmp/", "/home/", "/apps/"];

fn chars(text: &str) -> usize {
    text.chars().count()
}

fn rendered(caps: &BoardCaps) -> (String, String, String) {
    let label = computer_label(caps, MACHINE_ID);
    let description = skill_description(caps, &label);
    let body = skill_body(caps, &label);
    (label, description, body)
}

// ------------------------------------------------------------------------------------------
// The real shell, on RAM

#[derive(Default)]
struct Capture {
    out: Vec<u8>,
    err: Vec<u8>,
}

#[shell::async_trait(?Send)]
impl OutputSink for Capture {
    async fn stdout(&mut self, data: &[u8]) {
        self.out.extend_from_slice(data);
    }
    async fn stderr(&mut self, data: &[u8]) {
        self.err.extend_from_slice(data);
    }
}

static ROM: [RomFile; 1] = [README_ROM_FILE];

/// A session on the standard tree (RAM root, `/README.md`, mock `/dev` and `/proc`) with a
/// `ShellEnv` that implements nothing, like a firmware that has no app runtime yet.
fn shell() -> Session {
    let vfs = run(
        TimeMode::Virtual,
        standard_tree(TreeConfig {
            root: Rc::new(MemFs::new(1 << 20)),
            rom: &ROM,
            tmp_bytes: 64 * 1024,
            nodes: Some(Rc::new(MockNodes::new())),
            dev: DevConfig::DEFAULT,
            clock: Rc::new(NoClock),
        }),
    )
    .expect("standard tree");
    let session = Session::new(vfs, Rc::new(NoEnv), SessionConfig::default());
    // what the station adds to the shell's own commands
    session.register_command(station::update::command_stub::<
        stationsim::SimPlatform<stationsim::SimNet>,
    >());
    session
}

struct Output {
    status: i32,
    out: String,
    err: String,
}

fn sh(session: &Session, command: &str) -> Output {
    let mut capture = Capture::default();
    let request = ExecRequest {
        command,
        ..Default::default()
    };
    let result = run(TimeMode::Virtual, session.exec(request, &mut capture));
    let ExecOutcome::Exited(status) = result.outcome else {
        panic!("{command:?} did not run to its end: {:?}", result.outcome);
    };
    Output {
        status,
        out: String::from_utf8(capture.out).expect("utf-8 stdout"),
        err: String::from_utf8(capture.err).expect("utf-8 stderr"),
    }
}

/// The command groups `help` prints: its second paragraph, one line per group, the group name
/// first.
fn help_groups(session: &Session) -> Vec<(String, Vec<String>)> {
    let help = sh(session, "help");
    assert_eq!(help.status, 0, "help failed: {}", help.err);
    let table = help
        .out
        .split("\n\n")
        .nth(1)
        .expect("help: no command table");
    let groups: Vec<(String, Vec<String>)> = table
        .lines()
        .map(|line| {
            let mut words = line.split_whitespace().map(String::from);
            (words.next().expect("help: empty line"), words.collect())
        })
        .collect();
    // If `help` changes its layout, fail here and not with an empty list in the skill.
    let all: Vec<&str> = groups
        .iter()
        .flat_map(|(_, names)| names.iter().map(String::as_str))
        .collect();
    assert!(
        groups.len() >= 5 && all.len() >= 60,
        "help: unexpected layout\n{}",
        help.out
    );
    for name in ["ls", "grep", "help", "screenshot", "curl", "build"] {
        assert!(all.contains(&name), "help: no {name}\n{}", help.out);
    }
    // the commands the station registers with the shell itself (`run.rs`; they are in
    // the device's `help`, not in this bare session's)
    let mut groups = groups;
    let device = groups
        .iter_mut()
        .find(|(group, _)| group.starts_with("device"))
        .expect("help: no device group");
    device
        .1
        .extend(STATION_COMMANDS.iter().map(|c| c.to_string()));
    groups
}

/// Commands that are not the shell's own: the station adds them (`Session::register_command`).
const STATION_COMMANDS: [&str; 1] = ["call"];

/// The command list as it stands in the skill.
fn commands_block(groups: &[(String, Vec<String>)]) -> String {
    groups
        .iter()
        .map(|(group, names)| format!("- {group}: {}", names.join(" ")))
        .collect::<Vec<_>>()
        .join("\n")
}

// ------------------------------------------------------------------------------------------
// Code in the body

/// Every piece of code in the body: inline code spans and the lines of fenced blocks (without
/// the text of here-documents).
fn code_fragments(body: &str) -> Vec<String> {
    let mut fragments = Vec::new();
    let mut fenced = false;
    let mut heredoc = false;
    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            heredoc = false;
        } else if fenced {
            if heredoc {
                heredoc = line.trim() != "EOF";
            } else {
                heredoc = line.contains("<<");
                fragments.push(line.to_string());
            }
        } else {
            let pieces: Vec<&str> = line.split('`').collect();
            assert!(pieces.len() % 2 == 1, "unbalanced backticks in: {line}");
            fragments.extend(pieces.iter().skip(1).step_by(2).map(|s| s.to_string()));
        }
    }
    assert!(!fenced, "unclosed code fence");
    fragments
}

/// The command names of a fragment: the first word of each simple command.
fn command_words(fragment: &str) -> Vec<&str> {
    let code = fragment.split(" #").next().unwrap_or_default();
    code.split([';', '|', '&'])
        .filter_map(|simple| simple.split_whitespace().next())
        .collect()
}

/// The absolute paths a fragment mentions.
fn path_words(fragment: &str) -> Vec<&str> {
    let code = fragment.split(" #").next().unwrap_or_default();
    code.split_whitespace()
        .filter(|word| word.starts_with('/'))
        .collect()
}

fn path_is_documented(session: &Session, path: &str) -> bool {
    FIRMWARE_PATHS.contains(&path)
        || EXAMPLE_DIRS.iter().any(|dir| path.starts_with(dir))
        || sh(session, &format!("test -e '{path}'")).status == 0
}

// ------------------------------------------------------------------------------------------
// Tests

#[test]
fn name_label_and_description() {
    assert_eq!(skill_name(MACHINE_ID), "microstation-ab12");
    assert_eq!(
        skill_name("3F0C9a12-77aa-4c1e-9d3b-5a6b7c8d9e0f"),
        "microstation-3f0c"
    );
    assert_eq!(skill_name("x-9-z-A"), "microstation-9a00");
    assert_eq!(skill_name(""), "microstation-0000");
    // Already its own key, so no slug rule of the service changes it.
    let name = skill_name(MACHINE_ID);
    assert_eq!(grokclient::skills::name_key(&name), name);

    assert_eq!(
        computer_label(&stationsim::boards::CORE2_V13, MACHINE_ID),
        "MicroStation ab12 (M5Stack Core2 v1.3, not Linux: run 'help')"
    );
    let long_name = BoardCaps {
        name: "A board whose name goes on and on, far beyond what fits into the label of a computer, and then some",
        chip: "ESP32-S3-WROOM-1-N16R8",
        ..stationsim::boards::CORE2_V13
    };
    for caps in BOARDS.iter().chain([&long_name]) {
        let (label, description, _) = rendered(caps);
        assert!(chars(&label) <= 100, "label too long: {label}");
        assert!(label.starts_with("MicroStation ab12 ("), "{label}");
        assert!(label.ends_with(", not Linux: run 'help')"), "{label}");
        assert!(!label.contains('"'), "{label}");
        assert!(
            chars(&description) <= 300,
            "description has {} characters: {description}",
            chars(&description)
        );
        assert!(description.contains(&format!("“{label}”")), "{description}");
        // the service stores the description as it stands between the outer quotes: nothing
        // in it may need an escape, and the protocol helper must have nothing left to change
        assert!(!description.contains(['"', '\\']), "{description}");
        assert_eq!(
            grokclient::skills::plain_description(&description),
            description
        );
        assert!(description.contains(caps.chip), "{description}");
        assert!(!description.contains('\n'), "{description}");
        // Not cut short: the room is enough even for the longest label.
        assert!(description.ends_with("and limits."), "{description}");
    }
}

#[test]
fn body_size_and_shape() {
    let marker = version_marker();
    assert!(
        marker.contains(&format!("v{SKILL_VERSION} ")),
        "marker without the version: {marker}"
    );
    for caps in &BOARDS {
        let (label, description, body) = rendered(caps);
        println!(
            "{}: label {} chars, description {} chars, body {} chars / {} bytes",
            caps.name,
            chars(&label),
            chars(&description),
            chars(&body),
            body.len()
        );
        // (a budget for the bot's context, not a limit of the service: 4.8 kB went through
        // production's skills RPC byte for byte; raised from 5000 for `say`, `call`, `fwupdate`)
        assert!(
            chars(&body) <= 6000,
            "{}: body has {} chars",
            caps.name,
            chars(&body)
        );
        assert!(!body.contains("{{"), "{}: placeholder left", caps.name);
        assert!(!body.contains("}}"), "{}: placeholder left", caps.name);
        assert!(
            !body.contains("commands:"),
            "{}: block marker left",
            caps.name
        );
        assert_eq!(body.lines().last(), Some(marker.as_str()));
        assert!(body.ends_with(&marker));
        assert_eq!(body.matches(&marker).count(), 1);
        assert!(body.contains(&format!("\"{label}\"")));
        assert!(body.contains(caps.name) && body.contains(caps.chip));
        assert!(body.contains(&format!("{}x{}", caps.screen.width, caps.screen.height)));

        // What the client sends: front matter, the body, the marker in the last line.
        let content = grokclient::skills::skill_content(
            &skill_name(MACHINE_ID),
            &description,
            &body,
            &marker,
        );
        assert!(content.starts_with("---\nname: \"microstation-ab12\"\ndescription: \""));
        assert!(content.ends_with(&format!("{marker}\n")));
    }
    let core2 = rendered(&stationsim::boards::CORE2_V13).2;
    assert!(
        chars(&core2) >= 3000,
        "Core2 body has only {} chars",
        chars(&core2)
    );
    // The facts differ per board.
    assert!(core2.contains("320x240 colour touch screen"));
    assert!(core2.contains("x 0-319, y 0-239"));
    assert!(core2.contains("three keys A, B, C"));
    assert!(core2.contains("half-duplex"));
    assert!(core2.contains("4 MB of PSRAM") && core2.contains("16 MB of flash"));
    let epaper = rendered(&stationsim::boards::EPAPER_1IN54_V2).2;
    assert!(epaper.contains("200x200 black-and-white e-paper, slow to refresh"));
    assert!(epaper.contains("no touch; two keys"));
    assert!(!epaper.contains("half-duplex"));
    assert!(epaper.contains("8 MB of PSRAM") && epaper.contains("8 MB of flash"));
}

/// Drift guard: the command list in `assets/skill.md` is the one `help` prints.
#[test]
fn command_list_matches_the_shell() {
    let session = shell();
    let wanted = commands_block(&help_groups(&session));
    let template = std::fs::read_to_string(TEMPLATE_PATH).expect("assets/skill.md");
    let lines: Vec<&str> = template.lines().collect();
    let begin = lines
        .iter()
        .position(|line| *line == COMMANDS_BEGIN)
        .expect("assets/skill.md: no commands:begin line");
    let end = lines
        .iter()
        .position(|line| *line == COMMANDS_END)
        .expect("assets/skill.md: no commands:end line");
    assert!(begin < end, "assets/skill.md: commands:end before begin");
    let found = lines[begin + 1..end].join("\n");
    if found == wanted {
        return;
    }
    if std::env::var_os("UPDATE_SKILL").is_some() {
        let mut text = lines[..=begin].join("\n");
        text.push('\n');
        text.push_str(&wanted);
        text.push('\n');
        text.push_str(&lines[end..].join("\n"));
        text.push('\n');
        std::fs::write(TEMPLATE_PATH, text).expect("write assets/skill.md");
        println!("assets/skill.md: command list rewritten; bump SKILL_VERSION");
        return;
    }
    panic!(
        "the command list in assets/skill.md differs from the shell's `help`.\n\
         Run `UPDATE_SKILL=1 cargo test --test skill_text`, then bump SKILL_VERSION.\n\
         --- assets/skill.md\n{found}\n--- help\n{wanted}\n"
    );
}

/// Every command the body names exists in the shell, every path in the standard tree.
#[test]
fn body_names_only_real_commands_and_paths() {
    let session = shell();
    let commands: Vec<String> = help_groups(&session)
        .into_iter()
        .flat_map(|(_, names)| names)
        .collect();
    for caps in &BOARDS {
        let body = rendered(caps).2;
        let fragments = code_fragments(&body);
        assert!(fragments.len() > 40, "code spans not found");
        for fragment in &fragments {
            for word in command_words(fragment) {
                if word.starts_with('/') {
                    continue; // a path, checked below
                }
                assert!(
                    commands.iter().any(|c| c == word),
                    "{}: `{fragment}` starts with `{word}`, which is not a command of the shell",
                    caps.name
                );
            }
            for path in path_words(fragment) {
                assert!(
                    path_is_documented(&session, path),
                    "{}: `{fragment}` names {path}, which does not exist on the station",
                    caps.name
                );
            }
        }
        // The generated list is in the body, group by group.
        for line in commands_block(&help_groups(&session)).lines() {
            assert!(body.contains(line), "{}: missing {line}", caps.name);
        }
    }
}

/// The behaviour and the numbers the body quotes.
#[test]
fn body_quotes_the_shell_correctly() {
    let session = shell();
    let body = rendered(&stationsim::boards::CORE2_V13).2;

    // A feature the firmware does not provide: a failure status and this message.
    let unsupported = EnvError::unsupported().0;
    assert!(body.contains(&format!("\"{unsupported}\"")));
    for command in [
        "say hello",
        "touch /apps/hello.wasm; run /apps/hello.wasm",
        "stop hello",
        "home set default",
        "echo 'fn main() {}' > /tmp/a.rs; build /tmp/a.rs",
    ] {
        let r = sh(&session, command);
        assert_ne!(r.status, 0, "{command}");
        assert!(r.err.contains(&unsupported), "{command}: {}", r.err);
    }

    // An unknown command: 127 and a hint.
    assert!(body.contains("exits with 127 and a hint"));
    let r = sh(&session, "python3 x.py");
    assert_eq!(r.status, 127);
    assert!(r.err.contains("hint:"), "{}", r.err);

    // `help NAME` and `NAME --help`.
    assert!(sh(&session, "help tap").out.starts_with("usage: tap "));
    assert!(sh(&session, "tap --help").out.starts_with("usage: tap "));

    // The caps and the timeout, as the shell and the device's own guide have them.
    let limits = Limits::default();
    assert!(body.contains("are capped (256 KB, 64 KB)"));
    assert_eq!(
        (limits.sort_max, limits.capture_max),
        (256 * 1024, 64 * 1024)
    );
    let readme = std::str::from_utf8(README_MD).expect("utf-8 README");
    for quote in ["30 s by default", "/tmp/terminals"] {
        assert!(body.contains(quote) && readme.contains(quote), "{quote}");
    }
    assert_eq!(sh(&session, "pwd").out, "/home\n");
    assert!(body.contains("`/home` (start directory)"));

    // Where apps are built: both texts name the published SDK, as `build` does without a
    // build server (`tests/apps.rs`).
    assert!(body.contains(&format!("with the SDK from {}, ", appsvc::SDK_URL)));
    assert!(readme.contains(&format!("the SDK from\n{},", appsvc::SDK_URL)));
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// A bot keeps its copy of the skill until the marker changes, so every change of the text
/// that would be sent (template, phrases in `skill_text.rs`, a board preset, the label, the
/// description) needs a new `SKILL_VERSION`.
#[test]
fn version_changes_with_the_text() {
    let marker = version_marker();
    let mut text = String::new();
    for caps in &BOARDS {
        let (label, description, body) = rendered(caps);
        let unversioned = body.strip_suffix(&marker).expect("marker at the end");
        text.push_str(&format!("{label}\n{description}\n{unversioned}\n"));
    }
    let sum = fnv1a(&text);
    let (version, expected) = SKILL_CHECKSUM;
    if SKILL_VERSION != version {
        panic!(
            "SKILL_VERSION is {SKILL_VERSION} now: set SKILL_CHECKSUM in tests/skill_text.rs to \
             ({SKILL_VERSION}, {sum:#018x})"
        );
    }
    assert!(
        sum == expected,
        "the skill text changed: bump SKILL_VERSION in src/skill_text.rs and update this checksum \
         (SKILL_CHECKSUM in tests/skill_text.rs) to ({}, {sum:#018x})",
        SKILL_VERSION + 1
    );
}
