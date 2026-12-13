/* m5app.h - write MicroStation apps in freestanding C (wasm32, no libc).
 *
 *   #include "m5app.h"
 *   M5_APP("hello");
 *   void app_main(void) {
 *       for (;;) {
 *           m5_clear(M5_BLACK);
 *           m5_print(10, 10, "hello", M5_FONT_LARGE, M5_WHITE);
 *           m5_frame();
 *       }
 *   }
 *
 * One .c file per app; include this header exactly once. Code is plain blocking code: m5_frame(),
 * m5_sleep_ms(), m5_wait_event() and all I/O park the app inside the host.
 * There is no malloc: use static arrays. Reference: API.md.
 */
#ifndef M5APP_H
#define M5APP_H

#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>

#define M5_IMPORT(name) __attribute__((import_module("m5_v1"), import_name(#name))) extern

/* M5_APP("name"); declares the app: manifest name + exported entry point. Follow it with
 * `void app_main(void) {...}`. M5_MANIFEST("key=value"); adds a manifest line, e.g.
 * M5_MANIFEST("fullscreen=1"); for a screensaver. (The text must not contain quotes.) */
#define M5_MANIFEST(LINE) \
    __asm__(".section .custom_section.m5.manifest,\"\",@\n.ascii \"" LINE "\"\n.int8 10\n")
#define M5_APP(NAME)            \
    M5_MANIFEST("name=" NAME);  \
    __attribute__((export_name("app_main"))) void app_main(void)

/* ---- constants ---- */
#define M5_RGB(r, g, b) ((((r) >> 3) << 11) | (((g) >> 2) << 5) | ((b) >> 3))
#define M5_BLACK 0x0000
#define M5_WHITE 0xffff
#define M5_RED M5_RGB(255, 0, 0)
#define M5_GREEN M5_RGB(0, 255, 0)
#define M5_BLUE M5_RGB(0, 0, 255)
#define M5_YELLOW M5_RGB(255, 255, 0)
#define M5_CYAN M5_RGB(0, 255, 255)
#define M5_MAGENTA M5_RGB(255, 0, 255)
#define M5_ORANGE M5_RGB(255, 160, 0)
#define M5_GRAY M5_RGB(128, 128, 128)
#define M5_DARK_GRAY M5_RGB(48, 48, 48)

enum { M5_FONT_SMALL = 0, M5_FONT_MEDIUM = 1, M5_FONT_LARGE = 2, M5_FONT_HUGE = 3 };
enum { M5_EV_TOUCH_DOWN = 1, M5_EV_TOUCH_MOVE = 2, M5_EV_TOUCH_UP = 3, M5_EV_KEY_DOWN = 4, M5_EV_KEY_UP = 5 };
enum { M5_KEY_A = 0, M5_KEY_B = 1, M5_KEY_C = 2 };
enum { M5_O_READ = 1, M5_O_WRITE = 2, M5_O_CREATE = 4, M5_O_TRUNCATE = 8, M5_O_APPEND = 16 };
enum { M5_GET = 0, M5_POST = 1, M5_PUT = 2, M5_DELETE = 3, M5_HEAD = 4, M5_PATCH = 5 };
enum {
    M5_CAP_KEYS = 1, M5_CAP_SPEAKER = 2, M5_CAP_MIC = 4, M5_CAP_FULL_DUPLEX = 8, M5_CAP_SD = 16,
    M5_CAP_BATTERY = 32, M5_CAP_VIBRATION = 64, M5_CAP_RTC = 128, M5_CAP_IMU = 256,
    M5_CAP_TOUCH = 512, M5_CAP_MONO = 1024, M5_CAP_SLOW = 2048
};
enum { M5_INFO_PSRAM_KB = 0, M5_INFO_SPEAKER_HZ = 1, M5_INFO_MIC_HZ = 2, M5_INFO_CORNER_RADIUS = 3, M5_INFO_KEYS = 4, M5_INFO_FRAME_MS = 5 };
enum {
    M5_ERR_INVAL = -1, M5_ERR_NOT_FOUND = -2, M5_ERR_IO = -3, M5_ERR_LIMIT = -4,
    M5_ERR_BAD_HANDLE = -5, M5_ERR_UNSUPPORTED = -6, M5_ERR_TIMEOUT = -7, M5_ERR_BUSY = -8,
    M5_ERR_DENIED = -9, M5_ERR_EXISTS = -10, M5_ERR_NO_SPACE = -11, M5_ERR_NETWORK = -12,
    M5_ERR_TOO_BIG = -13
};

/* ---- structs filled by the host ---- */
typedef struct { uint8_t kind, key; int16_t x, y; uint16_t reserved; } m5_event_t;
typedef struct { int16_t x, y; } m5_point_t;
typedef struct {
    int16_t year; uint8_t month, day, hour, minute, second, weekday; /* weekday 0 = Sunday */
    int16_t utc_offset_min; uint16_t tz_known;
} m5_datetime_t;
typedef struct { uint32_t size, kind; /* 1 file, 2 directory */ } m5_stat_t;

/* ---- host functions (module m5_v1). "(blocking)": the app is parked until done. ---- */
/* BEGIN GENERATED (crates/apprt/src/api.rs) */
/* ---- System ---- */
/* API minor version of the host (this document: 1). */
M5_IMPORT(api_version) int m5_api_version(void);
/* Write a line to the app log. level: 0 error, 1 warn, 2 info, 3 debug. Lines are cut at 256 bytes. */
M5_IMPORT(log) void m5_log(int level, const char *msg, size_t len);
/* Terminate the app with an error message (what a panic does). */
M5_IMPORT(abort) _Noreturn void m5_abort(const char *msg, size_t len);
/* Terminate the app with an exit code (0 = success). */
M5_IMPORT(exit) _Noreturn void m5_exit(int code);
/* Copy the launch argument string into out; returns its full length. */
M5_IMPORT(arg) int m5_arg(void *out, size_t cap);
/* Exit and ask the system to start another app (name or path) with an argument. Returns only on error. */
M5_IMPORT(launch) int m5_launch(const char *app, size_t app_len, const char *arg, size_t arg_len);
/* Monotonic milliseconds since boot. */
M5_IMPORT(now_ms) int64_t m5_now_ms(void);
/* Unix time in seconds, 0 while the clock is not set. */
M5_IMPORT(unix_time) int64_t m5_unix_time(void);
/* Fill a 12-byte DateTime with local time. Returns 1, or 0 while the clock is not set. */
M5_IMPORT(local_time) int m5_local_time(void *out);
/* Sleep. Other tasks run meanwhile; this is the way to idle. (blocking) */
M5_IMPORT(sleep_ms) void m5_sleep_ms(int ms);
/* Random 32 bits. */
M5_IMPORT(random) int m5_random(void);
/* Battery percent 0..100, plus 256 while charging; negative if unknown. */
M5_IMPORT(battery) int m5_battery(void);
/* Set the backlight to 0..100 percent. */
M5_IMPORT(backlight) int m5_backlight(int percent);
/* Run the vibration motor for ms (max 2000). */
M5_IMPORT(vibrate) int m5_vibrate(int ms);
/* Board capability bits: 1 keys, 2 speaker, 4 microphone, 8 full-duplex audio, 16 SD card, 32 battery gauge, 64 vibration, 128 real-time clock, 256 IMU, 512 touch screen, 1024 monochrome display (colours are thresholded to black/white), 2048 slow display (e-paper: frame() blocks 0.3-2 s). */
M5_IMPORT(caps) int m5_caps(void);
/* Board numbers. what: 0 PSRAM KiB, 1 max speaker rate Hz, 2 max microphone rate Hz, 3 screen corner radius px, 4 bitmask of keys present (1 A, 2 B, 4 C), 5 typical ms between frames (33 on LCDs, 300+ on e-paper). */
M5_IMPORT(info) int m5_info(int what);
/* Copy the board name (e.g. `core2-v13`) into out; returns its full length. */
M5_IMPORT(board) int m5_board(void *out, size_t cap);
/* ---- Display ---- */
/* Width of the app surface in pixels (320 on the Core2; differs per board). */
M5_IMPORT(width) int m5_width(void);
/* Height of the app surface in pixels (240 on the Core2; differs per board, less if a status bar is shown). */
M5_IMPORT(height) int m5_height(void);
/* Fill the whole surface. */
M5_IMPORT(clear) void m5_clear(int color);
/* Set one pixel. */
M5_IMPORT(pixel) void m5_pixel(int x, int y, int color);
/* Line from (x0,y0) to (x1,y1), `width` pixels thick (1..16). */
M5_IMPORT(line) void m5_line(int x0, int y0, int x1, int y1, int width, int color);
/* Rectangle outline. */
M5_IMPORT(rect) void m5_rect(int x, int y, int w, int h, int color);
/* Filled rectangle. */
M5_IMPORT(fill_rect) void m5_fill_rect(int x, int y, int w, int h, int color);
/* Rounded rectangle outline with corner radius r. */
M5_IMPORT(round_rect) void m5_round_rect(int x, int y, int w, int h, int r, int color);
/* Filled rounded rectangle. */
M5_IMPORT(fill_round_rect) void m5_fill_round_rect(int x, int y, int w, int h, int r, int color);
/* Circle outline around (cx,cy). */
M5_IMPORT(circle) void m5_circle(int cx, int cy, int r, int color);
/* Filled circle. */
M5_IMPORT(fill_circle) void m5_fill_circle(int cx, int cy, int r, int color);
/* Filled triangle. */
M5_IMPORT(fill_triangle) void m5_fill_triangle(int x0, int y0, int x1, int y1, int x2, int y2, int color);
/* Draw UTF-8 text with its top-left corner at (x,y); transparent background. font: 0 small, 1 medium, 2 large, 3 huge. Returns the width in pixels. */
M5_IMPORT(text) int m5_text(int x, int y, const char *s, size_t len, int font, int color);
/* Width in pixels the text would take. */
M5_IMPORT(text_width) int m5_text_width(const char *s, size_t len, int font);
/* Line height of a font in pixels. */
M5_IMPORT(font_height) int m5_font_height(int font);
/* Draw w*h RGB565 pixels (little-endian u16, row by row; len = w*h*2 bytes). key: -1, or a colour to skip (transparency). scale: 1..8 enlarges every pixel. */
M5_IMPORT(blit) int m5_blit(int x, int y, int w, int h, const void *pixels, size_t len, int key, int scale);
/* Show what was drawn and wait until the display can take the next frame (about 30 per second on LCDs, 0.3-2 s on e-paper). Returns ms since the previous frame. (blocking) */
M5_IMPORT(frame) int m5_frame(void);
/* ---- Input ---- */
/* Fetch the next queued input event into an 8-byte Event. Returns 1, or 0 if the queue is empty. */
M5_IMPORT(poll_event) int m5_poll_event(void *out);
/* Wait up to timeout_ms (negative = forever) for an input event. Returns 1, or 0 on timeout. (blocking) */
M5_IMPORT(wait_event) int m5_wait_event(int timeout_ms, void *out);
/* Current touch position into a 4-byte Point. Returns 1 while the screen is touched, else 0 (always 0 without a touch screen). */
M5_IMPORT(touch) int m5_touch(void *out);
/* Bitmask of keys held now: 1 = A, 2 = B, 4 = C (boards without keys always return 0). */
M5_IMPORT(keys) int m5_keys(void);
/* ---- Audio ---- */
/* Queue a beep: freq_hz 20..20000, ms up to 10000, volume 0..100. Does not wait. */
M5_IMPORT(tone) int m5_tone(int freq_hz, int ms, int volume);
/* Queue PCM (16-bit little-endian mono; len in bytes) at rate_hz 8000..48000. Returns when queued, not when played. (blocking) */
M5_IMPORT(play_pcm) int m5_play_pcm(const void *samples, size_t len, int rate_hz, int volume);
/* Queue a WAV image (PCM 16-bit, mono or stereo) held in memory. (blocking) */
M5_IMPORT(play_wav) int m5_play_wav(const void *data, size_t len, int volume);
/* Start playing a WAV file. (blocking) */
M5_IMPORT(play_file) int m5_play_file(const char *path, size_t len, int volume);
/* Wait until playback finished or timeout_ms passed (negative = forever). Returns 1 if idle, 0 on timeout. (blocking) */
M5_IMPORT(audio_wait) int m5_audio_wait(int timeout_ms);
/* Stop playback and drop queued audio. */
M5_IMPORT(audio_stop) int m5_audio_stop(void);
/* Record the microphone into out (16-bit LE mono at rate_hz) until cap bytes or max_ms. Returns bytes recorded. (blocking) */
M5_IMPORT(record) int m5_record(void *out, size_t cap, int rate_hz, int max_ms);
/* Record max_ms of microphone audio into a WAV file. Returns milliseconds recorded. (blocking) */
M5_IMPORT(record_file) int m5_record_file(const char *path, size_t len, int rate_hz, int max_ms);
/* ---- Files ---- */
/* Open a file below the app's directory. flags: 1 read, 2 write, 4 create, 8 truncate, 16 append. Returns a handle (> 0). (blocking) */
M5_IMPORT(fs_open) int m5_fs_open(const char *path, size_t len, int flags);
/* Read up to cap bytes. Returns the count, 0 at end of file. (blocking) */
M5_IMPORT(fs_read) int m5_fs_read(int file, void *out, size_t cap);
/* Write bytes. Returns the count written. (blocking) */
M5_IMPORT(fs_write) int m5_fs_write(int file, const void *data, size_t len);
/* Move the file position. whence: 0 start, 1 current, 2 end. Returns the new position. (blocking) */
M5_IMPORT(fs_seek) int64_t m5_fs_seek(int file, int64_t offset, int whence);
/* Close a file handle. (blocking) */
M5_IMPORT(fs_close) int m5_fs_close(int file);
/* Delete a file or an empty directory. (blocking) */
M5_IMPORT(fs_remove) int m5_fs_remove(const char *path, size_t len);
/* Create a directory (parents included). (blocking) */
M5_IMPORT(fs_mkdir) int m5_fs_mkdir(const char *path, size_t len);
/* Rename or move a file. (blocking) */
M5_IMPORT(fs_rename) int m5_fs_rename(const char *from, size_t from_len, const char *to, size_t to_len);
/* Fill an 8-byte Stat { size: u32, kind: u32 (1 file, 2 directory) }. (blocking) */
M5_IMPORT(fs_stat) int m5_fs_stat(const char *path, size_t len, void *out);
/* List a directory as names separated by '\n' (directories end with '/'). Returns the full length; the text is cut at cap. (blocking) */
M5_IMPORT(fs_list) int m5_fs_list(const char *path, size_t len, void *out, size_t cap);
/* ---- Settings ---- */
/* Read a per-app setting. Returns the full value length (the copy is cut at cap) or NOT_FOUND. (blocking) */
M5_IMPORT(kv_get) int m5_kv_get(const char *key, size_t key_len, void *out, size_t cap);
/* Store a per-app setting (key up to 64 bytes, value up to 1024). Survives restarts. (blocking) */
M5_IMPORT(kv_set) int m5_kv_set(const char *key, size_t key_len, const void *val, size_t val_len);
/* Delete a setting. (blocking) */
M5_IMPORT(kv_remove) int m5_kv_remove(const char *key, size_t key_len);
/* ---- HTTP ---- */
/* Send a request and wait for the response head. method: 0 GET, 1 POST, 2 PUT, 3 DELETE, 4 HEAD, 5 PATCH. headers: 'Name: value' lines separated by '\n' (may be empty). timeout_ms <= 0 means the default. Returns a response handle (> 0). (blocking) */
M5_IMPORT(http_request) int m5_http_request(int method, const char *url, size_t url_len, const char *headers, size_t headers_len, const void *body, size_t body_len, int timeout_ms);
/* HTTP status code of a response. */
M5_IMPORT(http_status) int m5_http_status(int resp);
/* Copy a response header value (name is case-insensitive). Returns its full length or NOT_FOUND. */
M5_IMPORT(http_header) int m5_http_header(int resp, const char *name, size_t name_len, void *out, size_t cap);
/* Read the next part of the response body. Returns the count, 0 at the end. (blocking) */
M5_IMPORT(http_read) int m5_http_read(int resp, void *out, size_t cap);
/* Close a response handle. (blocking) */
M5_IMPORT(http_close) int m5_http_close(int resp);
/* ---- JSON ---- */
/* Extract one value from JSON text by path such as `main.temp` or `list[0].name`. Strings are unescaped, numbers/booleans copied as text, objects/arrays copied raw. Returns the full length (the copy is cut at cap) or NOT_FOUND / INVAL. */
M5_IMPORT(json_get) int m5_json_get(const char *json, size_t json_len, const char *path, size_t path_len, void *out, size_t cap);
/* END GENERATED */

/* ---- libc-free helpers ---- */
/* The compiler may emit calls to these even in freestanding code, so they are real symbols. */
void *memcpy(void *dst, const void *src, size_t n) {
    unsigned char *d = dst; const unsigned char *s = src;
    while (n--) *d++ = *s++;
    return dst;
}
void *memmove(void *dst, const void *src, size_t n) {
    unsigned char *d = dst; const unsigned char *s = src;
    if (d < s) { while (n--) *d++ = *s++; } else { while (n--) d[n] = s[n]; }
    return dst;
}
void *memset(void *dst, int c, size_t n) {
    unsigned char *d = dst;
    while (n--) *d++ = (unsigned char)c;
    return dst;
}
int memcmp(const void *a, const void *b, size_t n) {
    const unsigned char *x = a, *y = b;
    for (; n--; x++, y++) if (*x != *y) return *x - *y;
    return 0;
}
size_t strlen(const char *s) {
    size_t n = 0;
    while (s[n]) n++;
    return n;
}
static inline int m5_streq(const char *a, const char *b) {
    while (*a && *a == *b) { a++; b++; }
    return *a == *b;
}

/* Minimal vsnprintf: %d %i %u %x %X %c %s %%, flags '0' and '-', width, length l/ll.
 * No floating point: see m5_fixed(). Always NUL-terminates; returns the length written. */
static inline int m5_vsnprintf(char *buf, size_t cap, const char *fmt, va_list ap) {
    size_t n = 0;
#define M5_PUT_(ch) do { if (n + 1 < cap) buf[n++] = (char)(ch); } while (0)
    for (; *fmt; fmt++) {
        if (*fmt != '%') { M5_PUT_(*fmt); continue; }
        fmt++;
        int left = 0, zero = 0, width = 0, lng = 0;
        for (;; fmt++) {
            if (*fmt == '-') left = 1; else if (*fmt == '0') zero = 1; else break;
        }
        while (*fmt >= '0' && *fmt <= '9') width = width * 10 + (*fmt++ - '0');
        while (*fmt == 'l') { lng++; fmt++; }
        char tmp[24]; int len = 0, neg = 0; const char *s = tmp;
        switch (*fmt) {
        case 'd': case 'i': case 'u': case 'x': case 'X': {
            unsigned long long v;
            if (*fmt == 'd' || *fmt == 'i') {
                long long sv = lng >= 2 ? va_arg(ap, long long) : lng ? va_arg(ap, long) : va_arg(ap, int);
                neg = sv < 0;
                v = neg ? 0ULL - (unsigned long long)sv : (unsigned long long)sv;
            } else {
                v = lng >= 2 ? va_arg(ap, unsigned long long) : lng ? va_arg(ap, unsigned long) : va_arg(ap, unsigned);
            }
            unsigned base = (*fmt == 'x' || *fmt == 'X') ? 16 : 10;
            const char *digits = *fmt == 'X' ? "0123456789ABCDEF" : "0123456789abcdef";
            char rev[24]; int k = 0;
            do { rev[k++] = digits[v % base]; v /= base; } while (v);
            while (k) tmp[len++] = rev[--k];
            break;
        }
        case 'c': tmp[0] = (char)va_arg(ap, int); len = 1; break;
        case 's': s = va_arg(ap, const char *); if (!s) s = "(null)"; len = (int)strlen(s); break;
        case '%': tmp[0] = '%'; len = 1; break;
        case 0: fmt--; continue;
        default: tmp[0] = '%'; tmp[1] = *fmt; len = 2; break;
        }
        int pad = width - len - neg;
        if (!left && !zero) while (pad-- > 0) M5_PUT_(' ');
        if (neg) M5_PUT_('-');
        if (!left && zero) while (pad-- > 0) M5_PUT_('0');
        for (int i = 0; i < len; i++) M5_PUT_(s[i]);
        if (left) while (pad-- > 0) M5_PUT_(' ');
    }
#undef M5_PUT_
    if (cap) buf[n < cap ? n : cap - 1] = 0;
    return (int)n;
}
__attribute__((format(printf, 3, 4)))
static inline int m5_snprintf(char *buf, size_t cap, const char *fmt, ...) {
    va_list ap; va_start(ap, fmt);
    int n = m5_vsnprintf(buf, cap, fmt, ap);
    va_end(ap);
    return n;
}
/* Formats value / 10^decimals, e.g. m5_fixed(buf, n, -35, 1) gives "-3.5". Returns the length. */
static inline int m5_fixed(char *buf, size_t cap, int value, int decimals) {
    int scale = 1;
    for (int i = 0; i < decimals; i++) scale *= 10;
    unsigned a = value < 0 ? 0u - (unsigned)value : (unsigned)value;
    if (decimals <= 0) return m5_snprintf(buf, cap, "%d", value);
    char frac[12];
    m5_snprintf(frac, sizeof frac, "%u", a % (unsigned)scale + (unsigned)scale); /* "1ddd" */
    return m5_snprintf(buf, cap, "%s%u.%s", value < 0 ? "-" : "", a / (unsigned)scale, frac + 1);
}

/* printf to the app log (info level); lines are cut at 160 bytes. */
__attribute__((format(printf, 1, 2)))
static inline void m5_logf(const char *fmt, ...) {
    char line[160];
    va_list ap; va_start(ap, fmt);
    int n = m5_vsnprintf(line, sizeof line, fmt, ap);
    va_end(ap);
    m5_log(2, line, (size_t)n);
}
/* Draw a NUL-terminated string; returns its width. */
static inline int m5_print(int x, int y, const char *s, int font, int color) {
    return m5_text(x, y, s, strlen(s), font, color);
}
/* Draw a NUL-terminated string centred on cx. */
static inline int m5_print_centered(int cx, int y, const char *s, int font, int color) {
    size_t n = strlen(s);
    return m5_text(cx - m5_text_width(s, n, font) / 2, y, s, n, font, color);
}
/* printf at a screen position. */
__attribute__((format(printf, 5, 6)))
static inline int m5_printf(int x, int y, int font, int color, const char *fmt, ...) {
    char line[128];
    va_list ap; va_start(ap, fmt);
    int n = m5_vsnprintf(line, sizeof line, fmt, ap);
    va_end(ap);
    return m5_text(x, y, line, (size_t)n, font, color);
}
/* Stop the app with a message. */
static inline _Noreturn void m5_panic(const char *msg) { m5_abort(msg, strlen(msg)); }
#define M5_STR2_(x) #x
#define M5_STR_(x) M5_STR2_(x)
#define M5_ASSERT(cond) ((cond) ? (void)0 : m5_panic("assertion failed: " #cond " (line " M5_STR_(__LINE__) ")"))

/* sin(deg) * 1024 and cos(deg) * 1024 for any integer angle in degrees. */
static inline int m5_isin(int deg) {
    static const uint16_t q[17] = {0, 100, 200, 297, 392, 483, 569, 650, 724, 792, 851, 903, 946, 980, 1004, 1019, 1024};
    int d = deg % 360, sign = 1;
    if (d < 0) d += 360;
    if (d >= 180) { d -= 180; sign = -1; }
    if (d > 90) d = 180 - d;
    int pos = d * 16, i = pos / 90, frac = pos % 90;
    int a = q[i], b = q[i < 16 ? i + 1 : 16];
    return sign * (a + (b - a) * frac / 90);
}
static inline int m5_icos(int deg) { return m5_isin(deg + 90); }
/* Random number in 0..n-1. */
static inline uint32_t m5_random_below(uint32_t n) {
    return n ? (uint32_t)(((uint64_t)(uint32_t)m5_random() * n) >> 32) : 0;
}

#endif /* M5APP_H */
