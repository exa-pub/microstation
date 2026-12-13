//! Weather widget: HTTP GET of a JSON forecast, values picked with `json::get`, text rendering.
//! Start it with an argument "lat,lon,Place" to change the location.
#![no_std]
#![no_main]
use m5app::prelude::*;

// Big buffers live in statics: the stack is only a few KiB.
static mut BODY: [u8; 2048] = [0; 2048];

fn describe(code: i32) -> &'static str {
    match code {
        0 => "clear sky",
        1..=3 => "partly cloudy",
        45 | 48 => "fog",
        51..=67 => "rain",
        71..=77 => "snow",
        80..=82 => "showers",
        95..=99 => "thunderstorm",
        _ => "unknown",
    }
}

fn show(place: &str, big: &str, line1: &str, line2: &str) {
    let (w, h) = gfx::size();
    let mono = sys::caps().mono;
    let (bg, fg, hi) = if mono { (WHITE, BLACK, BLACK) } else { (rgb(0, 24, 48), WHITE, YELLOW) };
    gfx::clear(bg);
    gfx::text_centered(w / 2, h / 12, place, Font::Large, fg);
    gfx::text_centered(w / 2, h / 2 - 28, big, Font::Huge, hi);
    gfx::text_centered(w / 2, h * 3 / 4, line1, Font::Medium, fg);
    gfx::text_centered(w / 2, h * 3 / 4 + 20, line2, Font::Small, fg);
    gfx::frame();
}

fn main() {
    let mut arg_buf = [0u8; 64];
    let arg = sys::arg(&mut arg_buf);
    let mut parts = arg.splitn(3, ',');
    let (lat, lon, place) = match (parts.next(), parts.next(), parts.next()) {
        (Some(a), Some(b), Some(c)) => (a, b, c),
        _ => ("52.52", "13.41", "Berlin"),
    };
    let url = sfmt!(
        200,
        "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&current=temperature_2m,wind_speed_10m,weather_code",
        lat,
        lon
    );
    loop {
        show(place, "...", "loading", "");
        let body = unsafe { &mut *core::ptr::addr_of_mut!(BODY) };
        let pause_s = match http::get(&url, body) {
            Ok(json) => {
                let mut t = [0u8; 16];
                let mut wind = [0u8; 16];
                let temp = json::get(json, "current.temperature_2m", &mut t).unwrap_or("?");
                let wind = json::get(json, "current.wind_speed_10m", &mut wind).unwrap_or("?");
                let code = json::get_i32(json, "current.weather_code").unwrap_or(-1);
                let now = time::local().unwrap_or_default();
                show(
                    place,
                    &sfmt!(24, "{}\u{b0}C", temp),
                    &sfmt!(48, "{}, wind {} km/h", describe(code), wind),
                    &sfmt!(32, "updated {:02}:{:02}", now.hour, now.minute),
                );
                600
            }
            Err(e) => {
                log!("weather: request failed: {}", e);
                show(place, "--", "no data", &sfmt!(32, "error {}", e));
                30
            }
        };
        // Wake early on a tap or key press to refresh.
        input::wait(pause_s * 1000);
    }
}
m5app::app!(main, name = "weather");
