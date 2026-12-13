//! The engine binding: loading (validate + translate), the fuel-sliced async runner and the
//! bridge from `m5_v1` imports to the [`Host`] trait.
//!
//! This is the only module that names the interpreter (wasmi). Nothing of it appears in the
//! public API, so the engine can be replaced without touching embedders.

use crate::abi::{
    self, Errno, Event, Font, LogLevel, Method, OpenFlags, SeekFrom, API_VERSION, DATETIME_SIZE,
    ENTRY, EVENT_SIZE, MEMORY_IMPORT, MODULE, POINT_SIZE, STAT_SIZE,
};
use crate::api::{self, ApiFn, Ret};
use crate::control::Control;
use crate::datetime::DateTime;
use crate::error::{ExitReason, Fault, FaultKind, LoadError, Trap};
use crate::host::{Blit, Host, HttpRequest, Shape};
use crate::limits::{Limits, MAX_HANDLES};
use crate::wasm::{self, Manifest, ModuleInfo};
use crate::{json, wav};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;
use core::marker::PhantomData;
use core::ptr::NonNull;
use embassy_futures::select::{select, Either};
use embassy_futures::yield_now;
use wasmi::{
    Caller, CompilationMode, Config, CustomFuelCosts, EnforcedLimits, Engine, Extern, ExternType,
    Func, FuncType, Instance, Memory, Module, ResumableCall, ResumableCallHostTrap,
    ResumableCallOutOfFuel, Store, StoreLimits, StoreLimitsBuilder, TrapCode, Val, ValType,
};

/// Fuel charged for every host call on top of the interpreter's own accounting.
const HOST_CALL_FUEL: u64 = 20;
/// Fuel granted to instantiation: data and element segment initialisation (1 fuel per 64
/// bytes) and the start function, if any. Bounds the synchronous work `App::load` does on
/// behalf of guest code.
const INSTANTIATE_FUEL: u64 = 200_000;
use crate::COORD_MAX;

// ------------------------------------------------------------------------------------------
// public data types

/// Options for [`App::load`].
#[derive(Default)]
pub struct LoadOptions<'m> {
    /// Limits applied to this app.
    pub limits: Limits,
    /// Buffer for the linear memory of apps that import `env.memory` (what the build server
    /// produces). It must be at least as large as the module's initial memory; the app can grow
    /// up to its length. `None`: the runtime allocates the initial size from the global
    /// allocator. Ignored for modules that define their own memory (the engine allocates it).
    pub memory: Option<&'m mut [u8]>,
    /// Returns the bytes currently allocated from the heap(s) the engine uses. When given, the
    /// loader samples it to fill the exact `heap_*` fields of [`AppStats`].
    pub heap_used: Option<fn() -> usize>,
}

/// Size and activity figures of a loaded app.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppStats {
    // ---- static, known after load
    /// Size of the `.wasm` file.
    pub wasm_bytes: usize,
    /// Current size of the linear memory in bytes.
    pub memory_bytes: usize,
    /// Size the linear memory can grow to (buffer length, declared maximum and limit combined).
    pub memory_max_bytes: usize,
    /// The linear memory lives in the buffer passed in [`LoadOptions::memory`].
    pub memory_external: bool,
    /// Heap held by the loaded app: engine, translated code, store and instance, plus the linear
    /// memory unless it is external. Measured with [`LoadOptions::heap_used`]; `None` without
    /// a probe.
    pub heap_bytes: Option<usize>,
    /// Highest heap use seen at the loader's sampling points (after translation, after
    /// instantiation), relative to the start of the load. Translation needs a little more for
    /// a moment (see the README); a lower bound of the true peak.
    pub heap_load_peak_bytes: Option<usize>,
    /// Estimate of [`AppStats::heap_bytes`] for embedders without a probe, derived from the
    /// module's section sizes (about +-15% on a 64-bit host; a 32-bit target needs less).
    pub heap_estimate_bytes: usize,
    /// Number of `m5_v1` functions the app imports.
    pub imports: u32,
    /// Functions defined in the module.
    pub functions: u32,

    // ---- counters of the current run
    /// Fuel burned (about one per executed wasm instruction, plus host call charges).
    pub fuel: u64,
    /// Execution slices that ended because the fuel ran out.
    pub slices: u64,
    /// Blocking host calls performed.
    pub suspends: u64,
    /// All host calls.
    pub host_calls: u64,
    /// Frames presented.
    pub frames: u64,
    /// Forced rests of a CPU-bound app.
    pub throttles: u64,
    /// Open file and HTTP handles.
    pub open_handles: u32,
    pub file_bytes_written: u64,
    pub http_requests: u32,
    pub http_bytes_received: u64,
    pub record_ms: u32,
    pub log_lines_dropped: u32,
}

// ------------------------------------------------------------------------------------------
// store state

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HandleKind {
    Free,
    File,
    Http,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    kind: HandleKind,
    generation: u16,
    host_id: u32,
    /// HTTP: status code.
    status: u16,
    /// HTTP: body bytes the app may still read.
    budget: u32,
}

struct Handles {
    slots: [Slot; MAX_HANDLES],
}

impl Handles {
    fn new() -> Self {
        Handles {
            slots: [Slot {
                kind: HandleKind::Free,
                generation: 0,
                host_id: 0,
                status: 0,
                budget: 0,
            }; MAX_HANDLES],
        }
    }

    fn count(&self, kind: HandleKind) -> usize {
        self.slots.iter().filter(|s| s.kind == kind).count()
    }

    fn open(&mut self, kind: HandleKind, host_id: u32) -> Option<i32> {
        let idx = self.slots.iter().position(|s| s.kind == HandleKind::Free)?;
        let slot = &mut self.slots[idx];
        slot.generation = if slot.generation >= 0x7fff {
            1
        } else {
            slot.generation + 1
        };
        slot.kind = kind;
        slot.host_id = host_id;
        slot.status = 0;
        slot.budget = 0;
        Some(((slot.generation as i32) << 8) | (idx as i32 + 1))
    }

    fn index(&self, handle: i32, kind: HandleKind) -> Result<usize, Errno> {
        let idx = (handle & 0xff) as usize;
        if handle <= 0 || idx == 0 || idx > MAX_HANDLES {
            return Err(Errno::BadHandle);
        }
        let slot = &self.slots[idx - 1];
        if slot.kind != kind || slot.generation as i32 != handle >> 8 {
            return Err(Errno::BadHandle);
        }
        Ok(idx - 1)
    }
}

/// A blocking request recorded by a host function; performed by the runner, which then resumes
/// the guest with the result. Buffers are (ptr, len) pairs already checked against the memory.
#[derive(Clone, Copy, Debug)]
enum Op {
    Sleep(u32),
    Frame,
    WaitEvent {
        timeout: Option<u32>,
        out: u32,
    },
    PlayPcm {
        buf: Buf,
        rate: u32,
        volume: u8,
    },
    PlayFile {
        path: Buf,
        volume: u8,
    },
    AudioWait(Option<u32>),
    Record {
        out: Buf,
        rate: u32,
        max_ms: u32,
    },
    RecordFile {
        path: Buf,
        rate: u32,
        max_ms: u32,
    },
    FsOpen {
        path: Buf,
        flags: OpenFlags,
    },
    FsRead {
        slot: usize,
        out: Buf,
    },
    FsWrite {
        slot: usize,
        data: Buf,
    },
    FsSeek {
        slot: usize,
        pos: SeekFrom,
    },
    FsClose {
        slot: usize,
    },
    FsRemove {
        path: Buf,
    },
    FsMkdir {
        path: Buf,
    },
    FsRename {
        from: Buf,
        to: Buf,
    },
    FsStat {
        path: Buf,
        out: u32,
    },
    FsList {
        path: Buf,
        out: Buf,
    },
    KvGet {
        key: Buf,
        out: Buf,
    },
    KvSet {
        key: Buf,
        value: Buf,
    },
    KvRemove {
        key: Buf,
    },
    HttpRequest {
        method: Method,
        url: Buf,
        headers: Buf,
        body: Buf,
        timeout: u32,
    },
    HttpRead {
        slot: usize,
        out: Buf,
    },
    HttpClose {
        slot: usize,
    },
}

impl Op {
    /// The app is genuinely idle or waiting for I/O during this operation (as opposed to a
    /// zero-length sleep or poll, which must not reset the CPU throttle).
    fn rests(&self) -> bool {
        !matches!(
            self,
            Op::Sleep(0)
                | Op::WaitEvent {
                    timeout: Some(0),
                    ..
                }
                | Op::AudioWait(Some(0))
        )
    }
}

/// A checked byte range of guest memory.
#[derive(Clone, Copy, Debug)]
struct Buf {
    ptr: u32,
    len: u32,
}

impl Buf {
    fn range(self) -> core::ops::Range<usize> {
        self.ptr as usize..self.ptr as usize + self.len as usize
    }
}

/// What a host function hands back to the interpreter when it does not simply return.
enum Stop {
    Suspend(Op),
    Exit(ExitReason),
    Fault(FaultKind),
}

impl From<FaultKind> for Stop {
    fn from(f: FaultKind) -> Self {
        Stop::Fault(f)
    }
}

/// Marker error carried through the interpreter; the payload is kept in [`State::stop`].
#[derive(Debug)]
struct HostStop;

impl fmt::Display for HostStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("host stop")
    }
}

impl wasmi::errors::HostError for HostStop {}

struct State {
    /// The embedder's host, valid only while the interpreter runs inside [`App::enter`].
    host: Option<NonNull<dyn Host>>,
    store_limits: StoreLimits,
    memory: Option<Memory>,
    limits: Limits,
    stop: Option<(ApiFn, Stop)>,
    handles: Handles,
    arg: String,
    stats: AppStats,
    file_quota: u64,
    record_quota_ms: u32,
    log_window_start: u64,
    log_window_count: u32,
    unpaid_fuel: u64,
}

enum Phase {
    /// `app_main` has not been entered yet.
    Start,
    /// A slice ran out of fuel.
    OutOfFuel(ResumableCallOutOfFuel),
    /// The guest waits for a blocking host call.
    Blocked(ResumableCallHostTrap, Op, ApiFn),
    /// The app ended; the reason is returned again by further `run` calls.
    Done(ExitReason),
    /// Transient marker while the interpreter owns the call state.
    Busy,
}

/// A loaded (validated, translated, instantiated) app.
///
/// `'m` is the lifetime of the linear-memory buffer passed in [`LoadOptions::memory`]
/// (`'static` or anything if none is passed).
pub struct App<'m> {
    // Field order matters: the store (which refers to the memory buffer) drops first.
    store: Store<State>,
    entry: Func,
    phase: Phase,
    manifest: Manifest,
    budget: u64,
    since_suspend: u64,
    since_rest: u64,
    cleaned: bool,
    _owned_memory: Option<Box<[u8]>>,
    _buffer: PhantomData<&'m mut [u8]>,
}

// ------------------------------------------------------------------------------------------
// loading

fn limit(what: &'static str, value: u64, max: u64) -> Result<(), LoadError> {
    if value > max {
        Err(LoadError::Limit { what, value, max })
    } else {
        Ok(())
    }
}

/// Checks a module summary against the limits (also used by the build server).
pub fn check_limits(info: &ModuleInfo<'_>, limits: &Limits) -> Result<(), LoadError> {
    limit(
        "module size",
        info.wasm_bytes as u64,
        limits.max_module_bytes as u64,
    )?;
    limit(
        "functions",
        info.functions as u64,
        limits.max_functions as u64,
    )?;
    limit("globals", info.globals as u64, limits.max_globals as u64)?;
    limit("memories", info.memories as u64, 1)?;
    limit("tables", info.tables as u64, 1)?;
    limit(
        "table elements",
        info.table_elements as u64,
        limits.max_table_elements as u64,
    )?;
    limit(
        "data and element segments",
        info.data_segments as u64 + info.element_segments as u64,
        limits.max_segments as u64,
    )?;
    if let Some(m) = info.memory {
        limit(
            "memory size",
            m.initial_bytes,
            limits.max_memory_bytes as u64,
        )?;
    }
    if !info.has_entry {
        return Err(LoadError::NoEntry);
    }
    if info.manifest.api() > API_VERSION {
        return Err(LoadError::ApiTooNew {
            wanted: info.manifest.api(),
            have: API_VERSION,
        });
    }
    for imp in &info.imports {
        match imp.kind {
            wasm::ImportKind::Func if imp.module == MODULE => {
                if api::lookup(imp.name).is_none() {
                    return Err(LoadError::UnknownImport {
                        module: imp.module.to_string(),
                        name: imp.name.to_string(),
                    });
                }
            }
            wasm::ImportKind::Memory if (imp.module, imp.name) == MEMORY_IMPORT => {}
            _ => {
                return Err(LoadError::UnknownImport {
                    module: imp.module.to_string(),
                    name: imp.name.to_string(),
                })
            }
        }
    }
    Ok(())
}

fn engine_for(limits: &Limits) -> Engine {
    // The firmware links a wasm runtime in which everything this configuration does not use is
    // compiled out (`firmware/vendor/README.md`): only the WebAssembly proposals enabled here
    // (wasmparser's `COMPILED_IN` mask) and only eager, validated translation. Enabling another
    // proposal or `CompilationMode` here needs the same change there, or modules that the host
    // tests accept are refused on the device.
    let mut c = Config::default();
    let max_stack = limits.value_stack_max.max(256);
    c.consume_fuel(true)
        // Eager: with lazy translation an out-of-fuel during translation is not resumable in
        // wasmi 2.0.5 (see research/wasm-runtime.md §4.3).
        .compilation_mode(CompilationMode::Eager)
        .ignore_custom_sections(true)
        // A start function is allowed (wasm-ld emits one to initialise memory when the memory
        // is imported); it runs metered with `INSTANTIATE_FUEL` and cannot reach the host.
        .allow_start_fn(true)
        .enforced_limits(EnforcedLimits::strict())
        .set_max_recursion_depth(limits.max_call_depth.max(1))
        .set_max_cached_stacks(1)
        .wasm_custom_page_sizes(true)
        .wasm_tail_call(false)
        .wasm_multi_memory(false)
        .wasm_wide_arithmetic(false)
        // Translation and validation are not metered: load is a separate, bounded step
        // (bounded by `max_module_bytes`); only execution consumes fuel.
        .fuel_cost(CustomFuelCosts {
            bytes_copied_per_fuel: 64,
            fuel_per_bytes_translated: 0,
            fuel_per_bytes_validated: 0,
        });
    c.set_min_stack_height(limits.value_stack_initial.clamp(64, max_stack));
    c.set_max_stack_height(max_stack);
    Engine::new(&c)
}

fn val_types(desc: &api::ImportDesc) -> (Vec<ValType>, Vec<ValType>) {
    let params = desc
        .params
        .iter()
        .map(|p| {
            if p.ty.is_i64() {
                ValType::I64
            } else {
                ValType::I32
            }
        })
        .collect();
    let results = match desc.ret {
        Ret::I32 => alloc::vec![ValType::I32],
        Ret::I64 => alloc::vec![ValType::I64],
        Ret::Unit | Ret::Never => Vec::new(),
    };
    (params, results)
}

impl<'m> App<'m> {
    /// Validates, translates and instantiates an app.
    ///
    /// `wasm` is only borrowed for the duration of the call: nothing keeps a copy of the file
    /// (code is translated, data segments are copied into the module), so it may be a
    /// memory-mapped or PSRAM-resident buffer that is released afterwards.
    ///
    /// This is synchronous CPU work, bounded by `Limits::max_module_bytes` (about 0.1 ms per KiB
    /// of wasm on a PC; estimated 20-250 ms on the ESP32), and it needs several KiB of native
    /// stack: see the crate README.
    pub fn load(wasm: &[u8], options: LoadOptions<'m>) -> Result<App<'m>, LoadError> {
        let limits = options.limits;
        let heap = |probe: Option<fn() -> usize>| probe.map(|f| f());
        let heap0 = heap(options.heap_used);
        if wasm.len() > limits.max_module_bytes {
            // Check before parsing anything.
            return Err(LoadError::Limit {
                what: "module size",
                value: wasm.len() as u64,
                max: limits.max_module_bytes as u64,
            });
        }
        let mut info = wasm::inspect(wasm).map_err(LoadError::Parse)?;
        check_limits(&info, &limits)?;

        let engine = engine_for(&limits);
        let module = Module::new(&engine, wasm).map_err(|e| LoadError::Invalid(e.to_string()))?;
        let heap1 = heap(options.heap_used);

        let state = State {
            host: None,
            store_limits: StoreLimitsBuilder::new()
                .memory_size(limits.max_memory_bytes)
                .memories(1)
                .tables(1)
                .table_elements(limits.max_table_elements as usize)
                .instances(1)
                .build(),
            memory: None,
            file_quota: limits.max_file_write_bytes,
            record_quota_ms: limits.max_record_total_ms,
            limits: limits.clone(),
            stop: None,
            handles: Handles::new(),
            arg: String::new(),
            stats: AppStats::default(),
            log_window_start: 0,
            log_window_count: 0,
            unpaid_fuel: 0,
        };
        let mut store = Store::new(&engine, state);
        store.limiter(|s| &mut s.store_limits);

        // Resolve the imports in declaration order. Only the functions an app actually imports
        // get a host function object, which keeps the per-app overhead proportional to its use
        // of the API.
        let mut externs: Vec<Extern> = Vec::new();
        let mut imported_memory = None;
        let mut owned_memory = None;
        let mut memory_external = false;
        let mut backing_len = None;
        let mut n_imports = 0;
        let mut ext_buffer = options.memory;
        for imp in module.imports() {
            let unknown = || LoadError::UnknownImport {
                module: imp.module().to_string(),
                name: imp.name().to_string(),
            };
            match imp.ty() {
                ExternType::Func(ty) => {
                    if imp.module() != MODULE {
                        return Err(unknown());
                    }
                    let desc = api::lookup(imp.name()).ok_or_else(unknown)?;
                    let (params, results) = val_types(desc);
                    if ty.params() != params.as_slice() || ty.results() != results.as_slice() {
                        return Err(LoadError::ImportSignature {
                            name: desc.name,
                            expected: desc.wasm_signature(),
                        });
                    }
                    let id = desc.func;
                    let func = Func::new(
                        &mut store,
                        FuncType::new(params, results),
                        move |caller, args, rets| host_call(id, caller, args, rets),
                    );
                    externs.push(Extern::Func(func));
                    n_imports += 1;
                }
                ExternType::Memory(ty) => {
                    if (imp.module(), imp.name()) != MEMORY_IMPORT || imported_memory.is_some() {
                        return Err(unknown());
                    }
                    let want = info.memory.map_or(0, |m| m.initial_bytes) as usize;
                    let buffer: &mut [u8] = match ext_buffer.take() {
                        Some(buf) => {
                            if buf.len() < want {
                                return Err(LoadError::Limit {
                                    what: "memory size (buffer provided by the system)",
                                    value: want as u64,
                                    max: buf.len() as u64,
                                });
                            }
                            memory_external = true;
                            buf
                        }
                        None => {
                            let mut v: Vec<u8> = Vec::new();
                            v.try_reserve_exact(want)
                                .map_err(|_| LoadError::OutOfMemory)?;
                            v.resize(want, 0);
                            owned_memory.insert(v.into_boxed_slice())
                        }
                    };
                    backing_len = Some(buffer.len());
                    // SAFETY: wasmi wants a `'static` buffer because it keeps a raw pointer to
                    // it inside the store. The buffer outlives the store: either it is
                    // `owned_memory`, a field of `App` that is dropped after `store` (field
                    // order) and whose heap block does not move, or it is borrowed for `'m`,
                    // which `App<'m>` carries as a `PhantomData<&'m mut [u8]>` so the borrow
                    // stays exclusive for as long as the store can exist. The store never
                    // leaves `App`.
                    let buffer: &'static mut [u8] = unsafe {
                        core::slice::from_raw_parts_mut(buffer.as_mut_ptr(), buffer.len())
                    };
                    let mem = Memory::new_static(&mut store, *ty, buffer)
                        .map_err(|e| LoadError::Instantiate(e.to_string()))?;
                    imported_memory = Some(mem);
                    externs.push(Extern::Memory(mem));
                }
                _ => return Err(unknown()),
            }
        }

        store
            .set_fuel(INSTANTIATE_FUEL)
            .map_err(|e| LoadError::Instantiate(e.to_string()))?;
        let instance = Instance::new(&mut store, &module, &externs)
            .map_err(|e| LoadError::Instantiate(e.to_string()))?;
        let memory = imported_memory.or_else(|| {
            instance
                .exports(&store)
                .find_map(|export| export.into_memory())
        });
        let entry = instance.get_func(&store, ENTRY).ok_or(LoadError::NoEntry)?;
        {
            let ty = entry.ty(&store);
            if !ty.params().is_empty() || !ty.results().is_empty() {
                return Err(LoadError::NoEntry);
            }
        }
        drop(externs);
        drop(module);
        // The import list is not needed any more; release it before measuring.
        drop(core::mem::take(&mut info.imports));
        let heap2 = heap(options.heap_used);

        let mem_now = memory.map_or(0, |m| m.data_size(&store));
        // How far the memory can grow: declared maximum, limit, and for imported memories the
        // length of the buffer behind it.
        let mem_cap = info.memory.map_or(0, |m| {
            let declared = m
                .max_bytes
                .unwrap_or(u64::MAX)
                .min(limits.max_memory_bytes as u64);
            declared
                .min(backing_len.unwrap_or(usize::MAX) as u64)
                .max(mem_now as u64) as usize
        });
        let st = store.data_mut();
        st.memory = memory;
        st.stats = AppStats {
            wasm_bytes: wasm.len(),
            memory_bytes: mem_now,
            memory_max_bytes: mem_cap,
            memory_external,
            heap_bytes: heap0.zip(heap2).map(|(a, b)| b.saturating_sub(a)),
            heap_load_peak_bytes: heap0
                .zip(heap1.zip(heap2))
                .map(|(a, (b, c))| b.max(c).saturating_sub(a)),
            heap_estimate_bytes: estimate_heap(&info, n_imports)
                + if memory_external { 0 } else { mem_now },
            imports: n_imports,
            functions: info.functions,
            ..AppStats::default()
        };
        Ok(App {
            store,
            entry,
            phase: Phase::Start,
            manifest: info.manifest,
            budget: 0,
            since_suspend: 0,
            since_rest: 0,
            cleaned: false,
            _owned_memory: owned_memory,
            _buffer: PhantomData,
        })
    }

    /// The app's manifest (empty if the module has none).
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Sets the argument string the app can read with `arg()`. Call before [`App::run`].
    pub fn set_arg(&mut self, arg: &str) {
        self.store.data_mut().arg = String::from(arg);
    }

    /// Current figures. Cheap; may be called between `run` polls from the owning task.
    pub fn stats(&self) -> AppStats {
        let st = self.store.data();
        let mut s = st.stats.clone();
        s.memory_bytes = st.memory.map_or(0, |m| m.data_size(&self.store));
        s.open_handles = (MAX_HANDLES - st.handles.count(HandleKind::Free)) as u32;
        s
    }

    /// `Some(reason)` once the app has ended.
    pub fn exit_reason(&self) -> Option<&ExitReason> {
        match &self.phase {
            Phase::Done(r) => Some(r),
            _ => None,
        }
    }

    /// The app's linear memory (for debugging tools such as a memory dump command).
    pub fn memory(&self) -> &[u8] {
        match self.store.data().memory {
            Some(m) => m.data(&self.store),
            None => &[],
        }
    }
}

/// Rough heap need of a loaded module, excluding linear memory. Fitted to measurements on a
/// 64-bit host: a fixed part for engine, store and instance, about
/// twice the code section for the translated bytecode, the data segments, and per-function and
/// per-import bookkeeping. Within about 15% for modules from 1 KB to 110 KB.
fn estimate_heap(info: &ModuleInfo<'_>, imports: u32) -> usize {
    18 * 1024
        + info.code_bytes as usize * 2
        + info.data_bytes as usize
        + info.functions as usize * 120
        + imports as usize * 250
}

/// Heap estimate for a module that is not loaded yet; see [`AppStats::heap_estimate_bytes`].
/// Includes the linear memory unless it is imported (and may thus be supplied by the embedder).
pub fn estimate_heap_bytes(info: &ModuleInfo<'_>) -> usize {
    let imports = info
        .imports
        .iter()
        .filter(|i| i.kind == wasm::ImportKind::Func)
        .count() as u32;
    let memory = match info.memory {
        Some(m) if !m.imported => m.initial_bytes as usize,
        _ => 0,
    };
    estimate_heap(info, imports) + memory
}

// ------------------------------------------------------------------------------------------
// the runner

fn trap_reason(e: &wasmi::Error) -> ExitReason {
    let trap = match e.as_trap_code() {
        Some(TrapCode::UnreachableCodeReached) => Trap::Unreachable,
        Some(TrapCode::MemoryOutOfBounds) => Trap::MemoryOutOfBounds,
        Some(TrapCode::TableOutOfBounds) => Trap::TableOutOfBounds,
        Some(TrapCode::IndirectCallToNull) => Trap::IndirectCallToNull,
        Some(TrapCode::IntegerDivisionByZero) => Trap::DivisionByZero,
        Some(TrapCode::IntegerOverflow) => Trap::IntegerOverflow,
        Some(TrapCode::BadConversionToInteger) => Trap::BadConversion,
        Some(TrapCode::StackOverflow) => Trap::StackOverflow,
        Some(TrapCode::BadSignature) => Trap::BadSignature,
        Some(TrapCode::OutOfSystemMemory) | Some(TrapCode::GrowthOperationLimited) => {
            Trap::OutOfMemory
        }
        Some(TrapCode::OutOfFuel) | None => {
            log::warn!("app stopped by engine error: {e}");
            Trap::Engine
        }
    };
    ExitReason::Trap(trap)
}

impl App<'_> {
    /// Runs the interpreter with the host reachable from host functions.
    fn enter<H: Host>(
        &mut self,
        host: &mut H,
        f: impl FnOnce(&mut Store<State>) -> Result<ResumableCall, wasmi::Error>,
    ) -> Result<ResumableCall, wasmi::Error> {
        let dyn_host: &mut dyn Host = host;
        // SAFETY (lifetime erasure): the pointer is stored only for the duration of `f`, during
        // which `host` stays mutably borrowed by this function and is not used otherwise; it is
        // cleared before returning. Host functions run only inside `f`.
        let ptr: NonNull<dyn Host> = unsafe {
            core::mem::transmute::<NonNull<dyn Host + '_>, NonNull<dyn Host + 'static>>(
                NonNull::from(dyn_host),
            )
        };
        self.store.data_mut().host = Some(ptr);
        let _ = self.store.set_fuel(self.budget);
        let result = f(&mut self.store);
        self.store.data_mut().host = None;
        let left = self.store.get_fuel().unwrap_or(0);
        let unpaid = core::mem::take(&mut self.store.data_mut().unpaid_fuel);
        let used = self.budget.saturating_sub(left) + unpaid;
        self.budget = left;
        self.since_suspend += used;
        self.since_rest += used;
        self.store.data_mut().stats.fuel += used;
        host.fuel_used(used);
        result
    }

    /// Turns the outcome of an interpreter entry into the next phase.
    fn settle(&mut self, result: Result<ResumableCall, wasmi::Error>) {
        self.phase = match result {
            Ok(ResumableCall::Finished) => Phase::Done(ExitReason::Exited(0)),
            Ok(ResumableCall::OutOfFuel(call)) => {
                self.store.data_mut().stats.slices += 1;
                Phase::OutOfFuel(call)
            }
            Ok(ResumableCall::HostTrap(call)) => match self.store.data_mut().stop.take() {
                Some((func, Stop::Suspend(op))) => Phase::Blocked(call, op, func),
                Some((_, Stop::Exit(reason))) => Phase::Done(reason),
                Some((func, Stop::Fault(kind))) => Phase::Done(ExitReason::Fault(Fault {
                    func: func.name(),
                    kind,
                })),
                None => Phase::Done(trap_reason(call.host_error())),
            },
            Err(e) => Phase::Done(trap_reason(&e)),
        };
    }

    /// Runs the app until it ends.
    ///
    /// The guest executes in slices of `Limits::slice_fuel`; between slices the runner yields to
    /// the executor. Blocking guest calls await the corresponding [`Host`] future. A
    /// [`Control::kill`] is honoured at the next slice boundary or immediately while the guest is
    /// parked (the host future is dropped). [`Control::pause`] stops slices until resumed.
    ///
    /// When the app ends, every handle it still holds is closed through the host and audio is
    /// stopped, whatever the reason. The call is cancel-safe at slice boundaries: dropping the
    /// future and calling `run` again continues the app; a blocking host call that was in flight
    /// is issued again, and no cleanup happens until `run` is driven to completion (or
    /// [`App::cleanup`] is called). Calling `run` after the end returns the same reason.
    pub async fn run<H: Host>(&mut self, host: &mut H, control: &Control) -> ExitReason {
        loop {
            if let Phase::Done(reason) = &self.phase {
                let reason = reason.clone();
                self.cleanup(host).await;
                return reason;
            }
            if control.kill_requested() {
                self.phase = Phase::Done(ExitReason::Killed);
                continue;
            }
            if control.is_paused() {
                control.changed().await;
                continue;
            }
            match core::mem::replace(&mut self.phase, Phase::Busy) {
                Phase::Start => {
                    self.budget = self.store.data().limits.slice_fuel.max(1);
                    let entry = self.entry;
                    let r = self.enter(host, |store| entry.call_resumable(store, &[], &mut []));
                    self.settle(r);
                }
                Phase::OutOfFuel(call) => {
                    let limits = &self.store.data().limits;
                    let (watchdog, burst, rest_ms, slice) = (
                        limits.watchdog_fuel,
                        limits.burst_fuel,
                        limits.rest_ms,
                        limits.slice_fuel.max(1),
                    );
                    if watchdog != 0 && self.since_suspend >= watchdog {
                        drop(call);
                        self.phase = Phase::Done(ExitReason::Watchdog);
                        continue;
                    }
                    // Park the call while awaiting so that dropping this future loses nothing.
                    self.phase = Phase::OutOfFuel(call);
                    if burst != 0 && self.since_rest >= burst {
                        self.since_rest = 0;
                        self.store.data_mut().stats.throttles += 1;
                        if let Either::First(()) =
                            select(control.killed(), host.sleep_ms(rest_ms)).await
                        {
                            continue;
                        }
                    } else {
                        yield_now().await;
                    }
                    if control.kill_requested() || control.is_paused() {
                        continue;
                    }
                    let Phase::OutOfFuel(call) = core::mem::replace(&mut self.phase, Phase::Busy)
                    else {
                        unreachable!()
                    };
                    self.budget = slice.max(call.required_fuel());
                    let r = self.enter(host, |store| call.resume(store, &mut []));
                    self.settle(r);
                }
                Phase::Blocked(call, op, func) => {
                    self.phase = Phase::Blocked(call, op, func);
                    let result = match select(control.killed(), self.perform(host, op)).await {
                        Either::First(()) => continue,
                        Either::Second(v) => v,
                    };
                    let st = self.store.data_mut();
                    st.stats.suspends += 1;
                    self.since_suspend = 0;
                    if op.rests() {
                        self.since_rest = 0;
                    }
                    // The guest keeps the remainder of its slice; an exhausted slice yields
                    // first so that a loop of instantly-completing calls cannot starve others.
                    if self.budget == 0 {
                        self.store.data_mut().stats.slices += 1;
                        yield_now().await;
                        self.budget = self.store.data().limits.slice_fuel.max(1);
                    }
                    while control.is_paused() && !control.kill_requested() {
                        control.changed().await;
                    }
                    let Phase::Blocked(call, _, _) =
                        core::mem::replace(&mut self.phase, Phase::Busy)
                    else {
                        unreachable!()
                    };
                    if control.kill_requested() {
                        drop(call);
                        self.phase = Phase::Done(ExitReason::Killed);
                        continue;
                    }
                    let vals: &[Val] = match (&result, func.desc().ret) {
                        (_, Ret::Unit | Ret::Never) => &[],
                        (v, _) => core::slice::from_ref(v),
                    };
                    let r = self.enter(host, |store| call.resume(store, vals, &mut []));
                    self.settle(r);
                }
                Phase::Done(_) | Phase::Busy => {
                    // `Done` is handled above; `Busy` can only be seen after a panic unwound
                    // through an interpreter entry.
                    self.phase = Phase::Done(ExitReason::Trap(Trap::Engine));
                }
            }
        }
    }

    /// Closes every handle the app still holds and stops its audio. Called by [`App::run`] when
    /// the app ends; idempotent. Call it yourself only if you abandon an app without driving
    /// `run` to completion.
    pub async fn cleanup<H: Host>(&mut self, host: &mut H) {
        for i in 0..MAX_HANDLES {
            let slot = self.store.data().handles.slots[i];
            match slot.kind {
                HandleKind::Free => continue,
                HandleKind::File => host.fs_close(slot.host_id).await,
                HandleKind::Http => host.http_close(slot.host_id).await,
            }
            self.store.data_mut().handles.slots[i].kind = HandleKind::Free;
        }
        if !matches!(self.phase, Phase::Done(_)) {
            self.phase = Phase::Done(ExitReason::Killed);
        }
        if !self.cleaned {
            self.cleaned = true;
            host.audio_stop();
        }
    }

    /// Performs a blocking operation for the parked guest and returns the value to resume with.
    async fn perform<H: Host>(&mut self, host: &mut H, op: Op) -> Val {
        let memory = self.store.data().memory;
        let (mem, st): (&mut [u8], &mut State) = match memory {
            Some(m) => m.data_and_store_mut(&mut self.store),
            None => (&mut [], self.store.data_mut()),
        };
        fn code(r: Result<i32, Errno>) -> Val {
            Val::I32(r.unwrap_or_else(|e| e.code()))
        }
        fn unit(r: Result<(), Errno>) -> Result<i32, Errno> {
            r.map(|()| 0)
        }
        // Ranges were validated when the call was made and memory never shrinks, so plain
        // indexing cannot fail; paths and keys were validated as UTF-8 by the same call.
        fn text(mem: &[u8], b: Buf) -> &str {
            core::str::from_utf8(&mem[b.range()]).unwrap_or("")
        }
        match op {
            Op::Sleep(ms) => {
                host.sleep_ms(ms).await;
                Val::I32(0)
            }
            Op::Frame => {
                let dt = host.present().await;
                st.stats.frames += 1;
                Val::I32(dt.min(i32::MAX as u32) as i32)
            }
            Op::WaitEvent { timeout, out } => match host.wait_event(timeout).await {
                Some(ev) => {
                    write_event(mem, out, ev);
                    Val::I32(1)
                }
                None => Val::I32(0),
            },
            Op::PlayPcm { buf, rate, volume } => {
                code(unit(host.play_pcm(&mem[buf.range()], rate, volume).await))
            }
            Op::PlayFile { path, volume } => {
                code(unit(host.play_file(text(mem, path), volume).await))
            }
            Op::AudioWait(timeout) => Val::I32(host.audio_wait(timeout).await as i32),
            Op::Record { out, rate, max_ms } => {
                let r = host.record(&mut mem[out.range()], rate, max_ms).await;
                if let Ok(n) = r {
                    let ms = (n as u64 * 500 / rate.max(1) as u64) as u32;
                    st.stats.record_ms = st.stats.record_ms.saturating_add(ms);
                    st.record_quota_ms = st.record_quota_ms.saturating_sub(ms);
                }
                code(r.map(|n| n.min(out.len as usize) as i32))
            }
            Op::RecordFile { path, rate, max_ms } => {
                let r = host.record_file(text(mem, path), rate, max_ms).await;
                if let Ok(ms) = r {
                    let ms = ms.min(max_ms);
                    st.stats.record_ms = st.stats.record_ms.saturating_add(ms);
                    st.record_quota_ms = st.record_quota_ms.saturating_sub(ms);
                    let bytes = ms as u64 * rate as u64 * 2 / 1000 + 44;
                    st.stats.file_bytes_written += bytes;
                    st.file_quota = st.file_quota.saturating_sub(bytes);
                }
                code(r.map(|ms| ms.min(i32::MAX as u32) as i32))
            }
            Op::FsOpen { path, flags } => {
                let r = match host.fs_open(text(mem, path), flags).await {
                    Ok(id) => match st.handles.open(HandleKind::File, id) {
                        Some(h) => Ok(h),
                        None => {
                            host.fs_close(id).await;
                            Err(Errno::Limit)
                        }
                    },
                    Err(e) => Err(e),
                };
                code(r)
            }
            Op::FsRead { slot, out } => {
                let id = st.handles.slots[slot].host_id;
                let r = host.fs_read(id, &mut mem[out.range()]).await;
                code(r.map(|n| n.min(out.len as usize) as i32))
            }
            Op::FsWrite { slot, data } => {
                let id = st.handles.slots[slot].host_id;
                let allowed = (data.len as u64).min(st.file_quota) as usize;
                if allowed == 0 && data.len != 0 {
                    return code(Err(Errno::Limit));
                }
                let range = data.ptr as usize..data.ptr as usize + allowed;
                let r = host.fs_write(id, &mem[range]).await;
                if let Ok(n) = r {
                    let n = n.min(allowed) as u64;
                    st.file_quota -= n;
                    st.stats.file_bytes_written += n;
                }
                code(r.map(|n| n.min(allowed) as i32))
            }
            Op::FsSeek { slot, pos } => {
                let id = st.handles.slots[slot].host_id;
                match host.fs_seek(id, pos).await {
                    Ok(p) => Val::I64(p.min(i64::MAX as u64) as i64),
                    Err(e) => Val::I64(e.code() as i64),
                }
            }
            Op::FsClose { slot } => {
                let id = st.handles.slots[slot].host_id;
                host.fs_close(id).await;
                st.handles.slots[slot].kind = HandleKind::Free;
                Val::I32(0)
            }
            Op::FsRemove { path } => code(unit(host.fs_remove(text(mem, path)).await)),
            Op::FsMkdir { path } => code(unit(host.fs_mkdir(text(mem, path)).await)),
            Op::FsRename { from, to } => {
                code(unit(host.fs_rename(text(mem, from), text(mem, to)).await))
            }
            Op::FsStat { path, out } => match host.fs_stat(text(mem, path)).await {
                Ok(stat) => {
                    let o = out as usize;
                    mem[o..o + 4].copy_from_slice(&stat.size.to_le_bytes());
                    let kind: u32 = if stat.is_dir { 2 } else { 1 };
                    mem[o + 4..o + 8].copy_from_slice(&kind.to_le_bytes());
                    Val::I32(0)
                }
                Err(e) => Val::I32(e.code()),
            },
            Op::FsList { path, out } => {
                let Some((path, out)) = split(mem, path, out) else {
                    return code(Err(Errno::Inval));
                };
                let path = core::str::from_utf8(path).unwrap_or("");
                code(host.fs_list(path, out).await.map(clamp_len))
            }
            Op::KvGet { key, out } => {
                let Some((key, out)) = split(mem, key, out) else {
                    return code(Err(Errno::Inval));
                };
                let key = core::str::from_utf8(key).unwrap_or("");
                code(host.kv_get(key, out).await.map(clamp_len))
            }
            Op::KvSet { key, value } => {
                code(unit(host.kv_set(text(mem, key), &mem[value.range()]).await))
            }
            Op::KvRemove { key } => code(unit(host.kv_remove(text(mem, key)).await)),
            Op::HttpRequest {
                method,
                url,
                headers,
                body,
                timeout,
            } => {
                st.stats.http_requests += 1;
                let req = HttpRequest {
                    method,
                    url: text(mem, url),
                    headers: text(mem, headers),
                    body: &mem[body.range()],
                    timeout_ms: timeout,
                };
                let r = match host.http_request(req).await {
                    Ok(resp) => match st.handles.open(HandleKind::Http, resp.id) {
                        Some(h) => {
                            let slot = &mut st.handles.slots[(h & 0xff) as usize - 1];
                            slot.status = resp.status;
                            slot.budget = st.limits.max_http_response_bytes;
                            Ok(h)
                        }
                        None => {
                            host.http_close(resp.id).await;
                            Err(Errno::Limit)
                        }
                    },
                    Err(e) => Err(e),
                };
                code(r)
            }
            Op::HttpRead { slot, out } => {
                let s = st.handles.slots[slot];
                let allowed = out.len.min(s.budget) as usize;
                if allowed == 0 && out.len != 0 {
                    return code(Err(Errno::Limit));
                }
                let range = out.ptr as usize..out.ptr as usize + allowed;
                let r = host.http_read(s.host_id, &mut mem[range]).await;
                if let Ok(n) = r {
                    let n = n.min(allowed);
                    st.handles.slots[slot].budget -= n as u32;
                    st.stats.http_bytes_received += n as u64;
                }
                code(r.map(|n| n.min(allowed) as i32))
            }
            Op::HttpClose { slot } => {
                let id = st.handles.slots[slot].host_id;
                host.http_close(id).await;
                st.handles.slots[slot].kind = HandleKind::Free;
                Val::I32(0)
            }
        }
    }
}

fn clamp_len(n: usize) -> i32 {
    n.min(i32::MAX as usize) as i32
}

/// Borrows an input range and an output range of guest memory at once; `None` if they overlap.
fn split(mem: &mut [u8], input: Buf, output: Buf) -> Option<(&[u8], &mut [u8])> {
    let (i, o) = (input.range(), output.range());
    if i.is_empty() || o.is_empty() {
        // An empty range overlaps nothing.
        if i.is_empty() {
            return Some((&[], &mut mem[o]));
        }
        let (a, b) = mem.split_at_mut(i.end);
        return Some((&a[i], &mut b[..0]));
    }
    if i.end <= o.start {
        let (a, b) = mem.split_at_mut(o.start);
        Some((&a[i], &mut b[..o.end - o.start]))
    } else if o.end <= i.start {
        let (a, b) = mem.split_at_mut(i.start);
        Some((&b[..i.end - i.start], &mut a[o]))
    } else {
        None
    }
}

fn write_event(mem: &mut [u8], out: u32, ev: Event) {
    let o = out as usize;
    mem[o..o + EVENT_SIZE].copy_from_slice(&ev.to_abi());
}

// ------------------------------------------------------------------------------------------
// host functions (synchronous part)

/// Checked access to guest memory for one host call.
struct Guest<'a> {
    mem: &'a mut [u8],
}

impl Guest<'_> {
    fn buf(&self, ptr: i32, len: i32) -> Result<Buf, FaultKind> {
        let (ptr, len) = (ptr as u32, len as u32);
        if len == 0 {
            // Empty buffers carry no address (C passes NULL, Rust a dangling pointer).
            return Ok(Buf { ptr: 0, len: 0 });
        }
        let end = ptr as u64 + len as u64;
        if end > self.mem.len() as u64 {
            return Err(FaultKind::OutOfBounds {
                ptr,
                len,
                memory: self.mem.len() as u32,
            });
        }
        Ok(Buf { ptr, len })
    }

    fn bytes(&self, ptr: i32, len: i32) -> Result<&[u8], FaultKind> {
        Ok(&self.mem[self.buf(ptr, len)?.range()])
    }

    fn bytes_mut(&mut self, ptr: i32, len: i32) -> Result<&mut [u8], FaultKind> {
        let b = self.buf(ptr, len)?;
        Ok(&mut self.mem[b.range()])
    }

    /// A string argument: out-of-bounds is a fault, malformed UTF-8 an `Inval` error.
    fn str(&self, ptr: i32, len: i32) -> Result<Result<&str, Errno>, FaultKind> {
        Ok(core::str::from_utf8(self.bytes(ptr, len)?).map_err(|_| Errno::Inval))
    }

    /// A string argument that must be valid; returns the checked range for later use.
    fn str_buf(&self, ptr: i32, len: i32, max: usize) -> Result<Result<Buf, Errno>, FaultKind> {
        let b = self.buf(ptr, len)?;
        if b.len as usize > max {
            return Ok(Err(Errno::TooBig));
        }
        Ok(core::str::from_utf8(&self.mem[b.range()])
            .map(|_| b)
            .map_err(|_| Errno::Inval))
    }

    /// A path argument: validated and normalised (leading and trailing `/` removed).
    fn path(&self, ptr: i32, len: i32, max: usize) -> Result<Result<Buf, Errno>, FaultKind> {
        let b = match self.str_buf(ptr, len, max)? {
            Ok(b) => b,
            Err(e) => return Ok(Err(e)),
        };
        let s = &self.mem[b.range()];
        let lead = s.iter().take_while(|&&c| c == b'/').count();
        let trail = s[lead..].iter().rev().take_while(|&&c| c == b'/').count();
        let inner = &s[lead..s.len() - trail];
        let bad = inner.iter().any(|&c| c < 0x20 || c == b'\\' || c == 0x7f)
            || (!inner.is_empty()
                && inner
                    .split(|&c| c == b'/')
                    .any(|part| part.is_empty() || part == b"." || part == b".."));
        if bad {
            return Ok(Err(Errno::Inval));
        }
        Ok(Ok(Buf {
            ptr: if inner.is_empty() {
                0
            } else {
                b.ptr + lead as u32
            },
            len: inner.len() as u32,
        }))
    }
}

fn cut_str(s: &[u8], max: usize) -> &str {
    let s = &s[..s.len().min(max)];
    match core::str::from_utf8(s) {
        Ok(s) => s,
        // Keep the valid prefix (also handles a cut inside a multi-byte character).
        Err(e) => core::str::from_utf8(&s[..e.valid_up_to()]).unwrap_or(""),
    }
}

fn coord(v: i32) -> i32 {
    v.clamp(-COORD_MAX, COORD_MAX)
}

fn color(v: i32) -> u16 {
    v as u16
}

fn timeout(ms: i32) -> Option<u32> {
    if ms < 0 {
        None
    } else {
        Some(ms as u32)
    }
}

enum Out {
    Unit,
    I32(i32),
    I64(i64),
}

impl From<i32> for Out {
    fn from(v: i32) -> Self {
        Out::I32(v)
    }
}

impl From<Errno> for Out {
    fn from(e: Errno) -> Self {
        Out::I32(e.code())
    }
}

impl From<Result<(), Errno>> for Out {
    fn from(r: Result<(), Errno>) -> Self {
        Out::I32(r.map_or_else(|e| e.code(), |()| 0))
    }
}

/// Evaluates a `Result<T, Errno>`; on error returns the code to the guest.
macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return Ok(Out::I32(Errno::code(e))),
        }
    };
}

/// The trampoline registered for every imported function.
fn host_call(
    func: ApiFn,
    mut caller: Caller<'_, State>,
    args: &[Val],
    rets: &mut [Val],
) -> Result<(), wasmi::Error> {
    let memory = caller.data().memory;
    let mut extra_fuel = HOST_CALL_FUEL;
    let result = {
        let (mem, st): (&mut [u8], &mut State) = match memory {
            Some(m) => m.data_and_store_mut(&mut caller),
            None => (&mut [], caller.data_mut()),
        };
        st.stats.host_calls += 1;
        let guest = Guest { mem };
        match (check_buffers(func, &guest, args), st.host) {
            (Err(fault), _) => Err(Stop::Fault(fault)),
            // SAFETY: `host` is set by `App::enter` for exactly the duration of the interpreter
            // entry this call happens in, from a `&mut H` that is not used otherwise meanwhile.
            (Ok(()), Some(ptr)) => {
                let host: &mut dyn Host = unsafe { &mut *ptr.as_ptr() };
                sync_call(func, host, st, guest, args, &mut extra_fuel)
            }
            // Only reachable from a start function, which must not call the host.
            (Ok(()), None) => Err(Stop::Exit(ExitReason::Trap(Trap::Engine))),
        }
    };
    // Charge work done on the guest's behalf so that host calls cannot be used to dodge the
    // slice budget and the watchdog.
    if let Ok(fuel) = caller.get_fuel() {
        let paid = fuel.min(extra_fuel);
        let _ = caller.set_fuel(fuel - paid);
        // What the current slice cannot pay is still accounted (see `App::enter`), so the
        // total does not depend on where slices happen to end.
        caller.data_mut().unpaid_fuel += extra_fuel - paid;
    }
    match result {
        Ok(Out::Unit) => Ok(()),
        Ok(Out::I32(v)) => {
            if let Some(r) = rets.first_mut() {
                *r = Val::I32(v);
            }
            Ok(())
        }
        Ok(Out::I64(v)) => {
            if let Some(r) = rets.first_mut() {
                *r = Val::I64(v);
            }
            Ok(())
        }
        Err(stop) => {
            caller.data_mut().stop = Some((func, stop));
            Err(wasmi::Error::host(HostStop))
        }
    }
}

/// Bounds-checks every `(pointer, length)` pair of a call before anything else happens, so a bad
/// buffer is always reported as a fault, whatever the other arguments are. Pointers to
/// fixed-size structs (no length parameter) are checked by the individual functions.
fn check_buffers(func: ApiFn, guest: &Guest<'_>, args: &[Val]) -> Result<(), FaultKind> {
    let params = func.desc().params;
    for (i, p) in params.iter().enumerate() {
        let is_ptr = matches!(p.ty, api::Ty::Str | api::Ty::Ptr | api::Ty::Out);
        if is_ptr && params.get(i + 1).map(|n| n.ty) == Some(api::Ty::Len) {
            if let (Some(Val::I32(ptr)), Some(Val::I32(len))) = (args.get(i), args.get(i + 1)) {
                guest.buf(*ptr, *len)?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn sync_call(
    func: ApiFn,
    host: &mut dyn Host,
    st: &mut State,
    mut g: Guest<'_>,
    args: &[Val],
    fuel: &mut u64,
) -> Result<Out, Stop> {
    let a = |i: usize| match args.get(i) {
        Some(Val::I32(v)) => *v,
        _ => 0,
    };
    let a64 = |i: usize| match args.get(i) {
        Some(Val::I64(v)) => *v,
        _ => 0,
    };
    let lim = &st.limits;
    Ok(match func {
        // ---------------------------------------------------------------- system
        ApiFn::api_version => API_VERSION.into(),
        ApiFn::log => {
            let bytes = g.bytes(a(1), a(2))?;
            *fuel += bytes.len().min(lim.max_log_line) as u64 / 4;
            let now = host.now_ms();
            if now.saturating_sub(st.log_window_start) >= 1000 {
                st.log_window_start = now;
                st.log_window_count = 0;
            }
            st.log_window_count += 1;
            if st.log_window_count > lim.max_log_lines_per_sec {
                st.stats.log_lines_dropped += 1;
            } else {
                host.log(LogLevel::from_abi(a(0)), cut_str(bytes, lim.max_log_line));
            }
            Out::Unit
        }
        ApiFn::abort => {
            let msg = cut_str(g.bytes(a(0), a(1))?, 512).to_string();
            return Err(Stop::Exit(ExitReason::Panic(msg)));
        }
        ApiFn::exit => return Err(Stop::Exit(ExitReason::Exited(a(0)))),
        ApiFn::arg => {
            let out = g.bytes_mut(a(0), a(1))?;
            let arg = st.arg.as_bytes();
            let n = arg.len().min(out.len());
            out[..n].copy_from_slice(&arg[..n]);
            (arg.len() as i32).into()
        }
        ApiFn::launch => {
            let app = tri!(g.str_buf(a(0), a(1), lim.max_path)?);
            let arg = tri!(g.str_buf(a(2), a(3), 1024)?);
            if app.len == 0 {
                return Ok(Errno::Inval.into());
            }
            let text = |b: Buf| cut_str(&g.mem[b.range()], usize::MAX).to_string();
            return Err(Stop::Exit(ExitReason::Launch {
                app: text(app),
                arg: text(arg),
            }));
        }
        ApiFn::now_ms => Out::I64(host.now_ms() as i64),
        ApiFn::unix_time => Out::I64(host.wall_clock().map_or(0, |w| w.unix_secs)),
        ApiFn::local_time => {
            let out = g.bytes_mut(a(0), DATETIME_SIZE as i32)?;
            match host.wall_clock() {
                Some(w) => {
                    let dt = DateTime::from_unix(w.unix_secs, w.utc_offset_secs);
                    out.copy_from_slice(&dt.to_abi());
                    1.into()
                }
                None => {
                    out.fill(0);
                    0.into()
                }
            }
        }
        ApiFn::sleep_ms => return Err(Stop::Suspend(Op::Sleep(a(0).max(0) as u32))),
        ApiFn::random => (host.random() as i32).into(),
        ApiFn::battery => match host.battery() {
            Some(b) => (b.percent.min(100) as i32
                + if b.charging { abi::BATTERY_CHARGING } else { 0 })
            .into(),
            None => Errno::Unsupported.into(),
        },
        ApiFn::backlight => host.set_backlight(a(0).clamp(0, 100) as u8).into(),
        ApiFn::vibrate => host.vibrate(a(0).clamp(0, 2000) as u32).into(),
        ApiFn::caps => host.caps().bits().into(),
        ApiFn::info => {
            let c = host.caps();
            let v = match a(0) {
                0 => c.psram_kib,
                1 => c.speaker_max_hz,
                2 => c.mic_max_hz,
                3 => c.corner_radius as u32,
                4 => c.keys as u32,
                5 => c.frame_ms as u32,
                _ => return Ok(Errno::Inval.into()),
            };
            (v.min(i32::MAX as u32) as i32).into()
        }
        ApiFn::board => {
            let out = g.bytes_mut(a(0), a(1))?;
            let name = host.board_name().as_bytes();
            let n = name.len().min(out.len());
            out[..n].copy_from_slice(&name[..n]);
            (name.len() as i32).into()
        }

        // ---------------------------------------------------------------- display
        ApiFn::width => (host.screen_size().0 as i32).into(),
        ApiFn::height => (host.screen_size().1 as i32).into(),
        ApiFn::clear => {
            *fuel += 300;
            host.clear(color(a(0)));
            Out::Unit
        }
        ApiFn::pixel => {
            host.draw(
                Shape::Pixel {
                    x: coord(a(0)),
                    y: coord(a(1)),
                },
                color(a(2)),
            );
            Out::Unit
        }
        ApiFn::line => {
            *fuel += 30;
            host.draw(
                Shape::Line {
                    x0: coord(a(0)),
                    y0: coord(a(1)),
                    x1: coord(a(2)),
                    y1: coord(a(3)),
                    width: a(4).clamp(1, 16) as u8,
                },
                color(a(5)),
            );
            Out::Unit
        }
        ApiFn::rect | ApiFn::fill_rect => {
            let (w, h) = (coord(a(2)), coord(a(3)));
            *fuel += area_fuel(w, h);
            host.draw(
                Shape::Rect {
                    x: coord(a(0)),
                    y: coord(a(1)),
                    w,
                    h,
                    filled: func == ApiFn::fill_rect,
                },
                color(a(4)),
            );
            Out::Unit
        }
        ApiFn::round_rect | ApiFn::fill_round_rect => {
            let (w, h) = (coord(a(2)), coord(a(3)));
            *fuel += area_fuel(w, h);
            host.draw(
                Shape::RoundRect {
                    x: coord(a(0)),
                    y: coord(a(1)),
                    w,
                    h,
                    r: a(4).clamp(0, COORD_MAX),
                    filled: func == ApiFn::fill_round_rect,
                },
                color(a(5)),
            );
            Out::Unit
        }
        ApiFn::circle | ApiFn::fill_circle => {
            let r = a(2).clamp(0, COORD_MAX);
            *fuel += area_fuel(2 * r, 2 * r);
            host.draw(
                Shape::Circle {
                    cx: coord(a(0)),
                    cy: coord(a(1)),
                    r,
                    filled: func == ApiFn::fill_circle,
                },
                color(a(3)),
            );
            Out::Unit
        }
        ApiFn::fill_triangle => {
            *fuel += 300;
            host.draw(
                Shape::Triangle {
                    x0: coord(a(0)),
                    y0: coord(a(1)),
                    x1: coord(a(2)),
                    y1: coord(a(3)),
                    x2: coord(a(4)),
                    y2: coord(a(5)),
                },
                color(a(6)),
            );
            Out::Unit
        }
        ApiFn::text => {
            let s = cut_str(g.bytes(a(2), a(3))?, lim.max_text_bytes);
            *fuel += s.len() as u64 * 20;
            host.text(
                coord(a(0)),
                coord(a(1)),
                s,
                Font::from_abi(a(4)),
                color(a(5)),
            )
            .into()
        }
        ApiFn::text_width => {
            let s = cut_str(g.bytes(a(0), a(1))?, lim.max_text_bytes);
            *fuel += s.len() as u64 * 2;
            host.text_width(s, Font::from_abi(a(2))).into()
        }
        ApiFn::font_height => host.font_height(Font::from_abi(a(0))).into(),
        ApiFn::blit => {
            let (w, h) = (a(2), a(3));
            let pixels = g.bytes(a(4), a(5))?;
            if !(1..=1024).contains(&w) || !(1..=1024).contains(&h) {
                return Ok(Errno::Inval.into());
            }
            let need = w as usize * h as usize * 2;
            if pixels.len() < need {
                return Ok(Errno::Inval.into());
            }
            let scale = a(7).clamp(1, 8) as u8;
            *fuel += (need as u64 / 2) * (scale as u64 * scale as u64) / 8;
            host.blit(Blit {
                x: coord(a(0)),
                y: coord(a(1)),
                w: w as u32,
                h: h as u32,
                pixels: &pixels[..need],
                key: if (0..=0xffff).contains(&a(6)) {
                    Some(a(6) as u16)
                } else {
                    None
                },
                scale,
            });
            0.into()
        }
        ApiFn::frame => return Err(Stop::Suspend(Op::Frame)),

        // ---------------------------------------------------------------- input
        ApiFn::poll_event => {
            let out = g.buf(a(0), EVENT_SIZE as i32)?;
            match host.poll_event() {
                Some(ev) => {
                    write_event(g.mem, out.ptr, ev);
                    1.into()
                }
                None => 0.into(),
            }
        }
        ApiFn::wait_event => {
            let out = g.buf(a(1), EVENT_SIZE as i32)?;
            return Err(Stop::Suspend(Op::WaitEvent {
                timeout: timeout(a(0)),
                out: out.ptr,
            }));
        }
        ApiFn::touch => {
            let out = g.bytes_mut(a(0), POINT_SIZE as i32)?;
            match host.touch() {
                Some((x, y)) => {
                    out[0..2].copy_from_slice(&x.to_le_bytes());
                    out[2..4].copy_from_slice(&y.to_le_bytes());
                    1.into()
                }
                None => 0.into(),
            }
        }
        ApiFn::keys => (host.keys() as i32 & 7).into(),

        // ---------------------------------------------------------------- audio
        ApiFn::tone => {
            let (freq, ms, vol) = (a(0), a(1), a(2));
            if !(20..=20_000).contains(&freq) || ms < 0 {
                return Ok(Errno::Inval.into());
            }
            host.tone(
                freq as u32,
                (ms as u32).min(lim.max_tone_ms),
                vol.clamp(0, 100) as u8,
            )
            .into()
        }
        ApiFn::play_pcm => {
            let buf = g.buf(a(0), a(1) & !1)?;
            let rate = a(2);
            if !(8000..=48_000).contains(&rate) {
                return Ok(Errno::Inval.into());
            }
            *fuel += buf.len as u64 / 16;
            return Err(Stop::Suspend(Op::PlayPcm {
                buf,
                rate: rate as u32,
                volume: a(3).clamp(0, 100) as u8,
            }));
        }
        ApiFn::play_wav => {
            let image = g.buf(a(0), a(1))?;
            let Some(info) = wav::parse(&g.mem[image.range()]) else {
                return Ok(Errno::Inval.into());
            };
            if info.channels != 1 || info.bits != 16 || !(8000..=48_000).contains(&info.rate_hz) {
                return Ok(Errno::Inval.into());
            }
            *fuel += info.data_len as u64 / 16;
            return Err(Stop::Suspend(Op::PlayPcm {
                buf: Buf {
                    ptr: image.ptr + info.data_start as u32,
                    len: info.data_len as u32 & !1,
                },
                rate: info.rate_hz,
                volume: a(2).clamp(0, 100) as u8,
            }));
        }
        ApiFn::play_file => {
            let path = tri!(g.path(a(0), a(1), lim.max_path)?);
            return Err(Stop::Suspend(Op::PlayFile {
                path,
                volume: a(2).clamp(0, 100) as u8,
            }));
        }
        ApiFn::audio_wait => return Err(Stop::Suspend(Op::AudioWait(timeout(a(0))))),
        ApiFn::audio_stop => {
            host.audio_stop();
            0.into()
        }
        ApiFn::record | ApiFn::record_file => {
            let (rate, max_ms) = (a(2), a(3));
            if !(8000..=48_000).contains(&rate) || max_ms <= 0 {
                // still fault on a bad buffer first
                if func == ApiFn::record {
                    g.buf(a(0), a(1))?;
                }
                return Ok(Errno::Inval.into());
            }
            let mut max_ms = (max_ms as u32)
                .min(lim.max_record_ms)
                .min(st.record_quota_ms);
            if func == ApiFn::record {
                let out = g.buf(a(0), a(1) & !1)?;
                if max_ms == 0 {
                    return Ok(Errno::Limit.into());
                }
                return Err(Stop::Suspend(Op::Record {
                    out,
                    rate: rate as u32,
                    max_ms,
                }));
            }
            let path = tri!(g.path(a(0), a(1), lim.max_path)?);
            // The file may not exceed the remaining write quota.
            let quota_ms = st.file_quota.saturating_sub(44) * 1000 / (rate as u64 * 2);
            max_ms = max_ms.min(quota_ms.min(u32::MAX as u64) as u32);
            if max_ms == 0 || path.len == 0 {
                return Ok(if path.len == 0 {
                    Errno::Inval
                } else {
                    Errno::Limit
                }
                .into());
            }
            return Err(Stop::Suspend(Op::RecordFile {
                path,
                rate: rate as u32,
                max_ms,
            }));
        }

        // ---------------------------------------------------------------- files
        ApiFn::fs_open => {
            let path = tri!(g.path(a(0), a(1), lim.max_path)?);
            let Some(flags) = OpenFlags::from_abi(a(2)) else {
                return Ok(Errno::Inval.into());
            };
            if path.len == 0 {
                return Ok(Errno::Inval.into());
            }
            if st.handles.count(HandleKind::File) >= lim.max_open_files as usize
                || st.handles.count(HandleKind::Free) == 0
            {
                return Ok(Errno::Limit.into());
            }
            return Err(Stop::Suspend(Op::FsOpen { path, flags }));
        }
        ApiFn::fs_read => {
            let out = g.buf(a(1), a(2))?;
            let slot = tri!(st.handles.index(a(0), HandleKind::File));
            return Err(Stop::Suspend(Op::FsRead { slot, out }));
        }
        ApiFn::fs_write => {
            let data = g.buf(a(1), a(2))?;
            let slot = tri!(st.handles.index(a(0), HandleKind::File));
            return Err(Stop::Suspend(Op::FsWrite { slot, data }));
        }
        ApiFn::fs_seek => {
            let slot = match st.handles.index(a(0), HandleKind::File) {
                Ok(s) => s,
                Err(e) => return Ok(Out::I64(e.code() as i64)),
            };
            let off = a64(1);
            let pos = match a(2) {
                0 if off >= 0 => SeekFrom::Start(off as u64),
                1 => SeekFrom::Current(off),
                2 => SeekFrom::End(off),
                _ => return Ok(Out::I64(Errno::Inval.code() as i64)),
            };
            return Err(Stop::Suspend(Op::FsSeek { slot, pos }));
        }
        ApiFn::fs_close => {
            let slot = tri!(st.handles.index(a(0), HandleKind::File));
            return Err(Stop::Suspend(Op::FsClose { slot }));
        }
        ApiFn::fs_remove | ApiFn::fs_mkdir => {
            let path = tri!(g.path(a(0), a(1), lim.max_path)?);
            if path.len == 0 {
                return Ok(Errno::Inval.into());
            }
            return Err(Stop::Suspend(if func == ApiFn::fs_remove {
                Op::FsRemove { path }
            } else {
                Op::FsMkdir { path }
            }));
        }
        ApiFn::fs_rename => {
            let from = tri!(g.path(a(0), a(1), lim.max_path)?);
            let to = tri!(g.path(a(2), a(3), lim.max_path)?);
            if from.len == 0 || to.len == 0 {
                return Ok(Errno::Inval.into());
            }
            return Err(Stop::Suspend(Op::FsRename { from, to }));
        }
        ApiFn::fs_stat => {
            let out = g.buf(a(2), STAT_SIZE as i32)?;
            let path = tri!(g.path(a(0), a(1), lim.max_path)?);
            return Err(Stop::Suspend(Op::FsStat { path, out: out.ptr }));
        }
        ApiFn::fs_list => {
            let out = g.buf(a(2), a(3))?;
            let path = tri!(g.path(a(0), a(1), lim.max_path)?);
            return Err(Stop::Suspend(Op::FsList { path, out }));
        }

        // ---------------------------------------------------------------- settings
        ApiFn::kv_get | ApiFn::kv_remove | ApiFn::kv_set => {
            let extra = g.buf(a(2), a(3));
            let key = tri!(g.str_buf(a(0), a(1), lim.max_kv_key)?);
            if key.len == 0 || g.mem[key.range()].iter().any(|&c| c < 0x20 || c == 0x7f) {
                return Ok(Errno::Inval.into());
            }
            return Err(Stop::Suspend(match func {
                ApiFn::kv_get => Op::KvGet { key, out: extra? },
                ApiFn::kv_set => {
                    let value = extra?;
                    if value.len as usize > lim.max_kv_value {
                        return Ok(Errno::TooBig.into());
                    }
                    Op::KvSet { key, value }
                }
                _ => Op::KvRemove { key },
            }));
        }

        // ---------------------------------------------------------------- http
        ApiFn::http_request => {
            let body = g.buf(a(5), a(6))?;
            let url = tri!(g.str_buf(a(1), a(2), lim.max_url)?);
            let headers = tri!(g.str_buf(a(3), a(4), lim.max_http_headers)?);
            let Some(method) = Method::from_abi(a(0)) else {
                return Ok(Errno::Inval.into());
            };
            let url_text = &g.mem[url.range()];
            let scheme_ok = url_text.starts_with(b"http://") || url_text.starts_with(b"https://");
            if !scheme_ok || url_text.iter().any(|&c| c <= 0x20 || c == 0x7f) {
                return Ok(Errno::Inval.into());
            }
            if g.mem[headers.range()].iter().any(|&c| c == b'\r' || c == 0) {
                return Ok(Errno::Inval.into());
            }
            if body.len as usize > lim.max_http_request_body {
                return Ok(Errno::TooBig.into());
            }
            if st.handles.count(HandleKind::Http) >= lim.max_open_http as usize
                || st.handles.count(HandleKind::Free) == 0
                || st.stats.http_requests >= lim.max_http_requests
            {
                return Ok(Errno::Limit.into());
            }
            let timeout = match a(7) {
                t if t <= 0 => lim.http_timeout_default_ms,
                t => (t as u32).min(lim.http_timeout_max_ms),
            };
            return Err(Stop::Suspend(Op::HttpRequest {
                method,
                url,
                headers,
                body,
                timeout,
            }));
        }
        ApiFn::http_status => {
            let slot = tri!(st.handles.index(a(0), HandleKind::Http));
            (st.handles.slots[slot].status as i32).into()
        }
        ApiFn::http_header => {
            let out = g.buf(a(3), a(4))?;
            let name = tri!(g.str_buf(a(1), a(2), 64)?);
            let slot = tri!(st.handles.index(a(0), HandleKind::Http));
            let id = st.handles.slots[slot].host_id;
            let Some((name, out)) = split(g.mem, name, out) else {
                return Ok(Errno::Inval.into());
            };
            let name = core::str::from_utf8(name).unwrap_or("");
            match host.http_header(id, name, out) {
                Ok(n) => clamp_len(n).into(),
                Err(e) => e.into(),
            }
        }
        ApiFn::http_read => {
            let out = g.buf(a(1), a(2))?;
            let slot = tri!(st.handles.index(a(0), HandleKind::Http));
            return Err(Stop::Suspend(Op::HttpRead { slot, out }));
        }
        ApiFn::http_close => {
            let slot = tri!(st.handles.index(a(0), HandleKind::Http));
            return Err(Stop::Suspend(Op::HttpClose { slot }));
        }

        // ---------------------------------------------------------------- json
        ApiFn::json_get => {
            let out = g.buf(a(4), a(5))?;
            let text = g.buf(a(0), a(1))?;
            let path = g.str(a(2), a(3))?;
            let mut path_copy = [0u8; 128];
            let path = match path {
                Ok(p) if p.len() <= path_copy.len() => {
                    path_copy[..p.len()].copy_from_slice(p.as_bytes());
                    core::str::from_utf8(&path_copy[..p.len()]).unwrap_or("")
                }
                Ok(_) => return Ok(Errno::TooBig.into()),
                Err(e) => return Ok(e.into()),
            };
            *fuel += text.len as u64 / 2;
            let Some((text, out)) = split(g.mem, text, out) else {
                return Ok(Errno::Inval.into());
            };
            match json::get(text, path, out) {
                Ok(n) => clamp_len(n).into(),
                Err(e) => e.into(),
            }
        }
    })
}

fn area_fuel(w: i32, h: i32) -> u64 {
    (w.clamp(0, 1024) as u64 * h.clamp(0, 1024) as u64) / 256
}

impl fmt::Debug for App<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("name", &self.manifest.name())
            .field("stats", &self.stats())
            .finish()
    }
}
