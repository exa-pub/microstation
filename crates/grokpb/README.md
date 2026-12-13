# grokpb

The Grok service's protobuf wire types, generated from `proto/`, with no I/O.

**Not here:** transport or logic: that is `grokclient` and `grokvoice`.

**Layer:** bottom of the Grok stack. Used by `grokclient`, `grokvoice` and `tools/fakegrok`.

Regenerate from the repository root: `cargo run --manifest-path crates/grokpb/xtask/Cargo.toml`
(`-- --check` fails if stale).
