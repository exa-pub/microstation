# Grok service: client choices

Choices in `grokclient`, `grokvoice` and `convo` that the protocol does not force.

- **Sign-in without typing.** A login intent shown as a QR code and a short code, polled
  with DPoP proofs signed by a P-256 key made on the device. No password on the device.
- **Rotated refresh tokens are on flash before the new access token is used**, so a power
  cut at any moment leaves a usable session. A refresh is never replayed.
- **No token refresh during a call:** a DPoP signature takes the network core for about
  90 ms. A call starts with a token valid for at least an hour.
- **Nothing waits for the transcript watch.** It can take seconds to answer; lists and
  chats are unary listings, and after a send the chat is polled until the watch is up.
- **Calls run app-side** ("app-run"): the device runs the bot's tools through the harness.
  The server-run mode exists behind `CallMode::PreferServerRun` and is not used.
- **Dictation is one unary request** with a WAV body. Streaming recognition needs HTTP/2,
  which the station does not speak.
- **The station reports a POSIX client OS** as the bot's computer: the service accepts it, and
  it makes the model use POSIX paths and `sh`. The shell's `help`, `/README.md` and exit
  status 127 correct what is not Linux.
- **The call's tools behaviour** (when to send `response.create`, the relay's answer) follows
  what the service is expected to do. `tools/fakegrok` models it strictly; it is not
  confirmed against production.
- **A dropped call is not redialled** (20 s without a frame ends it).
