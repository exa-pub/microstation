//! The first boot on every touch screen class: the password page's code reads off each
//! screen, the sound sets the WiFi up, and home offers the keys' work on its dock.
use stationsim::{run_station, touch_board, Ap, TimeMode, World, TOUCH_SCREENS};

const SSID: &str = "M5EMU";
const PASSWORD: &str = "m5emu-wifi";

#[test]
fn setup_by_sound_on_every_touch_screen() {
    for &(w, h, r) in TOUCH_SCREENS {
        let world = World::new(touch_board(w, h, r));
        world.add_ap(Ap::new(SSID, PASSWORD, -40));
        let shots = std::env::var_os("SCREENS_SHOTS_DIR").map(std::path::PathBuf::from);
        let save = |c: &stationsim::Ctl<'_>, name: &str| {
            if let Some(dir) = &shots {
                std::fs::create_dir_all(dir).unwrap();
                let path = dir.join(format!("{w}x{h}-{name}.png"));
                c.glass().save_png(&path).unwrap();
            }
        };
        run_station(&world, &stationsim::config(), TimeMode::Virtual, async |c| {
            assert!(c.wait_text(SSID, 8000).await, "{w}x{h}: the list");
            assert!(c.tap_text(SSID).await);
            assert!(c.wait_text("Listening…", 3000).await, "{w}x{h}: sonic");
            c.settle(1000).await;
            save(c, "sonic");
            let url = c.read_qr().unwrap_or_else(|| panic!("{w}x{h}: the code reads"));
            let ms = c.play_password(&url, PASSWORD, 300);
            c.sleep(ms as u64).await;
            assert!(
                c.wait_log("ui: route Home", 15_000).await.is_some(),
                "{w}x{h}: online after the password"
            );
            c.settle(2000).await;
            save(c, "home");
            assert!(c.sees("Chats") && c.sees("Bot"), "{w}x{h}: the dock");
        })
        .unwrap();
    }
}
