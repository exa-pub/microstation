//! PCF85063A, SHTC3 and the power switches on mock buses.

mod common;

use epaper_1in54_v2_bsp::pcf85063::{self, DateTime, Pcf85063};
use epaper_1in54_v2_bsp::power::{NoPin, Rails};
use epaper_1in54_v2_bsp::shtc3::{self, crc8, Shtc3};
use common::{block_on, CountDelay, I2cOp, RegI2c, ScriptI2c};

const RTC: u8 = 0x51;
const SHT: u8 = 0x70;

// ---- RTC ---------------------------------------------------------------------------------------

fn rtc_bus() -> RegI2c {
    let bus = RegI2c::with_device(RTC);
    // power-on state: 2000-01-01 00:00:00 Saturday, oscillator-stop flag set
    for (r, v) in [(0x04, 0x80), (0x07, 0x01), (0x08, 0x06), (0x09, 0x01)] {
        bus.set(RTC, r, v);
    }
    bus
}

#[test]
fn rtc_without_valid_time_reads_none() {
    let bus = rtc_bus();
    let mut rtc = Pcf85063::new(bus.clone(), RTC);
    assert_eq!(block_on(rtc.read()), Ok(None));
    assert_eq!(block_on(rtc.read_unix()), Ok(None));
    // one transaction: register pointer 0x04, seven bytes back
    assert_eq!(bus.0.borrow().transactions[0], (RTC, vec![0x04], 7));
}

#[test]
fn rtc_set_stops_writes_and_restarts() {
    let bus = rtc_bus();
    bus.set(RTC, 0x00, 0x01); // CAP_SEL = 12.5 pF configured by someone: must survive
    let mut rtc = Pcf85063::new(bus.clone(), RTC);
    let t = 1_796_860_799; // 2026-12-09 23:59:59 UTC
    block_on(rtc.set_unix(t)).unwrap();
    let tx = bus.0.borrow().transactions.clone();
    assert_eq!(
        tx,
        vec![
            (RTC, vec![0x00], 1),       // read Control_1
            (RTC, vec![0x00, 0x21], 0), // STOP, 24 h, CAP_SEL kept
            (RTC, vec![0x04, 0x59, 0x59, 0x23, 0x09, 0x03, 0x12, 0x26], 0),
            (RTC, vec![0x00, 0x01], 0), // run
        ]
    );
    assert_eq!(block_on(rtc.read_unix()), Ok(Some(t)));
    let dt = block_on(rtc.read()).unwrap().unwrap();
    assert_eq!(
        dt,
        DateTime {
            year: 2026,
            month: 12,
            day: 9,
            hour: 23,
            minute: 59,
            second: 59
        }
    );
}

#[test]
fn rtc_set_switches_a_12_hour_clock_to_24_hours() {
    let bus = rtc_bus();
    bus.set(RTC, 0x00, 0x02);
    let mut rtc = Pcf85063::new(bus.clone(), RTC);
    block_on(rtc.set_unix(pcf85063::UNIX_2000 + 13 * 3600)).unwrap();
    assert_eq!(bus.get(RTC, 0x00), 0x00);
    assert_eq!(bus.get(RTC, 0x06), 0x13);
}

#[test]
fn rtc_refuses_dates_it_cannot_hold() {
    let bus = rtc_bus();
    let mut rtc = Pcf85063::new(bus.clone(), RTC);
    assert_eq!(block_on(rtc.set_unix(0)), Err(pcf85063::Error::InvalidDate));
    assert_eq!(
        block_on(rtc.set_unix(pcf85063::UNIX_2100)),
        Err(pcf85063::Error::InvalidDate)
    );
    assert!(bus.0.borrow().transactions.is_empty());
}

#[test]
fn rtc_garbage_reads_none_and_missing_chip_is_an_error() {
    let bus = rtc_bus();
    bus.set(RTC, 0x04, 0x7F); // not BCD
    let mut rtc = Pcf85063::new(bus, RTC);
    assert_eq!(block_on(rtc.read()), Ok(None));
    let mut rtc = Pcf85063::new(RegI2c::with_device(0x18), RTC);
    assert_eq!(
        block_on(rtc.read()),
        Err(pcf85063::Error::I2c(common::BusFault))
    );
}

// ---- SHTC3 -------------------------------------------------------------------------------------

fn with_crc(word: u16) -> [u8; 3] {
    let b = word.to_be_bytes();
    [b[0], b[1], crc8(&b)]
}

#[test]
fn sht_measurement_sequence() {
    let bus = ScriptI2c::default();
    let (t, h) = (with_crc(0x6666), with_crc(0x8000)); // 25.0 °C raw, 50 %
    bus.answer(&[t[0], t[1], t[2], h[0], h[1], h[2]]);
    let mut sht = Shtc3::new(bus.clone(), SHT, shtc3::BOARD_OFFSET_CENTI_C);
    let mut delay = CountDelay::default();
    let m = block_on(sht.measure(&mut delay)).unwrap();
    assert_eq!(m.temperature_centi_c, 2_499 - 400);
    assert_eq!(m.humidity_centi_percent, 5_000);
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(SHT, vec![0x35, 0x17]), // wake up
            I2cOp::Write(SHT, vec![0x78, 0x66]), // measure, T first, no clock stretching
            I2cOp::Read(SHT, 6),
            I2cOp::Write(SHT, vec![0xB0, 0x98]), // sleep
        ]
    );
    assert_eq!(delay.total_ms(), 16);
}

#[test]
fn sht_goes_back_to_sleep_after_a_failure() {
    // checksum error
    let bus = ScriptI2c::default();
    bus.answer(&[0x66, 0x66, 0x00, 0x80, 0x00, 0xA2]);
    let mut sht = Shtc3::new(bus.clone(), SHT, 0);
    assert_eq!(
        block_on(sht.measure(&mut CountDelay::default())),
        Err(shtc3::Error::Crc)
    );
    assert_eq!(bus.ops().last(), Some(&I2cOp::Write(SHT, vec![0xB0, 0x98])));
    // bus error on the read
    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(2);
    let mut sht = Shtc3::new(bus.clone(), SHT, 0);
    assert_eq!(
        block_on(sht.measure(&mut CountDelay::default())),
        Err(shtc3::Error::I2c(common::BusFault))
    );
    assert_eq!(bus.ops().last(), Some(&I2cOp::Write(SHT, vec![0xB0, 0x98])));
}

#[test]
fn sht_probe_checks_the_id() {
    let bus = ScriptI2c::default();
    bus.answer(&with_crc(0x0887)); // an SHTC3: xxxx 1xxx xx00 0111
    let mut sht = Shtc3::new(bus.clone(), SHT, 0);
    assert_eq!(block_on(sht.probe(&mut CountDelay::default())), Ok(0x0887));
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(SHT, vec![0x35, 0x17]),
            I2cOp::Write(SHT, vec![0xEF, 0xC8]),
            I2cOp::Read(SHT, 3),
            I2cOp::Write(SHT, vec![0xB0, 0x98]),
        ]
    );
    let bus = ScriptI2c::default();
    bus.answer(&with_crc(0x1234));
    let mut sht = Shtc3::new(bus, SHT, 0);
    assert_eq!(
        block_on(sht.probe(&mut CountDelay::default())),
        Err(shtc3::Error::WrongChip(0x1234))
    );
}

// ---- power switches ------------------------------------------------------------------------------

#[derive(Default, Clone)]
struct Pin(std::rc::Rc<std::cell::RefCell<Vec<bool>>>);

impl embedded_hal::digital::ErrorType for Pin {
    type Error = core::convert::Infallible;
}
impl embedded_hal::digital::OutputPin for Pin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().push(false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        self.0.borrow_mut().push(true);
        Ok(())
    }
}

#[test]
fn rails_have_the_vendor_polarities() {
    let (hold, epd, aud, pa) = (
        Pin::default(),
        Pin::default(),
        Pin::default(),
        Pin::default(),
    );
    let mut r = Rails::new(hold.clone(), epd.clone(), aud.clone(), pa.clone());
    // port_power.cpp: VBAT on = 1, EPD on = 0, Audio on = 0; es8311.c: PA on = 1
    r.hold().unwrap();
    r.panel_on().unwrap();
    r.audio_on().unwrap();
    r.amplifier_on().unwrap();
    r.amplifier_off().unwrap();
    r.audio_off().unwrap();
    r.panel_off().unwrap();
    r.release_hold().unwrap();
    assert_eq!(*hold.0.borrow(), [true, false]);
    assert_eq!(*epd.0.borrow(), [false, true]);
    assert_eq!(*aud.0.borrow(), [false, true]);
    assert_eq!(*pa.0.borrow(), [true, false]);
    // pins can be left out
    let mut r = Rails::new(NoPin, NoPin, NoPin, NoPin);
    r.hold().unwrap();
    r.amplifier_on().unwrap();
}

#[test]
fn shutdown_order_ends_with_the_latch() {
    use epaper_1in54_v2_bsp::power::shutdown::{Step, ORDER};
    let pos = |s: Step| ORDER.iter().position(|x| *x == s).unwrap();
    assert!(pos(Step::AmplifierOff) < pos(Step::CodecDown));
    assert!(pos(Step::CodecDown) < pos(Step::AudioRailOff));
    assert!(pos(Step::FinalPicture) < pos(Step::PanelSleep));
    assert!(pos(Step::PanelSleep) < pos(Step::PanelRailOff));
    assert!(pos(Step::PanelRailOff) < pos(Step::ReleaseHold));
    assert_eq!(ORDER.last(), Some(&Step::WaitOrDeepSleep));
}
