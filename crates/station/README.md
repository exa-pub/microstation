# station

The product core: the app, UI and audio tasks, the flows from boot to calls and updates, and
the `platform` traits a board implements.

**Not here:** protocols, DSP, drawing or file systems (the crates below); chip and board code
(`firmware`); the simulator (`stationsim`).

**Layer:** top of the portable crates; uses every feature and protocol crate and the
`uimodel` contract, never a board's UI. `firmware` and `stationsim` implement its `platform`
and run it.

**Inside**, from the bottom up, with no cycle:
- leaves: `bus` (what crosses between tasks), `config`, `platform`, `settings` and the like;
- `hub/`: what the network core's services share (devices, view, audio owner, updater and
  speech queues);
- services: `wifi`, `update/`, `cloud/` (the session), `voice/`, `apps`, `files`; the tasks
  `audio/` and `ui_task`. A service uses the hub and the leaves, not another service
  (`files` → `apps` aside);
- `run.rs`, the one place that joins them.

Snapshots: `UPDATE_SNAPSHOTS=1 cargo test` accepts changed pictures.
