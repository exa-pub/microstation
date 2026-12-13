# Updates: stock bootloader, our own rollback

## Decision

- The stock ESP-IDF second-stage bootloader is used unchanged: a custom one could not itself
  be updated safely. It boots the valid `otadata` entry with the higher sequence number and
  has no rollback.
- The firmware builds the rollback on top (`crates/fwupdate`):
  - the new entry goes into the `otadata` sector not in use; its sequence number is written
    last, as the commit. The old entry is never touched;
  - the entry's 20 label bytes, which the bootloader ignores, hold a **trial record** (boot
    count, confirmed and rejected marks, version, health target);
  - `fwupdate::boot_check` is the first statement of `main`; an unconfirmed image that
    reaches its fourth boot invalidates itself and the bootloader returns to the old one.
- **Healthy** = as far as the old image got (screen, WiFi, one authenticated exchange)
  within 10 minutes, then up for 30 s. An offline install expects no network.

## Consequences

- Host tests cut the power at every flash operation of an update and its recovery.
- An image that hangs before `boot_check` is not covered.
- Cable flashes must erase `otadata`, or a board that updated itself keeps booting the old
  slot ([development.md](../development.md#flashing)).
- Three quick resets of a freshly updated board roll it back.
- A new partition table or bootloader needs a cable.
