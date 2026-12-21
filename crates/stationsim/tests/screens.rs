//! The first boot on every touch screen class, on a compact screen by its keys and on a round
//! one by touch: the password page's code reads off each screen, the sound sets the WiFi up,
//! and home offers its items.
use station::platform::KeyClass;
use stationsim::{
    compact_board, round_board, run_station, touch_board, Ap, TimeMode, World, TOUCH_SCREENS,
};
use uimodel::Key;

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
        run_station(
            &world,
            &stationsim::config(),
            TimeMode::Virtual,
            async |c| {
                assert!(c.wait_text(SSID, 8000).await, "{w}x{h}: the list");
                assert!(c.tap_text(SSID).await);
                assert!(c.wait_text("Listening…", 3000).await, "{w}x{h}: sonic");
                c.settle(1000).await;
                save(c, "sonic");
                let url = c
                    .read_qr()
                    .unwrap_or_else(|| panic!("{w}x{h}: the code reads"));
                let ms = c.play_password(&url, PASSWORD, 300);
                c.sleep(ms as u64).await;
                assert!(
                    c.wait_log("ui: route Home", 15_000).await.is_some(),
                    "{w}x{h}: online after the password"
                );
                c.settle(2000).await;
                save(c, "home");
                assert!(c.sees("Chats") && c.sees("Bot"), "{w}x{h}: the dock");
            },
        )
        .unwrap();
    }
}

/// Save a picture of the glass under `$SCREENS_SHOTS_DIR`, if it is set.
fn save(c: &stationsim::Ctl<'_>, name: &str) {
    if let Some(dir) = std::env::var_os("SCREENS_SHOTS_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        c.glass()
            .save_png(&dir.join(format!("{name}.png")))
            .unwrap();
    }
}

#[test]
fn setup_by_sound_on_a_compact_screen_by_its_keys() {
    // a T-Display-like 240x135 with two keys: A next, B select
    let world = World::new(compact_board(240, 135, KeyClass::Two));
    world.add_ap(Ap::new(SSID, PASSWORD, -40));
    run_station(
        &world,
        &stationsim::config(),
        TimeMode::Virtual,
        async |c| {
            assert!(c.wait_text("Continue", 8000).await, "the keys' card");
            c.single(Key::B).await;
            assert!(c.wait_text(SSID, 8000).await, "the list");
            c.single(Key::B).await;
            assert!(c.wait_text("Listening…", 3000).await, "sonic");
            c.settle(1000).await;
            save(c, "compact-sonic");
            let url = c.read_qr().expect("the code reads");
            let ms = c.play_password(&url, PASSWORD, 300);
            c.sleep(ms as u64).await;
            assert!(
                c.wait_log("ui: route Home", 15_000).await.is_some(),
                "online"
            );
            c.settle(2000).await;
            save(c, "compact-home");
            assert!(c.sees("Chats") && c.sees("Grok"), "home's items");
        },
    )
    .unwrap();
}

#[test]
fn setup_by_sound_on_a_round_screen_by_touch() {
    let world = World::new(round_board(360, true, KeyClass::None));
    world.add_ap(Ap::new(SSID, PASSWORD, -40));
    run_station(
        &world,
        &stationsim::config(),
        TimeMode::Virtual,
        async |c| {
            assert!(c.wait_text(SSID, 8000).await, "the list");
            assert!(c.tap_text(SSID).await);
            assert!(c.wait_text("Listening…", 3000).await, "sonic");
            c.settle(1000).await;
            save(c, "round-sonic");
            let url = c.read_qr().expect("the code reads");
            let ms = c.play_password(&url, PASSWORD, 300);
            c.sleep(ms as u64).await;
            assert!(
                c.wait_log("ui: route Home", 15_000).await.is_some(),
                "online"
            );
            c.settle(2000).await;
            save(c, "round-home");
            // the first of home's buttons on the lower arc: Chats
            c.tap(105, 306).await;
            assert!(c.wait_text("Chats", 3000).await, "the chats by a tap");
        },
    )
    .unwrap();
}
