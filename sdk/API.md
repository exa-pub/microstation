# Writing apps for the station (API `m5_v1`, version 1)

An app is ONE source file (Rust or C) compiled to WebAssembly on your own computer with the
station's SDK (`/README.md` says where it is), uploaded, and started with `run app.wasm [arg]`. It runs sandboxed: no OS, no threads, no `std`/libc, only the calls below.

- Code is plain blocking code. Draw, then call `frame()`; idle with `sleep_ms()` / `input::wait()`.
  A loop that computes for seconds without one of these calls is killed by a watchdog.
- Screens differ per board: 320x240 colour LCD with touch and keys A/B/C (Core2), 200x200
  black/white e-paper with two keys and no touch, others. NEVER hard-code sizes: lay out from
  `gfx::size()` and check `sys::caps()`. Colours are RGB565 `u16`; mono panels show dark as black.
- On slow displays (`caps().slow`) `frame()` takes 0.3-2 s: redraw only when content changes
  (a clock once a minute). Without touch (`!caps().touch`) only key events arrive; without keys
  only touch. Offer both ways for every action.
- Memory is fixed at build time: default 32 KiB in total with an 8 KiB stack. Change with a first
  line `//@ mem=64k stack=8k` (up to 1 MiB). Keep big buffers in `static mut` or `Vec`, not on the
  stack. Stack overflow and bad pointers trap ("memory access out of bounds").
- Errors are negative codes: INVAL -1, NOT_FOUND -2, IO -3, LIMIT -4, BAD_HANDLE -5,
  UNSUPPORTED -6, TIMEOUT -7, BUSY -8, DENIED -9, EXISTS -10, NO_SPACE -11, NETWORK -12, TOO_BIG -13.
- Limits: 4 open files, 2 open HTTP responses, 1 MiB file writes per run, HTTP body 16 KiB up /
  256 KiB down per request, recording 30 s per call, log lines 256 bytes, kv value 1024 bytes.
- A panic, `exit(code)` or returning from `main` ends the app; the reason is shown by `run`.
  `log!` output goes to the app log.

## Rust

```rust
#![no_std]
#![no_main]
use m5app::prelude::*;  // the modules below, colours, Font, Event, Key, StrBuf,
                        // sfmt!, log!, Vec, String, Box, format!, vec!, fmt::Write
fn main() { /* ... */ }
m5app::app!(main, name = "myapp");          // screensavers add: fullscreen = true
```

No `std`: use `core::` and `alloc::`. Floats have no `.sin()`/`.sqrt()`: use `math::`. Formatting
without heap: `sfmt!(32, "{:02}:{:02}", h, m)` gives a `StrBuf<32>` usable as `&str`.
`Result<T>` below means `Result<T, Error>`; `Error` prints as its name (`NOT_FOUND`).

```rust
// gfx: (x, y) is the top-left corner; everything is clipped. Color = u16, rgb(r, g, b) -> Color,
// BLACK WHITE RED GREEN BLUE YELLOW CYAN MAGENTA ORANGE GRAY DARK_GRAY
gfx::size() -> (i32, i32)   gfx::width() -> i32   gfx::height() -> i32
gfx::clear(color)   gfx::pixel(x, y, color)
gfx::line(x0, y0, x1, y1, color)   gfx::thick_line(x0, y0, x1, y1, width, color)
gfx::rect(x, y, w, h, color)   gfx::fill_rect(x, y, w, h, color)
gfx::round_rect(x, y, w, h, r, color)  gfx::fill_round_rect(x, y, w, h, r, color)
gfx::circle(cx, cy, r, color)   gfx::fill_circle(cx, cy, r, color)
gfx::fill_triangle(x0, y0, x1, y1, x2, y2, color)
gfx::text(x, y, &str, font, color) -> i32   // returns width; UTF-8, Latin + Cyrillic
gfx::text_centered(cx, y, &str, font, color)   gfx::text_right(right, y, &str, font, color)
gfx::text_width(&str, font) -> i32   gfx::font_height(font) -> i32
// Font::Small | Medium | Large | Huge: about 10, 15, 20, 40 px high
gfx::blit(x, y, w, h, &[Color], key: Option<Color>, scale)  // w*h pixels; key = transparent
    // colour; scale 1..8 enlarges
gfx::frame() -> u32   // show the drawing, wait for the next frame (~30/s); returns ms passed

// input: Event::{TouchDown{x,y}, TouchMove{x,y}, TouchUp{x,y}, KeyDown(Key), KeyUp(Key)}, Key::{A,B,C}
input::poll() -> Option<Event>   // queued event, no waiting
input::wait(timeout_ms) -> Option<Event>   // sleeps until an event; -1 = forever
input::touch() -> Option<(i32, i32)>   input::key_down(Key) -> bool

// time
time::now_ms() -> u64   time::sleep_ms(ms)   time::unix_time() -> i64   // 0 = not set
time::local() -> Option<DateTime>  // year month day hour minute second weekday(0=Sun)
    // utc_offset_min; .weekday_name() .month_name(); None = not set

// audio: 16-bit mono samples, volume 0..100
audio::tone(freq_hz, ms, volume)   // queued, returns at once
audio::play_pcm(&[i16], rate_hz, volume) -> Result<()> // rate 8000..48000
audio::play_wav(&[u8], volume) -> Result<()>   audio::play_file(path, volume) -> Result<()>
audio::wait()   audio::wait_timeout(ms) -> bool   audio::stop()
audio::record(&mut [i16], rate_hz, max_ms) -> Result<usize>   // samples recorded
audio::record_file(path, rate_hz, max_ms) -> Result<u32>   // ms recorded (WAV)

// fs: the app's own directory; paths like "data/log.txt"; File closes on drop
fs::File::open(path) / fs::File::create(path) / fs::File::append(path) -> Result<File>
file.read(&mut [u8]) -> Result<usize>   file.write(&[u8]) -> Result<usize>   file.write_all(&[u8])
file.seek(pos) -> Result<u64>   file.seek_end(offset) -> Result<u64>
fs::read(path, &mut buf) -> Result<usize>   fs::read_str(path, &mut buf) -> Result<&str>
fs::write(path, &[u8]) -> Result<()>   fs::remove(path)   fs::mkdir(path)   fs::rename(a, b)
fs::stat(path) -> Result<Stat>  // .size .is_dir   fs::exists(path) -> bool
fs::list(dir, &mut buf) -> Result<&str>   // names separated by '\n', dirs end with '/'

// kv: small settings that survive restarts
kv::get(key, &mut buf) -> Option<&[u8]>   kv::get_str(key, &mut buf) -> Option<&str>
kv::set(key, &[u8]) -> bool   kv::get_i32(key) -> Option<i32>   kv::set_i32(key, v)   kv::remove(key)

// http (and https); json: the host extracts values, no parser needed in the app
http::get(url, &mut buf) -> Result<&str>   // body as text; non-2xx is Err(IO)
http::post(url, content_type, body, &mut buf) -> Result<&str>
http::request(http::Method::Get, url, "Name: value\nOther: v", body) -> Result<Response>
resp.status() -> u32   resp.header(name, &mut buf) -> Option<&str>
resp.read(&mut buf) -> Result<usize>  // 0 = end   resp.read_all(&mut buf) -> Result<usize>
json::get(json, "main.temp", &mut buf) -> Option<&str>   // path: a.b, list[0].name
json::get_i32(json, path) -> Option<i32>   json::get_f32(json, path)   json::get_bool(json, path)

// sys
sys::caps() -> Caps  // bools: keys speaker mic full_duplex sd_card battery vibration rtc imu
    // touch mono slow; numbers: keys_mask (1 A, 2 B, 4 C), frame_ms
sys::log(&str)   sys::exit(code) -> !   sys::arg(&mut buf) -> &str   // launch argument
sys::launch(app, arg)  // end and start another app   sys::board(&mut buf) -> &str
sys::random() -> u32   sys::random_below(n) -> u32   sys::battery() -> Option<(u32, bool)>
sys::backlight(percent)   sys::vibrate(ms)

// math
math::isin(deg) -> i32   math::icos(deg) -> i32   // result * 1024, any integer degrees
math::sin(rad) -> f32   math::cos(rad)   math::sqrt(x)   math::abs(x)   math::parse_f32(&str)
```

## C

`#include "m5app.h"` (only header besides `<stdint.h> <stddef.h> <stdbool.h> <stdarg.h>`), then
`M5_APP("name");` and `void app_main(void) { ... }`. No malloc: use static arrays. The functions
mirror the Rust ones with an `m5_` prefix; strings and buffers are passed as pointer + length.
Untyped parameters below are `int` (lengths `size_t`); `B` marks blocking calls.

```c
// BEGIN GENERATED (crates/apprt/src/api.rs)
// System
int m5_api_version()
void m5_log(level, const char *msg, len)
void m5_abort(const char *msg, len)
void m5_exit(code)
int m5_arg(void *out, cap)
int m5_launch(const char *app, app_len, const char *arg, arg_len)
int64_t m5_now_ms()
int64_t m5_unix_time()
int m5_local_time(void *out)
void m5_sleep_ms(ms) // B
int m5_random()
int m5_battery()
int m5_backlight(percent)
int m5_vibrate(ms)
int m5_caps()
int m5_info(what)
int m5_board(void *out, cap)
// Display
int m5_width()
int m5_height()
void m5_clear(color)
void m5_pixel(x, y, color)
void m5_line(x0, y0, x1, y1, width, color)
void m5_rect(x, y, w, h, color)
void m5_fill_rect(x, y, w, h, color)
void m5_round_rect(x, y, w, h, r, color)
void m5_fill_round_rect(x, y, w, h, r, color)
void m5_circle(cx, cy, r, color)
void m5_fill_circle(cx, cy, r, color)
void m5_fill_triangle(x0, y0, x1, y1, x2, y2, color)
int m5_text(x, y, const char *s, len, font, color)
int m5_text_width(const char *s, len, font)
int m5_font_height(font)
int m5_blit(x, y, w, h, const void *pixels, len, key, scale)
int m5_frame() // B
// Input
int m5_poll_event(void *out)
int m5_wait_event(timeout_ms, void *out) // B
int m5_touch(void *out)
int m5_keys()
// Audio
int m5_tone(freq_hz, ms, volume)
int m5_play_pcm(const void *samples, len, rate_hz, volume) // B
int m5_play_wav(const void *data, len, volume) // B
int m5_play_file(const char *path, len, volume) // B
int m5_audio_wait(timeout_ms) // B
int m5_audio_stop()
int m5_record(void *out, cap, rate_hz, max_ms) // B
int m5_record_file(const char *path, len, rate_hz, max_ms) // B
// Files
int m5_fs_open(const char *path, len, flags) // B
int m5_fs_read(file, void *out, cap) // B
int m5_fs_write(file, const void *data, len) // B
int64_t m5_fs_seek(file, int64_t offset, whence) // B
int m5_fs_close(file) // B
int m5_fs_remove(const char *path, len) // B
int m5_fs_mkdir(const char *path, len) // B
int m5_fs_rename(const char *from, from_len, const char *to, to_len) // B
int m5_fs_stat(const char *path, len, void *out) // B
int m5_fs_list(const char *path, len, void *out, cap) // B
// Settings
int m5_kv_get(const char *key, key_len, void *out, cap) // B
int m5_kv_set(const char *key, key_len, const void *val, val_len) // B
int m5_kv_remove(const char *key, key_len) // B
// HTTP
int m5_http_request(method, const char *url, url_len, const char *headers, headers_len, const void *body, body_len, timeout_ms) // B
int m5_http_status(resp)
int m5_http_header(resp, const char *name, name_len, void *out, cap)
int m5_http_read(resp, void *out, cap) // B
int m5_http_close(resp) // B
// JSON
int m5_json_get(const char *json, json_len, const char *path, path_len, void *out, cap)
// END GENERATED
```

Structs: `m5_event_t {uint8_t kind, key; int16_t x, y;}` with kind `M5_EV_TOUCH_DOWN/MOVE/UP`,
`M5_EV_KEY_DOWN/UP` and key `M5_KEY_A/B/C`; `m5_point_t {int16_t x, y;}`; `m5_datetime_t {year,
month, day, hour, minute, second, weekday, utc_offset_min}`; `m5_stat_t {size, kind}`.
Constants: `M5_FONT_SMALL..HUGE`, `M5_RGB(r,g,b)`, `M5_BLACK` ..., `M5_O_READ|WRITE|CREATE|
TRUNCATE|APPEND`, `M5_GET..`, `M5_CAP_KEYS|SPEAKER|MIC|TOUCH|MONO|SLOW|...`, `M5_ERR_*`.
Helpers: `m5_print(x, y, "text", font, color)`, `m5_print_centered`, `m5_printf(x, y, font,
color, fmt, ...)`, `m5_logf(fmt, ...)`, `m5_snprintf` (`%d %u %x %c %s %ld %lld`, width, `0`; no
floats: `m5_fixed(buf, n, -35, 1)` gives "-3.5"), `memcpy memset memmove memcmp strlen`,
`m5_isin(deg)`, `m5_icos(deg)`, `m5_random_below(n)`, `M5_ASSERT(x)`, `m5_panic("msg")`.

## Examples

Animation with input (works with touch or keys):

```rust
#![no_std]
#![no_main]
use m5app::prelude::*;

fn main() {
    let (w, h) = gfx::size();
    let (mut x, mut y, mut dx, mut dy) = (w / 2, h / 2, 3, 2);
    let mut color = GREEN;
    loop {
        while let Some(ev) = input::poll() {
            match ev {
                Event::TouchDown { x: tx, y: ty } => (x, y) = (tx, ty),
                Event::KeyDown(_) => color = rgb(sys::random() as u8, 200, sys::random() as u8),
                _ => {}
            }
        }
        x += dx;
        y += dy;
        if x < 10 || x > w - 10 { dx = -dx; }
        if y < 10 || y > h - 10 { dy = -dy; }
        gfx::clear(BLACK);
        gfx::fill_circle(x, y, 10, color);
        gfx::text(4, 4, &sfmt!(24, "{} {}", x, y), Font::Small, WHITE);
        gfx::frame();
    }
}
m5app::app!(main, name = "bounce");
```

Event-driven screen that also suits e-paper (redraws only on change, sleeps otherwise):

```rust
#![no_std]
#![no_main]
use m5app::prelude::*;

fn main() {
    let caps = sys::caps();
    let (bg, fg) = if caps.mono { (WHITE, BLACK) } else { (BLACK, WHITE) };
    let mut count = kv::get_i32("count").unwrap_or(0);
    loop {
        let (w, h) = gfx::size();
        gfx::clear(bg);
        gfx::text_centered(w / 2, h / 2 - 20, &sfmt!(16, "{}", count), Font::Huge, fg);
        let hint = if caps.touch { "tap: +1" } else { "key A: +1, B: reset" };
        gfx::text_centered(w / 2, h - 20, hint, Font::Small, fg);
        gfx::frame();
        match input::wait(-1) {
            Some(Event::TouchDown { .. }) | Some(Event::KeyDown(Key::A)) => count += 1,
            Some(Event::KeyDown(Key::B)) => count = 0,
            _ => continue,
        }
        kv::set_i32("count", count);
    }
}
m5app::app!(main, name = "counter");
```

HTTP + JSON:

```rust
#![no_std]
#![no_main]
use m5app::prelude::*;

static mut BODY: [u8; 4096] = [0; 4096];

fn main() {
    loop {
        let body = unsafe { &mut *core::ptr::addr_of_mut!(BODY) };
        let (w, h) = gfx::size();
        gfx::clear(BLACK);
        match http::get("https://api.github.com/repos/rust-lang/rust", body) {
            Ok(json) => {
                let mut name = [0u8; 48];
                let stars = json::get_i32(json, "stargazers_count").unwrap_or(0);
                gfx::text_centered(w / 2, h / 3, json::get(json, "full_name", &mut name).unwrap_or("?"), Font::Large, WHITE);
                gfx::text_centered(w / 2, h / 2, &sfmt!(24, "{} stars", stars), Font::Medium, YELLOW);
            }
            Err(e) => {
                gfx::text_centered(w / 2, h / 2, &sfmt!(32, "error: {}", e), Font::Medium, RED);
            }
        }
        gfx::frame();
        input::wait(300_000);   // refresh every 5 minutes, or at once on a tap or key
    }
}
m5app::app!(main, name = "stars");
```

C:

```c
#include "m5app.h"
M5_APP("hello-c");

void app_main(void) {
    int n = 0;
    for (;;) {
        int w = m5_width(), h = m5_height();
        m5_datetime_t t;
        m5_clear(M5_BLACK);
        if (m5_local_time(&t))
            m5_printf(8, 8, M5_FONT_MEDIUM, M5_WHITE, "%02d:%02d:%02d", t.hour, t.minute, t.second);
        m5_fill_round_rect(w / 4, h / 3, w / 2, h / 3, 8, M5_BLUE);
        m5_print_centered(w / 2, h / 2 - 8, "press", M5_FONT_MEDIUM, M5_WHITE);
        m5_printf(8, h - 20, M5_FONT_SMALL, M5_GRAY, "pressed %d times", n);
        m5_frame();
        m5_event_t ev;
        if (m5_wait_event(1000, &ev) && (ev.kind == M5_EV_TOUCH_DOWN || ev.kind == M5_EV_KEY_DOWN)) {
            n++;
            m5_tone(880, 60, 50);
        }
    }
}
```
