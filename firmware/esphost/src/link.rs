//! The link task: the C6 started, the SDIO card set up, the start-up handshake, then every
//! frame both ways.
//!
//! A C6 that restarts on its own (its watchdog, a brown-out) loses the card's set-up: its
//! transfers fail, or it stops answering. After a failed transfer or an unanswered call the
//! card is asked whether function 1 is still enabled; if not, the C6 is started again as at
//! power-on, and its start-up event tells the WiFi driver to set it up again.
//!
//! Function 1's registers are the slave's SLCHOST block: interrupt status and clear, the
//! count of bytes the slave has queued for the host (`PKT_LEN`, cumulative, 20 bits) and of
//! receive buffers it has made ready (`TOKEN_RDATA`, cumulative, 12 bits). Data moves by
//! CMD53 to addresses that end at `0x1F800`: a write that reaches it ends a frame. Blocks of
//! 512 bytes, the rest in byte mode.
use aligned::{A4, Aligned};
use core::sync::atomic::Ordering::Relaxed;

use embassy_futures::select::{Either4, select4};
use embassy_time::{Delay, Duration, Timer};
use esp_hal::{Async, gpio::Output, sdmmc::Slot};
use esphosted::{
    frame::{self, Frames, HEADER, Iface, PRIV_EVENT},
    init::{self, Slave},
    serial::Reassembly,
};
use sdio::sdio::SdioCard;

use crate::{rx, tx};

const INT_RAW: u32 = 0x50;
const PKT_LEN: u32 = 0x60;
const TOKEN_RDATA: u32 = 0x44;
const INT_CLR: u32 = 0xd4;
/// The host's interrupts to the slave (`CONF_W7`): bit 0 opens the data path.
const TO_SLAVE: u32 = 0x8c;
const OPEN_DATA_PATH: u8 = 1 << 0;
/// The CCCR's IO_ENABLE: bit 1, function 1.
const CCCR_IO_ENABLE: u32 = 0x02;
const FUNCTION_1: u8 = 1 << 1;
const END: u32 = 0x1f800;
const BLOCK: usize = 512;

/// The card clock: 40 MHz, the SD host's highest (esp-hal), the C6's high-speed mode.
const CLOCK_HZ: u32 = 40_000_000;
/// The C6's time to boot after its reset (ESP-Hosted's `SDIO_RESET_DELAY_MS`).
const BOOT: Duration = Duration::from_millis(1500);

type Card = SdioCard<Slot<'static, 1, Async>, Delay>;

/// Transfers that failed (a frame lost).
pub static BUS_ERRORS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Times the C6 was started again after it lost the card's set-up.
pub static RESTARTS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Something did not answer (a control call): is the card still set up?
pub(crate) static CHECK: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

fn a4(b: &[u8]) -> &Aligned<A4, [u8]> {
    debug_assert!(b.as_ptr() as usize % 4 == 0);
    // SAFETY: `Aligned` is `repr(C)` around the slice; the start is word-aligned
    unsafe { &*(b as *const [u8] as *const Aligned<A4, [u8]>) }
}

fn a4_mut(b: &mut [u8]) -> &mut Aligned<A4, [u8]> {
    debug_assert!(b.as_ptr() as usize % 4 == 0);
    // SAFETY: as above
    unsafe { &mut *(b as *mut [u8] as *mut Aligned<A4, [u8]>) }
}

async fn reg(card: &mut Card, addr: u32) -> Result<u32, sdio::MmcError> {
    let mut b = Aligned::<A4, [u8; 4]>([0; 4]);
    card.cmd53_read_bytes(1, true, addr, &mut b).await?;
    Ok(u32::from_le_bytes(*b))
}

async fn set_reg(card: &mut Card, addr: u32, v: u32) -> Result<(), sdio::MmcError> {
    let b = Aligned::<A4, [u8; 4]>(v.to_le_bytes());
    card.cmd53_write_bytes(1, true, addr, &b).await
}

/// One frame to the slave, ending at `END`.
async fn write(card: &mut Card, bytes: &[u8]) -> Result<(), sdio::MmcError> {
    card.cmd53_write::<BLOCK>(1, END - bytes.len() as u32, a4(bytes))
        .await
}

/// `len` bytes of the slave's queue into `buf`.
async fn read(card: &mut Card, buf: &mut [u8]) -> Result<(), sdio::MmcError> {
    let len = buf.len() as u32;
    card.cmd53_read::<BLOCK>(1, END - len, a4_mut(buf)).await
}

/// What the receive side waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rx {
    /// The slave may have more: look again.
    Check,
    /// Nothing queued: its interrupt.
    Idle,
    /// Frames queued, no room for them here: a buffer freed.
    NoRoom,
}

struct Link {
    card: Card,
    reset: Output<'static>,
    /// start-up events seen: a second one is a restart
    starts: u32,
    slave: Slave,
    /// bytes read of the slave's `PKT_LEN` count
    read: u32,
    /// receive buffers of the slave used, of its `TOKEN_RDATA` count
    sent: u32,
    /// receive buffers the slave has ready for us
    credit: u32,
    seq: u16,
    serial: Reassembly,
    /// a frame cut off at the end of the last read: its buffer, where it starts, its bytes
    carry: Option<(rx::Fill, usize, usize)>,
}

/// Runs the C6 and its link for good: `reset` is its enable line, `slot` the SD host's slot
/// it is on (pins set, in async mode).
pub async fn run(slot: Slot<'static, 1, Async>, reset: Output<'static>) -> ! {
    let mut link = Link {
        card: SdioCard::new_uninit(slot, Delay),
        reset,
        starts: 0,
        slave: Slave::default(),
        read: 0,
        sent: 0,
        credit: 0,
        seq: 0,
        serial: Reassembly::new(),
        carry: None,
    };
    if let Err((e, what)) = link.start().await {
        halt(e, what).await;
    }
    link.serve().await
}

async fn halt(e: sdio::MmcError, what: &str) -> ! {
    log::error!("esphost: {what}: {e:?}; no WiFi");
    crate::set_started(false);
    core::future::pending().await
}

impl Link {
    /// The C6 reset, the card acquired and set up, the link's counts from zero.
    async fn start(&mut self) -> Result<(), (sdio::MmcError, &'static str)> {
        self.reset.set_low();
        Timer::after_millis(10).await;
        self.reset.set_high();
        Timer::after(BOOT).await;
        self.card
            .reacquire(CLOCK_HZ)
            .await
            .map_err(|e| (e, "the card did not answer"))?;
        log::info!("esphost: card up at {} MHz", self.card.freq() / 1_000_000);
        (self.read, self.sent, self.credit, self.seq) = (0, 0, 0, 0);
        self.serial = Reassembly::new();
        self.carry = None;
        self.slave = Slave::default();
        self.setup()
            .await
            .map_err(|e| (e, "function 1 did not come up"))
    }

    /// Whether the card still has function 1 enabled; if not (or it does not answer), the C6
    /// restarted: it is started again (`true`).
    async fn check(&mut self) -> bool {
        match self.card.cmd52_read(0, CCCR_IO_ENABLE).await {
            Ok(v) if v & FUNCTION_1 != 0 => return false,
            Ok(v) => {
                log::warn!("esphost: the card's functions are {v:#04x}: the co-processor restarted")
            }
            Err(e) => {
                log::warn!("esphost: the card does not answer ({e:?}): the co-processor restarted")
            }
        }
        RESTARTS.fetch_add(1, Relaxed);
        crate::set_link(false);
        tx::flush_control();
        if let Err((e, what)) = self.start().await {
            halt(e, what).await;
        }
        true
    }

    async fn setup(&mut self) -> Result<(), sdio::MmcError> {
        let c = &mut self.card;
        c.enable_functions(1 << 1).await?;
        c.set_block_size(0, BLOCK as u16).await?;
        c.set_block_size(1, BLOCK as u16).await?;
        c.enable_interrupts(1 << 1).await?;
        // the slave sends its start-up event once the data path is open
        c.cmd52_write(1, TO_SLAVE, OPEN_DATA_PATH).await?;
        Ok(())
    }

    async fn serve(&mut self) -> ! {
        let mut rx = Rx::Check;
        loop {
            if rx == Rx::Check {
                rx = match self.receive().await {
                    Ok(r) => r,
                    Err(e) => {
                        BUS_ERRORS.fetch_add(1, Relaxed);
                        log::warn!("esphost: receive: {e:?}");
                        if self.check().await {
                            Rx::Check
                        } else {
                            Rx::Idle
                        }
                    }
                };
            }
            if let Err(e) = self.send().await {
                BUS_ERRORS.fetch_add(1, Relaxed);
                log::warn!("esphost: send: {e:?}");
                if self.check().await {
                    rx = Rx::Check;
                    continue;
                }
            }
            if rx == Rx::Check {
                continue;
            }
            // Wait: for the slave's interrupt (or, while its frames have no room here, for
            // room), for a frame to write, and while one waits for a buffer of the slave's,
            // a millisecond before its count is read again (the slave does not tell).
            let starved = tx::next().is_some() && self.credit == 0;
            let credit = async move {
                if starved {
                    Timer::after_millis(1).await
                } else {
                    core::future::pending().await
                }
            };
            let woke = match rx {
                Rx::NoRoom => {
                    let room = core::future::poll_fn(|cx| {
                        if rx::room(cx.waker()) {
                            core::task::Poll::Ready(())
                        } else {
                            core::task::Poll::Pending
                        }
                    });
                    select4(room, tx::PENDING.wait(), credit, CHECK.wait()).await
                }
                _ => {
                    let irq = self.card.wait_for_event();
                    match select4(irq, tx::PENDING.wait(), credit, CHECK.wait()).await {
                        Either4::First(_) => Either4::First(()),
                        Either4::Second(()) => Either4::Second(()),
                        Either4::Third(()) => Either4::Third(()),
                        Either4::Fourth(()) => Either4::Fourth(()),
                    }
                }
            };
            match woke {
                Either4::First(()) => rx = Rx::Check,
                Either4::Fourth(()) => {
                    if self.check().await {
                        rx = Rx::Check;
                    }
                }
                _ => {}
            }
        }
    }

    /// Takes the slave's interrupts and what it has queued.
    async fn receive(&mut self) -> Result<Rx, sdio::MmcError> {
        let ints = reg(&mut self.card, INT_RAW).await?;
        if ints != 0 {
            set_reg(&mut self.card, INT_CLR, ints).await?;
        }
        let count = reg(&mut self.card, PKT_LEN).await? & 0xf_ffff;
        let pending = count.wrapping_sub(self.read) & 0xf_ffff;
        if pending == 0 {
            return Ok(Rx::Idle);
        }
        // a buffer, and room for its frames in the queue (else the slave holds them)
        let (mut fill, start, have) = match self.carry.take() {
            Some(c) => c,
            None => match rx::take() {
                Some(f) => (f, 0, 0),
                None => return Ok(Rx::NoRoom),
            },
        };
        let at = start + have;
        let n = (pending as usize).min(rx::BUF - at);
        let r = read(&mut self.card, &mut fill.bytes()[at..at + n]).await;
        if r.is_err() {
            // (the bytes are gone from the slave's queue either way)
            self.read = count;
            return r.map(|_| Rx::Idle);
        }
        self.read = self.read.wrapping_add(n as u32) & 0xf_ffff;
        self.frames(fill, start, have + n);
        Ok(Rx::Check)
    }

    /// Hands the frames in `buf[start..start + len]` on; a cut-off one stays for the next read.
    fn frames(&mut self, buf: rx::Fill, start: usize, len: usize) {
        let (verify, aggregated) = (self.slave.checksums(), self.slave.aggregated);
        let mut cut = None;
        {
            let bytes = &buf_bytes(&buf)[start..start + len];
            let mut it = Frames::new(bytes, verify, aggregated);
            for f in it.by_ref() {
                let f = match f {
                    Ok(f) => f,
                    Err(frame::Error::Short) => break,
                    Err(e) => {
                        log::warn!("esphost: a bad frame ({e:?}): the rest of the read is lost");
                        break;
                    }
                };
                let payload = &bytes[f.payload.clone()];
                match Iface::from_u8(f.iface) {
                    Some(Iface::Sta) => {
                        buf.push(start + f.payload.start, f.payload.len());
                    }
                    Some(Iface::Serial) => match self.serial.push(f.flags, payload) {
                        Ok(Some(msg)) => crate::ctl::received(msg),
                        Ok(None) => {}
                        Err(_) => log::warn!("esphost: a control message too long"),
                    },
                    Some(Iface::Priv) if f.pkt_type == PRIV_EVENT => self.priv_event(payload),
                    _ => {}
                }
            }
            let rest = it.rest();
            if rest < len && frame::parse(&bytes[rest..], false) == Err(frame::Error::Short) {
                cut = Some((start + rest, len - rest));
            }
        }
        if let Some((at, n)) = cut {
            self.carry_over(buf, at, n);
        }
    }

    /// The bytes of a frame cut off at `buf[at..at + n]`: where the next read continues it.
    fn carry_over(&mut self, buf: rx::Fill, at: usize, n: usize) {
        // the same buffer if the rest of the frame fits behind it, else the front of another
        if at + frame::MAX_FRAME <= rx::BUF {
            self.carry = Some((buf, at, n));
            return;
        }
        let Some(mut next) = rx::take() else {
            log::warn!("esphost: no buffer for the rest of a frame: it is lost");
            return;
        };
        // (its end on a cache line: the read continues aligned)
        let start = (n + 63) / 64 * 64 - n;
        next.bytes()[start..start + n].copy_from_slice(&buf_bytes(&buf)[at..at + n]);
        drop(buf);
        self.carry = Some((next, start, n));
    }

    fn priv_event(&mut self, payload: &[u8]) {
        match init::parse_init(payload) {
            Ok(s) => {
                log::info!(
                    "esphost: slave chip {:#x}, version {:?}, caps {:#04x}, {} mode, transfer size {:?}",
                    s.chip.unwrap_or(0xff),
                    s.version,
                    s.caps,
                    match (s.aggregated, s.streaming) {
                        (true, _) => "aggregating",
                        (false, Some(true)) => "streaming",
                        _ => "packet",
                    },
                    s.transfer_size
                );
                let cfg = init::host_config(&s);
                self.slave = s;
                self.starts += 1;
                crate::STARTS.fetch_add(1, Relaxed);
                crate::set_started(true);
                if self.starts > 1 {
                    crate::ctl::restarted();
                }
                // (queued: the control slot is free at start-up)
                let _ =
                    embassy_futures::poll_once(tx::send_control(Iface::Priv, 0, PRIV_EVENT, |p| {
                        p[..cfg.len()].copy_from_slice(&cfg);
                        cfg.len()
                    }));
            }
            Err(e) => log::warn!("esphost: a PRIV event: {e:?}"),
        }
    }

    /// Writes what is queued while the slave has buffers for it.
    async fn send(&mut self) -> Result<(), sdio::MmcError> {
        while let Some(out) = tx::next() {
            if self.credit == 0 {
                let tokens = reg(&mut self.card, TOKEN_RDATA).await? >> 16 & 0xfff;
                self.credit = tokens.wrapping_sub(self.sent) & 0xfff;
                if self.credit == 0 {
                    return Ok(());
                }
            }
            let bytes = tx::slot(out.slot);
            self.seq = self.seq.wrapping_add(1);
            frame::seal(bytes, out.iface, out.flags, out.len, self.seq, out.pkt_type);
            let r = write(&mut self.card, &bytes[..HEADER + out.len]).await;
            tx::done(out);
            self.credit -= 1;
            self.sent = self.sent.wrapping_add(1) & 0xfff;
            r?;
        }
        Ok(())
    }
}

fn buf_bytes(f: &rx::Fill) -> &[u8; rx::BUF] {
    f.bytes_ref()
}
