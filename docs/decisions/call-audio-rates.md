# Call audio: 16 kHz up, 24 kHz down

Settled. Do not change it without asking the maintainer.

## Decision

- **Uplink 16 kHz**: the rate both boards capture at; no resampler in the call path.
- **Downlink 24 kHz**: the service's own rate, played as it comes, never resampled.

## Why

- With the same question, 16 kHz and 24 kHz input were recognised word for word alike, with
  the same latency; 16 kHz sends a third fewer bytes.
- The bot's voice is what the user listens to: 24 kHz keeps its quality. The service could
  send 16 kHz; that is not used.

## Consequences

- `CallConfig` carries separate microphone, wire and speaker rates.
- `tools/fakegrok` flags any other rate as a violation.
