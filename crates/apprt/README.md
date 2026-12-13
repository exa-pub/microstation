# apprt

The app runtime: loads, validates and runs a WebAssembly module (wasmi) in fuel slices, and
maps the `m5_v1` imports onto one `Host` trait.

**Not here:** what the imports do (the embedder's `Host`, in `appsvc`); admission and limits
across apps.

**Layer:** engine. No dependency on other crates here; used by `appsvc` and `tools/buildsrv`.
Why wasmi: [decision](../../docs/decisions/wasm-runtime.md).

The SDK files are checked against the imports: `UPDATE_GENERATED=1 cargo test` rewrites them.
