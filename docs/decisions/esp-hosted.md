# ESP-Hosted: the ESP32-P4's WiFi

## Decision

- **The C6 keeps the slave its board ships.** The host speaks what ESP-Hosted 1.4 to 3.0
  share: the 12-byte frame, the PRIV start-up event, endpoint TLVs on SERIAL and the 2.x RPC
  ids. A 3.0 slave proposes a 20-byte header and RPC v3; unanswered, it keeps both old ones.
- **Protocol without I/O** (`crates/esphosted`): about 16 RPC messages written by hand, no
  protobuf generator.
- **Transport** (`firmware/esphost`) on esp-hal's SD host and the `sdio` crate: slot 1,
  4 bits, 40 MHz, 512-byte blocks to function 1, transfers that end at `0x1F800`. The slave's
  `PKT_LEN` and `TOKEN_RDATA` counts say what it has queued and how many frames it takes.
- **Zero-copy receive.** One read brings the slave's frames back to back (streaming mode; 3.0
  pads each to 4 bytes and ends its aggregate with an empty header) into an 8 kB buffer of
  internal RAM, aligned for the DMA; each station frame is an `RxFrame` in place, a buffer free
  when its last frame is dropped. A frame cut off at the end of a read is the only copy: to
  the front of the next buffer.
- **One seam:** `netrun::radio` names esp-radio's station functions or esphost's, by feature;
  the WiFi policy (`firmware/src/net/wifi.rs`) runs on a `Radio` trait with an implementation
  for each. On the ESP32 and S3 the frames' path compiles to the same code as before.
- **No retries.** A failed transfer loses its frame; a call without an answer in 10 s fails.
  The slave does not signal free buffers: while a frame waits for one, the count is read again
  after 1 ms (its flow control, not a retry).
- **A C6 that restarts on its own** loses the card's set-up: its transfers fail, or (in m5emu)
  it falls silent. After a failed transfer or an unanswered call the host reads the card's
  IO_ENABLE; without function 1 it starts the C6 again as at power-on. The second start-up
  event tells the WiFi driver to set the slave up again; the station reconnects as after a lost
  link. The RPC's own `ESPInit` event is not needed for this.
- **Entropy:** without a radio the RNG needs the SAR ADC; the P4's TRNG is backported from
  esp-hal 1.3 and read where v3 silicon has it (`LP_TRNG`).

## Slave versions

All five that boards ship work in m5emu (`tests/cloud_p4.py`: WiFi, sign-in, the bot's
commands, a chat message; m5emu needs `tools/ci/m5emu-sdio-restart.patch` for 3.0). What each
needs of the host:

| Slave | Mode | Needs |
| --- | --- | --- |
| 1.4.7 | packet, no version or mode tag | the station config's `threshold` and `pmf_cfg` always sent (it reads them blindly) |
| 2.3.2 | packet | the configuration given twice: else it drops the first association to apply it again and stays off |
| 2.12.3, 2.13.1 | streaming | nothing more |
| 3.0.10 | aggregating | padded frames read; its header and RPC offers left unanswered |

## Only hardware tells

SDIO at 40 MHz and its sampling phase, the 1.5 s boot wait after the C6's reset, what a C6
that restarted does on the bus (a timeout, or a card that answers unset), byte-mode
transfers whose length is not a multiple of 4, DMA and cache coherence, `LP_TRNG` on v3,
throughput and the call's CPU load.
