//! Behaviour of the shell that has no bash counterpart: hints for commands
//! that cannot exist here, precise errors for unsupported syntax, device and
//! app commands, help texts, and embedder-provided commands.

mod common;

use std::rc::Rc;

use common::*;
use shell::{ExtArgs, ExternalCommand};
use vfs::devfs::mock::PlayState;
use vfs::{async_trait, InputEvent, Key};

/// The two tiers of the shell: with the cargo feature `extra` the six extra commands and
/// brace expansion work; without it (the firmware's build) they are unknown commands with a
/// hint that names the substitute, and `help`, `type` and `--help` do not know them.
#[test]
fn the_extra_tier_is_there_or_explained() {
    let st = station();
    let extra = [
        ("xxd", "echo hi | xxd -p", "68690a\n", "hexdump -C"),
        (
            "md5sum",
            "printf '' | md5sum | cut -c1-8",
            "d41d8cd9\n",
            "sha256sum",
        ),
        ("tac", "printf 'a\\nb\\n' | tac", "b\na\n", "tail -n"),
        ("tee", "echo hi | tee /tmp/tee.txt", "hi\n", "`>` or `>>`"),
        ("xargs", "echo a b | xargs -n1 echo", "a\nb\n", "for f in"),
        (
            "wget",
            "wget --help",
            "usage: wget [-q] [-O FILE] URL\n",
            "curl -s -o",
        ),
    ];
    let help = ok(&st.s, "help");
    for (name, cmd, out, hint) in extra {
        let listed = help
            .lines()
            .any(|l| l.split_whitespace().skip(1).any(|w| w == name));
        let r = run(&st.s, cmd);
        if cfg!(feature = "extra") {
            assert_eq!((r.code, r.out.as_str()), (0, out), "{cmd}: {}", r.err);
            // `tac` has no help entry in either tier
            assert_eq!(listed, name != "tac", "help: {name}");
            assert_eq!(run(&st.s, &format!("type {name}")).code, 0, "type {name}");
        } else {
            assert!(
                r.err.contains(&format!("sh: {name}: command not found")),
                "{cmd}: {}",
                r.err
            );
            assert!(
                r.err.contains("not in this firmware") && r.err.contains(hint),
                "{cmd}: {}",
                r.err
            );
            assert!(!listed, "help lists {name}");
            assert_ne!(run(&st.s, &format!("type {name}")).code, 0, "type {name}");
            assert_ne!(run(&st.s, &format!("help {name}")).code, 0, "help {name}");
        }
    }
    // Brace expansion is part of the tier; without it braces are ordinary characters.
    let braces = ok(&st.s, "echo a{b,c} {1..3}");
    if cfg!(feature = "extra") {
        assert_eq!(braces, "ab ac 1 2 3\n");
        assert!(help.contains("{a,b}"));
    } else {
        assert_eq!(braces, "a{b,c} {1..3}\n");
        assert!(!help.contains("{a,b}"));
    }
    // What the `core` tier keeps, whatever the build: the substitutes the hints name.
    assert_eq!(
        ok(&st.s, "printf 'hi' | hexdump -C | head -1 | cut -c1-16"),
        "00000000  68 69 \n"
    );
    assert_eq!(ok(&st.s, "printf '' | sha256sum | cut -c1-8"), "e3b0c442\n");
    assert_eq!(
        ok(&st.s, "for f in $(echo a b); do echo $f; done"),
        "a\nb\n"
    );
}

#[test]
fn missing_commands_give_127_and_one_hint() {
    let st = station();
    for (cmd, needle) in [
        ("python3 -c 'print(1)'", "build"),
        ("python script.py", "/API.md"),
        ("pip install requests", "/API.md"),
        ("node app.js", "build"),
        ("apt install curl", "no package manager"),
        ("apt-get update", "no package manager"),
        ("git status", "no version control"),
        ("gcc main.c", "build SRC"),
        ("cargo build", "build SRC"),
        ("make", "build SRC"),
        ("sudo ls", "without it"),
        ("vim file", "no interactive"),
        ("awk '{print $1}' f", "cut/sed"),
        ("jq .x f.json", "cut/sed"),
        ("tar xzf a.tgz", "no archive"),
        ("ssh host", "curl"),
        ("docker ps", "microcontroller"),
        ("systemctl status x", "microcontroller"),
        ("frobnicate", "help"),
        ("ln -s a b", "use cp"),
    ] {
        let r = run(&st.s, cmd);
        assert_eq!(r.code, 127, "{cmd}: {}", r.err);
        assert_eq!(r.out, "", "{cmd}");
        let lines: Vec<&str> = r.err.lines().collect();
        assert_eq!(lines.len(), 2, "{cmd}: {:?}", r.err);
        let name = cmd.split(' ').next().unwrap();
        assert_eq!(lines[0], format!("sh: {name}: command not found"));
        assert!(lines[1].starts_with("hint: "), "{cmd}: {}", lines[1]);
        assert!(
            lines[1].contains(needle),
            "{cmd}: hint {:?} lacks {needle:?}",
            lines[1]
        );
    }
    // In a pipeline and in a condition the status is still 127 / false.
    let r = run(
        &st.s,
        "python3 x.py | cat; echo ${PIPESTATUS:-n} $?; if python3; then echo y; else echo n; fi",
    );
    assert!(r.out.ends_with("n\n"), "{}", r.out);
}

#[test]
fn unsupported_syntax_is_reported_precisely() {
    let st = station();
    for (cmd, needle) in [
        ("arr=(1 2 3); echo ${arr[0]}", "not supported: arrays"),
        ("echo ${arr[1]}", "not supported: arrays"),
        ("diff <(ls) <(ls)", "not supported: process substitution"),
        (
            "for ((i=0; i<3; i++)); do echo $i; done",
            "not supported: C-style for",
        ),
        ("echo ${!name}", "not supported: indirect"),
        ("select x in a b; do echo $x; done", "not supported: select"),
        (
            "case x in x) echo 1;& y) echo 2;; esac",
            "not supported: case fall-through",
        ),
        ("coproc cat", "not supported: coprocesses"),
        ("echo ${x@Q}", "not supported"),
        ("cat <> file", "not supported: read-write"),
        ("echo 'unterminated", "unterminated single quote"),
        ("echo \"unterminated", "unterminated double quote"),
        ("if true; then echo x", "expected 'fi'"),
        ("echo $(", "syntax error"),
        ("a | | b", "unexpected '|'"),
        ("( echo x", "syntax error"),
    ] {
        let r = run(&st.s, cmd);
        assert_eq!(r.code, 2, "{cmd}: {} {}", r.out, r.err);
        assert_eq!(r.out, "", "{cmd}: nothing may run");
        assert_eq!(r.err.lines().count(), 1, "{cmd}: {:?}", r.err);
        assert!(r.err.starts_with("sh: "), "{cmd}: {}", r.err);
        assert!(
            r.err.contains(needle),
            "{cmd}: {:?} lacks {needle:?}",
            r.err
        );
    }
    // Refused at run time with a message, not silently ignored.
    for (cmd, needle) in [
        ("declare -a arr", "arrays are not supported"),
        ("read -a arr < /dev/null", "arrays are not supported"),
        ("alias ll='ls -l'", "aliases are not supported"),
        (
            "exec > /tmp/log",
            "persistent redirections are not supported",
        ),
        ("tail -f /README.md", "-f is not supported"),
        ("sed 'N;P;D' /README.md", "is not supported"),
        ("sort -V /README.md", "not supported"),
        #[cfg(feature = "extra")]
        ("echo a | xxd -i", "not supported"),
        ("curl -F a=b http://x", "not supported"),
        ("sha256sum -c sums", "not supported"),
    ] {
        let r = run(&st.s, cmd);
        assert_ne!(r.code, 0, "{cmd}");
        assert!(
            r.err.contains(needle),
            "{cmd}: {:?} lacks {needle:?}",
            r.err
        );
        assert_eq!(r.err.lines().count(), 1, "{cmd}: {:?}", r.err);
    }
    // `trap` is tolerated with a single warning per session.
    let r = run(&st.s, "trap 'rm -f x' EXIT; trap cleanup INT; echo ok");
    assert_eq!((r.code, r.out.as_str()), (0, "ok\n"));
    assert_eq!(r.err.lines().count(), 1);
    assert!(r.err.contains("traps are not supported"));
    assert_eq!(run(&st.s, "trap x EXIT").err, "");
}

#[test]
fn help_for_every_command() {
    let st = station();
    let all = ok(&st.s, "help");
    assert!(all.contains("files") && all.contains("device") && all.contains("/README.md"));
    let mut names = Vec::new();
    for line in all.lines() {
        let mut it = line.split_whitespace();
        if matches!(
            it.next(),
            Some("files" | "text" | "shell" | "system" | "device" | "network" | "apps")
        ) {
            names.extend(it.map(|s| s.to_string()));
        }
    }
    assert!(names.len() > 70, "{names:?}");
    for n in &names {
        let r = run(&st.s, &format!("{n} --help"));
        assert_eq!(r.code, 0, "{n} --help: {}", r.err);
        assert!(r.out.starts_with("usage: "), "{n}: {}", r.out);
        let r2 = run(&st.s, &format!("help {n}"));
        assert_eq!(r2.out, r.out, "{n}");
        // Every listed command resolves.
        assert_eq!(
            run(&st.s, &format!("command -v {n} >/dev/null")).code,
            0,
            "{n}"
        );
    }
    assert_ne!(run(&st.s, "help nosuchthing").code, 0);
    // The README shipped in ROM is what the hints point to, and it is small.
    let readme = ok(&st.s, "cat /README.md");
    assert!(readme.len() < 6 * 1024, "{}", readme.len());
    for word in [
        "screenshot",
        "/dev/screen.png",
        "build",
        "home set",
        "/tmp",
        "no operating system",
    ] {
        assert!(readme.contains(word), "README lacks {word}");
    }
}

#[test]
fn device_commands_use_the_device_files() {
    let st = station();
    // Screen.
    let out = ok(&st.s, "screenshot");
    assert!(out.starts_with("/tmp/screenshot.png ("), "{out}");
    assert_eq!(
        ok(&st.s, "hexdump -C -n 4 /tmp/screenshot.png | head -1"),
        "00000000  89 50 4e 47                                       |.PNG|\n"
    );
    ok(&st.s, "screenshot shot.bmp && head -c 2 shot.bmp");
    assert_eq!(ok(&st.s, "head -c 2 shot.bmp"), "BM");
    assert_eq!(
        ok(&st.s, "stat -c %s shot.bmp").trim(),
        (54 + 320 * 240 * 3).to_string()
    );
    assert_eq!(
        ok(&st.s, "cat /dev/screen.raw | wc -c").trim(),
        (320 * 240 * 2).to_string()
    );
    assert_eq!(st.nodes.screen_holds(), 0);
    // Touch and keys.
    ok(
        &st.s,
        "tap 10 20; tap 300 200 150; swipe 0 0 100 100 250; key b; key C 500",
    );
    ok(&st.s, "echo '5 6' > /dev/touch; echo A > /dev/keys");
    let ev = st.nodes.inputs();
    assert_eq!(ev.len(), 7, "{ev:?}");
    assert!(matches!(ev[0], InputEvent::Tap { x: 10, y: 20, .. }));
    assert!(matches!(
        ev[1],
        InputEvent::Tap {
            x: 300,
            y: 200,
            ms: 150
        }
    ));
    assert!(matches!(
        ev[2],
        InputEvent::Swipe {
            x1: 0,
            y1: 0,
            x2: 100,
            y2: 100,
            ms: 250
        }
    ));
    assert!(matches!(ev[3], InputEvent::Key { key: Key::B, .. }));
    assert!(matches!(
        ev[4],
        InputEvent::Key {
            key: Key::C,
            ms: 500
        }
    ));
    assert!(matches!(ev[5], InputEvent::Tap { x: 5, y: 6, .. }));
    assert!(matches!(ev[6], InputEvent::Key { key: Key::A, .. }));
    for bad in [
        "tap",
        "tap 1",
        "tap a b",
        "tap 400 10",
        "swipe 1 2 3",
        "key D",
        "key",
    ] {
        let r = run(&st.s, bad);
        assert_ne!(r.code, 0, "{bad}");
        assert!(!r.err.is_empty(), "{bad}");
    }
    assert_eq!(st.nodes.inputs().len(), 7);
    // Backlight.
    ok(&st.s, "backlight 35");
    assert_eq!(st.nodes.backlight_value(), 35);
    assert_eq!(ok(&st.s, "backlight"), "35\n");
    assert_ne!(run(&st.s, "backlight 101").code, 0);
    // Audio: record 0.25 s, play it back.
    let out = ok(&st.s, "rec /tmp/a.wav 0.25");
    assert!(out.starts_with("/tmp/a.wav ("), "{out}");
    assert_eq!(ok(&st.s, "head -c 4 /tmp/a.wav"), "RIFF");
    ok(&st.s, "play /tmp/a.wav");
    ok(&st.s, "cat /tmp/a.wav | play -");
    ok(&st.s, "cat /tmp/a.wav > /dev/speaker");
    let p = st.nodes.playbacks();
    assert_eq!(p.len(), 3);
    for pb in &p {
        assert_eq!(pb.state, PlayState::Finished);
        assert_eq!(pb.samples.len(), pb.rate as usize / 4);
    }
    assert!(!st.nodes.mic_active() && !st.nodes.speaker_active());
    let r = run(&st.s, "play /README.md.nope");
    assert_eq!(r.code, 1);
    assert_ne!(run(&st.s, "rec /tmp/x.wav").code, 0);
    // /proc-backed commands.
    st.nodes
        .set_proc("meminfo", "MemTotal: 520 kB\nMemFree: 45 kB\n");
    st.nodes.set_proc("battery", "87% charging\n");
    st.nodes.set_proc("apps", "clock running\n");
    st.nodes
        .set_proc("wifi", "connected HomeNet -50 dBm 192.168.1.7\n");
    assert_eq!(ok(&st.s, "free"), "MemTotal: 520 kB\nMemFree: 45 kB\n");
    assert_eq!(ok(&st.s, "battery"), "87% charging\n");
    assert_eq!(ok(&st.s, "apps"), "clock running\n");
    assert_eq!(
        ok(&st.s, "wifi status"),
        "connected HomeNet -50 dBm 192.168.1.7\n"
    );
    assert_eq!(ok(&st.s, "grep -c . /proc/meminfo"), "2\n");
    // Recursive tools never read device files.
    let r = run(
        &st.s,
        "grep -r RIFF / 2>&1 | head -3; du -s / >/dev/null; find / -name 'mic*'",
    );
    assert!(r.out.contains("/dev/mic.wav"), "{}", r.out);
    assert_eq!(st.nodes.mic_starts(), 1, "only the explicit rec may record");
    assert_eq!(st.nodes.playbacks().len(), 3);
}

#[test]
fn env_commands_are_routed() {
    let st = station();
    ok(
        &st.s,
        "tone 440 100; tone 880; say hello there; vibrate 50; notify 'Build done' now",
    );
    assert_eq!(
        st.env.take_calls(),
        [
            "tone 440 100",
            "tone 880 200",
            "say hello there",
            "vibrate 50",
            "notify Build done now"
        ]
    );
    for bad in [
        "tone",
        "tone 5 10",
        "tone x 1",
        "say",
        "vibrate 999999",
        "notify",
        "wifi connect x y",
    ] {
        assert_ne!(run(&st.s, bad).code, 0, "{bad}");
    }
    assert!(st.env.take_calls().is_empty());
    assert_eq!(ok(&st.s, "wifi scan | wc -l"), "2\n");
    assert_eq!(ok(&st.s, "uname -n; hostname"), "core2\ncore2\n");
    // the chip and the board come from the host
    assert_eq!(ok(&st.s, "uname -m -o"), "esp32s3 epaper-1in54-v2\n");
    ok(&st.s, "reboot");
    assert_eq!(st.env.take_calls(), ["reboot"]);
    assert_ne!(run(&st.s, "poweroff").code, 0);

    // curl.
    assert_eq!(
        ok(&st.s, "curl -s https://api.example/data"),
        "{\"ok\":true,\"temp\":21.5}\n"
    );
    assert_eq!(
        ok(
            &st.s,
            "curl -s https://api.example/data | grep -o '\"temp\":[0-9.]*' | cut -d: -f2"
        ),
        "21.5\n"
    );
    ok(&st.s, "curl -sSL -o /tmp/d.json https://api.example/data");
    assert_eq!(ok(&st.s, "cat /tmp/d.json | wc -c"), "24\n");
    assert_eq!(
        ok(
            &st.s,
            "curl -s -o /dev/null -w '%{http_code}\\n' https://api.example/missing"
        ),
        "404\n"
    );
    let r = run(&st.s, "curl -fsS https://api.example/missing");
    assert_eq!((r.code, r.out.as_str()), (22, ""));
    assert!(r.err.contains("404"));
    assert_eq!(run(&st.s, "curl -fs https://api.example/missing").err, "");
    let r = run(&st.s, "curl https://unreachable.example/");
    assert_eq!(r.code, 7);
    assert!(r.err.contains("Could not resolve host"));
    assert_eq!(run(&st.s, "curl -s https://unreachable.example/").err, "");
    st.env.take_calls();
    st.env.bodies.borrow_mut().clear();
    assert_eq!(
        ok(&st.s, "curl -s -X POST -H 'Content-Type: application/json' -H 'X-A: b' -d '{\"a\":1}' https://h/echo"),
        "{\"a\":1}"
    );
    assert_eq!(
        st.env.take_calls(),
        ["http POST https://h/echo len=Some(7) follow=false [Content-Type=application/json,X-A=b]"]
    );
    ok(&st.s, "printf 'file body' > /tmp/b.txt");
    assert_eq!(
        ok(&st.s, "curl -s --data-binary @/tmp/b.txt https://h/echo"),
        "file body"
    );
    assert_eq!(
        ok(&st.s, "echo piped | curl -s -d @- https://h/echo"),
        "piped\n"
    );
    assert_eq!(
        ok(&st.s, "curl -s -T /tmp/b.txt https://h/echo"),
        "file body"
    );
    assert_eq!(
        ok(
            &st.s,
            "curl -s -u user:pass https://h/echo -d x >/dev/null; echo done"
        ),
        "done\n"
    );
    let calls = st.env.take_calls();
    assert!(
        calls[0].contains("POST") && calls[0].contains("application/x-www-form-urlencoded"),
        "{calls:?}"
    );
    assert!(calls[2].starts_with("http PUT "), "{calls:?}");
    assert!(
        calls[3].contains("Authorization=Basic dXNlcjpwYXNz"),
        "{calls:?}"
    );
    let r = run(&st.s, "curl -si https://h/x | head -2");
    assert_eq!(r.out, "HTTP/1.1 200\r\nContent-Type: application/json\r\n");
    assert_eq!(
        ok(&st.s, "curl -sI https://h/x | head -1 | tr -d '\\r'"),
        "HTTP/1.1 200\n"
    );
    assert_eq!(ok(&st.s, "http https://h/x | wc -c"), "24\n");
    // A large download is streamed to a file.
    ok(&st.s, "cd /tmp && curl -sO https://h/big");
    assert_eq!(ok(&st.s, "wc -c < /tmp/big"), "100000\n");
    // `wget` is in the `extra` tier.
    if cfg!(feature = "extra") {
        ok(&st.s, "cd /tmp && wget -q https://h/big -O big2");
        assert_eq!(ok(&st.s, "wc -c < /tmp/big2"), "100000\n");
        let r = run(&st.s, "cd /tmp && wget https://h/dir/file.txt");
        assert_eq!(r.code, 0);
        assert!(r.err.contains("'file.txt' saved [24]"), "{}", r.err);
        assert_eq!(
            run(&st.s, "wget -q https://h/missing -O /tmp/m; ls /tmp/m").code,
            2
        );
        assert_eq!(ok(&st.s, "wget -qO- https://h/x | wc -c"), "24\n");
    } else {
        let r = run(&st.s, "wget -q https://h/big -O /tmp/big2");
        assert_eq!(r.code, 127);
        assert!(r.err.contains("curl -s -o FILE URL"), "{}", r.err);
    }

    // build / run / stop / home.
    st.env.take_calls();
    ok(&st.s, "cd /home && printf 'fn main() {}\\n' > hello.rs");
    assert_eq!(
        ok(&st.s, "build hello.rs -o /apps/hello.wasm"),
        "/apps/hello.wasm (21 bytes)\n"
    );
    assert_eq!(
        ok(&st.s, "build hello.rs && ls *.wasm"),
        "/home/hello.wasm (21 bytes)\nhello.wasm\n"
    );
    ok(&st.s, "printf 'int main(){return 0;}' > t.c && build t.c");
    let r = run(
        &st.s,
        "printf 'ERROR here' > bad.rs; build bad.rs -o /apps/hello.wasm",
    );
    assert_eq!(r.code, 1);
    assert!(
        r.err.contains("expected `;`") && r.err.contains("build: failed"),
        "{}",
        r.err
    );
    // A failed build keeps the previous module and leaves no temporary file.
    assert_eq!(
        ok(&st.s, "wc -c < /apps/hello.wasm; ls /apps"),
        "21\nhello.wasm\n"
    );
    assert_ne!(run(&st.s, "build notes.txt").code, 0);
    assert_ne!(run(&st.s, "build nope.rs").code, 0);
    st.env.take_calls();
    let r = run(&st.s, "run /apps/hello.wasm a b");
    assert_eq!((r.code, r.out.as_str()), (2, "app output\n"));
    // A wasm file can also be started by its path.
    let r = run(&st.s, "/apps/hello.wasm x");
    assert_eq!((r.code, r.out.as_str()), (1, "app output\n"));
    assert_eq!(
        st.env.take_calls(),
        ["run /apps/hello.wasm a b", "run /apps/hello.wasm x"]
    );
    assert_ne!(run(&st.s, "run /apps/none.wasm").code, 0);
    ok(&st.s, "stop hello");
    let r = run(&st.s, "stop ghost");
    assert_eq!(r.err, "stop: ghost: not running\n");
    assert_eq!(ok(&st.s, "home show"), "default (built-in home screen)\n");
    ok(&st.s, "home set /apps/hello.wasm");
    assert_eq!(ok(&st.s, "home show"), "/apps/hello.wasm\n");
    assert_ne!(run(&st.s, "home set /apps/none.wasm").code, 0);
    ok(&st.s, "home set default");
    assert_eq!(*st.env.home.borrow(), "");
    // Scripts with a foreign interpreter are refused with a hint.
    ok(
        &st.s,
        "printf '#!/usr/bin/env python3\\nprint(1)\\n' > p.py; chmod +x p.py",
    );
    let r = run(&st.s, "./p.py");
    assert_eq!(r.code, 126);
    assert!(
        r.err.contains("bad interpreter") && r.err.contains("hint:"),
        "{}",
        r.err
    );
}

struct Lamp {
    state: std::cell::Cell<bool>,
}

#[async_trait(?Send)]
impl ExternalCommand for Lamp {
    fn name(&self) -> &str {
        "lamp"
    }
    fn help(&self) -> &str {
        "lamp on|off|status|upper   switch the desk lamp"
    }
    async fn run(&self, a: ExtArgs<'_>) -> i32 {
        match a.argv.get(1).map(|s| s.as_str()) {
            Some("on") => self.state.set(true),
            Some("off") => self.state.set(false),
            Some("status") => {
                let line = format!(
                    "lamp is {} (cwd {})\n",
                    if self.state.get() { "on" } else { "off" },
                    a.cwd
                );
                let _ = a.stdout.write_all(line.as_bytes()).await;
            }
            Some("upper") => {
                // A filter: stdin to stdout.
                let mut buf = [0u8; 16];
                loop {
                    match a.stdin.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let up = buf[..n].to_ascii_uppercase();
                            if a.stdout.write_all(&up).await.is_err() {
                                return 141;
                            }
                        }
                    }
                }
            }
            _ => {
                let _ = a
                    .stderr
                    .write_all(b"lamp: usage: lamp on|off|status\n")
                    .await;
                return 2;
            }
        }
        0
    }
}

#[test]
fn external_commands() {
    let st = station();
    assert_eq!(run(&st.s, "lamp on").code, 127);
    let lamp = Rc::new(Lamp {
        state: std::cell::Cell::new(false),
    });
    st.s.register_command(lamp.clone());
    ok(&st.s, "lamp on");
    assert!(lamp.state.get());
    assert_eq!(
        ok(&st.s, "cd /tmp && lamp status"),
        "lamp is on (cwd /tmp)\n"
    );
    assert_eq!(ok(&st.s, "echo hello | lamp upper | tr L 1"), "HE11O\n");
    assert_eq!(
        ok(&st.s, "lamp status > /tmp/l.txt; wc -l < /tmp/l.txt"),
        "1\n"
    );
    let r = run(&st.s, "lamp bogus");
    assert_eq!(
        (r.code, r.err.as_str()),
        (2, "lamp: usage: lamp on|off|status\n")
    );
    assert!(ok(&st.s, "help").contains("extra    lamp"));
    assert_eq!(
        ok(&st.s, "help lamp"),
        "lamp on|off|status|upper   switch the desk lamp\n"
    );
    assert_eq!(
        ok(&st.s, "command -v lamp; type lamp"),
        "/bin/lamp\nlamp is /bin/lamp\n"
    );
    assert_eq!(
        ok(&st.s, "if lamp off; then echo switched; fi"),
        "switched\n"
    );
    assert!(!lamp.state.get());
}

#[test]
fn files_on_all_mounts() {
    let st = station();
    // Built-in files can be shadowed and restored.
    assert_eq!(ok(&st.s, "head -1 /README.md"), "# MicroStation\n");
    ok(&st.s, "echo edited > /README.md");
    assert_eq!(ok(&st.s, "cat /README.md"), "edited\n");
    ok(&st.s, "rm /README.md");
    assert_eq!(ok(&st.s, "head -1 /README.md"), "# MicroStation\n");
    let r = run(&st.s, "rm /README.md");
    assert_eq!(r.code, 1);
    assert!(r.err.contains("Read-only file system"), "{}", r.err);
    ok(&st.s, "sed -i 's/Micro/My/' /README.md");
    assert_eq!(ok(&st.s, "head -1 /README.md"), "# MyStation\n");
    // Moving between filesystems copies.
    ok(
        &st.s,
        "mkdir -p /home/p/q && echo data > /home/p/q/f && mv /home/p /tmp/p",
    );
    assert_eq!(ok(&st.s, "cat /tmp/p/q/f; ls /home"), "data\n");
    ok(&st.s, "cp -r /tmp/p /home/back && rm -rf /tmp/p");
    assert_eq!(ok(&st.s, "find /home/back -type f"), "/home/back/q/f\n");
    // Mount points are protected.
    for cmd in ["rm -rf /tmp", "rmdir /dev", "mv /proc /x", "rm -rf /"] {
        assert_ne!(run(&st.s, cmd).code, 0, "{cmd}");
    }
    assert_eq!(ok(&st.s, "ls -d /tmp /dev /proc"), "/dev\n/proc\n/tmp\n");
    let df = ok(&st.s, "df -h");
    for m in [" /\n", " /tmp\n", " /dev\n", " /proc\n"] {
        assert!(df.contains(m), "{df}");
    }
    // A full RAM disk reports ENOSPC and stays usable.
    let r = run(&st.s, "head -c 2000000 /dev/zero > /tmp/fill");
    assert_ne!(r.code, 0);
    assert!(r.err.contains("No space left on device"), "{}", r.err);
    ok(
        &st.s,
        "rm /tmp/fill && echo ok > /tmp/small && cat /tmp/small",
    );
    assert_eq!(st.root.open_handles(), 0);
}
