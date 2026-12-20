//! Test doubles shared by the driver crates' host tests.
//!
//! * [`RegI2c`] / [`ScriptI2c`]: I2C devices with a register file, or with scripted answers.
//! * [`SpiRec`]: an SPI bus with CS and DC pins, recorded in one ordered log.
//! * [`CountDelay`]: a delay that only counts.
//! * [`block_on`]: runs a driver's future on the test's stack (the doubles never wait).
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

/// Drive a future to completion by polling it in a loop (the doubles never return `Pending`).
pub fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

/// A bus error for fault injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusFault;

impl embedded_hal::spi::Error for BusFault {
    fn kind(&self) -> embedded_hal::spi::ErrorKind {
        embedded_hal::spi::ErrorKind::Other
    }
}

impl embedded_hal::i2c::Error for BusFault {
    fn kind(&self) -> embedded_hal::i2c::ErrorKind {
        embedded_hal::i2c::ErrorKind::NoAcknowledge(embedded_hal::i2c::NoAcknowledgeSource::Address)
    }
}

// ----------------------------------------------------------------------------------------------
// I2C doubles

/// An I2C bus with register-file devices (one byte of register address, auto-increment).
#[derive(Clone, Default)]
pub struct RegI2c(pub Rc<RefCell<RegI2cState>>);

#[derive(Default)]
pub struct RegI2cState {
    pub devices: BTreeMap<u8, Vec<u8>>,
    /// Every register write: (device, register, value).
    pub writes: Vec<(u8, u8, u8)>,
    /// Every transaction, for framing checks: (device, bytes written, bytes read).
    pub transactions: Vec<(u8, Vec<u8>, usize)>,
}

impl RegI2c {
    pub fn with_device(addr: u8) -> Self {
        let s = Self::default();
        s.0.borrow_mut().devices.insert(addr, vec![0u8; 256]);
        s
    }

    pub fn set(&self, addr: u8, reg: u8, value: u8) {
        self.0.borrow_mut().devices.get_mut(&addr).unwrap()[reg as usize] = value;
    }

    pub fn get(&self, addr: u8, reg: u8) -> u8 {
        self.0.borrow().devices[&addr][reg as usize]
    }

    pub fn image(&self, addr: u8) -> Vec<u8> {
        self.0.borrow().devices[&addr].clone()
    }

    /// The register writes to one device as (register, value).
    pub fn writes_to(&self, addr: u8) -> Vec<(u8, u8)> {
        self.0
            .borrow()
            .writes
            .iter()
            .filter(|w| w.0 == addr)
            .map(|w| (w.1, w.2))
            .collect()
    }

    pub fn clear_log(&self) {
        let mut s = self.0.borrow_mut();
        s.writes.clear();
        s.transactions.clear();
    }
}

impl embedded_hal_async::i2c::ErrorType for RegI2c {
    type Error = BusFault;
}

impl embedded_hal_async::i2c::I2c for RegI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [embedded_hal::i2c::Operation<'_>],
    ) -> Result<(), BusFault> {
        use embedded_hal::i2c::Operation;
        let mut st = self.0.borrow_mut();
        if !st.devices.contains_key(&address) {
            return Err(BusFault);
        }
        let mut pointer = 0usize;
        let mut written = Vec::new();
        let mut read = 0usize;
        for op in operations.iter_mut() {
            match op {
                Operation::Write(bytes) => {
                    written.extend_from_slice(bytes);
                    let Some((reg, values)) = bytes.split_first() else {
                        continue;
                    };
                    pointer = *reg as usize;
                    for v in values {
                        st.devices.get_mut(&address).unwrap()[pointer & 0xFF] = *v;
                        st.writes.push((address, pointer as u8, *v));
                        pointer += 1;
                    }
                }
                Operation::Read(buf) => {
                    read += buf.len();
                    for b in buf.iter_mut() {
                        *b = st.devices[&address][pointer & 0xFF];
                        pointer += 1;
                    }
                }
            }
        }
        st.transactions.push((address, written, read));
        Ok(())
    }
}

/// An I2C bus that records what is written and answers reads from a queue.
#[derive(Clone, Default)]
pub struct ScriptI2c(pub Rc<RefCell<ScriptState>>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum I2cOp {
    Write(u8, Vec<u8>),
    Read(u8, usize),
}

#[derive(Default)]
pub struct ScriptState {
    pub ops: Vec<I2cOp>,
    pub answers: VecDeque<Vec<u8>>,
    /// Fail the n-th transaction from now (0 = the next one).
    pub fail_at: Option<usize>,
}

impl ScriptI2c {
    pub fn answer(&self, bytes: &[u8]) {
        self.0.borrow_mut().answers.push_back(bytes.to_vec());
    }
    pub fn ops(&self) -> Vec<I2cOp> {
        self.0.borrow().ops.clone()
    }
}

impl embedded_hal_async::i2c::ErrorType for ScriptI2c {
    type Error = BusFault;
}

impl embedded_hal_async::i2c::I2c for ScriptI2c {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [embedded_hal::i2c::Operation<'_>],
    ) -> Result<(), BusFault> {
        use embedded_hal::i2c::Operation;
        let mut st = self.0.borrow_mut();
        if let Some(n) = st.fail_at {
            if n == 0 {
                st.fail_at = None;
                return Err(BusFault);
            }
            st.fail_at = Some(n - 1);
        }
        for op in operations.iter_mut() {
            match op {
                Operation::Write(bytes) => st.ops.push(I2cOp::Write(address, bytes.to_vec())),
                Operation::Read(buf) => {
                    st.ops.push(I2cOp::Read(address, buf.len()));
                    let a = st.answers.pop_front().expect("unexpected I2C read");
                    assert_eq!(a.len(), buf.len(), "scripted answer has the wrong length");
                    buf.copy_from_slice(&a);
                }
            }
        }
        Ok(())
    }
}

/// A delay that only counts.
#[derive(Clone, Default)]
pub struct CountDelay(pub Rc<RefCell<u64>>);

impl CountDelay {
    pub fn total_ms(&self) -> u64 {
        *self.0.borrow() / 1_000_000
    }
}

impl embedded_hal_async::delay::DelayNs for CountDelay {
    async fn delay_ns(&mut self, ns: u32) {
        *self.0.borrow_mut() += ns as u64;
    }
}

// ----------------------------------------------------------------------------------------------
// SPI double

/// One event on a recorded SPI bus, in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpiEv {
    /// The chip-select pin was set (true = high).
    Cs(bool),
    /// The data/command pin was set (true = high).
    Dc(bool),
    /// One `write` call with its bytes.
    Write(Vec<u8>),
    Flush,
}

/// An SPI bus and two output pins (CS, DC) that record into one ordered log.
#[derive(Clone, Default)]
pub struct SpiRec(pub Rc<RefCell<SpiRecState>>);

#[derive(Default)]
pub struct SpiRecState {
    pub log: Vec<SpiEv>,
    /// Fail the n-th `write` from now (0 = the next one) with [`BusFault`], recording nothing.
    pub fail_write_at: Option<usize>,
}

/// The bus half of [`SpiRec`].
pub struct RecSpi(Rc<RefCell<SpiRecState>>);

/// A pin of [`SpiRec`]; `cs` tells which event it records.
pub struct RecPin {
    st: Rc<RefCell<SpiRecState>>,
    cs: bool,
}

impl SpiRec {
    pub fn bus(&self) -> RecSpi {
        RecSpi(self.0.clone())
    }
    pub fn cs(&self) -> RecPin {
        RecPin {
            st: self.0.clone(),
            cs: true,
        }
    }
    pub fn dc(&self) -> RecPin {
        RecPin {
            st: self.0.clone(),
            cs: false,
        }
    }
    pub fn log(&self) -> Vec<SpiEv> {
        self.0.borrow().log.clone()
    }
    pub fn clear(&self) {
        self.0.borrow_mut().log.clear();
    }
    pub fn fail_write_at(&self, n: usize) {
        self.0.borrow_mut().fail_write_at = Some(n);
    }
}

impl embedded_hal::digital::ErrorType for RecPin {
    type Error = core::convert::Infallible;
}

impl embedded_hal::digital::OutputPin for RecPin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        let ev = if self.cs {
            SpiEv::Cs(false)
        } else {
            SpiEv::Dc(false)
        };
        self.st.borrow_mut().log.push(ev);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        let ev = if self.cs {
            SpiEv::Cs(true)
        } else {
            SpiEv::Dc(true)
        };
        self.st.borrow_mut().log.push(ev);
        Ok(())
    }
}

impl embedded_hal_async::spi::ErrorType for RecSpi {
    type Error = BusFault;
}

impl embedded_hal_async::spi::SpiBus<u8> for RecSpi {
    async fn read(&mut self, _words: &mut [u8]) -> Result<(), BusFault> {
        unimplemented!("SpiRec records writes only")
    }
    async fn write(&mut self, words: &[u8]) -> Result<(), BusFault> {
        let mut st = self.0.borrow_mut();
        if let Some(n) = st.fail_write_at {
            if n == 0 {
                st.fail_write_at = None;
                return Err(BusFault);
            }
            st.fail_write_at = Some(n - 1);
        }
        st.log.push(SpiEv::Write(words.to_vec()));
        Ok(())
    }
    async fn transfer(&mut self, _read: &mut [u8], _write: &[u8]) -> Result<(), BusFault> {
        unimplemented!("SpiRec records writes only")
    }
    async fn transfer_in_place(&mut self, _words: &mut [u8]) -> Result<(), BusFault> {
        unimplemented!("SpiRec records writes only")
    }
    async fn flush(&mut self) -> Result<(), BusFault> {
        self.0.borrow_mut().log.push(SpiEv::Flush);
        Ok(())
    }
}
