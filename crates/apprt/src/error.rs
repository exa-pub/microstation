//! Error and exit types, all printable for the shell (and thus for the bot).

use crate::wasm::ParseError;
use alloc::string::String;
use core::fmt;

/// Why a module was refused by [`crate::App::load`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// Not a wasm binary or structurally broken.
    Parse(ParseError),
    /// A limit of [`crate::Limits`] is exceeded.
    Limit {
        what: &'static str,
        value: u64,
        max: u64,
    },
    /// The module uses something the runtime does not offer (start function, ...).
    Unsupported(&'static str),
    /// No exported function `app_main` of type `() -> ()`.
    NoEntry,
    /// The manifest asks for a newer API than this firmware has.
    ApiTooNew { wanted: i32, have: i32 },
    /// An import that is not part of `m5_v1` (or not `env.memory`).
    UnknownImport { module: String, name: String },
    /// An `m5_v1` import declared with the wrong type.
    ImportSignature {
        name: &'static str,
        expected: String,
    },
    /// Validation or translation failed; the engine's message.
    Invalid(String),
    /// Instantiation failed (memory or table setup, segment initialisation).
    Instantiate(String),
    /// Not enough RAM for the linear memory.
    OutOfMemory,
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Parse(ParseError::NotWasm) => f.write_str("not a wasm binary"),
            LoadError::Parse(ParseError::Malformed) => f.write_str("malformed wasm binary"),
            LoadError::Limit { what, value, max } => {
                write!(f, "{what} {value} exceeds the limit {max}")
            }
            LoadError::Unsupported(what) => write!(f, "unsupported: {what}"),
            LoadError::NoEntry => f.write_str(
                "no entry point: the module must export `app_main` with type () -> () \
                 (Rust: `m5app::app!(main);`, C: `M5_APP(\"name\")` + `void app_main(void)`)",
            ),
            LoadError::ApiTooNew { wanted, have } => write!(
                f,
                "app needs m5_v1 API version {wanted}, this system provides {have}"
            ),
            LoadError::UnknownImport { module, name } => write!(
                f,
                "unknown import `{module}.{name}`: only functions of `m5_v1` listed in API.md \
                 (and the memory `env.memory`) can be imported"
            ),
            LoadError::ImportSignature { name, expected } => write!(
                f,
                "import `m5_v1.{name}` has the wrong signature, expected {expected}"
            ),
            LoadError::Invalid(msg) => write!(f, "invalid module: {msg}"),
            LoadError::Instantiate(msg) => write!(f, "cannot instantiate: {msg}"),
            LoadError::OutOfMemory => f.write_str("out of memory for the app's linear memory"),
        }
    }
}

/// A wasm trap: the guest did something the sandbox does not allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trap {
    Unreachable,
    MemoryOutOfBounds,
    TableOutOfBounds,
    IndirectCallToNull,
    DivisionByZero,
    IntegerOverflow,
    BadConversion,
    StackOverflow,
    BadSignature,
    OutOfMemory,
    /// Internal engine error (logged); should not happen.
    Engine,
}

impl fmt::Display for Trap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Trap::Unreachable => "unreachable code executed (abort without a message)",
            Trap::MemoryOutOfBounds => {
                "memory access out of bounds (bad pointer or index, or the app's stack \
                 overflowed: use smaller locals / less recursion, or raise `//@ stack=`)"
            }
            Trap::TableOutOfBounds => "table access out of bounds",
            Trap::IndirectCallToNull => "call through a null function pointer",
            Trap::DivisionByZero => "integer division by zero",
            Trap::IntegerOverflow => "integer overflow",
            Trap::BadConversion => "invalid float to integer conversion",
            Trap::StackOverflow => "call stack overflow (recursion too deep)",
            Trap::BadSignature => "indirect call with the wrong function type",
            Trap::OutOfMemory => "out of memory",
            Trap::Engine => "internal engine error",
        })
    }
}

/// What was wrong with a host call's arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultKind {
    /// A `(ptr, len)` pair does not lie inside the app's memory.
    OutOfBounds { ptr: u32, len: u32, memory: u32 },
}

/// A host call was made with arguments that cannot be honoured safely; the app is stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    /// Name of the `m5_v1` function.
    pub func: &'static str,
    pub kind: FaultKind,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            FaultKind::OutOfBounds { ptr, len, memory } => write!(
                f,
                "bad buffer passed to `{}`: ptr {:#x} + len {} is outside the app's memory ({} bytes)",
                self.func, ptr, len, memory
            ),
        }
    }
}

/// Why [`crate::App::run`] returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// `app_main` returned (code 0) or the app called `exit(code)`.
    Exited(i32),
    /// The app ended itself and asks for another app to be started.
    Launch { app: String, arg: String },
    /// Stopped through [`crate::Control::kill`].
    Killed,
    /// Killed by the runner: it burned `Limits::watchdog_fuel` without a blocking call.
    Watchdog,
    /// The app called `abort(msg)`; a Rust panic or a failed C assertion ends up here.
    Panic(String),
    /// A wasm trap.
    Trap(Trap),
    /// A host call with an invalid buffer.
    Fault(Fault),
}

impl ExitReason {
    /// The app ended on its own without an error.
    pub fn is_success(&self) -> bool {
        matches!(self, ExitReason::Exited(0) | ExitReason::Launch { .. })
    }
}

impl fmt::Display for ExitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExitReason::Exited(code) => write!(f, "exited with code {code}"),
            ExitReason::Launch { app, arg } => write!(f, "exited to launch `{app}` `{arg}`"),
            ExitReason::Killed => f.write_str("killed"),
            ExitReason::Watchdog => f.write_str(
                "killed by the watchdog: the app computed for too long without calling \
                 frame(), sleep_ms() or wait_event()",
            ),
            ExitReason::Panic(msg) => write!(f, "aborted: {msg}"),
            ExitReason::Trap(t) => write!(f, "trap: {t}"),
            ExitReason::Fault(fault) => write!(f, "fault: {fault}"),
        }
    }
}
