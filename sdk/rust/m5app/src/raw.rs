//! Raw `m5_v1` imports. GENERATED from `crates/apprt/src/api.rs`; do not edit.
//! Regenerate with `UPDATE_GENERATED=1 cargo test -p apprt --test generated`.

#[rustfmt::skip]
#[link(wasm_import_module = "m5_v1")]
extern "C" {
    // ---- System
    /// API minor version of the host (this document: 1).
    pub fn api_version() -> i32;
    /// Write a line to the app log. level: 0 error, 1 warn, 2 info, 3 debug. Lines are cut at 256 bytes.
    pub fn log(level: i32, msg: *const u8, len: usize);
    /// Terminate the app with an error message (what a panic does).
    pub fn abort(msg: *const u8, len: usize) -> !;
    /// Terminate the app with an exit code (0 = success).
    pub fn exit(code: i32) -> !;
    /// Copy the launch argument string into out; returns its full length.
    pub fn arg(out: *mut u8, cap: usize) -> i32;
    /// Exit and ask the system to start another app (name or path) with an argument. Returns only on error.
    pub fn launch(app: *const u8, app_len: usize, arg: *const u8, arg_len: usize) -> i32;
    /// Monotonic milliseconds since boot.
    pub fn now_ms() -> i64;
    /// Unix time in seconds, 0 while the clock is not set.
    pub fn unix_time() -> i64;
    /// Fill a 12-byte DateTime with local time. Returns 1, or 0 while the clock is not set.
    pub fn local_time(out: *mut u8) -> i32;
    /// Sleep. Other tasks run meanwhile; this is the way to idle. (blocking)
    pub fn sleep_ms(ms: i32);
    /// Random 32 bits.
    pub fn random() -> i32;
    /// Battery percent 0..100, plus 256 while charging; negative if unknown.
    pub fn battery() -> i32;
    /// Set the backlight to 0..100 percent.
    pub fn backlight(percent: i32) -> i32;
    /// Run the vibration motor for ms (max 2000).
    pub fn vibrate(ms: i32) -> i32;
    /// Board capability bits: 1 keys, 2 speaker, 4 microphone, 8 full-duplex audio, 16 SD card, 32 battery gauge, 64 vibration, 128 real-time clock, 256 IMU, 512 touch screen, 1024 monochrome display (colours are thresholded to black/white), 2048 slow display (e-paper: frame() blocks 0.3-2 s).
    pub fn caps() -> i32;
    /// Board numbers. what: 0 PSRAM KiB, 1 max speaker rate Hz, 2 max microphone rate Hz, 3 screen corner radius px, 4 bitmask of keys present (1 A, 2 B, 4 C), 5 typical ms between frames (33 on LCDs, 300+ on e-paper).
    pub fn info(what: i32) -> i32;
    /// Copy the board name (e.g. `core2-v13`) into out; returns its full length.
    pub fn board(out: *mut u8, cap: usize) -> i32;
    // ---- Display
    /// Width of the app surface in pixels (320 on the Core2; differs per board).
    pub fn width() -> i32;
    /// Height of the app surface in pixels (240 on the Core2; differs per board, less if a status bar is shown).
    pub fn height() -> i32;
    /// Fill the whole surface.
    pub fn clear(color: i32);
    /// Set one pixel.
    pub fn pixel(x: i32, y: i32, color: i32);
    /// Line from (x0,y0) to (x1,y1), `width` pixels thick (1..16).
    pub fn line(x0: i32, y0: i32, x1: i32, y1: i32, width: i32, color: i32);
    /// Rectangle outline.
    pub fn rect(x: i32, y: i32, w: i32, h: i32, color: i32);
    /// Filled rectangle.
    pub fn fill_rect(x: i32, y: i32, w: i32, h: i32, color: i32);
    /// Rounded rectangle outline with corner radius r.
    pub fn round_rect(x: i32, y: i32, w: i32, h: i32, r: i32, color: i32);
    /// Filled rounded rectangle.
    pub fn fill_round_rect(x: i32, y: i32, w: i32, h: i32, r: i32, color: i32);
    /// Circle outline around (cx,cy).
    pub fn circle(cx: i32, cy: i32, r: i32, color: i32);
    /// Filled circle.
    pub fn fill_circle(cx: i32, cy: i32, r: i32, color: i32);
    /// Filled triangle.
    pub fn fill_triangle(x0: i32, y0: i32, x1: i32, y1: i32, x2: i32, y2: i32, color: i32);
    /// Draw UTF-8 text with its top-left corner at (x,y); transparent background. font: 0 small, 1 medium, 2 large, 3 huge. Returns the width in pixels.
    pub fn text(x: i32, y: i32, s: *const u8, len: usize, font: i32, color: i32) -> i32;
    /// Width in pixels the text would take.
    pub fn text_width(s: *const u8, len: usize, font: i32) -> i32;
    /// Line height of a font in pixels.
    pub fn font_height(font: i32) -> i32;
    /// Draw w*h RGB565 pixels (little-endian u16, row by row; len = w*h*2 bytes). key: -1, or a colour to skip (transparency). scale: 1..8 enlarges every pixel.
    pub fn blit(x: i32, y: i32, w: i32, h: i32, pixels: *const u8, len: usize, key: i32, scale: i32) -> i32;
    /// Show what was drawn and wait until the display can take the next frame (about 30 per second on LCDs, 0.3-2 s on e-paper). Returns ms since the previous frame. (blocking)
    pub fn frame() -> i32;
    // ---- Input
    /// Fetch the next queued input event into an 8-byte Event. Returns 1, or 0 if the queue is empty.
    pub fn poll_event(out: *mut u8) -> i32;
    /// Wait up to timeout_ms (negative = forever) for an input event. Returns 1, or 0 on timeout. (blocking)
    pub fn wait_event(timeout_ms: i32, out: *mut u8) -> i32;
    /// Current touch position into a 4-byte Point. Returns 1 while the screen is touched, else 0 (always 0 without a touch screen).
    pub fn touch(out: *mut u8) -> i32;
    /// Bitmask of keys held now: 1 = A, 2 = B, 4 = C (boards without keys always return 0).
    pub fn keys() -> i32;
    // ---- Audio
    /// Queue a beep: freq_hz 20..20000, ms up to 10000, volume 0..100. Does not wait.
    pub fn tone(freq_hz: i32, ms: i32, volume: i32) -> i32;
    /// Queue PCM (16-bit little-endian mono; len in bytes) at rate_hz 8000..48000. Returns when queued, not when played. (blocking)
    pub fn play_pcm(samples: *const u8, len: usize, rate_hz: i32, volume: i32) -> i32;
    /// Queue a WAV image (PCM 16-bit, mono or stereo) held in memory. (blocking)
    pub fn play_wav(data: *const u8, len: usize, volume: i32) -> i32;
    /// Start playing a WAV file. (blocking)
    pub fn play_file(path: *const u8, len: usize, volume: i32) -> i32;
    /// Wait until playback finished or timeout_ms passed (negative = forever). Returns 1 if idle, 0 on timeout. (blocking)
    pub fn audio_wait(timeout_ms: i32) -> i32;
    /// Stop playback and drop queued audio.
    pub fn audio_stop() -> i32;
    /// Record the microphone into out (16-bit LE mono at rate_hz) until cap bytes or max_ms. Returns bytes recorded. (blocking)
    pub fn record(out: *mut u8, cap: usize, rate_hz: i32, max_ms: i32) -> i32;
    /// Record max_ms of microphone audio into a WAV file. Returns milliseconds recorded. (blocking)
    pub fn record_file(path: *const u8, len: usize, rate_hz: i32, max_ms: i32) -> i32;
    // ---- Files
    /// Open a file below the app's directory. flags: 1 read, 2 write, 4 create, 8 truncate, 16 append. Returns a handle (> 0). (blocking)
    pub fn fs_open(path: *const u8, len: usize, flags: i32) -> i32;
    /// Read up to cap bytes. Returns the count, 0 at end of file. (blocking)
    pub fn fs_read(file: i32, out: *mut u8, cap: usize) -> i32;
    /// Write bytes. Returns the count written. (blocking)
    pub fn fs_write(file: i32, data: *const u8, len: usize) -> i32;
    /// Move the file position. whence: 0 start, 1 current, 2 end. Returns the new position. (blocking)
    pub fn fs_seek(file: i32, offset: i64, whence: i32) -> i64;
    /// Close a file handle. (blocking)
    pub fn fs_close(file: i32) -> i32;
    /// Delete a file or an empty directory. (blocking)
    pub fn fs_remove(path: *const u8, len: usize) -> i32;
    /// Create a directory (parents included). (blocking)
    pub fn fs_mkdir(path: *const u8, len: usize) -> i32;
    /// Rename or move a file. (blocking)
    pub fn fs_rename(from: *const u8, from_len: usize, to: *const u8, to_len: usize) -> i32;
    /// Fill an 8-byte Stat { size: u32, kind: u32 (1 file, 2 directory) }. (blocking)
    pub fn fs_stat(path: *const u8, len: usize, out: *mut u8) -> i32;
    /// List a directory as names separated by '\n' (directories end with '/'). Returns the full length; the text is cut at cap. (blocking)
    pub fn fs_list(path: *const u8, len: usize, out: *mut u8, cap: usize) -> i32;
    // ---- Settings
    /// Read a per-app setting. Returns the full value length (the copy is cut at cap) or NOT_FOUND. (blocking)
    pub fn kv_get(key: *const u8, key_len: usize, out: *mut u8, cap: usize) -> i32;
    /// Store a per-app setting (key up to 64 bytes, value up to 1024). Survives restarts. (blocking)
    pub fn kv_set(key: *const u8, key_len: usize, val: *const u8, val_len: usize) -> i32;
    /// Delete a setting. (blocking)
    pub fn kv_remove(key: *const u8, key_len: usize) -> i32;
    // ---- HTTP
    /// Send a request and wait for the response head. method: 0 GET, 1 POST, 2 PUT, 3 DELETE, 4 HEAD, 5 PATCH. headers: 'Name: value' lines separated by '\n' (may be empty). timeout_ms <= 0 means the default. Returns a response handle (> 0). (blocking)
    pub fn http_request(method: i32, url: *const u8, url_len: usize, headers: *const u8, headers_len: usize, body: *const u8, body_len: usize, timeout_ms: i32) -> i32;
    /// HTTP status code of a response.
    pub fn http_status(resp: i32) -> i32;
    /// Copy a response header value (name is case-insensitive). Returns its full length or NOT_FOUND.
    pub fn http_header(resp: i32, name: *const u8, name_len: usize, out: *mut u8, cap: usize) -> i32;
    /// Read the next part of the response body. Returns the count, 0 at the end. (blocking)
    pub fn http_read(resp: i32, out: *mut u8, cap: usize) -> i32;
    /// Close a response handle. (blocking)
    pub fn http_close(resp: i32) -> i32;
    // ---- JSON
    /// Extract one value from JSON text by path such as `main.temp` or `list[0].name`. Strings are unescaped, numbers/booleans copied as text, objects/arrays copied raw. Returns the full length (the copy is cut at cap) or NOT_FOUND / INVAL.
    pub fn json_get(json: *const u8, json_len: usize, path: *const u8, path_len: usize, out: *mut u8, cap: usize) -> i32;
}
