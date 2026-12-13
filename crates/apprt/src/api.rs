//! The single description of the `m5_v1` import surface.
//!
//! The table below is the source of truth. From it are derived:
//!
//! * the import resolution and signature check at load time ([`lookup`]),
//! * the Rust SDK `extern` block (`sdk/rust/m5app/src/raw.rs`), the C declarations in
//!   `sdk/c/m5app.h` and the function list in `sdk/API.md` (see [`gen`]; a test regenerates and
//!   compares them so they cannot drift),
//! * the build server's import validation.

use alloc::string::String;
use core::fmt::Write;

/// ABI-level parameter type. All of them are `i32` on the wire except [`Ty::I64`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    /// Plain `i32` scalar.
    I32,
    /// `i64` scalar.
    I64,
    /// Pointer to UTF-8 text in guest memory; always followed by a [`Ty::Len`].
    Str,
    /// Pointer to input bytes in guest memory; always followed by a [`Ty::Len`].
    Ptr,
    /// Pointer to an output buffer or struct in guest memory.
    Out,
    /// Byte length or capacity belonging to the preceding pointer.
    Len,
}

impl Ty {
    /// `true` for wasm `i64`, `false` for wasm `i32`.
    pub const fn is_i64(self) -> bool {
        matches!(self, Ty::I64)
    }
}

/// Result type of an import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ret {
    /// No result.
    Unit,
    /// `i32`; negative values are [`crate::Errno`] codes unless stated otherwise.
    I32,
    /// `i64`.
    I64,
    /// The call never returns (declared without a result on the wasm level).
    Never,
}

/// One named parameter.
#[derive(Clone, Copy, Debug)]
pub struct Param {
    pub name: &'static str,
    pub ty: Ty,
}

/// Description of one `m5_v1` import.
#[derive(Clone, Copy, Debug)]
pub struct ImportDesc {
    pub func: ApiFn,
    pub name: &'static str,
    pub params: &'static [Param],
    pub ret: Ret,
    /// The call may suspend the app until the host finished the operation.
    pub blocking: bool,
    /// Section heading used by the generators.
    pub group: &'static str,
    pub doc: &'static str,
}

macro_rules! ty {
    (i32) => {
        Ty::I32
    };
    (i64) => {
        Ty::I64
    };
    (str) => {
        Ty::Str
    };
    (ptr) => {
        Ty::Ptr
    };
    (out) => {
        Ty::Out
    };
    (len) => {
        Ty::Len
    };
}

macro_rules! ret {
    () => {
        Ret::Unit
    };
    (i32) => {
        Ret::I32
    };
    (i64) => {
        Ret::I64
    };
    (never) => {
        Ret::Never
    };
}

macro_rules! blocking {
    (sync) => {
        false
    };
    (block) => {
        true
    };
}

macro_rules! api {
    ($(
        [$group:literal]
        $(
            #[doc = $doc:literal]
            $kind:ident fn $name:ident ( $($p:ident : $pt:ident),* ) $(-> $ret:ident)? ;
        )*
    )*) => {
        /// Identifier of an `m5_v1` import (one variant per function, named like the import).
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u8)]
        pub enum ApiFn {
            $($( $name, )*)*
        }

        /// All imports of `m5_v1`, in documentation order.
        pub const IMPORTS: &[ImportDesc] = &[
            $($(
                ImportDesc {
                    func: ApiFn::$name,
                    name: stringify!($name),
                    params: &[$( Param { name: stringify!($p), ty: ty!($pt) } ),*],
                    ret: ret!($($ret)?),
                    blocking: blocking!($kind),
                    group: $group,
                    doc: $doc,
                },
            )*)*
        ];
    };
}

api! {
    ["System"]
    #[doc = "API minor version of the host (this document: 1)."]
    sync fn api_version() -> i32;
    #[doc = "Write a line to the app log. level: 0 error, 1 warn, 2 info, 3 debug. Lines are cut at 256 bytes."]
    sync fn log(level: i32, msg: str, len: len);
    #[doc = "Terminate the app with an error message (what a panic does)."]
    sync fn abort(msg: str, len: len) -> never;
    #[doc = "Terminate the app with an exit code (0 = success)."]
    sync fn exit(code: i32) -> never;
    #[doc = "Copy the launch argument string into out; returns its full length."]
    sync fn arg(out: out, cap: len) -> i32;
    #[doc = "Exit and ask the system to start another app (name or path) with an argument. Returns only on error."]
    sync fn launch(app: str, app_len: len, arg: str, arg_len: len) -> i32;
    #[doc = "Monotonic milliseconds since boot."]
    sync fn now_ms() -> i64;
    #[doc = "Unix time in seconds, 0 while the clock is not set."]
    sync fn unix_time() -> i64;
    #[doc = "Fill a 12-byte DateTime with local time. Returns 1, or 0 while the clock is not set."]
    sync fn local_time(out: out) -> i32;
    #[doc = "Sleep. Other tasks run meanwhile; this is the way to idle."]
    block fn sleep_ms(ms: i32);
    #[doc = "Random 32 bits."]
    sync fn random() -> i32;
    #[doc = "Battery percent 0..100, plus 256 while charging; negative if unknown."]
    sync fn battery() -> i32;
    #[doc = "Set the backlight to 0..100 percent."]
    sync fn backlight(percent: i32) -> i32;
    #[doc = "Run the vibration motor for ms (max 2000)."]
    sync fn vibrate(ms: i32) -> i32;
    #[doc = "Board capability bits: 1 keys, 2 speaker, 4 microphone, 8 full-duplex audio, 16 SD card, 32 battery gauge, 64 vibration, 128 real-time clock, 256 IMU, 512 touch screen, 1024 monochrome display (colours are thresholded to black/white), 2048 slow display (e-paper: frame() blocks 0.3-2 s)."]
    sync fn caps() -> i32;
    #[doc = "Board numbers. what: 0 PSRAM KiB, 1 max speaker rate Hz, 2 max microphone rate Hz, 3 screen corner radius px, 4 bitmask of keys present (1 A, 2 B, 4 C), 5 typical ms between frames (33 on LCDs, 300+ on e-paper)."]
    sync fn info(what: i32) -> i32;
    #[doc = "Copy the board name (e.g. `core2-v13`) into out; returns its full length."]
    sync fn board(out: out, cap: len) -> i32;

    ["Display"]
    #[doc = "Width of the app surface in pixels (320 on the Core2; differs per board)."]
    sync fn width() -> i32;
    #[doc = "Height of the app surface in pixels (240 on the Core2; differs per board, less if a status bar is shown)."]
    sync fn height() -> i32;
    #[doc = "Fill the whole surface."]
    sync fn clear(color: i32);
    #[doc = "Set one pixel."]
    sync fn pixel(x: i32, y: i32, color: i32);
    #[doc = "Line from (x0,y0) to (x1,y1), `width` pixels thick (1..16)."]
    sync fn line(x0: i32, y0: i32, x1: i32, y1: i32, width: i32, color: i32);
    #[doc = "Rectangle outline."]
    sync fn rect(x: i32, y: i32, w: i32, h: i32, color: i32);
    #[doc = "Filled rectangle."]
    sync fn fill_rect(x: i32, y: i32, w: i32, h: i32, color: i32);
    #[doc = "Rounded rectangle outline with corner radius r."]
    sync fn round_rect(x: i32, y: i32, w: i32, h: i32, r: i32, color: i32);
    #[doc = "Filled rounded rectangle."]
    sync fn fill_round_rect(x: i32, y: i32, w: i32, h: i32, r: i32, color: i32);
    #[doc = "Circle outline around (cx,cy)."]
    sync fn circle(cx: i32, cy: i32, r: i32, color: i32);
    #[doc = "Filled circle."]
    sync fn fill_circle(cx: i32, cy: i32, r: i32, color: i32);
    #[doc = "Filled triangle."]
    sync fn fill_triangle(x0: i32, y0: i32, x1: i32, y1: i32, x2: i32, y2: i32, color: i32);
    #[doc = "Draw UTF-8 text with its top-left corner at (x,y); transparent background. font: 0 small, 1 medium, 2 large, 3 huge. Returns the width in pixels."]
    sync fn text(x: i32, y: i32, s: str, len: len, font: i32, color: i32) -> i32;
    #[doc = "Width in pixels the text would take."]
    sync fn text_width(s: str, len: len, font: i32) -> i32;
    #[doc = "Line height of a font in pixels."]
    sync fn font_height(font: i32) -> i32;
    #[doc = "Draw w*h RGB565 pixels (little-endian u16, row by row; len = w*h*2 bytes). key: -1, or a colour to skip (transparency). scale: 1..8 enlarges every pixel."]
    sync fn blit(x: i32, y: i32, w: i32, h: i32, pixels: ptr, len: len, key: i32, scale: i32) -> i32;
    #[doc = "Show what was drawn and wait until the display can take the next frame (about 30 per second on LCDs, 0.3-2 s on e-paper). Returns ms since the previous frame."]
    block fn frame() -> i32;

    ["Input"]
    #[doc = "Fetch the next queued input event into an 8-byte Event. Returns 1, or 0 if the queue is empty."]
    sync fn poll_event(out: out) -> i32;
    #[doc = "Wait up to timeout_ms (negative = forever) for an input event. Returns 1, or 0 on timeout."]
    block fn wait_event(timeout_ms: i32, out: out) -> i32;
    #[doc = "Current touch position into a 4-byte Point. Returns 1 while the screen is touched, else 0 (always 0 without a touch screen)."]
    sync fn touch(out: out) -> i32;
    #[doc = "Bitmask of keys held now: 1 = A, 2 = B, 4 = C (boards without keys always return 0)."]
    sync fn keys() -> i32;

    ["Audio"]
    #[doc = "Queue a beep: freq_hz 20..20000, ms up to 10000, volume 0..100. Does not wait."]
    sync fn tone(freq_hz: i32, ms: i32, volume: i32) -> i32;
    #[doc = "Queue PCM (16-bit little-endian mono; len in bytes) at rate_hz 8000..48000. Returns when queued, not when played."]
    block fn play_pcm(samples: ptr, len: len, rate_hz: i32, volume: i32) -> i32;
    #[doc = "Queue a WAV image (PCM 16-bit, mono or stereo) held in memory."]
    block fn play_wav(data: ptr, len: len, volume: i32) -> i32;
    #[doc = "Start playing a WAV file."]
    block fn play_file(path: str, len: len, volume: i32) -> i32;
    #[doc = "Wait until playback finished or timeout_ms passed (negative = forever). Returns 1 if idle, 0 on timeout."]
    block fn audio_wait(timeout_ms: i32) -> i32;
    #[doc = "Stop playback and drop queued audio."]
    sync fn audio_stop() -> i32;
    #[doc = "Record the microphone into out (16-bit LE mono at rate_hz) until cap bytes or max_ms. Returns bytes recorded."]
    block fn record(out: out, cap: len, rate_hz: i32, max_ms: i32) -> i32;
    #[doc = "Record max_ms of microphone audio into a WAV file. Returns milliseconds recorded."]
    block fn record_file(path: str, len: len, rate_hz: i32, max_ms: i32) -> i32;

    ["Files"]
    #[doc = "Open a file below the app's directory. flags: 1 read, 2 write, 4 create, 8 truncate, 16 append. Returns a handle (> 0)."]
    block fn fs_open(path: str, len: len, flags: i32) -> i32;
    #[doc = "Read up to cap bytes. Returns the count, 0 at end of file."]
    block fn fs_read(file: i32, out: out, cap: len) -> i32;
    #[doc = "Write bytes. Returns the count written."]
    block fn fs_write(file: i32, data: ptr, len: len) -> i32;
    #[doc = "Move the file position. whence: 0 start, 1 current, 2 end. Returns the new position."]
    block fn fs_seek(file: i32, offset: i64, whence: i32) -> i64;
    #[doc = "Close a file handle."]
    block fn fs_close(file: i32) -> i32;
    #[doc = "Delete a file or an empty directory."]
    block fn fs_remove(path: str, len: len) -> i32;
    #[doc = "Create a directory (parents included)."]
    block fn fs_mkdir(path: str, len: len) -> i32;
    #[doc = "Rename or move a file."]
    block fn fs_rename(from: str, from_len: len, to: str, to_len: len) -> i32;
    #[doc = "Fill an 8-byte Stat { size: u32, kind: u32 (1 file, 2 directory) }."]
    block fn fs_stat(path: str, len: len, out: out) -> i32;
    #[doc = "List a directory as names separated by '\\n' (directories end with '/'). Returns the full length; the text is cut at cap."]
    block fn fs_list(path: str, len: len, out: out, cap: len) -> i32;

    ["Settings"]
    #[doc = "Read a per-app setting. Returns the full value length (the copy is cut at cap) or NOT_FOUND."]
    block fn kv_get(key: str, key_len: len, out: out, cap: len) -> i32;
    #[doc = "Store a per-app setting (key up to 64 bytes, value up to 1024). Survives restarts."]
    block fn kv_set(key: str, key_len: len, val: ptr, val_len: len) -> i32;
    #[doc = "Delete a setting."]
    block fn kv_remove(key: str, key_len: len) -> i32;

    ["HTTP"]
    #[doc = "Send a request and wait for the response head. method: 0 GET, 1 POST, 2 PUT, 3 DELETE, 4 HEAD, 5 PATCH. headers: 'Name: value' lines separated by '\\n' (may be empty). timeout_ms <= 0 means the default. Returns a response handle (> 0)."]
    block fn http_request(method: i32, url: str, url_len: len, headers: str, headers_len: len, body: ptr, body_len: len, timeout_ms: i32) -> i32;
    #[doc = "HTTP status code of a response."]
    sync fn http_status(resp: i32) -> i32;
    #[doc = "Copy a response header value (name is case-insensitive). Returns its full length or NOT_FOUND."]
    sync fn http_header(resp: i32, name: str, name_len: len, out: out, cap: len) -> i32;
    #[doc = "Read the next part of the response body. Returns the count, 0 at the end."]
    block fn http_read(resp: i32, out: out, cap: len) -> i32;
    #[doc = "Close a response handle."]
    block fn http_close(resp: i32) -> i32;

    ["JSON"]
    #[doc = "Extract one value from JSON text by path such as `main.temp` or `list[0].name`. Strings are unescaped, numbers/booleans copied as text, objects/arrays copied raw. Returns the full length (the copy is cut at cap) or NOT_FOUND / INVAL."]
    sync fn json_get(json: str, json_len: len, path: str, path_len: len, out: out, cap: len) -> i32;
}

/// Finds an import by name.
pub fn lookup(name: &str) -> Option<&'static ImportDesc> {
    IMPORTS.iter().find(|d| d.name == name)
}

impl ApiFn {
    /// The description of this function.
    pub fn desc(self) -> &'static ImportDesc {
        &IMPORTS[self as usize]
    }

    /// The import name.
    pub fn name(self) -> &'static str {
        self.desc().name
    }
}

impl ImportDesc {
    /// Human readable wasm-level signature, e.g. `(i32, i32, i64) -> i32`.
    pub fn wasm_signature(&self) -> String {
        let mut s = String::from("(");
        for (i, p) in self.params.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            s.push_str(if p.ty.is_i64() { "i64" } else { "i32" });
        }
        s.push(')');
        match self.ret {
            Ret::I32 => s.push_str(" -> i32"),
            Ret::I64 => s.push_str(" -> i64"),
            Ret::Unit | Ret::Never => {}
        }
        s
    }
}

/// Text generators for the SDK artefacts.
pub mod gen {
    use super::*;

    /// Marker lines delimiting generated regions in hand-maintained files.
    pub const BEGIN: &str = "BEGIN GENERATED (crates/apprt/src/api.rs)";
    pub const END: &str = "END GENERATED";

    fn groups() -> impl Iterator<Item = (&'static str, impl Iterator<Item = &'static ImportDesc>)> {
        let mut names: alloc::vec::Vec<&'static str> = alloc::vec::Vec::new();
        for d in IMPORTS {
            if !names.contains(&d.group) {
                names.push(d.group);
            }
        }
        names
            .into_iter()
            .map(|g| (g, IMPORTS.iter().filter(move |d| d.group == g)))
    }

    /// The complete `raw.rs` of the Rust SDK.
    pub fn rust_raw() -> String {
        let mut s = String::new();
        s.push_str(
            "//! Raw `m5_v1` imports. GENERATED from `crates/apprt/src/api.rs`; do not edit.\n",
        );
        s.push_str(
            "//! Regenerate with `UPDATE_GENERATED=1 cargo test -p apprt --test generated`.\n\n",
        );
        s.push_str("#[rustfmt::skip]\n#[link(wasm_import_module = \"m5_v1\")]\nextern \"C\" {\n");
        for (group, items) in groups() {
            let _ = writeln!(s, "    // ---- {group}");
            for d in items {
                let _ = writeln!(
                    s,
                    "    /// {}{}",
                    d.doc,
                    if d.blocking { " (blocking)" } else { "" }
                );
                let _ = write!(s, "    pub fn {}(", d.name);
                for (i, p) in d.params.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    let ty = match p.ty {
                        Ty::I32 => "i32",
                        Ty::I64 => "i64",
                        Ty::Str | Ty::Ptr => "*const u8",
                        Ty::Out => "*mut u8",
                        Ty::Len => "usize",
                    };
                    // `str`-like names that are Rust keywords do not occur; keep names as they are.
                    let _ = write!(s, "{}: {}", p.name, ty);
                }
                s.push(')');
                match d.ret {
                    Ret::Unit => {}
                    Ret::I32 => s.push_str(" -> i32"),
                    Ret::I64 => s.push_str(" -> i64"),
                    Ret::Never => s.push_str(" -> !"),
                }
                s.push_str(";\n");
            }
        }
        s.push_str("}\n");
        s
    }

    fn c_proto(d: &ImportDesc) -> String {
        let mut s = String::new();
        let ret = match d.ret {
            Ret::Unit => "void",
            Ret::I32 => "int",
            Ret::I64 => "int64_t",
            Ret::Never => "_Noreturn void",
        };
        let _ = write!(s, "{} m5_{}(", ret, d.name);
        if d.params.is_empty() {
            s.push_str("void");
        }
        for (i, p) in d.params.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            let ty = match p.ty {
                Ty::I32 => "int ",
                Ty::I64 => "int64_t ",
                Ty::Str => "const char *",
                Ty::Ptr => "const void *",
                Ty::Out => "void *",
                Ty::Len => "size_t ",
            };
            let _ = write!(s, "{}{}", ty, p.name);
        }
        s.push(')');
        s
    }

    /// The import declarations placed between the markers in `sdk/c/m5app.h`.
    pub fn c_decls() -> String {
        let mut s = String::new();
        for (group, items) in groups() {
            let _ = writeln!(s, "/* ---- {group} ---- */");
            for d in items {
                let _ = writeln!(
                    s,
                    "/* {}{} */",
                    d.doc,
                    if d.blocking { " (blocking)" } else { "" }
                );
                let _ = writeln!(s, "M5_IMPORT({}) {};", d.name, c_proto(d));
            }
        }
        s
    }

    /// The compact function list placed between the markers in `sdk/API.md`: C prototypes with
    /// `int` parameter types left out to save space.
    pub fn md_list() -> String {
        let mut s = String::new();
        for (group, items) in groups() {
            let _ = writeln!(s, "// {group}");
            for d in items {
                let ret = match d.ret {
                    Ret::Unit | Ret::Never => "void",
                    Ret::I32 => "int",
                    Ret::I64 => "int64_t",
                };
                let _ = write!(s, "{} m5_{}(", ret, d.name);
                for (i, p) in d.params.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(match p.ty {
                        Ty::I32 | Ty::Len => "",
                        Ty::I64 => "int64_t ",
                        Ty::Str => "const char *",
                        Ty::Ptr => "const void *",
                        Ty::Out => "void *",
                    });
                    s.push_str(p.name);
                }
                s.push(')');
                if d.blocking {
                    s.push_str(" // B");
                }
                s.push('\n');
            }
        }
        s
    }

    /// Replaces the region between the [`BEGIN`] and [`END`] marker lines of `file` with `body`.
    /// Returns `None` if the markers are missing.
    pub fn splice(file: &str, body: &str) -> Option<String> {
        let b = file.find(BEGIN)?;
        let b_end = b + file[b..].find('\n')? + 1;
        let e = b_end + file[b_end..].find(END)?;
        let e_start = file[..e].rfind('\n').map_or(b_end, |i| i + 1);
        let mut out = String::with_capacity(file.len() + body.len());
        out.push_str(&file[..b_end]);
        out.push_str(body);
        out.push_str(&file[e_start..]);
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_consistent() {
        for (i, d) in IMPORTS.iter().enumerate() {
            assert_eq!(d.func as usize, i);
            assert_eq!(lookup(d.name).unwrap().func, d.func);
            // every pointer is followed by a length, except fixed-size out structs
            for (j, p) in d.params.iter().enumerate() {
                if matches!(p.ty, Ty::Str | Ty::Ptr) {
                    assert_eq!(d.params[j + 1].ty, Ty::Len, "{}", d.name);
                }
            }
            assert!(d.params.len() <= 8);
        }
        let mut names: alloc::vec::Vec<_> = IMPORTS.iter().map(|d| d.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), IMPORTS.len());
    }

    #[test]
    fn splice_replaces_region() {
        let f = "a\n/* BEGIN GENERATED (crates/apprt/src/api.rs) */\nold\n/* END GENERATED */\nz\n";
        let out = gen::splice(f, "new\n").unwrap();
        assert_eq!(
            out,
            "a\n/* BEGIN GENERATED (crates/apprt/src/api.rs) */\nnew\n/* END GENERATED */\nz\n"
        );
    }
}
