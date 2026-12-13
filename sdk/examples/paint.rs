//! Touch paint: pick a colour in the top bar, draw with a finger, "CLR" (or key A) clears.
#![no_std]
#![no_main]
use m5app::prelude::*;

const COLORS: [Color; 6] = [WHITE, RED, GREEN, BLUE, YELLOW, MAGENTA];

struct Ui {
    w: i32,
    bar: i32,
    cell: i32,
    color: Color,
}

impl Ui {
    fn draw_bar(&self) {
        gfx::fill_rect(0, 0, self.w, self.bar, DARK_GRAY);
        for (i, &c) in COLORS.iter().enumerate() {
            let x = i as i32 * self.cell;
            gfx::fill_round_rect(x + 3, 3, self.cell - 6, self.bar - 6, 5, c);
            if c == self.color {
                gfx::round_rect(x + 1, 1, self.cell - 2, self.bar - 2, 6, WHITE);
            }
        }
        let x = COLORS.len() as i32 * self.cell;
        gfx::text_centered(x + (self.w - x) / 2, (self.bar - 15) / 2, "CLR", Font::Medium, WHITE);
    }

    fn clear(&self) {
        gfx::clear(BLACK);
        self.draw_bar();
    }
}

fn main() {
    let (w, h) = gfx::size();
    if !sys::caps().touch {
        gfx::clear(BLACK);
        gfx::text_centered(w / 2, h / 2 - 8, "paint needs a touch screen", Font::Small, WHITE);
        gfx::frame();
        input::wait(10_000);
        return;
    }
    let mut ui = Ui { w, bar: (h / 8).max(24), cell: w / (COLORS.len() as i32 + 1), color: WHITE };
    ui.clear();
    let mut last: Option<(i32, i32)> = None;
    loop {
        while let Some(ev) = input::poll() {
            match ev {
                Event::TouchDown { x, y } if y < ui.bar => {
                    match COLORS.get((x / ui.cell) as usize) {
                        Some(&c) => {
                            ui.color = c;
                            ui.draw_bar();
                        }
                        None => ui.clear(),
                    }
                    last = None;
                }
                Event::TouchDown { x, y } | Event::TouchMove { x, y } => {
                    if y >= ui.bar + 2 {
                        let (px, py) = last.unwrap_or((x, y));
                        gfx::thick_line(px, py, x, y, 4, ui.color);
                        gfx::fill_circle(x, y, 2, ui.color);
                        last = Some((x, y));
                    }
                }
                Event::TouchUp { .. } => last = None,
                Event::KeyDown(Key::A) => ui.clear(),
                _ => {}
            }
        }
        gfx::frame();
    }
}
m5app::app!(main, name = "paint");
