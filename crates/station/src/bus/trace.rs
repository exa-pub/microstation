//! Everything that crossed the station's channels, in order, for a test to look at (feature
//! `trace`; the simulator turns it on).

use alloc::vec::Vec;
use core::cell::RefCell;

/// One thing that crossed the station's channels.
#[derive(Debug, Clone, PartialEq)]
pub enum TraceItem {
    /// The UI reported an action and the app task took it.
    Action(uimodel::Action),
    /// The app task (or the stage) sent this to the UI.
    Ui(super::UiMsg),
    /// The app changed phase.
    Phase(super::Phase),
}

/// Record of everything that crossed the channels, in order.
pub struct Trace(critical_section::Mutex<RefCell<Vec<TraceItem>>>);

impl Trace {
    pub(crate) const fn new() -> Self {
        Self(critical_section::Mutex::new(RefCell::new(Vec::new())))
    }

    pub(crate) fn push(&self, item: TraceItem) {
        critical_section::with(|cs| self.0.borrow_ref_mut(cs).push(item));
    }

    /// Everything so far.
    pub fn items(&self) -> Vec<TraceItem> {
        critical_section::with(|cs| self.0.borrow_ref(cs).clone())
    }

    /// Number of items so far (a position to pass to [`Trace::since`]).
    pub fn len(&self) -> usize {
        critical_section::with(|cs| self.0.borrow_ref(cs).len())
    }

    /// True if nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Items recorded at or after position `from`.
    pub fn since(&self, from: usize) -> Vec<TraceItem> {
        critical_section::with(|cs| self.0.borrow_ref(cs)[from..].to_vec())
    }
}
