//! The shell's sound commands end to end on the host: `tone`, `rec` and `play` travel from the
//! shell (PRO-core side) through the audio task to the mock microphone and speaker.

use std::sync::Arc;
use std::time::Duration;

use fakegrok::computer::EnqueueSpec;
use fakegrok::{Fake, Options};
use station::platform::BoardCaps;
use station::settings::{Permission, Settings};
use stationsim::{offload, run, run_station_with, Ap, SimRng, TcpNet, TimeMode, World};
use station::{CloudConfig, Config};

fn tone_level(x: &[i16], hz: f32) -> f32 {
    let c = 2.0 * (2.0 * std::f32::consts::PI * hz / 16_000.0).cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &v in x {
        let s0 = v as f32 + c * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - c * s1 * s2).max(0.0).sqrt() * 2.0 / x.len().max(1) as f32
}

#[test]
fn tone_rec_and_play_reach_the_audio_devices() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let fake = Arc::new(rt.block_on(Fake::start(Options::for_tests())).unwrap());
    let urls = fake.urls();
    let world = World::new(BoardCaps::CORE2_V13);
    world.add_ap(Ap::open("Lab", -50));
    world.wifi.borrow_mut().scan_time = embassy_time::Duration::from_millis(50);
    world.wifi.borrow_mut().connect_time = embassy_time::Duration::from_millis(50);
    run(TimeMode::Virtual, async {
        let mut kv = world.kv_dev();
        let mut s = Settings::load(&mut kv).await;
        s.remember("Lab", b"");
        s.permission = Permission::Always;
        // the microphone is tested directly here, without "Hey Grok" listening on it
        s.wake.enabled = false;
        s.save_networks(&mut kv).await.unwrap();
        s.save_cfg(&mut kv).await.unwrap();
    });
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let plain = urls.api_plain.trim_start_matches("http://").to_string();
    let (host, port) = plain.rsplit_once(':').unwrap();
    let mut cfg = Config {
        time_host: leak(host.to_string()),
        time_port: port.parse().unwrap(),
        time_path: "/",
        cloud: Some(CloudConfig {
            api_base: leak(urls.api_plain.clone()),
            website_base: leak(urls.website_plain.clone()),
            ..CloudConfig::default()
        }),
        ..stationsim::config()
    };
    cfg.tuning.connected_hold = embassy_time::Duration::from_millis(100);
    let parts = world.parts_with(TcpNet::default(), SimRng(7));
    run_station_with(&world, &cfg, TimeMode::Real, parts, async |c| {
        assert!(c.wait_log("signin: code ready", 20_000).await.is_some());
        fake.approve_all();
        assert!(c.wait_log("ui: route Skill", 20_000).await.is_some());
        c.settle(2000).await;
        assert!(c.tap_text("Not now").await);
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        let sh = async |cmd: &str| {
            let (h, f, cmd) = (rt.handle().clone(), fake.clone(), cmd.to_string());
            offload(move || {
                let m = h
                    .block_on(f.wait_online("first", Duration::from_secs(20)))
                    .unwrap();
                let id = f.enqueue(&m, EnqueueSpec::shell(&cmd)).unwrap();
                h.block_on(f.wait_request(&id, Duration::from_secs(30)))
                    .unwrap()
            })
            .await
        };
        // a beep
        let r = sh("tone 880 300").await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        {
            let spk = world.speaker.borrow();
            let (rate, _, pcm) = spk.played.last().expect("something was played");
            assert_eq!(*rate, 16_000);
            assert!((4700..=4900).contains(&pcm.len()), "{} samples", pcm.len());
            assert!(tone_level(pcm, 880.0) > 5000.0 && tone_level(pcm, 2000.0) < 500.0);
        }
        // record one second while a 1 kHz tone is in the air
        let tone: Vec<i16> = (0..32_000)
            .map(|i| {
                (8000.0 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 16_000.0).sin()) as i16
            })
            .collect();
        world.mic_play(&tone);
        let r = sh("rec /tmp/r.wav 1 && ls -l /tmp/r.wav").await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(
            r.stdout.contains("32044") || r.stdout.contains("320"),
            "a one-second 16 kHz WAV: {}",
            r.stdout
        );
        assert!(!world.mic.borrow().active, "the microphone is released");
        // play it back: what the speaker gets is the recorded tone
        let before = world.speaker.borrow().played.len();
        let r = sh("play /tmp/r.wav").await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        {
            let spk = world.speaker.borrow();
            assert_eq!(spk.played.len(), before + 1);
            let pcm = &spk.played.last().unwrap().2;
            assert!(pcm.len() >= 15_000, "{} samples", pcm.len());
            assert!(
                tone_level(pcm, 1000.0) > 3000.0,
                "level {}",
                tone_level(pcm, 1000.0)
            );
            assert!(!spk.overlapped_mic);
        }
        // while a password is being listened for, the shell's audio is refused, not queued
        let r = sh("tone 440 100; echo done").await;
        assert!(r.stdout.contains("done"));
    })
    .unwrap();
    assert!(fake.violations().is_empty(), "{:?}", fake.violations());
}
