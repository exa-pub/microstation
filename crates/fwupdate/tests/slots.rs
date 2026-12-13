//! The slot state machine against the bootloader model: selection, trial, confirm, the three
//! ways back, and what the entries look like on flash.

mod common;

use common::*;
use fwupdate::crc::otadata_crc;
use fwupdate::otadata::{self, Entry, OtaData, STATE_UNDEFINED, STATE_VALID, TrialParams};
use fwupdate::sim::{self, SimFlash, Tear};
use fwupdate::{BootReport, RejectReason, Rollback, Slot, SlotError, boot_check};

fn fresh() -> (SimFlash, Vec<u8>, Vec<u8>) {
    let mut flash = SimFlash::new(FLASH_LEN);
    let old = sim::test_image(CHIP, 1, 9000);
    let new = sim::test_image(CHIP, 2, 9000);
    flash.load(LAYOUT.slots[0].offset, &old);
    (flash, old, new)
}

fn boot(flash: &mut SimFlash) -> Slot {
    sim::bootloader(flash, &LAYOUT, CHIP).expect("bricked").slot
}

fn params(version: fwupdate::Version) -> TrialParams {
    TrialParams {
        version,
        max_tries: 3,
        expect: 2,
    }
}

fn normal() -> BootReport {
    BootReport::Normal { rolled_back: None }
}

#[test]
fn first_boot_of_a_fresh_station() {
    let (mut flash, _, _) = fresh();
    // blank otadata: the bootloader starts ota_0 and writes entry 0 itself
    let b = sim::bootloader(&mut flash, &LAYOUT, CHIP).unwrap();
    assert_eq!((b.slot, b.wrote_otadata, b.refused), (Slot::OTA0, true, 0));
    let data = OtaData::read(&mut flash, &LAYOUT).unwrap();
    // byte for byte what ESP-IDF writes (esp-bootloader-esp-idf's SLOT_COUNT_1_VALID)
    let mut expect = [0xFFu8; 32];
    expect[..4].copy_from_slice(&[1, 0, 0, 0]);
    expect[24..28].copy_from_slice(&[2, 0, 0, 0]);
    expect[28..].copy_from_slice(&[154, 152, 67, 71]);
    assert_eq!(data.entries[0].0, expect);
    assert!(data.entries[1].is_blank());
    assert_eq!(data.selected(), Some(Slot::OTA0));
    assert_eq!(boot_check(&mut flash, &LAYOUT, Slot::OTA0), Ok(normal()));
    // nothing was written by the check
    assert_eq!(flash.stats.programs + flash.stats.erases, 0);
    let b = sim::bootloader(&mut flash, &LAYOUT, CHIP).unwrap();
    assert!(!b.wrote_otadata);
}

#[test]
fn switch_trial_confirm() {
    let (mut flash, _, new) = fresh();
    assert_eq!(boot(&mut flash), Slot::OTA0);
    flash.load(LAYOUT.slots[1].offset, &new);
    otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 1, 0))).unwrap();

    let data = OtaData::read(&mut flash, &LAYOUT).unwrap();
    let e = data.entries[1];
    assert_eq!(
        (e.seq(), e.state(), e.crc()),
        (2, STATE_UNDEFINED, otadata_crc(2))
    );
    assert_eq!(
        e.0[28..],
        [116, 55, 246, 85],
        "the CRC ESP-IDF expects for seq 2"
    );
    let t = e.trial().unwrap();
    assert_eq!(
        (t.version, t.max_tries, t.expect, t.used),
        (v(1, 1, 0), 3, 2, 0)
    );
    assert!(t.pending());
    assert_eq!(
        data.entries[0].state(),
        STATE_VALID,
        "the old entry is untouched"
    );

    assert_eq!(boot(&mut flash), Slot::OTA1);
    assert_eq!(
        boot_check(&mut flash, &LAYOUT, Slot::OTA1),
        Ok(BootReport::Trial {
            attempt: 1,
            of: 3,
            version: v(1, 1, 0),
            expect: 2
        })
    );
    assert_eq!(otadata::confirm(&mut flash, &LAYOUT, Slot::OTA1), Ok(true));
    assert_eq!(otadata::confirm(&mut flash, &LAYOUT, Slot::OTA1), Ok(false));
    // an established image cannot be given up
    assert_eq!(
        otadata::reject(&mut flash, &LAYOUT, Slot::OTA1, RejectReason::Unhealthy),
        Ok(false)
    );
    for _ in 0..5 {
        assert_eq!(boot(&mut flash), Slot::OTA1);
        assert_eq!(boot_check(&mut flash, &LAYOUT, Slot::OTA1), Ok(normal()));
    }
    assert_eq!(flash.stats.violations, 0);
    // one erase for the whole switch: everything after the entry write is in place
    assert_eq!(flash.stats.erases, 1);
}

#[test]
fn an_image_that_never_confirms_is_undone_after_its_tries() {
    let (mut flash, _, new) = fresh();
    boot(&mut flash);
    flash.load(LAYOUT.slots[1].offset, &new);
    otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 1, 0))).unwrap();
    for attempt in 1..=3 {
        assert_eq!(boot(&mut flash), Slot::OTA1);
        assert_eq!(
            boot_check(&mut flash, &LAYOUT, Slot::OTA1),
            Ok(BootReport::Trial {
                attempt,
                of: 3,
                version: v(1, 1, 0),
                expect: 2
            })
        );
    }
    assert_eq!(boot(&mut flash), Slot::OTA1);
    assert_eq!(
        boot_check(&mut flash, &LAYOUT, Slot::OTA1),
        Ok(BootReport::RollBackNow {
            version: v(1, 1, 0)
        })
    );
    // the firmware resets; the bootloader is back on the old slot
    assert_eq!(boot(&mut flash), Slot::OTA0);
    let report = BootReport::Normal {
        rolled_back: Some(Rollback {
            version: v(1, 1, 0),
            reason: RejectReason::TriesExhausted,
        }),
    };
    assert_eq!(boot_check(&mut flash, &LAYOUT, Slot::OTA0), Ok(report));
    // reported at every boot until the station has recorded it
    assert_eq!(boot_check(&mut flash, &LAYOUT, Slot::OTA0), Ok(report));
    otadata::mark_reported(&mut flash, &LAYOUT).unwrap();
    assert_eq!(boot_check(&mut flash, &LAYOUT, Slot::OTA0), Ok(normal()));
    assert_eq!(flash.stats.erases, 1, "counting and undoing never erase");
    assert_eq!(flash.stats.violations, 0);
}

#[test]
fn rejecting_for_health_returns_to_the_old_image() {
    let (mut flash, _, new) = fresh();
    boot(&mut flash);
    flash.load(LAYOUT.slots[1].offset, &new);
    otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(2, 0, 0))).unwrap();
    assert_eq!(boot(&mut flash), Slot::OTA1);
    boot_check(&mut flash, &LAYOUT, Slot::OTA1).unwrap();
    assert_eq!(
        otadata::reject(&mut flash, &LAYOUT, Slot::OTA1, RejectReason::Unhealthy),
        Ok(true)
    );
    assert_eq!(boot(&mut flash), Slot::OTA0);
    assert_eq!(
        boot_check(&mut flash, &LAYOUT, Slot::OTA0),
        Ok(BootReport::Normal {
            rolled_back: Some(Rollback {
                version: v(2, 0, 0),
                reason: RejectReason::Unhealthy
            })
        })
    );
}

#[test]
fn an_image_the_bootloader_refuses() {
    let (mut flash, _, new) = fresh();
    boot(&mut flash);
    // verified by its package hash, yet not an image the bootloader accepts
    let mut broken = new.clone();
    let last = broken.len() - 1;
    broken[last] ^= 1;
    flash.load(LAYOUT.slots[1].offset, &broken);
    otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 1, 0))).unwrap();
    let b = sim::bootloader(&mut flash, &LAYOUT, CHIP).unwrap();
    assert_eq!((b.slot, b.refused), (Slot::OTA0, 1), "falls back by itself");
    assert_eq!(
        boot_check(&mut flash, &LAYOUT, Slot::OTA0),
        Ok(BootReport::Normal {
            rolled_back: Some(Rollback {
                version: v(1, 1, 0),
                reason: RejectReason::NotBootable
            })
        })
    );
    // the entry is out of the way: the bootloader no longer tries (and hashes) that slot
    let b = sim::bootloader(&mut flash, &LAYOUT, CHIP).unwrap();
    assert_eq!((b.slot, b.refused), (Slot::OTA0, 0));

    // the same for a wrong-chip image
    let (mut flash, _, _) = fresh();
    boot(&mut flash);
    flash.load(
        LAYOUT.slots[1].offset,
        &sim::test_image(fwupdate::image::CHIP_ESP32S3, 2, 9000),
    );
    otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 1, 0))).unwrap();
    assert_eq!(boot(&mut flash), Slot::OTA0);
}

#[test]
fn many_updates_alternate_slots_and_sectors() {
    let (mut flash, old, new) = fresh();
    let mut running = boot(&mut flash);
    let mut last_seq = 1;
    for n in 0..40u16 {
        let img = if n % 2 == 0 { &new } else { &old };
        flash.load(LAYOUT.slot(running.other()).offset, img);
        otadata::activate(&mut flash, &LAYOUT, running, params(v(1, 0, n))).unwrap();
        let next = boot(&mut flash);
        assert_eq!(next, running.other());
        assert!(matches!(
            boot_check(&mut flash, &LAYOUT, next),
            Ok(BootReport::Trial { attempt: 1, .. })
        ));
        assert_eq!(otadata::confirm(&mut flash, &LAYOUT, next), Ok(true));
        let data = OtaData::read(&mut flash, &LAYOUT).unwrap();
        let seq = data.entries[data.active().unwrap()].seq();
        assert_eq!(seq, last_seq + 1);
        last_seq = seq;
        running = next;
    }
    assert_eq!(flash.stats.erases, 40);
    assert_eq!(flash.stats.violations, 0);
}

#[test]
fn update_after_a_rollback_and_after_a_fallback() {
    let (mut flash, old, new) = fresh();
    boot(&mut flash);
    flash.load(LAYOUT.slots[1].offset, &new);
    otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 1, 0))).unwrap();
    boot(&mut flash);
    boot_check(&mut flash, &LAYOUT, Slot::OTA1).unwrap();
    otadata::reject(&mut flash, &LAYOUT, Slot::OTA1, RejectReason::Unhealthy).unwrap();
    assert_eq!(boot(&mut flash), Slot::OTA0);
    // next update over the rolled-back one
    otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 2, 0))).unwrap();
    assert_eq!(boot(&mut flash), Slot::OTA1);
    assert!(matches!(
        boot_check(&mut flash, &LAYOUT, Slot::OTA1),
        Ok(BootReport::Trial {
            attempt: 1,
            version,
            ..
        }) if version == v(1, 2, 0)
    ));
    otadata::confirm(&mut flash, &LAYOUT, Slot::OTA1).unwrap();

    // the established image in ota_1 gets damaged: the bootloader falls back to ota_0
    flash.load(LAYOUT.slots[0].offset, &old);
    let off = LAYOUT.slots[1].offset + 100;
    let b = flash.peek(off, 1)[0];
    flash.load(off, &[!b]);
    let b = sim::bootloader(&mut flash, &LAYOUT, CHIP).unwrap();
    assert_eq!((b.slot, b.refused), (Slot::OTA0, 1));
    assert_eq!(boot_check(&mut flash, &LAYOUT, Slot::OTA0), Ok(normal()));
    // before the damaged slot is rewritten, the choice is moved to the running slot
    otadata::settle(&mut flash, &LAYOUT, Slot::OTA0).unwrap();
    let data = OtaData::read(&mut flash, &LAYOUT).unwrap();
    assert_eq!(data.selected(), Some(Slot::OTA0));
    let b = sim::bootloader(&mut flash, &LAYOUT, CHIP).unwrap();
    assert_eq!((b.slot, b.refused), (Slot::OTA0, 0));
    // settle is idempotent and free when there is nothing to do
    let erases = flash.stats.erases;
    otadata::settle(&mut flash, &LAYOUT, Slot::OTA0).unwrap();
    assert_eq!(flash.stats.erases, erases);
    assert_eq!(flash.stats.violations, 0);
}

#[test]
fn a_reject_interrupted_after_its_first_write_is_finished_at_the_next_boot() {
    for (cut, tear) in [
        (0, Tear::After),
        (1, Tear::Partial(7)),
        (1, Tear::After),
        (2, Tear::Before),
    ] {
        let (mut flash, _, new) = fresh();
        boot(&mut flash);
        flash.load(LAYOUT.slots[1].offset, &new);
        otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 1, 0))).unwrap();
        boot(&mut flash);
        boot_check(&mut flash, &LAYOUT, Slot::OTA1).unwrap();
        let power = flash.power();
        power.cut_at(power.ops() + cut, tear);
        assert_eq!(
            otadata::reject(&mut flash, &LAYOUT, Slot::OTA1, RejectReason::Unhealthy),
            Err(SlotError::Flash)
        );
        power.restore();
        // either the old image is back already, or the new one boots once more and finishes
        let mut slot = boot(&mut flash);
        if slot == Slot::OTA1 {
            assert!(
                matches!(
                    boot_check(&mut flash, &LAYOUT, slot),
                    Ok(BootReport::RollBackNow { .. })
                ),
                "cut {cut} {tear:?}"
            );
            slot = boot(&mut flash);
        }
        assert_eq!(slot, Slot::OTA0);
        assert!(matches!(
            boot_check(&mut flash, &LAYOUT, slot),
            Ok(BootReport::Normal {
                rolled_back: Some(Rollback {
                    reason: RejectReason::Unhealthy,
                    ..
                })
            })
        ));
        assert_eq!(flash.stats.violations, 0);
    }
}

#[test]
fn a_flash_error_while_switching_leaves_the_old_choice() {
    for nth in 0..2 {
        let (mut flash, _, new) = fresh();
        boot(&mut flash);
        flash.load(LAYOUT.slots[1].offset, &new);
        flash.fail_program_in = Some(nth);
        assert_eq!(
            otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 1, 0))),
            Err(SlotError::Flash)
        );
        assert_eq!(boot(&mut flash), Slot::OTA0);
        assert_eq!(boot_check(&mut flash, &LAYOUT, Slot::OTA0), Ok(normal()));
        // and the switch works when tried again
        otadata::activate(&mut flash, &LAYOUT, Slot::OTA0, params(v(1, 1, 0))).unwrap();
        assert_eq!(boot(&mut flash), Slot::OTA1);
    }
}

#[test]
fn entries_as_the_bootloader_judges_them() {
    let entry = |seq: u32, state: u32, crc: u32| {
        let mut b = [0xFFu8; 32];
        b[..4].copy_from_slice(&seq.to_le_bytes());
        b[24..28].copy_from_slice(&state.to_le_bytes());
        b[28..].copy_from_slice(&crc.to_le_bytes());
        Entry(b)
    };
    let good = |seq| entry(seq, STATE_VALID, otadata_crc(seq));
    let blank = Entry([0xFF; 32]);
    let select = |a, b| OtaData { entries: [a, b] }.selected();
    assert_eq!(select(blank, blank), None);
    assert_eq!(select(good(1), blank), Some(Slot::OTA0));
    assert_eq!(select(blank, good(1)), Some(Slot::OTA0));
    assert_eq!(select(good(1), good(2)), Some(Slot::OTA1));
    assert_eq!(select(good(3), good(2)), Some(Slot::OTA0));
    assert_eq!(
        select(good(4), good(4)),
        Some(Slot::OTA1),
        "tie: entry 0, seq 4"
    );
    // states: NEW, PENDING_VERIFY, VALID, UNDEFINED select; INVALID and ABORTED do not
    for (state, usable) in [
        (0, true),
        (1, true),
        (2, true),
        (3, false),
        (4, false),
        (u32::MAX, true),
    ] {
        let e = entry(2, state, otadata_crc(2));
        assert_eq!(e.usable(), usable, "state {state:#x}");
        assert_eq!(
            select(good(1), e),
            Some(if usable { Slot::OTA1 } else { Slot::OTA0 })
        );
    }
    // a wrong CRC never selects
    assert_eq!(select(good(1), entry(2, STATE_VALID, 0)), Some(Slot::OTA0));
    assert_eq!(select(entry(0, STATE_VALID, 0), blank), None);
}
