# buildsrv

A development build server: compiles one app source (Rust or C) to a `.wasm` the runtime
accepts, or returns diagnostics trimmed for an LLM.

**Not here:** product stations: they never compile; only a station with `build.url` set uses
it.

**Layer:** host tool. Uses `apprt` to validate; used by tests of `station` and `appsvc`.
