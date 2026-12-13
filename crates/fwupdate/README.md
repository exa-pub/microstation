# fwupdate

Updates over the air, portable part: package and manifest formats, the A/B slot state machine
with our own rollback, resumable install, health rule, schedule.

**Not here:** flash access and HTTP (behind traits, implemented by `station` and `firmware`);
making packages (`tools/fwpack`).

**Layer:** engine, no dependencies here. Used by `station`, `firmware` and `tools/fwpack`. Why:
[rollback](../../docs/decisions/ota-rollback.md),
[updates](../../docs/decisions/firmware-updates.md).
