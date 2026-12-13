# stationsim

The station on the host: virtual or real time, a mock platform (scripted WiFi, a WAV
microphone, a KV store, a PNG framebuffer, update flash) with both boards' screens, and a
harness that runs the three tasks next to a test script.

**Not here:** product logic (`station`); the scripted tool around it (`tools/hostsim`).

**Layer:** host only, above `station` and the board UIs; `station`'s tests and
`tools/hostsim` use it, never the firmware.
