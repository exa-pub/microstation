//! The PCF85063A on mock buses.

use pcf85063a::{self as pcf85063, DateTime, Pcf85063};
use testkit::{block_on, RegI2c};

const RTC: u8 = 0x51;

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
        Err(pcf85063::Error::I2c(testkit::BusFault))
    );
}
