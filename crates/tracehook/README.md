# tracehook

Trace points for a bring-up timeline of a call's audio. Empty functions unless the `on` feature
is set.

**Not here:** the trace buffer and its dump (`firmware`, `bringup` builds only).

**Layer:** bottom, no dependencies. Called by `convo`, `grokvoice`, `station` and the vendored
radio driver.
