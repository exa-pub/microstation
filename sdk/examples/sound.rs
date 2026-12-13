//! Sound toy: a one-octave touch piano. Keys A/B/C play notes too; a short PCM chirp is
//! synthesised at start to show sample playback.
#![no_std]
#![no_main]
use m5app::prelude::*;

const NOTES: [(u32, &str); 8] = [
    (262, "C"), (294, "D"), (330, "E"), (349, "F"), (392, "G"), (440, "A"), (494, "B"), (523, "C"),
];

fn draw(w: i32, h: i32, pressed: Option<usize>) {
    let kw = w / NOTES.len() as i32;
    gfx::clear(BLACK);
    gfx::text_centered(w / 2, 6, "piano", Font::Medium, GRAY);
    for (i, (_, name)) in NOTES.iter().enumerate() {
        let x = i as i32 * kw;
        let c = if pressed == Some(i) { ORANGE } else { WHITE };
        gfx::fill_round_rect(x + 2, 30, kw - 4, h - 34, 6, c);
        gfx::text_centered(x + kw / 2, h - 30, name, Font::Medium, BLACK);
    }
}

fn play(i: usize) {
    audio::stop();
    audio::tone(NOTES[i].0, 250, 60);
}

fn main() {
    let (w, h) = gfx::size();
    let caps = sys::caps();
    if caps.speaker {
        // Rising chirp: 0.1 s of 16 kHz samples.
        let mut pcm: Vec<i16> = Vec::with_capacity(1600);
        let mut phase = 0i32;
        for i in 0..1600 {
            phase += 8 + i / 40;
            pcm.push((math::isin(phase) * 12) as i16);
        }
        if let Err(e) = audio::play_pcm(&pcm, 16000, 50) {
            log!("sound: play_pcm failed: {}", e);
        }
    }
    let mut pressed = None;
    let mut dirty = true;
    loop {
        // Redraw only when something changed, then sleep until the next input.
        if dirty {
            draw(w, h, pressed);
            gfx::frame();
            dirty = false;
        }
        let key = match input::wait(-1) {
            Some(Event::TouchDown { x, y }) | Some(Event::TouchMove { x, y }) if y >= 30 => {
                Some((x * NOTES.len() as i32 / w).clamp(0, 7) as usize)
            }
            Some(Event::KeyDown(Key::A)) => Some(0),
            Some(Event::KeyDown(Key::B)) => Some(2),
            Some(Event::KeyDown(Key::C)) => Some(4),
            Some(Event::TouchUp { .. }) | Some(Event::KeyUp(_)) => None,
            _ => continue,
        };
        if key != pressed {
            if let Some(i) = key {
                play(i);
            }
            pressed = key;
            dirty = true;
        }
    }
}
m5app::app!(main, name = "sound");
