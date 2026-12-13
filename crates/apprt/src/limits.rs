//! Per-app limits. Every knob has a default suited to the Core2; the shell or the manifest may
//! override them per app.

/// Limits enforced on one app. `Default` gives the values documented on each field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    // ---- load time
    /// Largest accepted `.wasm` file. Default 256 KiB (translated code takes roughly 2x this).
    pub max_module_bytes: usize,
    /// Hard cap of the linear memory in bytes; a module whose *initial* memory is larger is
    /// refused, growth beyond it fails (`memory.grow` returns -1). Default 1 MiB.
    pub max_memory_bytes: usize,
    /// Most functions defined in the module. Default 4000.
    pub max_functions: u32,
    /// Most globals. Default 256.
    pub max_globals: u32,
    /// Most table elements (indirect call targets). Default 4096.
    pub max_table_elements: u32,
    /// Most data segments plus element segments. Default 1000.
    pub max_segments: u32,
    /// Deepest wasm call nesting before a `StackOverflow` trap. Default 128.
    pub max_call_depth: usize,
    /// Initial size of the interpreter's value stack in bytes (the hot, random-access structure;
    /// worth keeping in internal RAM). Default 2 KiB.
    pub value_stack_initial: usize,
    /// Largest size the value stack may grow to before a `StackOverflow` trap. Default 32 KiB.
    pub value_stack_max: usize,

    // ---- scheduling
    /// Fuel per execution slice: the upper bound of guest work between two executor yields.
    /// One fuel is roughly one wasm instruction. Default 20_000 (1-2 ms on the ESP32, estimated).
    pub slice_fuel: u64,
    /// Fuel an app may burn without making any blocking call before it is killed as hung
    /// ([`crate::ExitReason::Watchdog`]). 0 disables the watchdog. Default 20_000_000.
    pub watchdog_fuel: u64,
    /// Fuel an app may burn without resting (frame, sleep, I/O wait) before the runner makes it
    /// rest for [`Limits::rest_ms`], which caps the CPU share of busy apps. 0 disables
    /// throttling. Default 400_000.
    pub burst_fuel: u64,
    /// Length of a forced rest. Default 10 ms.
    pub rest_ms: u32,

    // ---- resources
    /// Files an app may have open at once (at most 8 handles in total). Default 4.
    pub max_open_files: u8,
    /// HTTP responses an app may have open at once. Default 2.
    pub max_open_http: u8,
    /// Bytes an app may write to files during one run (`record_file` included). Default 1 MiB.
    pub max_file_write_bytes: u64,
    /// Longest path in bytes. Default 128.
    pub max_path: usize,
    /// Longest URL in bytes. Default 1024.
    pub max_url: usize,
    /// Most request header bytes. Default 2048.
    pub max_http_headers: usize,
    /// Largest request body. Default 16 KiB.
    pub max_http_request_body: usize,
    /// Most body bytes delivered per response; reading on fails with `Errno::Limit`.
    /// Default 256 KiB.
    pub max_http_response_bytes: u32,
    /// HTTP requests per run. Default 1000.
    pub max_http_requests: u32,
    /// Timeout applied when the app passes none, and the upper bound of what it may ask for,
    /// in ms. Defaults 15_000 and 60_000.
    pub http_timeout_default_ms: u32,
    pub http_timeout_max_ms: u32,
    /// Longest single microphone recording in ms. Default 30_000.
    pub max_record_ms: u32,
    /// Total microphone time per run in ms. Default 300_000.
    pub max_record_total_ms: u32,
    /// Longest tone in ms. Default 10_000.
    pub max_tone_ms: u32,
    /// Longest log line in bytes (longer ones are cut). Default 256.
    pub max_log_line: usize,
    /// Log lines accepted per second (more are dropped and counted). Default 50.
    pub max_log_lines_per_sec: u32,
    /// Longest text drawn or measured per call in bytes (longer strings are cut). Default 512.
    pub max_text_bytes: usize,
    /// Settings key and value sizes. Defaults 64 and 1024.
    pub max_kv_key: usize,
    pub max_kv_value: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_module_bytes: 256 * 1024,
            max_memory_bytes: 1024 * 1024,
            max_functions: 4000,
            max_globals: 256,
            max_table_elements: 4096,
            max_segments: 1000,
            max_call_depth: 128,
            value_stack_initial: 2 * 1024,
            value_stack_max: 32 * 1024,
            slice_fuel: 20_000,
            watchdog_fuel: 20_000_000,
            burst_fuel: 400_000,
            rest_ms: 10,
            max_open_files: 4,
            max_open_http: 2,
            max_file_write_bytes: 1024 * 1024,
            max_path: 128,
            max_url: 1024,
            max_http_headers: 2048,
            max_http_request_body: 16 * 1024,
            max_http_response_bytes: 256 * 1024,
            max_http_requests: 1000,
            http_timeout_default_ms: 15_000,
            http_timeout_max_ms: 60_000,
            max_record_ms: 30_000,
            max_record_total_ms: 300_000,
            max_tone_ms: 10_000,
            max_log_line: 256,
            max_log_lines_per_sec: 50,
            max_text_bytes: 512,
            max_kv_key: 64,
            max_kv_value: 1024,
        }
    }
}

/// Total handle slots per app (files + HTTP responses).
pub const MAX_HANDLES: usize = 8;
