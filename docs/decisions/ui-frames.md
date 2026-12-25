# UI frames beside the audio: one frame is the longest step

## Decision

- The UI, the audio engine and a call's microphone share the APP core's one executor. A frame
  is painted and flushed in one piece; then the UI lets every task that became ready run
  before its next step (`ui_task.rs`).
- That takes two yields. The executor takes the ready tasks in batches, the last one woken
  first: after one yield the UI is the first of the batch the audio waits in, and draws a
  second frame before it.
- The framebuffer is filled by the word, in loops without calls ([image-size.md](image-size.md)):
  the cost of a frame is its pixels, and most of them are fills.
- **The limit:** while whole screens are drawn one after another, the audio waits at most
  80 ms of the 128 ms it has queued; 40 ms on the P4, whose cache misses m5emu does not count.
  `tests/boards.py` measures it (`redraw` on the bring-up console) on every board with a
  microphone, daily, and on the boards of a pull request.

## Why

- With one yield the engine waited for two frames: 2 × 60 ms at 1024 × 600, 2 × 100 ms at
  800 × 1280 (m5emu). The transmit ring ran dry, and the microphone, on its clock, lost
  samples. Nine tenths of a P4's frame was a call per pixel in the fill; without it a whole
  screen takes 4 to 9 ms. On the S3 PSRAM sets the time: 29 ms at 480 × 480.
- **Not in bands** with yields between them: every band lays the screen out again, the UI
  contract grows, and a panel that streams the framebuffer shows half a picture for longer.
- **Not the engine in an executor of its own** above the UI: the microphone's reader and the
  echo canceller would still wait, with 128 ms of queue, and I2C and the queues would be shared
  between priorities on every board.
- **Not longer rings:** they hide a slow frame and add delay to a call.

## Limits

- On a P4 chip painting PSRAM through the caches and writing them back takes longer than in
  m5emu; the rest of the 128 ms is for that. A board's `mic:` log line says how long the engine
  waited.
- One-bit panels (e-paper, the RLCD) are measured, not held to the limit: their flush turns the
  whole picture to bits in one step, up to 0.6 s on the ePaper-3.97. A call loses sound there.
- A larger S3 screen, or a P4 board beyond the limit, needs the bands.
