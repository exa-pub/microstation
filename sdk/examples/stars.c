/* Starfield animation in C: stars fly out of the centre; a tap or key press bursts new ones. */
#include "m5app.h"

M5_APP("stars");
M5_MANIFEST("fullscreen=1");

#define N 64
static struct { int x, y, z; } stars[N];

static void spawn(int i, int z) {
    stars[i].x = (int)m5_random_below(2000) - 1000;
    stars[i].y = (int)m5_random_below(2000) - 1000;
    stars[i].z = z;
}

void app_main(void) {
    int w = m5_width(), h = m5_height();
    int mono = m5_caps() & M5_CAP_MONO;
    for (int i = 0; i < N; i++) spawn(i, 1 + (int)m5_random_below(255));
    for (;;) {
        m5_event_t ev;
        while (m5_poll_event(&ev))
            if (ev.kind == M5_EV_TOUCH_DOWN || ev.kind == M5_EV_KEY_DOWN)
                for (int i = 0; i < N / 2; i++) spawn(i, 255);
        m5_clear(M5_BLACK);
        for (int i = 0; i < N; i++) {
            stars[i].z -= 5;
            if (stars[i].z <= 0) spawn(i, 255);
            int px = stars[i].x * 80 / stars[i].z + w / 2;
            int py = stars[i].y * 80 / stars[i].z + h / 2;
            if (px < 0 || px >= w || py < 0 || py >= h) { spawn(i, 255); continue; }
            int c = 255 - stars[i].z;
            int size = c > 170 ? 3 : c > 85 ? 2 : 1;
            m5_fill_rect(px, py, size, size, mono ? M5_WHITE : M5_RGB(c, c, c));
        }
        m5_frame();
    }
}
