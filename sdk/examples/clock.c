/* Digital clock with date and battery, in C. Lays itself out from the screen size and updates
 * once a second (once a minute on slow e-paper displays). */
//@ mem=16k stack=4k
#include "m5app.h"

M5_APP("clock-c");
M5_MANIFEST("fullscreen=1");

static const char *const DAYS[] = {"Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"};
static const char *const MONTHS[] = {"Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"};

void app_main(void) {
    int caps = m5_caps();
    int slow = caps & M5_CAP_SLOW, mono = caps & M5_CAP_MONO;
    int bg = mono ? M5_WHITE : M5_BLACK, fg = mono ? M5_BLACK : M5_WHITE;
    int accent = mono ? M5_BLACK : M5_CYAN;
    for (;;) {
        int w = m5_width(), h = m5_height();
        char buf[48];
        m5_datetime_t t;
        m5_clear(bg);
        if (m5_local_time(&t)) {
            if (slow || w < 240)
                m5_snprintf(buf, sizeof buf, "%02d:%02d", t.hour, t.minute);
            else
                m5_snprintf(buf, sizeof buf, "%02d:%02d:%02d", t.hour, t.minute, t.second);
            m5_print_centered(w / 2, h / 2 - 34, buf, M5_FONT_HUGE, accent);
            m5_print_centered(w / 2, h / 2 + 18, DAYS[t.weekday % 7], M5_FONT_LARGE, fg);
            m5_snprintf(buf, sizeof buf, "%d %s %d", t.day, MONTHS[(t.month + 11) % 12], t.year);
            m5_print_centered(w / 2, h / 2 + 44, buf, M5_FONT_MEDIUM, fg);
        } else {
            m5_print_centered(w / 2, h / 2 - 10, "clock not set", M5_FONT_MEDIUM, fg);
            t.second = 0;
        }
        int batt = m5_battery();
        if (batt >= 0) {
            m5_snprintf(buf, sizeof buf, "%d%%%s", batt & 0xff, batt & 0x100 ? " +" : "");
            m5_print(w - 6 - m5_text_width(buf, strlen(buf), M5_FONT_SMALL), 4, buf, M5_FONT_SMALL, fg);
        }
        m5_frame();
        m5_sleep_ms(slow ? (60 - t.second) * 1000 : 1000 - (int)(m5_now_ms() % 1000));
    }
}
