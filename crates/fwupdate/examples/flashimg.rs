//! Builds flash images for checking the bootloader model against the real second-stage
//! bootloader in an emulator (or on a board), together with what the model predicts.
//!
//! ```text
//! cargo run --features sim --example flashimg -- FACTORY.bin SECOND_APP.bin OUT_DIR
//! ```
//!
//! `FACTORY.bin`: a merged 16 MB image (bootloader, partition table, a probe firmware in
//! `ota_0`, blank otadata). `SECOND_APP.bin`: another probe application image, for `ota_1`.
//! For each scenario `OUT_DIR/NAME.bin` is the flash to boot and `OUT_DIR/expected.txt` has a
//! line `NAME SLOT OTADATA0 OTADATA1`: the slot the model's bootloader starts and the two
//! otadata entries (hex) after bootloader + `boot_check` + `Updater::open` (+ `confirm` when
//! on trial), which is what the probe firmware does before it idles.

use std::fmt::Write as _;

use embedded_storage::nor_flash::ReadNorFlash;
use fwupdate::crc::otadata_crc;
use fwupdate::otadata::{self, TrialParams};
use fwupdate::partition::SECTOR;
use fwupdate::sim::{self, SimFlash, SimStore, block_on};
use fwupdate::{
    BoardId, BootReport, Config, Identity, Layout, RejectReason, Slot, Updater, Version, boot_check,
};

const CHIP: u16 = fwupdate::image::CHIP_ESP32;

fn entry(seq: u32, state: u32, crc: Option<u32>) -> [u8; 32] {
    let mut b = [0xFFu8; 32];
    b[..4].copy_from_slice(&seq.to_le_bytes());
    b[24..28].copy_from_slice(&state.to_le_bytes());
    b[28..].copy_from_slice(&crc.unwrap_or(otadata_crc(seq)).to_le_bytes());
    b
}

fn hex(b: &[u8]) -> String {
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

type Prepare = Box<dyn Fn(&mut SimFlash, &Layout)>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [factory, second, out] = args.as_slice() else {
        eprintln!("usage: flashimg FACTORY.bin SECOND_APP.bin OUT_DIR");
        std::process::exit(2);
    };
    let factory = std::fs::read(factory).expect("factory image");
    let second = std::fs::read(second).expect("second application image");
    std::fs::create_dir_all(out).unwrap();

    const VALID: u32 = 2;
    let put = |e0: Option<[u8; 32]>, e1: Option<[u8; 32]>| -> Prepare {
        Box::new(move |f: &mut SimFlash, l: &Layout| {
            if let Some(e) = e0 {
                f.load(l.otadata, &e);
            }
            if let Some(e) = e1 {
                f.load(l.otadata + SECTOR, &e);
            }
        })
    };
    let damage = |slot: usize| -> Prepare {
        Box::new(move |f: &mut SimFlash, l: &Layout| {
            let at = l.slots[slot].offset + 0x2000;
            let b = f.peek(at, 1)[0];
            f.load(at, &[b ^ 0x5A]);
        })
    };
    let both = |a: Prepare, b: Prepare| -> Prepare {
        Box::new(move |f: &mut SimFlash, l: &Layout| {
            a(f, l);
            b(f, l);
        })
    };
    let trial = |tries_used: u8, reject: bool| -> Prepare {
        Box::new(move |f: &mut SimFlash, l: &Layout| {
            // what the firmware itself writes: first boot, then a switch to ota_1
            sim::bootloader(f, l, CHIP).unwrap();
            let params = TrialParams {
                version: Version::new(1, 4, 0),
                max_tries: 3,
                expect: 1,
            };
            otadata::activate(f, l, Slot::OTA0, params).unwrap();
            for _ in 0..tries_used {
                boot_check(f, l, Slot::OTA1).unwrap();
            }
            if reject {
                otadata::reject(f, l, Slot::OTA1, RejectReason::Unhealthy).unwrap();
            }
        })
    };
    let e = |seq, state| Some(entry(seq, state, None));
    let scenarios: Vec<(&str, Prepare)> = vec![
        ("blank", put(None, None)),
        ("e0_valid", put(e(1, VALID), None)),
        ("e1_higher", put(e(1, VALID), e(2, VALID))),
        ("e1_state_new", put(e(1, VALID), e(2, 0))),
        ("e1_state_pending", put(e(1, VALID), e(2, 1))),
        ("e1_state_invalid", put(e(1, VALID), e(2, 3))),
        ("e1_state_aborted", put(e(1, VALID), e(2, 4))),
        ("e1_state_undefined", put(e(1, VALID), e(2, u32::MAX))),
        (
            "e1_crc_zero",
            put(e(1, VALID), Some(entry(2, VALID, Some(0)))),
        ),
        (
            "e1_deselected",
            put(e(1, VALID), Some(entry(0, u32::MAX, Some(0)))),
        ),
        ("e0_higher", put(e(3, VALID), e(2, VALID))),
        ("tie", put(e(4, VALID), e(4, VALID))),
        (
            "e1_selected_slot1_damaged",
            both(put(e(1, VALID), e(2, VALID)), damage(1)),
        ),
        (
            "only_e0_selects_slot1_damaged",
            both(put(e(2, VALID), None), damage(1)),
        ),
        (
            "e0_bad_crc",
            put(Some(entry(5, VALID, Some(0x1234_5678))), None),
        ),
        ("e1_invalid_e0_blank", put(None, e(2, 3))),
        ("blank_slot0_damaged", damage(0)),
        ("trial_fresh", trial(0, false)),
        ("trial_second_boot", trial(1, false)),
        ("trial_used_up", trial(3, false)),
        ("trial_rejected", trial(1, true)),
    ];

    let mut expected = String::new();
    for (name, prepare) in &scenarios {
        let mut flash = SimFlash::new(factory.len());
        flash.load(0, &factory);
        let layout = Layout::from_partition_table(&mut flash).expect("partition table");
        flash.load(layout.slots[1].offset, &second);
        prepare(&mut flash, &layout);
        std::fs::write(format!("{out}/{name}.bin"), flash.contents()).unwrap();

        // --- the model: bootloader, then what the probe firmware does
        let mut slots = Vec::new();
        for _ in 0..4 {
            let boot = sim::bootloader(&mut flash, &layout, CHIP).expect("model: nothing boots");
            slots.push(boot.slot.0);
            let report = boot_check(&mut flash, &layout, boot.slot).unwrap();
            if matches!(report, BootReport::RollBackNow { .. }) {
                continue; // the probe resets
            }
            let running = if boot.slot == Slot::OTA0 {
                Version::new(1, 0, 0)
            } else {
                Version::new(1, 4, 0)
            };
            let cfg = Config::new(Identity {
                image: BoardId::new("core2-v13").unwrap(),
                board: BoardId::new("core2-v13").unwrap(),
                chip_id: CHIP,
                running,
            });
            let store = SimStore::new(flash.power());
            block_on(async {
                let mut up = Updater::open(&mut flash, store, layout, cfg, boot.slot, report).await;
                if up.trial().is_some() {
                    up.confirm().await.unwrap();
                }
            });
            break;
        }
        let mut e0 = [0u8; 32];
        let mut e1 = [0u8; 32];
        flash.read(layout.otadata, &mut e0).unwrap();
        flash.read(layout.otadata + SECTOR, &mut e1).unwrap();
        let boots: Vec<String> = slots.iter().map(|s| s.to_string()).collect();
        writeln!(
            expected,
            "{name} {} {} {}",
            boots.join(","),
            hex(&e0),
            hex(&e1)
        )
        .unwrap();
    }
    std::fs::write(format!("{out}/expected.txt"), &expected).unwrap();
    print!("{expected}");
}
