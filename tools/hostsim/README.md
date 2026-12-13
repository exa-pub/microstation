# hostsim

The station's three tasks on a std platform, headless and scripted, for both boards, in virtual
time or against `tools/fakegrok`.

**Not here:** board timing, the radio and the real audio path (emulator and boards).

**Layer:** host tool over `stationsim`, `station`, `vfs`, `sonic`, `audiokit`, `uikit`.

`cargo test` runs `scripts/` for both boards; script commands are parsed in `src/script.rs`.
