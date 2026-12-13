# fakegrok

A strict fake of the Grok backend, sign-in website and voice endpoint in one process, for every
client test, hostsim and the emulator.

**Not here:** production: no test needs the real service.

**Layer:** host tool. Uses `grokpb`; dev-dependency of `grokclient`, `grokvoice`, `convo`,
`station`.
